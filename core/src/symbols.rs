//! Bionic → Darwin symbol dispatch table.
//!
//! Android guest code is compiled against bionic (Android's libc). Its
//! `open`, `pthread_mutex_lock`, etc. must never silently fall through to
//! Darwin's identically-named exports: struct layouts, errno values, flag
//! constants and even `pthread_mutex_t` sizes differ (bionic arm64 = 40 bytes,
//! Darwin arm64 = 64 bytes). Every symbol is classified explicitly:
//!
//! - `Direct`: signature, layout and semantics are identical → forward as-is.
//! - `Wrap`: differences exist → route through a hand-written shim.
//! - `Data`: guest directly reads/writes global objects → provide bionic
//!   shaped storage (`__sF`, `environ`, TLS, …).

use std::collections::HashMap;

/// How a bionic symbol is resolved against the Darwin host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SymbolKind {
    Direct,
    Wrap,
    Data,
}

/// One entry in the dispatch table.
#[derive(Debug, Clone)]
pub struct Symbol {
    pub name: &'static str,
    pub kind: SymbolKind,
    /// Offset into the shim table for `Wrap`/`Data`, unused for `Direct`.
    pub shim: usize,
}

/// The bionic ABI dispatch table.
#[derive(Debug, Default)]
pub struct DispatchTable {
    entries: HashMap<&'static str, Symbol>,
}

impl DispatchTable {
    /// Build a table preloaded with the symbols most games touch.
    pub fn with_common() -> Self {
        let mut t = Self::default();
        // Direct: pure math / string primitives with identical ABI.
        for name in [
            "strlen", "memcpy", "memset", "memmove", "strcmp", "strncmp",
            "sin", "cos", "sqrt", "floor", "ceil", "pow",
        ] {
            t.insert(Symbol { name, kind: SymbolKind::Direct, shim: 0 });
        }
        // Wrap: syscall / pthread / errno semantics differ.
        for (i, name) in [
            "open", "openat", "read", "write", "close", "ioctl",
            "pthread_mutex_lock", "pthread_mutex_unlock", "pthread_create",
            "mmap", "munmap", "stat", "fstat", "getpid", "dlopen",
        ]
        .into_iter()
        .enumerate()
        {
            t.insert(Symbol { name, kind: SymbolKind::Wrap, shim: i + 1 });
        }
        // Data: bionic-shaped globals the guest reads/writes directly.
        for (i, name) in ["__sF", "environ", "__stack_chk_guard"].into_iter().enumerate() {
            t.insert(Symbol { name, kind: SymbolKind::Data, shim: i + 1 });
        }
        t
    }

    pub fn insert(&mut self, sym: Symbol) {
        self.entries.insert(sym.name, sym);
    }

    pub fn lookup(&self, name: &str) -> Option<&Symbol> {
        self.entries.get(name)
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// All wrap shims that must be implemented before a guest can link.
    pub fn required_shims(&self) -> Vec<&'static str> {
        let mut v: Vec<_> = self
            .entries
            .values()
            .filter(|s| s.kind != SymbolKind::Direct)
            .map(|s| s.name)
            .collect();
        v.sort_unstable();
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_silent_fallthrough() {
        let t = DispatchTable::with_common();
        assert_eq!(t.lookup("open").unwrap().kind, SymbolKind::Wrap);
        assert_eq!(t.lookup("memcpy").unwrap().kind, SymbolKind::Direct);
        assert_eq!(t.lookup("__sF").unwrap().kind, SymbolKind::Data);
        assert!(t.lookup("nonexistent").is_none());
        assert!(!t.required_shims().is_empty());
    }
}
