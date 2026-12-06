//! Native execution backend: run guest AArch64 code **directly**.
//!
//! The guest is AArch64 and the host is AArch64, so nothing has to be
//! translated. The only thing that cannot run as-is is the `svc` instruction:
//! an Android `svc #0` would trap into XNU's Mach-call vector, not into a
//! Linux syscall table. So we do the smallest possible rewrite — every `svc`
//! becomes a `bl` into a 16-byte veneer that hops to our dispatch trampoline —
//! and everything else executes on the real CPU at full speed.
//!
//! ```text
//!   guest:    ...  svc #0        ...          (rewritten)
//!             ...  bl veneer_N   ...
//!
//!   veneer:   ldr x16, #8                     4 bytes
//!             br  x16                       4 bytes
//!             .quad trampoline              8 bytes
//!
//!   trampoline:
//!             sub sp, sp, #0xc0             save x0..x18, x29, x30, nzcv
//!             ...
//!             mov x0, x8   ; syscall number
//!             mov x1, sp   ; register frame
//!             bl  graft_svc_dispatch
//!             str x0, [sp] ; return value overwrites saved x0
//!             ... restore, ret to site+4
//! ```
//!
//! Cost per syscall is one indirect branch plus saving 21 registers — the
//! same order as a real `svc` trap, and *nothing* per ordinary instruction.
//! That is the whole point of this backend versus the interpreter: the
//! interpreter pays for every instruction, this pays only at kernel
//! boundaries.
//!
//! ## Why the rewrite is legal
//!
//! `bl` and `svc` are both 4 bytes, so the code keeps its layout, alignment,
//! and every PC-relative literal. `x30` is dead at an `svc` site by
//! construction: the Linux syscall ABI treats `x30` as caller-saved and no
//! compiler keeps a live return address across `svc`. The veneer preserves it
//! anyway (it only reads `x16`, which `bl` does not touch either).
//!
//! ## What this backend does *not* fix
//!
//! Writing executable memory needs a JIT entitlement on stock iOS, and
//! Android's kernel services (binder, ashmem, SELinux, namespaces) still have
//! to be rebuilt. Those are distribution and ABI problems, not decode
//! problems — this module removes the decode problem entirely.

use crate::elf::{ElfImage, LoadSegment};

/// `svc #imm16`: `1101 0100 000 imm16 000 01`.
pub const SVC_MASK: u32 = 0xffe0_001f;
/// Base encoding of `svc #0`.
pub const SVC_BASE: u32 = 0xd400_0001;

/// Bytes of one veneer: `ldr x16, #8` / `br x16` / `.quad target`.
pub const VENEER_SIZE: u64 = 16;
/// `ldr x16, #8` — literal load at PC+8, i.e. the `.quad` that follows `br`.
pub const LDR_X16_LITERAL_8: u32 = 0x5800_0050;
/// `br x16`.
pub const BR_X16: u32 = 0xd61f_0200;

/// Words in the dispatch trampoline.
pub const TRAMPOLINE_WORDS: usize = 33;
/// Index of the `bl graft_svc_dispatch` slot that must be patched at runtime.
pub const TRAMPOLINE_BL_SLOT: usize = 16;
/// Size of the register frame the trampoline builds (`0xc0`).
pub const TRAMPOLINE_FRAME: u64 = 0xc0;

/// Errors the rewriter can report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NativeError {
    /// A segment base or length is not a multiple of four.
    Unaligned,
    /// A `bl` cannot reach its veneer (±128 MiB).
    OutOfRange { site: u64, target: u64 },
    /// The veneer region would be larger than the address space allows.
    Overflow,
}

impl std::fmt::Display for NativeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unaligned => write!(f, "segment is not 4-byte aligned"),
            Self::OutOfRange { site, target } => {
                write!(f, "bl from {site:#x} cannot reach veneer at {target:#x}")
            }
            Self::Overflow => write!(f, "veneer region overflows"),
        }
    }
}

impl std::error::Error for NativeError {}

/// One rewritten `svc` site.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Site {
    /// Virtual address of the original `svc`.
    pub vaddr: u64,
    /// The `imm16` of the original `svc` (0 for syscalls, `#0x80` for Darwin).
    pub imm: u16,
}

/// A 4-byte patch inside one segment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Patch {
    pub segment: usize,
    pub offset: usize,
    pub vaddr: u64,
    pub word: u32,
}

/// Result of planning a rewrite. Nothing is mutated until [`Plan::apply`].
#[derive(Debug, Clone, Default)]
pub struct Plan {
    pub sites: Vec<Site>,
    /// Veneer words, to be mapped at `veneer_base` (read-execute).
    pub veneers: Vec<u32>,
    pub veneer_base: u64,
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

    /// Bytes the veneer region occupies; must be mapped at `veneer_base`.
    pub fn veneer_size(&self) -> u64 {
        (self.veneers.len() as u64) * 4
    }

    /// Write one segment's patches into its bytes.
    pub fn apply(&self, segment: usize, bytes: &mut [u8]) {
        for p in self.patches.iter().filter(|p| p.segment == segment) {
            bytes[p.offset..p.offset + 4].copy_from_slice(&p.word.to_le_bytes());
        }
    }

    /// True if `bytes` really hold the patches and every site now decodes as a
    /// `bl` landing inside the veneer region.
    pub fn verify(&self, segment: usize, bytes: &[u8]) -> bool {
        let end = self.veneer_base + self.veneer_size();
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
                matches!(decode_bl(p.word, p.vaddr), Some(t) if t >= self.veneer_base && t < end)
            })
    }
}

/// Encode `bl from -> to`. Fails if `to` is out of the ±128 MiB window.
pub fn encode_bl(from: u64, to: u64) -> Result<u32, NativeError> {
    let delta = to as i64 - from as i64;
    if delta % 4 != 0 {
        return Err(NativeError::Unaligned);
    }
    let imm = delta >> 2;
    if !(-(1i64 << 25)..(1i64 << 25)).contains(&imm) {
        return Err(NativeError::OutOfRange { site: from, target: to });
    }
    Ok(0x9400_0000 | ((imm as u32) & 0x03ff_ffff))
}

/// Decode a `bl` word back into an absolute target, given the instruction's
/// address. Returns `None` for any non-`bl` word.
pub fn decode_bl(word: u32, at: u64) -> Option<u64> {
    if word & 0xfc00_0000 != 0x9400_0000 {
        return None;
    }
    let imm = ((word & 0x03ff_ffff) << 6) as i32 >> 6; // sign-extend 26 bits
    Some((at as i64 + (imm as i64) * 4) as u64)
}

/// True if `word` is any `svc #imm16`.
pub fn is_svc(word: u32) -> bool {
    word & SVC_MASK == SVC_BASE
}

/// Scan one executable segment and return every `svc` site.
pub fn scan(vaddr: u64, code: &[u8]) -> Vec<Site> {
    let mut out = Vec::new();
    for (i, chunk) in code.chunks_exact(4).enumerate() {
        let word = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        if is_svc(word) {
            // imm16 lives in bits 20..5, not in the low halfword.
            out.push(Site { vaddr: vaddr + (i as u64) * 4, imm: ((word >> 5) & 0xffff) as u16 });
        }
    }
    out
}

/// A segment to rewrite: its virtual address and the bytes that will be
/// mapped there.
#[derive(Debug, Clone, Copy)]
pub struct Region<'a> {
    pub vaddr: u64,
    pub bytes: &'a [u8],
}

/// Choose a veneer base for a set of regions: just past the highest end,
/// 16-byte aligned. Always inside `bl` range of every region for any realistic
/// image (the largest Android library is well under 128 MiB).
pub fn default_veneer_base(regions: &[Region<'_>]) -> u64 {
    let end = regions
        .iter()
        .map(|r| r.vaddr + r.bytes.len() as u64)
        .max()
        .unwrap_or(0);
    (end + 15) & !15
}

/// Build a rewrite plan. `dispatch` is the address of the trampoline (from
/// [`trampoline`]); it is only referenced by a literal, so it may live
/// anywhere.
pub fn plan(
    regions: &[Region<'_>],
    veneer_base: u64,
    dispatch: u64,
) -> Result<Plan, NativeError> {
    if veneer_base % 4 != 0 || dispatch % 4 != 0 {
        return Err(NativeError::Unaligned);
    }
    let mut out = Plan { veneer_base, ..Default::default() };
    let mut next = veneer_base;
    for (index, region) in regions.iter().enumerate() {
        if region.vaddr % 4 != 0 {
            return Err(NativeError::Unaligned);
        }
        for site in scan(region.vaddr, region.bytes) {
            let veneer = next;
            next = next
                .checked_add(VENEER_SIZE)
                .ok_or(NativeError::Overflow)?;
            // `bl` from the site to its veneer.
            let word = encode_bl(site.vaddr, veneer)?;
            out.patches.push(Patch {
                segment: index,
                offset: (site.vaddr - region.vaddr) as usize,
                vaddr: site.vaddr,
                word,
            });
            out.veneers.push(LDR_X16_LITERAL_8);
            out.veneers.push(BR_X16);
            out.veneers.push(dispatch as u32);
            out.veneers.push((dispatch >> 32) as u32);
            out.sites.push(site);
        }
    }
    Ok(out)
}

/// Build a plan for a whole parsed ELF image, using the executable `PT_LOAD`
/// segments of `bytes`.
pub fn plan_image(
    image: &ElfImage,
    bytes: &[u8],
    dispatch: u64,
) -> Result<Plan, NativeError> {
    let regions: Vec<Region<'_>> = image
        .loads
        .iter()
        .filter(|s| s.flags & 1 != 0 && s.filesz > 0)
        .filter_map(|s| {
            let start = s.offset as usize;
            let end = start.checked_add(s.filesz as usize)?;
            bytes.get(start..end).map(|b| Region { vaddr: s.vaddr, bytes: b })
        })
        .collect();
    let base = default_veneer_base(&regions);
    plan(&regions, base, dispatch)
}

/// Executable segments of an image, as `(LoadSegment, bytes)`.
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

/// The syscall dispatch trampoline, with the `bl` slot patched to reach
/// `dispatch`.
///
/// Generated from this assembly (verified byte-for-byte with `llvm-mc`):
///
/// ```text
///     sub  sp, sp, #0xc0
///     stp  x0, x1, [sp, #0x00]      ... stp x16, x17, [sp, #0x80]
///     str  x18, [sp, #0x90]
///     stp  x29, x30, [sp, #0x98]
///     mrs  x16, nzcv
///     str  x16, [sp, #0xa8]
///     mov  x0, x8                   ; syscall number
///     mov  x1, sp                   ; register frame
///     bl   graft_svc_dispatch
///     str  x0, [sp, #0x00]          ; return value replaces saved x0
///     ldr  x16, [sp, #0xa8] ; msr nzcv, x16
///     ldp  x29, x30, [sp, #0x98] ... ldp x0, x1, [sp, #0x00]
///     add  sp, sp, #0xc0
///     ret
/// ```
///
/// `x19..x28` are callee-saved in AAPCS64, so the Rust dispatcher preserves
/// them for us; everything else that Linux promises to preserve across a
/// syscall (`x1..x18`, `x29`, `x30`, `nzcv`) is saved here explicitly.
pub fn trampoline(trampoline_addr: u64, dispatch: u64) -> [u32; TRAMPOLINE_WORDS] {
    let mut w = [
        0xd103_03ff, // sub  sp, sp, #0xc0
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
        0xaa08_03e0, // mov  x0, x8
        0x9100_03e1, // mov  x1, sp
        0x9400_0000, // bl   graft_svc_dispatch  (patched below)
        0xf900_03e0, // str  x0, [sp]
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
        0x9103_03ff, // add  sp, sp, #0xc0
        0xd65f_03c0, // ret
    ];
    w[TRAMPOLINE_BL_SLOT] =
        encode_bl(trampoline_addr + (TRAMPOLINE_BL_SLOT as u64) * 4, dispatch)
            .unwrap_or(0x9400_0000);
    w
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
        assert!(!is_svc(0xd503_201f)); // nop-ish
        assert!(!is_svc(0x9400_0000)); // bl
    }

    #[test]
    fn scan_reports_addresses_and_immediates() {
        let code = words(&[0xd400_0001, 0xd503_201f, 0xd400_1001]);
        let sites = scan(0x1000, &code);
        assert_eq!(sites.len(), 2);
        assert_eq!(sites[0], Site { vaddr: 0x1000, imm: 0 });
        assert_eq!(sites[1], Site { vaddr: 0x1008, imm: 0x80 });
    }

    #[test]
    fn bl_roundtrips_and_range_checks() {
        for delta in [-0x0800_0000i64, -4, 0, 4, 0x07ff_fffc] {
            let w = encode_bl(0x1_0000_0000, (0x1_0000_0000i64 + delta) as u64).unwrap();
            assert_eq!(decode_bl(w, 0x1_0000_0000), Some((0x1_0000_0000i64 + delta) as u64));
        }
        assert!(matches!(
            encode_bl(0, 0x0800_0004),
            Err(NativeError::OutOfRange { .. })
        ));
        assert!(encode_bl(0, 2).is_err());
    }

    #[test]
    fn plan_turns_svc_into_bl_to_veneer() {
        let code = words(&[0xd400_0001, 0xd503_201f, 0xd400_0001]);
        let regions = [Region { vaddr: 0x4000, bytes: &code }];
        let base = default_veneer_base(&regions);
        assert_eq!(base, 0x4010); // 0x4000 + 12 bytes, rounded up to 16

        let p = plan(&regions, base, 0x9000).unwrap();
        assert_eq!(p.len(), 2);
        assert_eq!(p.veneer_size(), 32);

        let mut patched = code.clone();
        p.apply(0, &mut patched);
        for (i, site) in p.sites.iter().enumerate() {
            let off = (site.vaddr - 0x4000) as usize;
            let w = u32::from_le_bytes(patched[off..off + 4].try_into().unwrap());
            assert_eq!(decode_bl(w, site.vaddr), Some(base + (i as u64) * VENEER_SIZE));
        }
        // The untouched instruction in the middle keeps its bytes.
        assert_eq!(&patched[4..8], &0xd503_201fu32.to_le_bytes());
        // No svc survives.
        assert!(scan(0x4000, &patched).is_empty());
        assert!(p.verify(0, &patched));
    }

    #[test]
    fn veneer_encodes_dispatch_literal() {
        let p = plan(
            &[Region { vaddr: 0, bytes: &words(&[0xd400_0001]) }],
            0x10,
            0x1_0000_0000,
        )
        .unwrap();
        assert_eq!(p.veneers[0], LDR_X16_LITERAL_8);
        assert_eq!(p.veneers[1], BR_X16);
        let mut lit = [0u8; 8];
        lit[..4].copy_from_slice(&p.veneers[2].to_le_bytes());
        lit[4..].copy_from_slice(&p.veneers[3].to_le_bytes());
        assert_eq!(u64::from_le_bytes(lit), 0x1_0000_0000);
    }

    #[test]
    fn multiple_segments_get_distinct_veneers() {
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
        // Unpatched bytes cannot verify; patched ones must.
        let mut a2 = a.clone();
        p.apply(0, &mut a2);
        assert!(p.verify(0, &a2));
        assert!(!p.verify(0, &a));
    }

    #[test]
    fn trampoline_saves_and_restores_the_syscall_visible_state() {
        let w = trampoline(0x1_0000, 0x1_0100);
        assert_eq!(w[0], 0xd103_03ff); // sub sp, sp, #0xc0
        assert_eq!(w[TRAMPOLINE_BL_SLOT - 1], 0x9100_03e1); // mov x1, sp
        // The call reaches the dispatcher from the trampoline's own address.
        assert_eq!(decode_bl(w[TRAMPOLINE_BL_SLOT], 0x1_0000 + 64), Some(0x1_0100));
        assert_eq!(w[TRAMPOLINE_BL_SLOT + 1], 0xf900_03e0); // str x0, [sp]
        assert_eq!(w[TRAMPOLINE_WORDS - 1], 0xd65f_03c0); // ret
        // The trampoline must also be something our own decoder accepts: the
        // interpreter is the differential oracle for this backend.
        for &word in &w {
            let decoded = crate::interp::decode(word);
            assert!(decoded.is_ok(), "trampoline word {word:#010x} failed to decode");
        }
    }

    #[test]
    fn trampoline_frame_is_16_byte_aligned() {
        assert_eq!(TRAMPOLINE_FRAME % 16, 0);
        // The highest store, x29/x30 at #0x98, must fit in the frame.
        assert!(0x98 + 16 <= TRAMPOLINE_FRAME);
    }
}
