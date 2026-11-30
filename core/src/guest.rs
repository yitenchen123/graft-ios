//! User-space Linux ABI surface provided to the Android guest.
//!
//! Twoyi avoids a real Linux kernel by reimplementing the interfaces Android
//! actually uses: Binder IPC, the property trie, futex priority inheritance,
//! and a 48-bit VMA layer that reconciles 4 KB guest pages with 16 KB host
//! pages. This module defines the dispatch surface those subsystems plug into.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};

/// A guest syscall number (ARM64 Linux convention).
pub type SyscallNo = u32;

/// Result of translating one guest syscall to host operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyscallOutcome {
    /// Fully handled in user space; return this value to the guest.
    Handled(i64),
    /// Forwarded to a Darwin host call.
    Forwarded(i64),
    /// Not implemented yet — guest sees ENOSYS.
    Unsupported,
}

/// Guest property area mirror (`/dev/__properties__`).
#[derive(Debug, Default)]
pub struct PropertyArea {
    props: HashMap<String, String>,
    /// Monotonic serial, mirroring bionic's property trie generation counter.
    serial: AtomicU64,
}

impl PropertyArea {
    pub fn get(&self, key: &str) -> Option<&str> {
        self.props.get(key).map(String::as_str)
    }

    pub fn set(&mut self, key: impl Into<String>, value: impl Into<String>) {
        self.props.insert(key.into(), value.into());
        self.serial.fetch_add(1, Ordering::SeqCst);
    }

    pub fn generation(&self) -> u64 {
        self.serial.load(Ordering::SeqCst)
    }
}

/// The ABI dispatch hub. Subsystems (binder, properties, futex, VMA) register
/// themselves here; the translator calls `syscall()` for every guest trap.
#[derive(Debug, Default)]
pub struct AbiHub {
    pub properties: PropertyArea,
    handled: HashMap<SyscallNo, String>,
}

impl AbiHub {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a syscall as handled by a named subsystem.
    pub fn register(&mut self, no: SyscallNo, subsystem: &str) {
        self.handled.insert(no, subsystem.to_string());
    }

    /// Translate one guest syscall.
    pub fn syscall(&self, no: SyscallNo, arg1: u64, arg2: u64) -> SyscallOutcome {
        match self.handled.get(&no) {
            None => SyscallOutcome::Unsupported,
            Some(name) if name == "properties" => {
                // __system_property_get(key_ptr, buf_ptr) — pointers are guest
                // addresses; a real build translates through the VMA layer.
                let _ = (arg1, arg2);
                SyscallOutcome::Handled(0)
            }
            Some(_) => SyscallOutcome::Forwarded(0),
        }
    }

    pub fn handles(&self, no: SyscallNo) -> bool {
        self.handled.contains_key(&no)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn property_generation_advances() {
        let mut p = PropertyArea::default();
        p.set("ro.build.version.release", "13");
        assert_eq!(p.get("ro.build.version.release"), Some("13"));
        assert_eq!(p.generation(), 1);
    }

    #[test]
    fn unhandled_syscall_is_enosys() {
        let hub = AbiHub::new();
        assert_eq!(hub.syscall(999, 0, 0), SyscallOutcome::Unsupported);
    }
}
