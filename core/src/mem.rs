//! Guest virtual memory management.
//!
//! Android guest pages are 4 KB; Apple Silicon host pages are 16 KB. Twoyi
//! solves the mismatch with a 48-bit VMA region plus a software data TLB so
//! guest page tables never need a real kernel. Here we model the VMA allocator
//! and the translation lookaside buffer used by the address-translation path.

use std::collections::HashMap;

pub const GUEST_PAGE: u64 = 4096;
pub const HOST_PAGE: u64 = 16384;

/// A guest virtual memory area.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Vma {
    pub start: u64,
    pub len: u64,
    /// Host-side base this VMA is backed by.
    pub host_base: u64,
}

/// Software data TLB: caches guest-page → host-page translations.
#[derive(Debug, Default)]
pub struct SoftwareTlb {
    entries: HashMap<u64, u64>,
    hits: u64,
    misses: u64,
}

impl SoftwareTlb {
    pub fn translate(&mut self, guest_page: u64) -> Option<u64> {
        if let Some(&host) = self.entries.get(&guest_page) {
            self.hits += 1;
            return Some(host);
        }
        self.misses += 1;
        None
    }

    pub fn insert(&mut self, guest_page: u64, host_page: u64) {
        self.entries.insert(guest_page, host_page);
    }

    pub fn hit_rate(&self) -> f64 {
        let total = self.hits + self.misses;
        if total == 0 { 0.0 } else { self.hits as f64 / total as f64 }
    }
}

/// 48-bit guest address-space allocator.
#[derive(Debug)]
pub struct VmaSpace {
    cursor: u64,
    vmas: Vec<Vma>,
    pub tlb: SoftwareTlb,
}

impl VmaSpace {
    /// Guest address space starts at 0x0000_1000_0000_0000 (48-bit layout).
    pub fn new() -> Self {
        Self { cursor: 0x0000_1000_0000_0000, vmas: Vec::new(), tlb: SoftwareTlb::default() }
    }

    /// Map `len` bytes, returning the guest base address.
    pub fn map(&mut self, len: u64, host_base: u64) -> Vma {
        let len = align_up(len, GUEST_PAGE);
        let vma = Vma { start: self.cursor, len, host_base };
        self.cursor += len;
        self.vmas.push(vma);
        vma
    }

    /// Translate a guest virtual address to a host address via the software TLB.
    pub fn translate(&mut self, guest_addr: u64) -> Option<u64> {
        let page = guest_addr / GUEST_PAGE;
        let off = guest_addr % GUEST_PAGE;
        if let Some(host_page) = self.tlb.translate(page) {
            return Some(host_page + off);
        }
        for vma in &self.vmas {
            if guest_addr >= vma.start && guest_addr < vma.start + vma.len {
                let guest_off = guest_addr - vma.start;
                let host_page_base = vma.host_base + guest_off;
                self.tlb.insert(page, host_page_base - off);
                return Some(host_page_base);
            }
        }
        None
    }
}

pub fn align_up(value: u64, align: u64) -> u64 {
    (value + align - 1) / align * align
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_and_translates() {
        let mut space = VmaSpace::new();
        let vma = space.map(4096, 0x7000_0000_0000);
        let host = space.translate(vma.start + 0x10).unwrap();
        assert_eq!(host, 0x7000_0000_0010);
        // second hit goes through the TLB
        assert!(space.translate(vma.start + 0x20).is_some());
    }
}
