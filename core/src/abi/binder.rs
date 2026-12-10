//! Userspace virtual Binder (`/dev/binder`) for Android IPC.
//!
//! Android's servicemanager, zygote and surfaceflinger all talk over Binder.
//! Instead of a kernel driver, Graft routes Binder transactions through a
//! userspace message bus. This module models the node/service registry and
//! the transaction envelope; a real build wires it to a Mach message or a
//! local socket transport.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};

/// A Binder handle (28-bit object id, like the kernel's `binder_ref`).
pub type BinderHandle = u32;

/// A registered Binder service name → handle.
#[derive(Debug, Default)]
pub struct ServiceManager {
    services: HashMap<String, BinderHandle>,
    next: AtomicU32,
}

impl Clone for ServiceManager {
    fn clone(&self) -> Self {
        Self {
            services: self.services.clone(),
            next: AtomicU32::new(self.next.load(Ordering::SeqCst)),
        }
    }
}

impl ServiceManager {
    pub fn new() -> Self {
        Self::default()
    }

    /// `add_service(name, node)` — returns the assigned handle.
    pub fn add_service(&mut self, name: impl Into<String>) -> BinderHandle {
        let h = self.next.fetch_add(1, Ordering::SeqCst) + 1;
        self.services.insert(name.into(), h);
        h
    }

    /// `get_service(name)`.
    pub fn get(&self, name: &str) -> Option<BinderHandle> {
        self.services.get(name).copied()
    }

    pub fn len(&self) -> usize {
        self.services.len()
    }

    pub fn is_empty(&self) -> bool {
        self.services.is_empty()
    }

    /// All live handles, used by the bus to validate transactions.
    pub fn values(&self) -> impl Iterator<Item = BinderHandle> + '_ {
        self.services.values().copied()
    }
}

/// A Binder transaction envelope.
#[derive(Debug, Clone)]
pub struct Transaction {
    pub target: BinderHandle,
    pub code: u32,
    pub data: Vec<u8>,
}

/// Result of a Binder transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransactionError {
    UnknownHandle(BinderHandle),
    DeadObject,
}

/// Routes transactions to registered service nodes.
#[derive(Debug, Default, Clone)]
pub struct BinderBus {
    pub services: ServiceManager,
    delivered: Vec<Transaction>,
}

impl BinderBus {
    pub fn new() -> Self {
        Self::default()
    }

    /// Deliver a transaction if the target handle is live.
    pub fn transact(&mut self, tx: Transaction) -> Result<(), TransactionError> {
        let live = self.services.values().any(|h| h == tx.target);
        if !live {
            return Err(TransactionError::DeadObject);
        }
        self.delivered.push(tx);
        Ok(())
    }

    pub fn delivered(&self) -> &[Transaction] {
        &self.delivered
    }
}

/// Kernel Binder ioctl / command protocol numbers (AArch64, LP64).
///
/// We match on the low 16 bits (`_IOC_NR` + type byte) rather than the full
/// encoded word: the high bits encode direction and payload size, which vary
/// with struct layout, while `0x6201` (binder WRITE_READ) is stable.
pub mod proto {
    /// `BINDER_WRITE_READ` — `_IOWR('b', 1, binder_write_read)`.
    pub const IOCTL_WRITE_READ: u64 = 0x6201;
    /// `BINDER_SET_MAX_THREADS` — `_IOW('b', 5, size_t)`.
    pub const IOCTL_SET_MAX_THREADS: u64 = 0x6205;
    /// `BINDER_SET_CONTEXT_MGR` — servicemanager registers as handle 0.
    pub const IOCTL_SET_CONTEXT_MGR: u64 = 0x6207;
    /// `BINDER_THREAD_EXIT`.
    pub const IOCTL_THREAD_EXIT: u64 = 0x6208;
    /// `BINDER_VERSION` — returns the binder protocol version (7).
    pub const IOCTL_VERSION: u64 = 0x6209;

    // BC_* commands: guest writes these into `write_buffer`.
    pub const BC_TRANSACTION: u32 = 0x6300;
    pub const BC_REPLY: u32 = 0x6301;
    pub const BC_FREE_BUFFER: u32 = 0x6303;
    pub const BC_INCREFS: u32 = 0x6304;
    pub const BC_ACQUIRE: u32 = 0x6305;
    pub const BC_RELEASE: u32 = 0x6306;
    pub const BC_DECREFS: u32 = 0x6307;
    pub const BC_REGISTER_LOOPER: u32 = 0x630b;
    pub const BC_ENTER_LOOPER: u32 = 0x630c;
    pub const BC_EXIT_LOOPER: u32 = 0x630d;
    pub const BC_REQUEST_DEATH_NOTIFICATION: u32 = 0x630e;

    // BR_* commands: driver writes these into `read_buffer`.
    pub const BR_ERROR: u32 = 0x7200;
    pub const BR_OK: u32 = 0x7201;
    pub const BR_TRANSACTION: u32 = 0x7202;
    pub const BR_REPLY: u32 = 0x7203;
    pub const BR_TRANSACTION_COMPLETE: u32 = 0x7206;
    pub const BR_NOOP: u32 = 0x720c;
    pub const BR_SPAWN_LOOPER: u32 = 0x720d;
    pub const BR_FAILED_REPLY: u32 = 0x7211;

    /// `BINDER_CURRENT_PROTOCOL_VERSION`.
    pub const PROTOCOL_VERSION: i32 = 7;

    /// `struct binder_write_read` has six 64-bit fields (48 bytes).
    pub const BINDER_WRITE_READ_SIZE: usize = 48;
    /// `struct binder_transaction_data` is 64 bytes on LP64.
    pub const BINDER_TRANSACTION_DATA_SIZE: usize = 64;
}

/// The context manager (servicemanager) is always handle 0 in Binder.
pub const CONTEXT_MGR_HANDLE: BinderHandle = 0;

/// Result of processing a `BINDER_WRITE_READ` ioctl: the BR command stream
/// that must be copied back into the guest's `read_buffer`.
#[derive(Debug, Default)]
pub struct WriteReadResult {
    /// Serialized BR_* commands and payloads.
    pub read: Vec<u8>,
    /// Number of bytes of `write_buffer` consumed.
    pub write_consumed: usize,
}

impl BinderBus {
    /// Process one `BINDER_WRITE_READ`: parse the BC command stream and emit
    /// the corresponding BR replies.
    ///
    /// `write` is the guest's `write_buffer`; `read_capacity` is the guest's
    /// `read_size`. `read_parcel(ptr, size)` fetches a transaction's Parcel
    /// from guest memory — injected as a callback so this module stays free of
    /// any address-space dependency and remains byte-in/byte-out testable.
    /// A BC_TRANSACTION targeting the context manager is looked up in the
    /// service registry: ADD_SERVICE registers the name decoded from the
    /// Parcel, GET_SERVICE / CHECK_SERVICE return its handle.
    pub fn write_read(
        &mut self,
        write: &[u8],
        read_capacity: usize,
        read_parcel: &dyn Fn(u64, usize) -> Option<Vec<u8>>,
    ) -> WriteReadResult {
        let mut out = WriteReadResult::default();
        let mut i = 0usize;
        while i + 4 <= write.len() {
            let cmd = u32::from_le_bytes(write[i..i + 4].try_into().unwrap());
            i += 4;
            match cmd {
                proto::BC_ENTER_LOOPER | proto::BC_REGISTER_LOOPER => {
                    push_u32(&mut out.read, proto::BR_NOOP);
                }
                proto::BC_EXIT_LOOPER => {
                    push_u32(&mut out.read, proto::BR_NOOP);
                }
                proto::BC_FREE_BUFFER => {
                    // Payload is a single binder_uintptr_t (8 bytes).
                    if i + 8 > write.len() { break; }
                    i += 8;
                    push_u32(&mut out.read, proto::BR_NOOP);
                }
                proto::BC_INCREFS | proto::BC_ACQUIRE | proto::BC_RELEASE
                | proto::BC_DECREFS | proto::BC_REQUEST_DEATH_NOTIFICATION => {
                    // Payload is one 32-bit handle (or handle+cookie for death
                    // notification); consume it and acknowledge with BR_NOOP.
                    let n = if cmd == proto::BC_REQUEST_DEATH_NOTIFICATION { 16 } else { 4 };
                    if i + n > write.len() { break; }
                    i += n;
                    push_u32(&mut out.read, proto::BR_NOOP);
                }
                proto::BC_TRANSACTION | proto::BC_REPLY => {
                    if i + proto::BINDER_TRANSACTION_DATA_SIZE > write.len() { break; }
                    let td = &write[i..i + proto::BINDER_TRANSACTION_DATA_SIZE];
                    i += proto::BINDER_TRANSACTION_DATA_SIZE;
                    self.transaction(td, cmd == proto::BC_REPLY, read_parcel, &mut out.read);
                }
                _ => {
                    // Unknown command: stop rather than mis-parse the stream.
                    break;
                }
            }
            if out.read.len() >= read_capacity { break; }
        }
        out.write_consumed = i;
        out.read.truncate(read_capacity);
        out
    }

    /// Handle one BC_TRANSACTION / BC_REPLY. `td` is a 64-byte
    /// `binder_transaction_data`. For transactions to the context manager we
    /// implement the servicemanager protocol (ADD_SERVICE / GET_SERVICE).
    fn transaction(
        &mut self,
        td: &[u8],
        is_reply: bool,
        read_parcel: &dyn Fn(u64, usize) -> Option<Vec<u8>>,
        out: &mut Vec<u8>,
    ) {
        let target = u64::from_le_bytes(td[0..8].try_into().unwrap()) as u32;
        let code = u32::from_le_bytes(td[16..20].try_into().unwrap());
        let data_size = u64::from_le_bytes(td[32..40].try_into().unwrap()) as usize;
        // data.ptr.buffer lives at offset 48 in binder_transaction_data (LP64).
        let buffer_ptr = u64::from_le_bytes(td[48..56].try_into().unwrap());

        // Every BC_TRANSACTION gets a BR_TRANSACTION_COMPLETE; BC_REPLY gets
        // BR_NOOP (the kernel sends TRANSACTION_COMPLETE for the outgoing
        // transaction, not for the reply).
        if !is_reply {
            push_u32(out, proto::BR_TRANSACTION_COMPLETE);
        }

        // Fetch the request Parcel from guest memory.
        let parcel = if buffer_ptr != 0 && data_size > 0 {
            read_parcel(buffer_ptr, data_size.min(4096)).unwrap_or_default()
        } else {
            Vec::new()
        };

        if is_reply || target != CONTEXT_MGR_HANDLE {
            // No live peer process to deliver to in the synthetic image; the
            // transaction is still recorded so tests and tracing can see it.
            self.delivered.push(Transaction {
                target: target as BinderHandle,
                code,
                data: parcel,
            });
            return;
        }

        // IServiceManager transaction codes (FIRST_CALL_TRANSACTION = 1).
        const GET_SERVICE: u32 = 1;
        const CHECK_SERVICE: u32 = 2;
        const ADD_SERVICE: u32 = 3;
        const LIST_SERVICES: u32 = 4;
        let name = crate::abi::parcel::service_name(&parcel);
        let reply: i32 = match code {
            ADD_SERVICE => {
                // add_service returns 0 on success; register the name decoded
                // from the Parcel (fall back to a generated name only when the
                // guest sent something we cannot parse).
                let n = name.unwrap_or_else(|| format!("svc{}", self.services.len() + 1));
                self.services.add_service(n);
                0
            }
            GET_SERVICE | CHECK_SERVICE => {
                // Return the live handle for the requested service, or 0
                // (null binder / not found). This is the key to real service
                // discovery: a non-zero handle means the client can transact.
                name.and_then(|n| self.services.get(&n)).map(|h| h as i32).unwrap_or(0)
            }
            LIST_SERVICES => self.services.len() as i32,
            _ => -1, // UNKNOWN_TRANSACTION
        };
        push_br_reply(out, reply);
    }
}

fn push_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}

/// Append a BR_REPLY envelope whose `binder_transaction_data` carries one
/// 4-byte payload at offset 0 (a status code / handle in servicemanager).
fn push_br_reply(out: &mut Vec<u8>, payload: i32) {
    push_u32(out, proto::BR_REPLY);
    let mut td = [0u8; proto::BINDER_TRANSACTION_DATA_SIZE];
    // target.ptr = 0, cookie = 0, code = 0, flags = 0, sender pid/euid = 0.
    td[32..40].copy_from_slice(&4u64.to_le_bytes()); // data_size
    td[40..48].copy_from_slice(&0u64.to_le_bytes()); // offsets_size
    // data.ptr.buffer (offset 48) and offsets (offset 56) are guest pointers;
    // the caller patches them after staging the payload in guest memory.
    td[56..60].copy_from_slice(&(payload as u32).to_le_bytes());
    // Stash the payload inline in the buffer field's low word as a fallback so
    // the reply is meaningful even before guest-memory staging is wired up.
    td[48..52].copy_from_slice(&(payload as u32).to_le_bytes());
    out.extend_from_slice(&td);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registers_and_routes() {
        let mut bus = BinderBus::new();
        let h = bus.services.add_service("surfaceflinger");
        assert_eq!(bus.services.get("surfaceflinger"), Some(h));
        bus.transact(Transaction { target: h, code: 1, data: vec![1, 2, 3] }).unwrap();
        assert_eq!(bus.delivered().len(), 1);
        assert!(bus.transact(Transaction { target: 999, code: 1, data: vec![] }).is_err());
    }
}
