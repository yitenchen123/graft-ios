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
#[derive(Debug, Default)]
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
