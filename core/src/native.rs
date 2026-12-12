//! Native execution backend: run guest AArch64 code **directly**.
//!
//! The guest is AArch64 and the host is AArch64, so nothing has to be
//! translated. The only instruction that cannot run as-is is `svc`: an Android
//! `svc #0` would trap into XNU's Mach-call vector instead of a Linux syscall
//! table. So we rewrite exactly that instruction — and nothing else.
//!
//! ```text
//!   site:   svc #0                ->   b  stub_N          (4 B, same layout)
//!   stub_N: sub sp, sp, #0xb0          save x0..x18, x29, x30, nzcv
//!           ...
//!           mov x0, x8  ; syscall number
//!           mov x1, sp  ; register frame
//!           adr x2, .   ; this stub's own address (diagnostics)
//!           ldr x16, =graft_svc_dispatch ; full 64-bit address
//!           blr x16
//!           str x0, [sp] ; return value replaces saved x0
//!           ... restore everything ...
//!           b   site+4   ; direct branch: no register is touched
//! ```
//!
//! ## Why `b` and not `bl`
//!
//! The obvious rewrite is `bl veneer`, but `bl` writes `x30`, and `x30` is
//! **live** at a syscall site: bionic's syscall stubs are literally
//! `svc #0` / `ret`, i.e. they expect the kernel to hand `x30` back untouched
//! (Linux preserves every register except `x0`). A `bl` there would destroy the
//! stub's return address. A direct `b` to a per-site stub touches no register,
//! and the stub returns with another direct `b` — so the whole rewrite is
//! register-transparent.
//!
//! ## What it costs
//!
//! 136 bytes of stub per site and zero cost per ordinary instruction. The
//! measured syscall surface of a real LineageOS 24 image is 1160 sites across
//! 779 libraries, i.e. ~158 KiB of stubs for the whole system — smaller than
//! one medium-sized `.so`.
//!
//! ## What this backend does *not* fix
//!
//! Producing executable pages needs either a JIT entitlement, or a build-time
//! ELF -> Mach-O container so dyld can load already-patched, signed code. And
//! Android's kernel services (binder, ashmem, SELinux, namespaces) still have
//! to be rebuilt. Both are outside instruction decoding.

use crate::elf::{ElfImage, LoadSegment};

/// `svc #imm16`: `1101 0100 000 imm16 000 01`.
pub const SVC_MASK: u32 = 0xffe0_001f;
/// Base encoding of `svc #0`.
pub const SVC_BASE: u32 = 0xd400_0001;

/// Size of the per-site stub frame (`0xb0`, 16-byte aligned).
pub const STUB_FRAME: u64 = 0xb0;
/// Words in one per-site stub (three of them are padding/alignment).
pub const STUB_WORDS: usize = 40;
/// Bytes in one per-site stub, 16-byte aligned so the embedded dispatch
/// literal stays 8-byte aligned.
pub const STUB_SIZE: u64 = (STUB_WORDS as u64) * 4;
/// Index of the `ldr x16, =dispatch` word inside a stub.
pub const STUB_BL_SLOT: usize = 17;
/// Index of the `blr x16` word inside a stub.
pub const STUB_CALL_SLOT: usize = 18;
/// Index of the 64-bit dispatcher address embedded in a stub.
///
/// The literal lives at the very END of the stub, after the terminating `b`.
/// It must not sit in the middle of the instruction stream: after `blr x16`
/// returns, the CPU would otherwise fall through into the 8 data bytes and
/// execute them as instructions (an illegal instruction / SIGSEGV). Keeping
/// it past the `b site+4` terminator means control never reaches the literal.
pub const STUB_DISPATCH_SLOT: usize = 38;
/// Index of the trailing `b site+4` word inside a stub.
pub const STUB_TAIL_SLOT: usize = 34;
/// Index of the `adr x2, .` word (the stub's own address, for diagnostics).
pub const STUB_SITE_SLOT: usize = 16;

/// Errors the rewriter can report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NativeError {
    /// A segment base or length is not a multiple of four.
    Unaligned,
    /// A direct branch cannot reach its target (±128 MiB).
    OutOfRange { from: u64, to: u64 },
    /// The stub region would be larger than the address space allows.
    Overflow,
}

impl std::fmt::Display for NativeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unaligned => write!(f, "address is not 4-byte aligned"),
            Self::OutOfRange { from, to } => {
                write!(f, "branch from {from:#x} cannot reach {to:#x}")
            }
            Self::Overflow => write!(f, "stub region overflows"),
        }
    }
}

impl std::error::Error for NativeError {}

/// One rewritten `svc` site.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Site {
    /// Virtual address of the original `svc`.
    pub vaddr: u64,
    /// The `imm16` of the original `svc` (0 for syscalls, `0x80` for Darwin).
    pub imm: u16,
    /// Address of the stub this site now branches to.
    pub stub: u64,
}

/// A 4-byte patch inside one segment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Patch {
    pub segment: usize,
    pub offset: usize,
    pub vaddr: u64,
    pub word: u32,
}

/// Result of planning a rewrite. Nothing is mutated until [`Plan::apply`] and
/// [`Plan::stub_bytes`] are used.
#[derive(Debug, Clone, Default)]
pub struct Plan {
    pub sites: Vec<Site>,
    /// Stub words, to be mapped at `stub_base` (read-execute).
    pub stubs: Vec<u32>,
    pub stub_base: u64,
    pub patches: Vec<Patch>,
}

impl Plan {
    /// Number of `svc` instructions that were replaced.
    pub fn len(&self) -> usize {
        self.sites.len()
    }

    pub fn is_empty(&self) -> bool {
        self.sites.is_empty()
    }

    /// Bytes the stub region occupies; must be mapped at `stub_base`.
    pub fn stub_size(&self) -> u64 {
        (self.stubs.len() as u64) * 4
    }

    /// The stub region as little-endian bytes, ready to copy into the
    /// executable mapping at `stub_base`.
    pub fn stub_bytes(&self) -> Vec<u8> {
        self.stubs.iter().flat_map(|w| w.to_le_bytes()).collect()
    }

    /// Write one segment's patches into its bytes.
    pub fn apply(&self, segment: usize, bytes: &mut [u8]) {
        for p in self.patches.iter().filter(|p| p.segment == segment) {
            bytes[p.offset..p.offset + 4].copy_from_slice(&p.word.to_le_bytes());
        }
    }

    /// True if `bytes` really hold the patches and every site now decodes as a
    /// direct branch into the stub region.
    pub fn verify(&self, segment: usize, bytes: &[u8]) -> bool {
        let end = self.stub_base + self.stub_size();
        self.patches
            .iter()
            .filter(|p| p.segment == segment)
            .all(|p| {
                let stored = bytes
                    .get(p.offset..p.offset + 4)
                    .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
                if stored != Some(p.word) {
                    return false;
                }
                matches!(decode_b(p.word, p.vaddr), Some(t) if t >= self.stub_base && t < end)
            })
    }

    /// Every stub must call the dispatcher and end with `b site+4`.
    pub fn verify_stubs(&self, dispatch: u64) -> bool {
        self.sites.iter().enumerate().all(|(i, site)| {
            let at = self.stub_base + (i as u64) * STUB_SIZE;
            let base = i * STUB_WORDS;
            let tail = self.stubs[base + STUB_TAIL_SLOT];
            let embedded = (self.stubs[base + STUB_DISPATCH_SLOT] as u64)
                | ((self.stubs[base + STUB_DISPATCH_SLOT + 1] as u64) << 32);
            decode_b(tail, at + (STUB_TAIL_SLOT as u64) * 4) == Some(site.vaddr + 4)
                && embedded == dispatch
                && self.stubs[base + STUB_CALL_SLOT] == 0xd63f_0200
        })
    }
}

fn encode_branch(from: u64, to: u64, op: u32) -> Result<u32, NativeError> {
    let delta = to as i64 - from as i64;
    if delta % 4 != 0 {
        return Err(NativeError::Unaligned);
    }
    let imm = delta >> 2;
    if !(-(1i64 << 25)..(1i64 << 25)).contains(&imm) {
        return Err(NativeError::OutOfRange { from, to });
    }
    Ok(op | ((imm as u32) & 0x03ff_ffff))
}

fn decode_branch(word: u32, at: u64, op: u32) -> Option<u64> {
    if word & 0xfc00_0000 != op {
        return None;
    }
    let imm = ((word & 0x03ff_ffff) << 6) as i32 >> 6; // sign-extend 26 bits
    Some((at as i64 + (imm as i64) * 4) as u64)
}

/// Encode `b from -> to` (`0b000101`).
pub fn encode_b(from: u64, to: u64) -> Result<u32, NativeError> {
    encode_branch(from, to, 0x1400_0000)
}

/// Encode `bl from -> to` (`0b100101`).
pub fn encode_bl(from: u64, to: u64) -> Result<u32, NativeError> {
    encode_branch(from, to, 0x9400_0000)
}

/// Decode a `b` word back into an absolute target.
pub fn decode_b(word: u32, at: u64) -> Option<u64> {
    decode_branch(word, at, 0x1400_0000)
}

/// Decode a `bl` word back into an absolute target.
pub fn decode_bl(word: u32, at: u64) -> Option<u64> {
    decode_branch(word, at, 0x9400_0000)
}

/// True if `word` is any `svc #imm16`.
pub fn is_svc(word: u32) -> bool {
    word & SVC_MASK == SVC_BASE
}

/// Scan one executable segment and return every `svc` as `(address, imm16)`.
pub fn scan(vaddr: u64, code: &[u8]) -> Vec<(u64, u16)> {
    let mut out = Vec::new();
    for (i, chunk) in code.chunks_exact(4).enumerate() {
        let word = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        if is_svc(word) {
            // imm16 lives in bits 20..5, not in the low halfword.
            out.push((vaddr + (i as u64) * 4, ((word >> 5) & 0xffff) as u16));
        }
    }
    out
}

/// A segment to rewrite: its virtual address and the bytes mapped there.
#[derive(Debug, Clone, Copy)]
pub struct Region<'a> {
    pub vaddr: u64,
    pub bytes: &'a [u8],
}

/// Choose a stub base for a set of regions: just past the highest end,
/// 16-byte aligned. Always inside branch range of every region for any
/// realistic image (the largest Android library is well under 128 MiB).
pub fn default_stub_base(regions: &[Region<'_>]) -> u64 {
    let end = regions
        .iter()
        .map(|r| r.vaddr + r.bytes.len() as u64)
        .max()
        .unwrap_or(0);
    (end + 15) & !15
}

/// Build one stub. Only three words depend on where the stub lives, where it
/// goes back to, and where the dispatcher is.
fn stub_words(stub_addr: u64, dispatch: u64, resume: u64) -> [u32; STUB_WORDS] {
    let mut w = [
        0xd102_c3ff, // sub  sp, sp, #0xb0
        0xa900_07e0, // stp  x0, x1, [sp]
        0xa901_0fe2, // stp  x2, x3, [sp, #0x10]
        0xa902_17e4, // stp  x4, x5, [sp, #0x20]
        0xa903_1fe6, // stp  x6, x7, [sp, #0x30]
        0xa904_27e8, // stp  x8, x9, [sp, #0x40]
        0xa905_2fea, // stp  x10, x11, [sp, #0x50]
        0xa906_37ec, // stp  x12, x13, [sp, #0x60]
        0xa907_3fee, // stp  x14, x15, [sp, #0x70]
        0xa908_47f0, // stp  x16, x17, [sp, #0x80]
        0xf900_4bf2, // str  x18, [sp, #0x90]
        0xa909_fbfd, // stp  x29, x30, [sp, #0x98]
        0xd53b_4210, // mrs  x16, nzcv
        0xf900_57f0, // str  x16, [sp, #0xa8]
        0xaa08_03e0, // mov  x0, x8      (syscall number)
        0x9100_03e1, // mov  x1, sp      (register frame)
        0x1000_0002, // adr  x2, .       (this stub, for diagnostics)
        // ldr x16, #84: literal at slot 38 = 0x98; PC here is slot 17 = 0x44;
        // 0x44 + 0x54 = 0x98. The literal sits AFTER the terminator so the
        // instruction stream never falls through into the 8 data bytes.
        0x5800_02b0, // ldr  x16, #84   (the dispatcher literal at the end)
        0xd63f_0200, // blr  x16
        0xf900_03e0, // str  x0, [sp]    (return value replaces saved x0)
        0xf940_57f0, // ldr  x16, [sp, #0xa8]
        0xd51b_4210, // msr  nzcv, x16
        0xa949_fbfd, // ldp  x29, x30, [sp, #0x98]
        0xf940_4bf2, // ldr  x18, [sp, #0x90]
        0xa948_47f0, // ldp  x16, x17, [sp, #0x80]
        0xa947_3fee, // ldp  x14, x15, [sp, #0x70]
        0xa946_37ec, // ldp  x12, x13, [sp, #0x60]
        0xa945_2fea, // ldp  x10, x11, [sp, #0x50]
        0xa944_27e8, // ldp  x8, x9, [sp, #0x40]
        0xa943_1fe6, // ldp  x6, x7, [sp, #0x30]
        0xa942_17e4, // ldp  x4, x5, [sp, #0x20]
        0xa941_0fe2, // ldp  x2, x3, [sp, #0x10]
        0xa940_07e0, // ldp  x0, x1, [sp]
        0x9102_c3ff, // add  sp, sp, #0xb0
        0x1400_0000, // b    resume      (patched, slot 34)
        0xd503_201f, // nop  (slot 35, padding)
        0xd503_201f, // nop  (slot 36, padding)
        0xd503_201f, // nop  (slot 37, padding)
        0x0000_0000, // .quad dispatch   (patched, slot 38)
        0x0000_0000, // .quad dispatch   (patched, slot 39)
    ];
    w[STUB_DISPATCH_SLOT] = dispatch as u32;
    w[STUB_DISPATCH_SLOT + 1] = (dispatch >> 32) as u32;
    w[STUB_TAIL_SLOT] =
        encode_b(stub_addr + (STUB_TAIL_SLOT as u64) * 4, resume).unwrap_or(0x1400_0000);
    w
}

/// Build a rewrite plan. `dispatch` is the address of the Rust syscall
/// dispatcher; it is only reached through a `bl`, so it may live anywhere.
pub fn plan(regions: &[Region<'_>], stub_base: u64, dispatch: u64) -> Result<Plan, NativeError> {
    if stub_base % 4 != 0 || dispatch % 4 != 0 {
        return Err(NativeError::Unaligned);
    }
    let mut out = Plan { stub_base, ..Default::default() };
    let mut next = stub_base;
    for (index, region) in regions.iter().enumerate() {
        if region.vaddr % 4 != 0 {
            return Err(NativeError::Unaligned);
        }
        for (vaddr, imm) in scan(region.vaddr, region.bytes) {
            let stub = next;
            next = next.checked_add(STUB_SIZE).ok_or(NativeError::Overflow)?;
            let word = encode_b(vaddr, stub)?;
            out.patches.push(Patch {
                segment: index,
                offset: (vaddr - region.vaddr) as usize,
                vaddr,
                word,
            });
            out.stubs
                .extend_from_slice(&stub_words(stub, dispatch, vaddr + 4));
            out.sites.push(Site { vaddr, imm, stub });
        }
    }
    Ok(out)
}

/// Executable segments of an image, as `(segment, bytes)`.
pub fn exec_regions<'a>(image: &ElfImage, bytes: &'a [u8]) -> Vec<(LoadSegment, &'a [u8])> {
    image
        .loads
        .iter()
        .filter(|s| s.flags & 1 != 0 && s.filesz > 0)
        .filter_map(|s| {
            let start = s.offset as usize;
            let end = start.checked_add(s.filesz as usize)?;
            bytes.get(start..end).map(|b| (*s, b))
        })
        .collect()
}

/// Build a plan for a whole parsed ELF image, using its executable `PT_LOAD`
/// segments.
pub fn plan_image(image: &ElfImage, bytes: &[u8], dispatch: u64) -> Result<Plan, NativeError> {
    let owned = exec_regions(image, bytes);
    let regions: Vec<Region<'_>> = owned
        .iter()
        .map(|(s, b)| Region { vaddr: s.vaddr, bytes: b })
        .collect();
    let base = default_stub_base(&regions);
    plan(&regions, base, dispatch)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(ws: &[u32]) -> Vec<u8> {
        ws.iter().flat_map(|w| w.to_le_bytes()).collect()
    }

    #[test]
    fn detects_every_svc_variant() {
        assert!(is_svc(0xd400_0001)); // svc #0
        assert!(is_svc(0xd400_1001)); // svc #0x80 (Darwin)
        assert!(is_svc(0xd41f_ffe1)); // svc #0xffff
        assert!(!is_svc(0xd400_0000)); // hvc
        assert!(!is_svc(0xd503_201f)); // nop
        assert!(!is_svc(0x9400_0000)); // bl
        assert!(!is_svc(0x1400_0000)); // b
    }

    #[test]
    fn scan_reports_addresses_and_immediates() {
        let code = words(&[0xd400_0001, 0xd503_201f, 0xd400_1001]);
        assert_eq!(scan(0x1000, &code), vec![(0x1000, 0), (0x1008, 0x80)]);
    }

    #[test]
    fn branches_roundtrip_and_range_check() {
        for delta in [-0x0800_0000i64, -4, 0, 4, 0x07ff_fffc] {
            let target = (0x1_0000_0000i64 + delta) as u64;
            let b = encode_b(0x1_0000_0000, target).unwrap();
            assert_eq!(decode_b(b, 0x1_0000_0000), Some(target));
            let bl = encode_bl(0x1_0000_0000, target).unwrap();
            assert_eq!(decode_bl(bl, 0x1_0000_0000), Some(target));
        }
        assert!(matches!(
            encode_b(0, 0x0800_0004),
            Err(NativeError::OutOfRange { .. })
        ));
        assert!(encode_b(0, 2).is_err());
        // `b` and `bl` must never be mistaken for each other.
        assert_eq!(decode_bl(0x1400_0000, 0), None);
        assert_eq!(decode_b(0x9400_0000, 0), None);
    }

    #[test]
    fn plan_rewrites_svc_into_direct_branch() {
        let code = words(&[0xd400_0001, 0xd503_201f, 0xd400_0001]);
        let regions = [Region { vaddr: 0x4000, bytes: &code }];
        let base = default_stub_base(&regions);
        assert_eq!(base, 0x4010); // 0x4000 + 12 bytes, rounded up to 16

        let p = plan(&regions, base, 0x9000).unwrap();
        assert_eq!(p.len(), 2);
        assert_eq!(p.stub_size(), 2 * STUB_SIZE);

        let mut patched = code.clone();
        p.apply(0, &mut patched);
        for site in &p.sites {
            let off = (site.vaddr - 0x4000) as usize;
            let w = u32::from_le_bytes(patched[off..off + 4].try_into().unwrap());
            assert_eq!(decode_b(w, site.vaddr), Some(site.stub));
        }
        // The untouched instruction in the middle keeps its bytes.
        assert_eq!(&patched[4..8], &0xd503_201fu32.to_le_bytes());
        assert!(scan(0x4000, &patched).is_empty());
        assert!(p.verify(0, &patched));
        assert!(p.verify_stubs(0x9000));
    }

    #[test]
    fn stub_returns_to_site_plus_four_without_touching_a_register() {
        let code = words(&[0xd400_0001]);
        let regions = [Region { vaddr: 0x5000, bytes: &code }];
        let base = default_stub_base(&regions);
        let p = plan(&regions, base, 0x7000).unwrap();

        // The site becomes a `b`, never a `bl`: x30 survives at the site.
        assert!(decode_bl(p.patches[0].word, 0x5000).is_none());

        let tail = p.stubs[STUB_TAIL_SLOT];
        assert_eq!(decode_b(tail, base + (STUB_TAIL_SLOT as u64) * 4), Some(0x5004));
        assert_eq!(p.stubs[0], 0xd102_c3ff); // sub sp, sp, #0xb0
        assert_eq!(p.stubs[33], 0x9102_c3ff); // add sp, sp, #0xb0
        assert_eq!(p.stubs[STUB_BL_SLOT], 0x5800_02b0); // ldr x16, #84
        assert_eq!(p.stubs[STUB_CALL_SLOT], 0xd63f_0200); // blr x16
        // The dispatcher address is a full 64-bit literal at the END of the
        // stub (past the `b` terminator), so the CPU never executes it.
        let lit = (p.stubs[STUB_DISPATCH_SLOT] as u64)
            | ((p.stubs[STUB_DISPATCH_SLOT + 1] as u64) << 32);
        assert_eq!(lit, 0x7000);
        // `ldr x16, #84` at slot 17 (0x44) lands on slot 38 (0x98): 0x44+0x54.
        assert_eq!(
            base + (STUB_DISPATCH_SLOT as u64) * 4,
            base + (STUB_BL_SLOT as u64) * 4 + 84
        );
        // The literal must be strictly after the terminating branch.
        assert!(STUB_DISPATCH_SLOT > STUB_TAIL_SLOT);
        assert_eq!(p.stubs[STUB_SITE_SLOT], 0x1000_0002); // adr x2, .
    }

    #[test]
    fn stub_preserves_everything_linux_preserves() {
        let p = plan(
            &[Region { vaddr: 0, bytes: &words(&[0xd400_0001]) }],
            0x10,
            0x1_0000,
        )
        .unwrap();
        assert_eq!(
            p.stubs[1..=11].to_vec(),
            vec![
                0xa900_07e0, // stp x0,  x1,  [sp]
                0xa901_0fe2, // stp x2,  x3,  [sp, #0x10]
                0xa902_17e4, // stp x4,  x5,  [sp, #0x20]
                0xa903_1fe6, // stp x6,  x7,  [sp, #0x30]
                0xa904_27e8, // stp x8,  x9,  [sp, #0x40]
                0xa905_2fea, // stp x10, x11, [sp, #0x50]
                0xa906_37ec, // stp x12, x13, [sp, #0x60]
                0xa907_3fee, // stp x14, x15, [sp, #0x70]
                0xa908_47f0, // stp x16, x17, [sp, #0x80]
                0xf900_4bf2, // str x18, [sp, #0x90]
                0xa909_fbfd, // stp x29, x30, [sp, #0x98]
            ]
        );
        // Restored in exactly the reverse order (slots 22..=32).
        assert_eq!(
            p.stubs[22..=32].to_vec(),
            vec![
                0xa949_fbfd, 0xf940_4bf2, 0xa948_47f0, 0xa947_3fee, 0xa946_37ec,
                0xa945_2fea, 0xa944_27e8, 0xa943_1fe6, 0xa942_17e4, 0xa941_0fe2,
                0xa940_07e0,
            ]
        );
        assert_eq!(p.stubs[12], 0xd53b_4210); // mrs x16, nzcv
        assert_eq!(p.stubs[13], 0xf900_57f0); // str x16, [sp, #0xa8]
        assert_eq!(p.stubs[20], 0xf940_57f0); // ldr x16, [sp, #0xa8]
        assert_eq!(p.stubs[21], 0xd51b_4210); // msr nzcv, x16
    }

    #[test]
    fn every_stub_word_is_something_we_can_decode() {
        let p = plan(
            &[Region { vaddr: 0x1000, bytes: &words(&[0xd400_0001]) }],
            0x2000,
            0x3000,
        )
        .unwrap();
        for (i, &word) in p.stubs.iter().enumerate() {
            // The embedded dispatch address and the padding are data, not
            // instructions; everything else must decode.
            if (STUB_DISPATCH_SLOT..STUB_DISPATCH_SLOT + 2).contains(&i) || i > STUB_TAIL_SLOT {
                continue;
            }
            assert!(
                crate::interp::decode(word).is_ok(),
                "stub word {i} = {word:#010x} does not decode"
            );
        }
    }

    #[test]
    fn multiple_segments_get_distinct_stubs() {
        let a = words(&[0xd400_0001]);
        let b = words(&[0xd400_0001, 0xd400_0001]);
        let regions = [
            Region { vaddr: 0x1000, bytes: &a },
            Region { vaddr: 0x8000, bytes: &b },
        ];
        let p = plan(&regions, 0x9000, 0x2000).unwrap();
        assert_eq!(p.len(), 3);
        assert_eq!(p.patches.iter().filter(|x| x.segment == 0).count(), 1);
        assert_eq!(p.patches.iter().filter(|x| x.segment == 1).count(), 2);
        assert_ne!(p.sites[0].stub, p.sites[1].stub);

        let mut a2 = a.clone();
        p.apply(0, &mut a2);
        assert!(p.verify(0, &a2));
        assert!(!p.verify(0, &a)); // unpatched bytes must not verify
    }

    #[test]
    fn stub_frame_is_aligned_and_fits() {
        assert_eq!(STUB_FRAME % 16, 0);
        assert!(0x98 + 16 <= STUB_FRAME); // stp x29, x30, [sp, #0x98]
        assert!(0xa8 + 8 <= STUB_FRAME); // str x16, [sp, #0xa8]
        assert_eq!(STUB_SIZE, 160);
    }
}
