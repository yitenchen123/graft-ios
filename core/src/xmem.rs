//! Dual-view executable memory manager.
//!
//! iOS enforces W^X: a page is either writable or executable, never both, and
//! AMFI requires executable pages to originate from signed code. Graft needs
//! two *views* of the same physical pages:
//!
//! - an **RW view** used by the linker/translator to write machine code and
//!   apply relocations;
//! - an **RX view** mapped from the same pages, which is what the CPU jumps to.
//!
//! On a JIT-capable host we create the RX alias at runtime. On stock iOS we
//! never call this path — AOT code is already in the signed `__TEXT` segment.
//! Memory is intentionally never returned (a one-shot quota) to avoid W^X
//! page flips that AMFI would reject.

// Only real iOS devices get the mach_vm double-map path. macOS CI runners
// also report target_vendor=apple, but there the unit tests only exercise
// bookkeeping — running mach_vm_remap on a host test binary caused SIGBUS.
#[cfg(target_os = "ios")]
use std::ffi::c_int;

#[cfg(target_os = "ios")]
extern "C" {
    fn mach_vm_allocate(task: u32, address: *mut u64, size: u64, flags: c_int) -> c_int;
    fn mach_vm_remap(
        target_task: u32,
        address: *mut u64,
        size: u64,
        mask: u64,
        anywhere: c_int,
        src_task: u32,
        src_address: u64,
        copy: c_int,
        protect: c_int,
        max_protection: c_int,
        inheritance: c_int,
        shared: c_int,
        reserved: c_int,
    ) -> c_int;
    fn mach_task_self() -> u32;
}

/// Error from the executable-memory allocator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum XmemError {
    AllocationFailed,
    RemapFailed,
    UnsupportedHost,
}

/// A region of executable memory with separate RW and RX views.
#[derive(Debug)]
pub struct DualView {
    /// Writable view (translator writes here).
    pub rw: *mut u8,
    /// Executable view (CPU fetches here), aliases the same pages as `rw`.
    pub rx: *const u8,
    /// Size in bytes.
    pub len: usize,
}

// Safety: the two views alias immutable physical pages after publication;
// callers must respect the write-then-seal lifecycle documented below.
unsafe impl Send for DualView {}
unsafe impl Sync for DualView {}

impl DualView {
    /// Allocate `len` bytes and map both an RW and an RX view.
    ///
    /// # Safety
    /// Only call on a host where runtime codegen is permitted (JIT granted or
    /// jailbroken). On stock iOS this will fail at the AMFI layer by design.
    pub unsafe fn allocate(len: usize) -> Result<Self, XmemError> {
        if len == 0 {
            return Err(XmemError::AllocationFailed);
        }
        #[cfg(target_os = "ios")]
        {
            let task = mach_task_self();
            let mut rw_addr: u64 = 0;
            // VM_FLAGS_ANYWHERE = 0x1, VM_PROT_READ|WRITE = 0x3
            if mach_vm_allocate(task, &mut rw_addr, len as u64, 0x1) != 0 {
                return Err(XmemError::AllocationFailed);
            }
            let mut rx_addr: u64 = 0;
            // mach_vm_remap with copy=0 gives a shared alias of the same pages.
            let rc = mach_vm_remap(
                task, &mut rx_addr, len as u64, 0, 0x1, task, rw_addr, 0,
                0x5, /* READ|EXECUTE */ 0x5, 0x1, 0, 0,
            );
            if rc != 0 {
                return Err(XmemError::RemapFailed);
            }
            Ok(DualView {
                rw: rw_addr as *mut u8,
                rx: rx_addr as *const u8,
                len,
            })
        }
        #[cfg(not(target_os = "ios"))]
        {
            // macOS CI runners and Linux dev hosts: model the dual view with
            // a single allocation. Unit tests only exercise bookkeeping; the
            // real mach_vm path is compiled only for iOS devices.
            let layout = std::alloc::Layout::from_size_align(len, 16)
                .map_err(|_| XmemError::AllocationFailed)?;
            let ptr = std::alloc::alloc_zeroed(layout);
            if ptr.is_null() {
                return Err(XmemError::AllocationFailed);
            }
            Ok(DualView { rw: ptr, rx: ptr as *const u8, len })
        }
    }

    /// Write translated bytes into the RW view before sealing.
    pub fn write(&mut self, code: &[u8]) -> Result<(), XmemError> {
        if code.len() > self.len {
            return Err(XmemError::AllocationFailed);
        }
        // SAFETY: caller owns this region and is in the write phase.
        unsafe { std::ptr::copy_nonoverlapping(code.as_ptr(), self.rw, code.len()) };
        Ok(())
    }

    /// Resolve an offset in the RW view to its executable address in the RX view.
    pub fn entry(&self, offset: usize) -> Option<*const u8> {
        if offset >= self.len {
            return None;
        }
        // SAFETY: both views are the same length and alias the same pages.
        Some(unsafe { self.rx.add(offset) })
    }
}

impl Drop for DualView {
    fn drop(&mut self) {
        // Deliberately leaked: page-flip avoidance means we never unmap code
        // pages. This mirrors Husk's "allocate once, never return" policy.
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allocate_and_write() {
        let mut region = unsafe { DualView::allocate(4096).unwrap() };
        region.write(&[0x90, 0x90]).unwrap();
        assert!(region.entry(0).is_some());
        assert!(region.entry(4096).is_none());
    }
}
