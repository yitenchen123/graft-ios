//! Guest virtual memory and the Linux memory syscalls' backing store.
//!
//! Android guest pages are 4 KB; Apple Silicon host pages are 16 KB. Twoyi
//! solves the mismatch with a 48-bit VMA region plus a software data TLB so
//! guest page tables never need a real kernel. Here we model the VMA allocator
//! and the translation lookaside buffer used by the address-translation path,
//! and provide the concrete page store the interpreter executes against.
//!
//! The page store is deliberately *sparse* and page-granular:
//! - guest virtual address → 4 KB page lookup, independent of host page size;
//! - per-page `Prot` bits so `mprotect` is real, not a no-op;
//! - `map`/`unmap`/`protect` are the primitives behind `brk`, `mmap`,
//!   `munmap` and `mprotect`.
//!
//! Keeping this in one place prevents the old split between `interp::Memory`
//! (the real store) and `mem::VmaSpace` (an unused model) from drifting.

use std::collections::{BTreeMap, HashMap};

pub const GUEST_PAGE: u64 = 4096;
pub const HOST_PAGE: u64 = 16384;

/// Initial brk reservation shared by the loader and the bare-VM fallback.
pub const HEAP_INITIAL: u64 = 1 * 1024 * 1024;

/// Access bits for one guest page.
///
/// Mirrors the Linux `PROT_*` values so syscall arguments can be converted
/// without a lookup table. `Prot` is intentionally small; it is metadata, not
/// a capability system.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Prot(u8);

impl Prot {
    pub const NONE: Self = Self(0);
    pub const READ: Self = Self(1);
    pub const WRITE: Self = Self(2);
    pub const EXEC: Self = Self(4);
    pub const RW: Self = Self(3);
    pub const RX: Self = Self(5);
    pub const RWX: Self = Self(7);

    pub const fn from_bits(bits: u8) -> Self {
        Self(bits & 0b111)
    }

    pub const fn bits(self) -> u8 {
        self.0
    }

    pub const fn contains(self, required: Self) -> bool {
        self.0 & required.0 == required.0
    }

    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Convert ELF `p_flags` (PF_X=1, PF_W=2, PF_R=4) into guest page bits.
    pub const fn from_elf_flags(flags: u32) -> Self {
        let read = if flags & 4 != 0 { Self::READ.0 } else { 0 };
        let write = if flags & 2 != 0 { Self::WRITE.0 } else { 0 };
        let exec = if flags & 1 != 0 { Self::EXEC.0 } else { 0 };
        Self(read | write | exec)
    }
}

/// Errors from the page store. Interpreter errors convert from these at the
/// boundary so memory code does not depend on IR/execution error types.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemError {
    Unmapped(u64),
    PermissionDenied(u64),
    BadAlignment(u64),
    AlreadyMapped(u64),
    InvalidRange,
}

#[derive(Debug, Clone)]
struct Page {
    data: Box<[u8]>,
    prot: Prot,
}

impl Page {
    fn zeroed(prot: Prot) -> Self {
        Self {
            data: vec![0u8; GUEST_PAGE as usize].into_boxed_slice(),
            prot,
        }
    }
}

/// Sparse page-granular guest address space.
///
/// Pages are keyed by their 4 KB-aligned guest base. Mapping is allowed at an
/// unaligned address for ELF segments; the bytes are copied at the correct
/// in-page offset. `mmap`/`munmap`/`mprotect` callers still follow the Linux
/// rule that the address itself is page-aligned.
#[derive(Debug, Default)]
pub struct Memory {
    pages: BTreeMap<u64, Page>,
    /// Large `MAP_NORESERVE`-style reservations. Each entry covers
    /// `[start, end)` with a single protection; pages are materialised only
    /// when touched. This is what lets a guest reserve gigabytes of shadow
    /// memory (scudo does) without the host paying for it up front.
    lazy: BTreeMap<u64, LazyRange>,
}

/// A lazily-backed zero region. `end` is exclusive and page-aligned.
#[derive(Debug, Clone, Copy)]
struct LazyRange {
    end: u64,
    prot: Prot,
}

/// Minimum size before `map_zeroed` switches to lazy reservation. Small
/// mappings (stacks, brk) stay fully materialised so the hot path is a plain
/// `BTreeMap` lookup.
const LAZY_MIN: u64 = 8 << 20;

impl Memory {
    pub fn new() -> Self {
        Self::default()
    }

    /// Map `data` at `base` with full RWX permissions.
    ///
    /// Kept as the simple entry point used by tests and raw block fixtures.
    /// Production loaders use [`Memory::map_with_prot`].
    pub fn map(&mut self, base: u64, data: Vec<u8>) -> Result<(), MemError> {
        self.map_with_prot(base, data, Prot::RWX)
    }

    /// Map `data` at `base` with explicit page permissions.
    ///
    /// Existing pages in the range cause `AlreadyMapped`; callers that need
    /// replace semantics (`MAP_FIXED`) unmap first. This makes overlapping
    /// segment bugs visible instead of silently letting "later map wins".
    pub fn map_with_prot(&mut self, base: u64, data: Vec<u8>, prot: Prot) -> Result<(), MemError> {
        if data.is_empty() {
            return Ok(());
        }
        self.map_pages(base, data.len() as u64, prot)?;
        self.copy_in_checked(base, &data, false)
    }

    /// Map `len` zero bytes at `base` with `prot`. Used for guest stacks,
    /// the initial brk heap, and anonymous `mmap`.
    ///
    /// Allocates page-by-page instead of materialising a temporary zeroed
    /// `Vec`, so a large `mmap` does not transiently double its memory use.
    pub fn map_zeroed(&mut self, base: u64, len: u64, prot: Prot) -> Result<(), MemError> {
        if len == 0 {
            return Ok(());
        }
        if len < LAZY_MIN {
            return self.map_pages(base, len, prot);
        }
        let end = base.checked_add(len).ok_or(MemError::InvalidRange)?;
        if !self.is_range_free(base, len) {
            return Err(MemError::AlreadyMapped(base));
        }
        self.lazy.insert(base, LazyRange { end, prot });
        Ok(())
    }

    /// Reserve the pages covering `[base, base+len)`.
    fn map_pages(&mut self, base: u64, len: u64, prot: Prot) -> Result<(), MemError> {
        let end = base.checked_add(len).ok_or(MemError::InvalidRange)?;
        let first = align_down(base, GUEST_PAGE);
        let last = align_down(end - 1, GUEST_PAGE);

        let mut page = first;
        while page <= last {
            if self.pages.contains_key(&page) || self.lazy_covers(page) {
                return Err(MemError::AlreadyMapped(page));
            }
            page = page.checked_add(GUEST_PAGE).ok_or(MemError::InvalidRange)?;
        }

        let mut page = first;
        while page <= last {
            self.pages.insert(page, Page::zeroed(prot));
            page = page.checked_add(GUEST_PAGE).ok_or(MemError::InvalidRange)?;
        }
        Ok(())
    }

    /// Protection of the lazy reservation covering `page`, if any.
    fn lazy_covers(&self, page: u64) -> bool {
        self.lazy_prot(page).is_some()
    }

    fn lazy_prot(&self, page: u64) -> Option<Prot> {
        let (&start, range) = self.lazy.range(..=page).next_back()?;
        if page >= start && page < range.end {
            Some(range.prot)
        } else {
            None
        }
    }

    /// Clip existing lazy reservations to exclude `[addr, end)`.
    fn lazy_remove(&mut self, addr: u64, end: u64) {
        let hits: Vec<(u64, u64, Prot)> = self
            .lazy
            .range(..end)
            .filter(|(s, r)| **s < end && r.end > addr)
            .map(|(&s, r)| (s, r.end, r.prot))
            .collect();
        for (s, e, prot) in hits {
            self.lazy.remove(&s);
            if s < addr {
                self.lazy.insert(s, LazyRange { end: addr, prot });
            }
            if e > end {
                self.lazy.insert(end, LazyRange { end: e, prot });
            }
        }
    }

    /// Apply `prot` to lazy reservations intersecting `[addr, end)`, splitting
    /// them at the range boundaries.
    fn lazy_protect(&mut self, addr: u64, end: u64, prot: Prot) {
        let hits: Vec<(u64, u64, Prot)> = self
            .lazy
            .range(..end)
            .filter(|(s, r)| **s < end && r.end > addr)
            .map(|(&s, r)| (s, r.end, r.prot))
            .collect();
        for (s, e, old) in hits {
            let lo = s.max(addr);
            let hi = e.min(end);
            if lo == s && hi == e {
                if let Some(r) = self.lazy.get_mut(&s) {
                    r.prot = prot;
                }
                continue;
            }
            self.lazy.remove(&s);
            if s < lo {
                self.lazy.insert(s, LazyRange { end: lo, prot: old });
            }
            self.lazy.insert(lo, LazyRange { end: hi, prot });
            if hi < e {
                self.lazy.insert(hi, LazyRange { end: e, prot: old });
            }
        }
    }

    /// Materialise the zero page at `page` that a lazy range covers.
    fn materialize(&mut self, page: u64) -> Option<Prot> {
        let prot = self.lazy_prot(page)?;
        self.pages.insert(page, Page::zeroed(prot));
        Some(prot)
    }

    /// Remove every page in `[addr, addr+len)`.
    ///
    /// Like Linux `munmap`, `addr` must be page-aligned, `len` is rounded up,
    /// and unmapped pages inside the range are not an error.
    pub fn unmap(&mut self, addr: u64, len: u64) -> Result<(), MemError> {
        if addr % GUEST_PAGE != 0 {
            return Err(MemError::BadAlignment(addr));
        }
        if len == 0 {
            return Ok(());
        }
        let end = addr.checked_add(len).ok_or(MemError::InvalidRange)?;
        let last = align_down(end - 1, GUEST_PAGE);
        self.lazy_remove(addr, last + GUEST_PAGE);

        let keys: Vec<u64> = self.pages.range(addr..last + GUEST_PAGE).map(|(&k, _)| k).collect();
        for k in keys {
            self.pages.remove(&k);
        }
        Ok(())
    }

    /// Length of `[start, end)` covered by materialised pages or lazy ranges.
    fn covered_len(&self, start: u64, end: u64) -> u64 {
        let mut spans: Vec<(u64, u64)> = Vec::new();
        for (&p, _) in self.pages.range(start..end) {
            spans.push((p, (p + GUEST_PAGE).min(end)));
        }
        for (&s, r) in self.lazy.range(..end) {
            if s < end && r.end > start {
                spans.push((s.max(start), r.end.min(end)));
            }
        }
        spans.sort_unstable();
        let mut total = 0u64;
        let mut cur = start;
        for (a, b) in spans {
            if b <= cur {
                continue;
            }
            let a = a.max(cur);
            total += b - a;
            cur = b;
        }
        total
    }

    /// Apply `prot` to every page in `[addr, addr+len)`.
    ///
    /// The range is rounded outward to page boundaries. Every covered page
    /// must already exist; silently protecting a hole would hide loader bugs.
    pub fn protect(&mut self, addr: u64, len: u64, prot: Prot) -> Result<(), MemError> {
        if len == 0 {
            return Ok(());
        }
        let end = addr.checked_add(len).ok_or(MemError::InvalidRange)?;
        let first = align_down(addr, GUEST_PAGE);
        let last = align_down(end - 1, GUEST_PAGE);
        let span_end = last + GUEST_PAGE;

        if self.covered_len(first, span_end) < span_end - first {
            // Report the first hole we can find cheaply.
            return Err(MemError::Unmapped(first));
        }

        let keys: Vec<u64> = self.pages.range(first..span_end).map(|(&k, _)| k).collect();
        for k in keys {
            if let Some(entry) = self.pages.get_mut(&k) {
                entry.prot = prot;
            }
        }
        self.lazy_protect(first, span_end, prot);
        Ok(())
    }

    /// True when no page in the range exists.
    pub fn is_range_free(&self, addr: u64, len: u64) -> bool {
        if len == 0 {
            return true;
        }
        let Some(end) = addr.checked_add(len) else {
            return false;
        };
        let first = align_down(addr, GUEST_PAGE);
        let last = align_down(end - 1, GUEST_PAGE);
        let span_end = last + GUEST_PAGE;
        if self.pages.range(first..span_end).next().is_some() {
            return false;
        }
        if self
            .lazy
            .range(..span_end)
            .any(|(&s, r)| s < span_end && r.end > first)
        {
            return false;
        }
        true
    }

    /// True when every page in the range exists, regardless of permissions.
    pub fn is_range_mapped(&self, addr: u64, len: u64) -> bool {
        if len == 0 {
            return true;
        }
        let Some(end) = addr.checked_add(len) else {
            return false;
        };
        let first = align_down(addr, GUEST_PAGE);
        let last = align_down(end - 1, GUEST_PAGE);
        let span_end = last + GUEST_PAGE;
        self.covered_len(first, span_end) >= span_end - first
    }

    /// Find a free page-aligned range of `len` bytes at or after `start`.
    ///
    /// `align` is rounded up to at least one guest page. Returns `None` on
    /// arithmetic overflow or if the scan cannot produce a valid address.
    pub fn find_free(&self, start: u64, len: u64, align: u64) -> Option<u64> {
        if len == 0 {
            return None;
        }
        let align = align.max(GUEST_PAGE);
        let len = align_up(len, GUEST_PAGE);
        let mut candidate = align_up(start, align);

        // Build the sorted list of occupied spans from materialised pages and
        // lazy reservations, then advance past any overlap.
        let mut spans: Vec<(u64, u64)> = Vec::new();
        for &p in self.pages.keys() {
            spans.push((p, p.saturating_add(GUEST_PAGE)));
        }
        for (&s, r) in &self.lazy {
            spans.push((s, r.end));
        }
        spans.sort_unstable();
        for (s, e) in spans {
            if e <= candidate {
                continue;
            }
            if s >= candidate.checked_add(len)? {
                break;
            }
            candidate = align_up(e, align);
        }

        candidate.checked_add(len)?;
        Some(candidate)
    }

    pub fn read(&self, addr: u64, len: usize) -> Result<Vec<u8>, MemError> {
        self.read_with_prot(addr, len, Prot::READ)
    }

    fn read_with_prot(
        &self,
        addr: u64,
        len: usize,
        required: Prot,
    ) -> Result<Vec<u8>, MemError> {
        if len == 0 {
            return Ok(Vec::new());
        }
        let end = addr
            .checked_add(len as u64)
            .ok_or(MemError::InvalidRange)?;
        let mut out = Vec::with_capacity(len);
        let mut cur = addr;

        while cur < end {
            let page_base = align_down(cur, GUEST_PAGE);
            let off = (cur - page_base) as usize;
            let take = (GUEST_PAGE as usize - off).min((end - cur) as usize);
            if let Some(page) = self.pages.get(&page_base) {
                if !page.prot.contains(required) {
                    return Err(MemError::PermissionDenied(cur));
                }
                out.extend_from_slice(&page.data[off..off + take]);
            } else if let Some(prot) = self.lazy_prot(page_base) {
                if !prot.contains(required) {
                    return Err(MemError::PermissionDenied(cur));
                }
                out.resize(out.len() + take, 0);
            } else {
                return Err(MemError::Unmapped(cur));
            }
            cur += take as u64;
        }
        Ok(out)
    }

    pub fn write(&mut self, addr: u64, bytes: &[u8]) -> Result<(), MemError> {
        self.copy_in_checked(addr, bytes, true)
    }

    /// Copy bytes into mapped pages, optionally enforcing `Prot::WRITE`.
    ///
    /// `check_prot = false` is used only while mapping a segment: the loader
    /// maps writable, applies relocations, then seals with `protect`.
    fn copy_in_checked(
        &mut self,
        addr: u64,
        bytes: &[u8],
        check_prot: bool,
    ) -> Result<(), MemError> {
        if bytes.is_empty() {
            return Ok(());
        }
        let end = addr
            .checked_add(bytes.len() as u64)
            .ok_or(MemError::InvalidRange)?;
        let mut cur = addr;
        let mut written = 0usize;

        while cur < end {
            let page_base = align_down(cur, GUEST_PAGE);
            if !self.pages.contains_key(&page_base) {
                // A write to a lazily-reserved zero page materialises it.
                if self.materialize(page_base).is_none() {
                    return Err(MemError::Unmapped(cur));
                }
            }
            let page = self.pages.get_mut(&page_base).ok_or(MemError::Unmapped(cur))?;
            if check_prot && !page.prot.contains(Prot::WRITE) {
                return Err(MemError::PermissionDenied(cur));
            }
            let off = (cur - page_base) as usize;
            let take = (GUEST_PAGE as usize - off).min(bytes.len() - written);
            page.data[off..off + take].copy_from_slice(&bytes[written..written + take]);
            cur += take as u64;
            written += take;
        }
        Ok(())
    }

    pub fn read_u32(&self, addr: u64) -> Result<u32, MemError> {
        if addr % 4 != 0 {
            return Err(MemError::BadAlignment(addr));
        }
        let b = self.read(addr, 4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    /// Fetch one instruction word. Unlike `read_u32`, this requires
    /// `PROT_EXEC`; a data page is not executable just because it is readable.
    pub fn fetch_u32(&self, addr: u64) -> Result<u32, MemError> {
        if addr % 4 != 0 {
            return Err(MemError::BadAlignment(addr));
        }
        let b = self.read_with_prot(addr, 4, Prot::READ.union(Prot::EXEC))?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    pub fn read_u64(&self, addr: u64) -> Result<u64, MemError> {
        if addr % 8 != 0 {
            return Err(MemError::BadAlignment(addr));
        }
        let b = self.read(addr, 8)?;
        Ok(u64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    pub fn write_u64(&mut self, addr: u64, value: u64) -> Result<(), MemError> {
        if addr % 8 != 0 {
            return Err(MemError::BadAlignment(addr));
        }
        self.write(addr, &value.to_le_bytes())
    }
}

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
        if total == 0 {
            0.0
        } else {
            self.hits as f64 / total as f64
        }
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
        Self {
            cursor: 0x0000_1000_0000_0000,
            vmas: Vec::new(),
            tlb: SoftwareTlb::default(),
        }
    }

    /// Map `len` bytes, returning the guest base address.
    pub fn map(&mut self, len: u64, host_base: u64) -> Vma {
        let len = align_up(len, GUEST_PAGE);
        let vma = Vma {
            start: self.cursor,
            len,
            host_base,
        };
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

pub fn align_down(value: u64, align: u64) -> u64 {
    if align <= 1 {
        value
    } else {
        value / align * align
    }
}

pub fn align_up(value: u64, align: u64) -> u64 {
    if align <= 1 {
        return value;
    }
    match value.checked_add(align - 1) {
        Some(v) => v / align * align,
        None => (u64::MAX / align) * align,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_and_reads_bytes() {
        let mut mem = Memory::new();
        mem.map(0x400000, b"hello".to_vec()).unwrap();
        assert_eq!(mem.read(0x400000, 5).unwrap(), b"hello");
        assert_eq!(mem.read_u32(0x400000).unwrap(), u32::from_le_bytes(*b"hell"));
        assert_eq!(mem.read(0x400004, 1).unwrap(), b"o");
    }

    #[test]
    fn rejects_overlapping_maps() {
        let mut mem = Memory::new();
        mem.map(0x400000, vec![1; 16]).unwrap();
        assert_eq!(
            mem.map(0x400008, vec![2; 16]),
            Err(MemError::AlreadyMapped(0x400000))
        );
    }

    #[test]
    fn maps_unaligned_segment_into_page() {
        let mut mem = Memory::new();
        mem.map(0x400123, b"abc".to_vec()).unwrap();
        assert_eq!(mem.read(0x400123, 3).unwrap(), b"abc");
        // The gap before the segment is zero-filled, not readable as data.
        assert_eq!(mem.read(0x400120, 3).unwrap(), vec![0u8; 3]);
    }

    #[test]
    fn unmap_removes_pages_and_is_idempotent() {
        let mut mem = Memory::new();
        mem.map_zeroed(0x800000, GUEST_PAGE * 2, Prot::RW).unwrap();
        mem.write(0x800000, b"x").unwrap();
        mem.unmap(0x800000, GUEST_PAGE).unwrap();
        assert!(mem.read(0x800000, 1).is_err());
        // Second munmap of the same range is still successful.
        mem.unmap(0x800000, GUEST_PAGE).unwrap();
        assert_eq!(mem.read(0x801000, 1).unwrap(), vec![0u8]);
    }

    #[test]
    fn protect_blocks_writes_until_rw() {
        let mut mem = Memory::new();
        mem.map_zeroed(0x900000, GUEST_PAGE, Prot::RW).unwrap();
        mem.write(0x900000, b"a").unwrap();
        mem.protect(0x900000, GUEST_PAGE, Prot::READ).unwrap();
        assert_eq!(mem.write(0x900000, b"b"), Err(MemError::PermissionDenied(0x900000)));
        mem.protect(0x900000, GUEST_PAGE, Prot::RW).unwrap();
        mem.write(0x900000, b"b").unwrap();
        assert_eq!(mem.read(0x900000, 1).unwrap(), b"b");
    }

    #[test]
    fn protect_rejects_holes() {
        let mut mem = Memory::new();
        assert_eq!(
            mem.protect(0xa00000, GUEST_PAGE, Prot::READ),
            Err(MemError::Unmapped(0xa00000))
        );
    }

    #[test]
    fn fetch_requires_exec_permission() {
        let mut mem = Memory::new();
        mem.map_with_prot(0xb00000, vec![0u8; 4], Prot::READ).unwrap();
        assert_eq!(mem.read_u32(0xb00000).unwrap(), 0);
        assert_eq!(
            mem.fetch_u32(0xb00000),
            Err(MemError::PermissionDenied(0xb00000))
        );
        mem.protect(0xb00000, 4, Prot::RX).unwrap();
        assert_eq!(mem.fetch_u32(0xb00000).unwrap(), 0);
    }

    #[test]
    fn find_free_respects_alignment_and_holes() {
        let mut mem = Memory::new();
        mem.map_zeroed(0x1000, GUEST_PAGE * 2, Prot::RW).unwrap();
        let addr = mem.find_free(0x1000, GUEST_PAGE, GUEST_PAGE).unwrap();
        assert_eq!(addr, 0x3000);
        let aligned = mem.find_free(0x1000, GUEST_PAGE, 0x10000).unwrap();
        assert_eq!(aligned, 0x10000);
    }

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
