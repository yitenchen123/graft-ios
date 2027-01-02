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
    /// Set when interpreted guest code stores into this page, so the host can
    /// publish the shadow back into guest physical RAM before the kernel reads
    /// it through uaccess. Kernel-side writes (`sync_from_buffer`) clear it via
    /// `take_dirty` instead of setting it.
    dirty: bool,
}

impl Page {
    fn zeroed(prot: Prot) -> Self {
        Self {
            data: vec![0u8; GUEST_PAGE as usize].into_boxed_slice(),
            prot,
            dirty: false,
        }
    }
}

/// Sparse page-granular guest address space.
///
/// Pages are keyed by their 4 KB-aligned guest base. Mapping is allowed at an
/// unaligned address for ELF segments; the bytes are copied at the correct
/// in-page offset. `mmap`/`munmap`/`mprotect` callers still follow the Linux
/// rule that the address itself is page-aligned.
#[derive(Debug, Default, Clone)]
pub struct Memory {
    pages: BTreeMap<u64, Page>,
    /// Lazy `PROT_NONE`/`MAP_NORESERVE` style reservations: `[start, end)` with
    /// a single protection. Pages are materialised on first write, so a guest
    /// reserving gigabytes of address space costs only a map entry.
    reserved: BTreeMap<u64, Reserve>,
    /// Set while the loader runs IFUNC resolvers: segments are still mapped
    /// uniformly RW, so code fetch must not demand PROT_EXEC yet.
    exec_anywhere: bool,
}

/// A lazily-backed guest range. Never overlaps `pages` or another `Reserve`.
#[derive(Debug, Clone, Copy)]
struct Reserve {
    start: u64,
    end: u64,
    prot: Prot,
}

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
        self.copy_in_checked(base, &data, false, false)
    }

    /// Map `len` zero bytes at `base` with `prot`. Used for guest stacks,
    /// the initial brk heap, and anonymous `mmap`.
    ///
    /// Backed lazily: only the range metadata is recorded, and individual
    /// pages materialise on first write. `mmap` of an 8 GiB reservation (what
    /// bionic and ART do at startup) therefore costs one B-tree entry instead
    /// of two million `Page`s.
    pub fn map_zeroed(&mut self, base: u64, len: u64, prot: Prot) -> Result<(), MemError> {
        if len == 0 {
            return Ok(());
        }
        let end = base.checked_add(len).ok_or(MemError::InvalidRange)?;
        let first = align_down(base, GUEST_PAGE);
        let last = align_down(end - 1, GUEST_PAGE) + GUEST_PAGE;
        if self.range_has_pages(first, last) || self.reserve_overlaps(first, last) {
            return Err(MemError::AlreadyMapped(first));
        }
        self.reserved.insert(
            first,
            Reserve {
                start: first,
                end: last,
                prot,
            },
        );
        Ok(())
    }

    /// Reserve the pages covering `[base, base+len)`.
    fn map_pages(&mut self, base: u64, len: u64, prot: Prot) -> Result<(), MemError> {
        let end = base.checked_add(len).ok_or(MemError::InvalidRange)?;
        let first = align_down(base, GUEST_PAGE);
        let last = align_down(end - 1, GUEST_PAGE);

        let mut page = first;
        while page <= last {
            if self.pages.contains_key(&page) {
                return Err(MemError::AlreadyMapped(page));
            }
            if self.reserve_at(page).is_some() {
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

    /// True when any materialised page starts inside `[start, end)`.
    fn range_has_pages(&self, start: u64, end: u64) -> bool {
        self.pages.range(start..end).next().is_some()
    }

    /// The reservation covering `page`, if any.
    fn reserve_at(&self, page: u64) -> Option<Reserve> {
        self.reserved
            .range(..=page)
            .next_back()
            .map(|(_, r)| *r)
            .filter(|r| r.end > page)
    }

    fn reserve_overlaps(&self, start: u64, end: u64) -> bool {
        self.reserved.range(..end).any(|(_, r)| r.end > start)
    }

    /// Drop `[start, end)` from the reservation map, keeping the parts of any
    /// straddling reservation outside the hole.
    fn reserve_remove(&mut self, start: u64, end: u64) {
        let hits: Vec<Reserve> = self
            .reserved
            .range(..end)
            .filter(|(_, r)| r.end > start)
            .map(|(_, r)| *r)
            .collect();
        for r in hits {
            self.reserved.remove(&r.start);
            if r.start < start {
                self.reserved.insert(
                    r.start,
                    Reserve {
                        start: r.start,
                        end: start,
                        prot: r.prot,
                    },
                );
            }
            if r.end > end {
                self.reserved.insert(
                    end,
                    Reserve {
                        start: end,
                        end: r.end,
                        prot: r.prot,
                    },
                );
            }
        }
    }

    /// Replace the reservations covering `[start, end)` with one range.
    fn reserve_set(&mut self, start: u64, end: u64, prot: Prot) {
        self.reserve_remove(start, end);
        self.reserved.insert(
            start,
            Reserve {
                start,
                end,
                prot,
            },
        );
    }

    /// Materialise a lazily-reserved page so it can be written.
    fn realise_page(&mut self, page: u64) -> Option<&mut Page> {
        if !self.pages.contains_key(&page) {
            let r = self.reserve_at(page)?;
            self.reserve_remove(page, page + GUEST_PAGE);
            self.pages.insert(page, Page::zeroed(r.prot));
        }
        self.pages.get_mut(&page)
    }

    /// Discard the materialised pages in `[addr, addr+len)` while keeping the
    /// mapping: this is Linux `madvise(MADV_DONTNEED)`.
    ///
    /// Anonymous pages are replaced by fresh zero pages on next access: reads
    /// see zero and writes re-materialise the page. The mapping's protection is
    /// preserved by re-inserting a `Reserve` for every dropped page (materialised
    /// pages no longer have a reserve entry, since `realise_page` consumed it).
    /// Pages outside the range and reserves in the middle are left untouched.
    pub fn discard_pages(&mut self, addr: u64, len: u64) -> Result<(), MemError> {
        if addr % GUEST_PAGE != 0 {
            return Err(MemError::BadAlignment(addr));
        }
        if len == 0 {
            return Ok(());
        }
        let end = addr.checked_add(len).ok_or(MemError::InvalidRange)?;
        let first = align_down(addr, GUEST_PAGE);
        let last = align_down(end - 1, GUEST_PAGE) + GUEST_PAGE;

        let mut page = first;
        while page < last {
            if let Some(removed) = self.pages.remove(&page) {
                // Re-establish a lazy zero page with the same protection.
                if self.reserve_at(page).is_none() {
                    self.reserved.insert(
                        page,
                        Reserve {
                            start: page,
                            end: page + GUEST_PAGE,
                            prot: removed.prot,
                        },
                    );
                }
            }
            page = page.checked_add(GUEST_PAGE).ok_or(MemError::InvalidRange)?;
        }
        Ok(())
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

        let mut page = addr;
        while page <= last {
            self.pages.remove(&page);
            page = page.checked_add(GUEST_PAGE).ok_or(MemError::InvalidRange)?;
        }
        self.reserve_remove(addr, last + GUEST_PAGE);
        Ok(())
    }

    /// Apply `prot` to every page in `[addr, addr+len)`.
    ///
    /// The range is rounded outward to page boundaries. Every covered page
    /// must already exist; silently protecting a hole would hide loader bugs.
    /// Permissions of the page containing `addr`, for diagnostics.
    pub fn prot_at(&self, addr: u64) -> Option<Prot> {
        self.pages.get(&align_down(addr, GUEST_PAGE)).map(|p| p.prot)
    }

    /// Every materialised page, for differential testing against a reference
    /// emulator. Returns `(guest_page, bytes)` in ascending address order.
    pub fn snapshot_pages(&self) -> Vec<(u64, Vec<u8>)> {
        self.pages
            .iter()
            .map(|(&addr, page)| (addr, page.data.to_vec()))
            .collect()
    }

    pub fn protect(&mut self, addr: u64, len: u64, prot: Prot) -> Result<(), MemError> {
        if len == 0 {
            return Ok(());
        }
        let end = addr.checked_add(len).ok_or(MemError::InvalidRange)?;
        let first = align_down(addr, GUEST_PAGE);
        let last = align_down(end - 1, GUEST_PAGE);

        // Validate the whole range first so an mprotect() over a hole does
        // not leave a partially-updated permission map.
        let mut page = first;
        while page <= last {
            if !self.pages.contains_key(&page) && self.reserve_at(page).is_none() {
                return Err(MemError::Unmapped(page));
            }
            page = page.checked_add(GUEST_PAGE).ok_or(MemError::InvalidRange)?;
        }

        // Only reserved (not yet materialised) runs get a reservation entry;
        // materialised pages keep their own prot.
        let mut run_start: Option<u64> = None;
        let mut page = first;
        while page <= last {
            if self.pages.contains_key(&page) {
                if let Some(s) = run_start.take() {
                    self.reserve_set(s, page, prot);
                }
                if let Some(entry) = self.pages.get_mut(&page) {
                    entry.prot = prot;
                }
            } else if run_start.is_none() {
                run_start = Some(page);
            }
            page = page.checked_add(GUEST_PAGE).ok_or(MemError::InvalidRange)?;
        }
        if let Some(s) = run_start {
            self.reserve_set(s, last + GUEST_PAGE, prot);
        }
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
        let mut page = align_down(addr, GUEST_PAGE);
        let last = align_down(end - 1, GUEST_PAGE);
        while page <= last {
            if self.pages.contains_key(&page) || self.reserve_at(page).is_some() {
                return false;
            }
            let Some(next) = page.checked_add(GUEST_PAGE) else {
                return false;
            };
            page = next;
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
        let mut page = align_down(addr, GUEST_PAGE);
        let last = align_down(end - 1, GUEST_PAGE);
        while page <= last {
            if !self.pages.contains_key(&page) && self.reserve_at(page).is_none() {
                return false;
            }
            let Some(next) = page.checked_add(GUEST_PAGE) else {
                return false;
            };
            page = next;
        }
        true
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

        // Walk occupied intervals in address order: materialised pages are
        // 4 KB entries, reservations are their whole span.
        let mut occ: Vec<(u64, u64)> = self
            .pages
            .keys()
            .map(|&p| (p, p.saturating_add(GUEST_PAGE)))
            .chain(self.reserved.values().map(|r| (r.start, r.end)))
            .collect();
        occ.sort_unstable();

        for (s, e) in occ {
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

    /// Allow instruction fetch from non-executable pages (loader bootstrapping).
    pub fn set_exec_anywhere(&mut self, on: bool) {
        self.exec_anywhere = on;
    }

    /// Snapshot all mapped pages that contain non-zero bytes. Used at fork()
    /// time so a child's zero-backed COW re-maps can recover the parent's
    /// authoritative EL0 data (TLS, pthread_internal_t, stack, .bss) even when
    /// the intermediate unmap/remap sequence loses the live shadow page.
    pub fn snapshot_nonzero_pages(&self) -> Vec<(u64, Vec<u8>)> {
        self.pages
            .iter()
            .filter(|(_, p)| p.data.iter().any(|&b| b != 0))
            .map(|(&addr, p)| (addr, p.data.to_vec()))
            .collect()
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
        // AArch64 Top Byte Ignore: bits 63:56 of a data address are a pointer
        // tag on Android (MTE / heap tagging), not part of the address.
        let addr = untag(addr);
        let end = addr
            .checked_add(len as u64)
            .ok_or(MemError::InvalidRange)?;
        let mut out = Vec::with_capacity(len);
        let mut cur = addr;

        while cur < end {
            let page_base = align_down(cur, GUEST_PAGE);
            let off = (cur - page_base) as usize;
            let take = (GUEST_PAGE as usize - off).min((end - cur) as usize);
            match self.pages.get(&page_base) {
                Some(page) => {
                    if !page.prot.contains(required) {
                        return Err(MemError::PermissionDenied(cur));
                    }
                    out.extend_from_slice(&page.data[off..off + take]);
                }
                None => match self.reserve_at(page_base) {
                    // Lazily reserved: always reads as zero, once readable.
                    Some(r) if r.prot.contains(required) => {
                        out.resize(out.len() + take, 0);
                    }
                    Some(_) => return Err(MemError::PermissionDenied(cur)),
                    None => {
                        if std::env::var_os("GRAFT_DEBUG_MEM").is_some() {
                            eprintln!("read fail: addr={addr:#x} len={len} cur={cur:#x} end={end:#x} page={page_base:#x}");
                        }
                        return Err(MemError::Unmapped(cur));
                    }
                },
            }
            cur += take as u64;
        }
        Ok(out)
    }

    pub fn write(&mut self, addr: u64, bytes: &[u8]) -> Result<(), MemError> {
        self.copy_in_checked(addr, bytes, true, true)
    }

    /// Write bytes produced by the kernel through uaccess. The kernel writes
    /// the same bytes through its own alias, so the shadow page is not
    /// "interpreter-dirty" and must not be published back over physical RAM.
    pub fn write_from_kernel(&mut self, addr: u64, bytes: &[u8]) -> Result<(), MemError> {
        self.copy_in_checked(addr, bytes, true, false)
    }

    /// Report the interpreter-dirty bit of the page containing `addr` without
    /// clearing it. Anonymous VMA pages keep their dirty bit set because their
    /// authoritative contents live in the shadow, not at a physmap offset.
    pub fn is_dirty(&self, addr: u64) -> bool {
        let base = align_down(addr, GUEST_PAGE);
        self.pages.get(&base).map(|p| p.dirty).unwrap_or(false)
    }

    /// Consume and report the interpreter-dirty bit of the page containing
    /// `addr`. Returns false when the page is absent or was never stored to by
    /// interpreted code since it was last published.
    pub fn take_dirty(&mut self, addr: u64) -> bool {
        let base = align_down(addr, GUEST_PAGE);
        match self.pages.get_mut(&base) {
            Some(p) => { let d = p.dirty; p.dirty = false; d }
            None => false,
        }
    }

    /// Snapshot an interpreter-dirty guest page without clearing the dirty
    /// bit. Used before a re-map rebuilds the shadow, so EL0 writes that have
    /// not yet been published to the direct physmap are never lost.
    pub fn dirty_page_bytes(&self, addr: u64) -> Option<Vec<u8>> {
        let base = align_down(addr, GUEST_PAGE);
        self.pages.get(&base).filter(|p| p.dirty).map(|p| p.data.to_vec())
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
        mark_dirty: bool,
    ) -> Result<(), MemError> {
        let addr = untag(addr);
        if WRITE_LOG.load(std::sync::atomic::Ordering::Relaxed) {
            let mut g = WRITE_RING.lock().unwrap();
            let ring = g.get_or_insert_with(|| std::collections::VecDeque::with_capacity(256));
            if ring.len() >= 256 {
                ring.pop_front();
            }
            let mut v = [0u8; 8];
            let n = bytes.len().min(8);
            v[..n].copy_from_slice(&bytes[..n]);
            ring.push_back((
                WATCH_PC.load(std::sync::atomic::Ordering::Relaxed),
                addr,
                bytes.len() as u32,
                u64::from_le_bytes(v),
            ));
        }
        let (lo, hi) = (
            WATCH_LO.load(std::sync::atomic::Ordering::Relaxed),
            WATCH_HI.load(std::sync::atomic::Ordering::Relaxed),
        );
        if lo != 0 && addr < hi && lo < addr + bytes.len() as u64 {
            let n = bytes.len().min(8);
            let mut b = [0u8; 8];
            b[..n].copy_from_slice(&bytes[..n]);
            eprintln!(
                "RANGE write {addr:#x}+{} pc={:#x} value={:#x}",
                bytes.len(),
                WATCH_PC.load(std::sync::atomic::Ordering::Relaxed),
                u64::from_le_bytes(b)
            );
        }
        let watch = WATCH_ADDR.load(std::sync::atomic::Ordering::Relaxed);
        if watch != 0 && addr <= watch && watch < addr + bytes.len() as u64 {
            eprintln!(
                "WATCH write {addr:#x}+{} pc={:#x} value={:#x}",
                bytes.len(),
                WATCH_PC.load(std::sync::atomic::Ordering::Relaxed),
                u64::from_le_bytes({
                    let mut b = [0u8; 8];
                    let n = bytes.len().min(8);
                    b[..n].copy_from_slice(&bytes[..n]);
                    b
                })
            );
        }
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
            let off = (cur - page_base) as usize;
            let take = (GUEST_PAGE as usize - off).min(bytes.len() - written);
            if !self.pages.contains_key(&page_base) {
                let prot = match self.reserve_at(page_base) {
                    Some(r) => r.prot,
                    None => return Err(MemError::Unmapped(cur)),
                };
                if check_prot && !prot.contains(Prot::WRITE) {
                    return Err(MemError::PermissionDenied(cur));
                }
                self.realise_page(page_base).ok_or(MemError::Unmapped(cur))?;
            }
            let page = self
                .pages
                .get_mut(&page_base)
                .ok_or(MemError::Unmapped(cur))?;
            if check_prot && !page.prot.contains(Prot::WRITE) {
                return Err(MemError::PermissionDenied(cur));
            }
            page.data[off..off + take].copy_from_slice(&bytes[written..written + take]);
            if mark_dirty { page.dirty = true; }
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
        // AArch64 images routinely mark code segments PF_X without PF_R
        // (execute-only, relying on the MMU to allow fetch). Instruction
        // fetch therefore checks EXEC alone -- requiring READ here made every
        // call into an execute-only library trap with PermissionDenied.
        let required = if self.exec_anywhere { Prot(0) } else { Prot::EXEC };
        let b = self.read_with_prot(addr, 4, required)?;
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

/// Address to trace writes to (`GRAFT_WATCH=0x...`), for diagnostics.
pub static WATCH_ADDR: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Half-open range to trace writes to (`GRAFT_WATCH_LO`/`GRAFT_WATCH_HI`).
pub static WATCH_LO: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static WATCH_HI: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// When set (`GRAFT_WRITELOG=1`), keep the last 256 writes (pc, addr, len, value).
pub static WRITE_LOG: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// Ring buffer backing `WRITE_LOG`; dumped by the boot probe on a fault.
pub static WRITE_RING: std::sync::Mutex<
    Option<std::collections::VecDeque<(u64, u64, u32, u64)>>,
> = std::sync::Mutex::new(None);
/// PC of the instruction currently executing, published by the interpreter.
pub static WATCH_PC: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Strip the AArch64 pointer tag (TBI): bits 63:56 are ignored on access.
fn untag(addr: u64) -> u64 {
    addr & 0x00ff_ffff_ffff_ffff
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
    fn madvise_dontneed_zeroes_pages_but_keeps_mapping() {
        // MADV_DONTNEED drops materialised pages while keeping the mapping:
        // reads see zero and writes re-materialise with the original protection.
        let mut mem = Memory::new();
        mem.map_zeroed(0xa00000, GUEST_PAGE * 2, Prot::RW).unwrap();
        mem.write(0xa00000, b"dirty").unwrap();
        assert_eq!(mem.read(0xa00000, 5).unwrap(), b"dirty");
        mem.discard_pages(0xa00000, GUEST_PAGE).unwrap();
        // Dropped page reads as zero; the neighbouring page is untouched.
        assert_eq!(mem.read(0xa00000, 5).unwrap(), vec![0u8; 5]);
        mem.write(0xa00000, b"fresh").unwrap();
        assert_eq!(mem.read(0xa00000, 5).unwrap(), b"fresh");
        assert_eq!(mem.read(0xa00000 + GUEST_PAGE, 1).unwrap(), vec![0u8]);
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
    fn dirty_page_bytes_survives_remap_without_clearing_dirty() {
        let mut mem = Memory::new();
        mem.map_with_prot(0x1000, vec![0u8; GUEST_PAGE as usize], Prot::RWX)
            .unwrap();
        assert!(mem.dirty_page_bytes(0x1000).is_none());
        assert!(!mem.is_dirty(0x1000));
        mem.write(0x1020, &[0xde, 0xad, 0xbe, 0xef]).unwrap();
        assert!(mem.is_dirty(0x1000));
        let snap = mem.dirty_page_bytes(0x1000).unwrap();
        assert!(mem.is_dirty(0x1000));
        assert_eq!(&snap[0x20..0x24], &[0xde, 0xad, 0xbe, 0xef]);
        // Snapshotting must not clear the dirty bit: uaccess still needs to
        // publish the page if no re-map happens.
        assert!(mem.take_dirty(0x1000));
        assert!(!mem.take_dirty(0x1000));
    }

    #[test]
    fn snapshot_nonzero_pages_captures_only_populated_pages() {
        let mut mem = Memory::new();
        mem.map_zeroed(0x1000, GUEST_PAGE * 3, Prot::RW).unwrap();
        mem.write(0x1020, &[0xde, 0xad, 0xbe, 0xef]).unwrap();
        let snap = mem.snapshot_nonzero_pages();
        assert_eq!(snap.len(), 1);
        assert_eq!(snap[0].0, 0x1000);
        assert_eq!(&snap[0].1[0x20..0x24], &[0xde, 0xad, 0xbe, 0xef]);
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
