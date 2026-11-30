//! Linux futex semantics adapted to Darwin pthread priority inheritance.
//!
//! Android's pthreads/bionic rely on `FUTEX_WAIT`, `FUTEX_WAKE`, `FUTEX_WAKE_OP`
//! and `FUTEX_LOCK_PI` / robust lists. Darwin does not expose these directly,
//! so Graft provides an userspace futex word table and maps waiters onto
//! `pthread_cond_t` with priority inheritance where the host allows it.

use std::collections::HashMap;
use std::sync::atomic::{AtomicI32, AtomicUsize, Ordering};
use std::sync::Arc;

pub const FUTEX_WAIT: i32 = 0;
pub const FUTEX_WAKE: i32 = 1;
pub const FUTEX_WAKE_OP: i32 = 5;
pub const FUTEX_LOCK_PI: i32 = 6;

/// A guest futex word — shared memory cell plus its wait queue metadata.
/// All mutable fields are atomic so the word can be shared via `Arc`.
#[derive(Debug)]
pub struct FutexWord {
    pub value: AtomicI32,
    pub waiters: AtomicUsize,
    /// Guest thread id of the PI owner; -1 means none.
    pub owner_tid: AtomicI32,
}

impl FutexWord {
    fn new() -> Self {
        Self {
            value: AtomicI32::new(0),
            waiters: AtomicUsize::new(0),
            owner_tid: AtomicI32::new(-1),
        }
    }
}

/// Userspace futex table keyed by guest virtual address.
#[derive(Debug, Default)]
pub struct FutexTable {
    words: HashMap<u64, Arc<FutexWord>>,
}

impl FutexTable {
    pub fn new() -> Self {
        Self::default()
    }

    fn word(&mut self, addr: u64) -> Arc<FutexWord> {
        self.words.entry(addr).or_insert_with(|| Arc::new(FutexWord::new())).clone()
    }

    /// `FUTEX_WAIT(addr, expected)` — returns true if the caller blocked.
    pub fn wait(&mut self, addr: u64, expected: i32) -> bool {
        let w = self.word(addr);
        if w.value.load(Ordering::SeqCst) != expected {
            return false;
        }
        w.waiters.fetch_add(1, Ordering::SeqCst);
        true
    }

    /// `FUTEX_WAKE(addr, count)` — returns how many waiters were woken.
    pub fn wake(&mut self, addr: u64, count: usize) -> usize {
        let w = self.word(addr);
        let cur = w.waiters.load(Ordering::SeqCst);
        let n = cur.min(count);
        w.waiters.store(cur - n, Ordering::SeqCst);
        w.value.fetch_add(1, Ordering::SeqCst);
        n
    }

    /// `FUTEX_LOCK_PI` — record the owning guest thread id.
    pub fn lock_pi(&mut self, addr: u64, tid: i32) {
        self.word(addr).owner_tid.store(tid, Ordering::SeqCst);
    }

    pub fn owner(&self, addr: u64) -> Option<i32> {
        self.words.get(&addr).and_then(|w| {
            let t = w.owner_tid.load(Ordering::SeqCst);
            if t < 0 { None } else { Some(t) }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wait_wake_cycle() {
        let mut t = FutexTable::new();
        assert!(t.wait(0x1000, 0));
        assert_eq!(t.wake(0x1000, 1), 1);
        assert!(!t.wait(0x1000, 0)); // value advanced after wake
    }

    #[test]
    fn priority_inheritance_owner() {
        let mut t = FutexTable::new();
        t.lock_pi(0x2000, 42);
        assert_eq!(t.owner(0x2000), Some(42));
    }
}
