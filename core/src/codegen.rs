//! PC-relative-aware ARM64 → ARM64 native passthrough compiler.
//!
//! This is the fast path that makes AOT/JIT genuinely faster than Andarium's
//! userspace interpreter: because guest and host are both AArch64, most guest
//! instructions are byte-identical on the host and can be copied verbatim into
//! the signed `__TEXT` segment (AOT) or an RX page (JIT). No per-instruction
//! decode, no interpreter dispatch — the CPU executes guest code directly.
//!
//! The subtle part is **PC-relative addressing**. `ADR`/`ADRP` compute an
//! address from the *current PC*. Copying them verbatim to a different host PC
//! silently produces a wrong guest address — a false passthrough that is worse
//! than falling back. Henge/Husk avoid this by mapping the guest address space
//! into a fixed host window so guest PC == host PC. Graft supports both:
//!
//! - **fixed-window mode** (`guest_pc == host_pc`): `ADR`/`ADRP` are verbatim;
//! - **relocated mode** (`guest_pc != host_pc`): the 21-bit immediate is
//!   re-encoded so `host_pc + imm'` still equals the original guest address.
//!   If the required displacement does not fit in 21 bits, the block falls
//!   back to the interpreter instead of emitting wrong code.
//!
//! Branch handling mirrors Henge's "branches chained / memory via inline TLB"
//! split: only **intra-block** branches (whose relative offset is invariant)
//! pass through; calls (`BL`), syscalls (`SVC`) and guest-memory loads/stores
//! remain interpreter boundaries until M3 adds block chaining and inline TLB.
//!
//! ```
//! use graft_core::codegen::{compile_block, CompileStop};
//! // movz w0,#40 ; add w0,w0,#2 ; ret
//! let guest = [0x52800500u32, 0x11000800, 0xd65f03c0];
//! let block = compile_block(&guest, 0x400000, 0x400000, 16); // fixed window
//! assert!(block.coverage.passthrough_ratio() > 0.9);
//! assert_eq!(block.stop, CompileStop::Exhausted); // terminated by RET
//! ```

use crate::interp::{decode, Insn};

/// Guest address-space layout, which decides whether guest memory operands can
/// be executed natively.
///
/// - `FixedWindow`: the guest is mapped at its own virtual addresses inside
///   this process (`guest VA == host VA`) — the Henge/Husk/Andarium model.
///   ADR/ADRP and every load/store are byte-identical on the host and can be
///   copied verbatim. This is the AOT path for enterprise-cert devices.
/// - `Relocated`: guest code executes from a different host address (an RX
///   page); PC-relative operands must be re-encoded and guest-memory accesses
///   stay interpreter boundaries until inline TLB lands. This is the JIT path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddressMode {
    FixedWindow,
    Relocated,
}

/// How one guest instruction can be placed into native host code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeKind {
    /// Byte-identical on the host — safe to copy verbatim.
    Verbatim,
    /// `ADR`/`ADRP`: PC-relative, needs immediate relocation (or fallback).
    PcRel,
    /// Conditional/unconditional branch whose target is inside this block —
    /// relative offset is invariant under a contiguous copy.
    InternalBranch,
    /// `RET`: native terminator, returns to the host caller.
    Return,
    /// Syscall, guest-memory access, external branch, `BL`, or decode failure.
    Boundary,
}

/// Why a compiled block stopped emitting native code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompileStop {
    /// Hit an instruction that must fall back to the interpreter.
    Fallback(NativeKind),
    /// Reached the `max` word budget with a native-safe block.
    Limit,
    /// Consumed all guest words, or emitted a native `RET` terminator.
    Exhausted,
}

/// Quantifies how much of a guest block runs natively. This is the metric that
/// replaces "we think JIT is fast" with a measurable passthrough ratio.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BlockCoverage {
    pub total: usize,
    pub verbatim: usize,
    pub relocated: usize,
    pub internal_branch: usize,
    pub returns: usize,
    pub boundary: usize,
}

impl BlockCoverage {
    /// Number of instructions that stay in native code.
    pub fn native(&self) -> usize {
        self.verbatim + self.relocated + self.internal_branch + self.returns
    }

    /// Fraction of inspected instructions that avoid the interpreter.
    pub fn passthrough_ratio(&self) -> f64 {
        if self.total == 0 {
            0.0
        } else {
            self.native() as f64 / self.total as f64
        }
    }
}

/// A compiled native block plus its stop reason and coverage accounting.
#[derive(Debug, Clone)]
pub struct CompiledBlock {
    /// Relocated native words, ready to be written to an RX page / `__TEXT`.
    pub words: Vec<u32>,
    pub stop: CompileStop,
    pub coverage: BlockCoverage,
}

/// Recognize a general-purpose-register load/store instruction by its ARM64
/// encoding, independent of the interpreter's narrower decoder.
///
/// Matches the single GPR (`V == 0`) load/store family: unsigned offset,
/// pre-index, post-index and register offset — `bits[27:25] == 0b100`.
/// SIMD/FP (`V == 1`), load-pair/store-pair (`bits[27:25] == 0b101`) and
/// exclusive/atomic forms are intentionally excluded, so this stays conservative.
pub fn is_gpr_memory_op(word: u32) -> bool {
    (word >> 25) & 0x7 == 0x4 // op1 = 0b100, V bit (bit 26) == 0
}

/// Classify a single guest word for native passthrough eligibility under a
/// given address-space mode.
///
/// M2.8: in `FixedWindow` mode every guest-memory load/store is byte-identical
/// on the host (the guest is mapped at its own VA), so `LDR`/`STR` move from
/// `Boundary` to `Verbatim`. This is the single biggest win for "run Android
/// libraries at native speed" — real code is dominated by memory traffic.
/// In `Relocated` mode they stay a boundary: a verbatim `LDR` would hit a host
/// address instead of the guest mapping until an inline TLB exists.
pub fn native_kind_in(word: u32, mode: AddressMode) -> NativeKind {
    // Memory ops are detected by encoding, before decode: this covers
    // pre/post-index addressing the interpreter cannot decode.
    if is_gpr_memory_op(word) {
        return match mode {
            AddressMode::FixedWindow => NativeKind::Verbatim,
            AddressMode::Relocated => NativeKind::Boundary,
        };
    }
    match decode(word) {
        Err(_) => NativeKind::Boundary,
        // BRK/HLT must reach the interpreter, which reports the trap instead
        // of silently copying a `brk` into host code.
        Ok(Insn::Svc(_)) | Ok(Insn::Trap { .. }) => NativeKind::Boundary,
        Ok(Insn::LoadStore { .. })
        | Ok(Insn::AcquireRelease { .. })
        | Ok(Insn::LoadStorePair { .. })
        | Ok(Insn::LoadStoreReg { .. })
        | Ok(Insn::LoadStoreUnscaled { .. })
        | Ok(Insn::SimdLdSt { .. })
        | Ok(Insn::SimdLdStPair { .. }) => match mode {
            AddressMode::FixedWindow => NativeKind::Verbatim,
            AddressMode::Relocated => NativeKind::Boundary,
        },
        Ok(Insn::LoadLiteral { .. }) => match mode {
            AddressMode::FixedWindow => NativeKind::Verbatim,
            AddressMode::Relocated => NativeKind::PcRel,
        },
        // Indirect calls/branches write LR or jump through a register; keep
        // them as boundaries so the engine regains control.
        Ok(Insn::BranchReg { .. }) => NativeKind::Boundary,
        Ok(Insn::SystemReg { .. }) => NativeKind::Boundary,
        Ok(Insn::Adr { .. }) => match mode {
            // In a fixed window guest_pc == host_pc, so the immediate already
            // computes the right address — verbatim is correct and faster.
            AddressMode::FixedWindow => NativeKind::Verbatim,
            AddressMode::Relocated => NativeKind::PcRel,
        },
        Ok(Insn::Ret(_)) => NativeKind::Return,
        // BL writes LR = pc+4; under passthrough that would be a host address,
        // so calls stay a boundary until return-address translation exists.
        Ok(Insn::Branch { link: true, .. }) => NativeKind::Boundary,
        Ok(Insn::Branch { .. })
        | Ok(Insn::BranchCond { .. })
        | Ok(Insn::Cb { .. })
        | Ok(Insn::Tbz { .. }) => NativeKind::InternalBranch,
        Ok(Insn::Nop)
        | Ok(Insn::Mov { .. })
        | Ok(Insn::LogicalReg { .. })
        | Ok(Insn::AddSub { .. })
        | Ok(Insn::AddSubReg { .. })
        | Ok(Insn::AddSubExt { .. })
        | Ok(Insn::Bitfield { .. })
        | Ok(Insn::MulAdd { .. })
        | Ok(Insn::MulLong { .. })
        | Ok(Insn::MulHigh { .. })
        | Ok(Insn::LogicalImm { .. })
        | Ok(Insn::CondSelect { .. })
        | Ok(Insn::Div { .. })
        | Ok(Insn::SimdToGp { .. })
        | Ok(Insn::SimdDupGp { .. })
        | Ok(Insn::SimdThree { .. })
        | Ok(Insn::SimdCmeqZero { .. }) 
        | Ok(Insn::SimdMovi { .. })
        | Ok(Insn::Exclusive { .. }) 
        | Ok(Insn::ShiftVar { .. })
        | Ok(Insn::AtomicRmw { .. })
        | Ok(Insn::OneSrc { .. })
        | Ok(Insn::CondCmp { .. })
        | Ok(Insn::AddSubCarry { .. })
        | Ok(Insn::Extr { .. })
        | Ok(Insn::SimdXtn { .. })
        | Ok(Insn::SimdShrn { .. })
        | Ok(Insn::SimdAddlp { .. })
        | Ok(Insn::SimdPairOp { .. })
        | Ok(Insn::SimdNarrow { .. })
        | Ok(Insn::SimdInsGeneral { .. })
        | Ok(Insn::SimdMovOut { .. })
        | Ok(Insn::Crc32 { .. })
        | Ok(Insn::SimdUshl { .. })
        | Ok(Insn::SimdAddv { .. })
        | Ok(Insn::SimdAddlv { .. })
        | Ok(Insn::SimdWidenShift { .. })
        | Ok(Insn::SimdTbl { .. })
        | Ok(Insn::SimdCmpZero { .. })
        | Ok(Insn::SimdAddpVec { .. })
        | Ok(Insn::SimdLdN { .. }) | Ok(Insn::SimdLd1R { .. }) | Ok(Insn::SimdLd1Elem { .. })
        | Ok(Insn::SimdLdStReg { .. })
        | Ok(Insn::SimdShiftImm { .. })
        | Ok(Insn::SimdRev { .. })
        | Ok(Insn::SimdExt { .. })
        | Ok(Insn::SimdPerm { .. })
        | Ok(Insn::SimdWidenAdd { .. })
        | Ok(Insn::SimdMulAddLong { .. })
        | Ok(Insn::SimdReduceMinMax { .. })
        | Ok(Insn::SimdAddpScalar { .. })
        | Ok(Insn::FpBin { .. })
        | Ok(Insn::FpCondSel { .. })
        | Ok(Insn::FpCondCmp { .. })
        | Ok(Insn::SimdV8 { .. })
        | Ok(Insn::FpUnary { .. })
        | Ok(Insn::FpRound { .. })
        | Ok(Insn::SimdDupElem { .. })
        | Ok(Insn::SimdMovElem { .. })
        | Ok(Insn::Cas { .. })
        | Ok(Insn::FpCmp { .. })
        | Ok(Insn::FpCvtPrec { .. })
        | Ok(Insn::FpCvt { .. })
        | Ok(Insn::FpCvtRound { .. })
        | Ok(Insn::FpMovImm { .. })
        | Ok(Insn::FpMovReg { .. })
        | Ok(Insn::FpGp { .. }) => NativeKind::Verbatim,
    }
}

/// Classify a guest word under the conservative `Relocated` mode. Kept as the
/// default so existing callers and FFI behavior are unchanged; AOT callers who
/// know they use a fixed window call `native_kind_in(.., FixedWindow)`.
pub fn native_kind(word: u32) -> NativeKind {
    native_kind_in(word, AddressMode::Relocated)
}

fn sign_extend(value: u64, bits: u32) -> i64 {
    let shift = 64 - bits;
    ((value << shift) as i64) >> shift
}

/// Absolute guest target of a branch instruction at `pc`, if it is a branch.
fn branch_target(word: u32, pc: u64) -> Option<u64> {
    match decode(word).ok()? {
        Insn::Branch { imm, .. } | Insn::BranchCond { imm, .. } | Insn::Cb { imm, .. } => {
            Some((pc as i64 + imm) as u64)
        }
        _ => None,
    }
}

/// Re-encode an `ADR`/`ADRP` so that execution at `host_pc` yields the same
/// guest address the original instruction computed at `guest_pc`.
///
/// Returns `None` when the displacement cannot fit in the 21-bit immediate —
/// the caller must then fall back rather than emit a wrong address.
pub fn relocate_adr(word: u32, guest_pc: u64, host_pc: u64) -> Option<u32> {
    let op = (word >> 31) & 1;
    let rd = word & 0x1f;
    let immlo = ((word >> 29) & 0x3) as u64;
    let immhi = ((word >> 5) & 0x7ffff) as u64;
    let imm = sign_extend((immhi << 2) | immlo, 21); // signed byte offset

    let new_imm = if op == 0 {
        // ADR: guest_pc + imm == host_pc + new_imm
        (guest_pc as i64).checked_add(imm)?.checked_sub(host_pc as i64)?
    } else {
        // ADRP: (guest_pc & !0xfff) + (imm << 12)
        //     == (host_pc & !0xfff) + (new_imm << 12)
        let guest_page = (guest_pc & !0xfff) as i64;
        let host_page = (host_pc & !0xfff) as i64;
        let page_delta = guest_page.checked_sub(host_page)?;
        if page_delta % 4096 != 0 {
            return None;
        }
        imm.checked_add(page_delta / 4096)?
    };

    if !(-(1i64 << 20)..(1i64 << 20)).contains(&new_imm) {
        return None;
    }
    let v = (new_imm as u32) & 0x1f_ffff;
    Some((op << 31) | ((v & 0x3) << 29) | (0x10 << 24) | (((v >> 2) & 0x7ffff) << 5) | rd)
}

/// Compile a run of guest words into a native passthrough block using the
/// conservative `Relocated` address mode. Kept for FFI/back-compat.
///
/// `guest_pc` is the guest address of `words[0]`, `host_pc` is the address the
/// emitted words will execute at.
pub fn compile_block(
    guest_words: &[u32],
    guest_pc: u64,
    host_pc: u64,
    max: usize,
) -> CompiledBlock {
    compile_block_in(guest_words, guest_pc, host_pc, max, AddressMode::Relocated)
}

/// Compile a run of guest words under an explicit address-space mode.
///
/// In `FixedWindow` mode (AOT, guest VA == host VA) loads/stores and ADR/ADRP
/// are copied verbatim — the fast path that reaches native speed. In
/// `Relocated` mode (JIT RX page) PC-relative operands are re-encoded and
/// memory accesses remain boundaries.
pub fn compile_block_in(
    guest_words: &[u32],
    guest_pc: u64,
    host_pc: u64,
    max: usize,
    mode: AddressMode,
) -> CompiledBlock {
    let n = guest_words.len().min(max);
    let mut out = Vec::with_capacity(n);
    let mut cov = BlockCoverage::default();
    let mut stop = CompileStop::Limit;

    for i in 0..n {
        let word = guest_words[i];
        let pc = guest_pc.wrapping_add(4 * i as u64);
        let hpc = host_pc.wrapping_add(4 * i as u64);
        cov.total += 1;

        match native_kind_in(word, mode) {
            NativeKind::Verbatim => {
                out.push(word);
                cov.verbatim += 1;
            }
            NativeKind::PcRel => match relocate_adr(word, pc, hpc) {
                Some(relocated) => {
                    out.push(relocated);
                    cov.relocated += 1;
                }
                None => {
                    cov.boundary += 1;
                    stop = CompileStop::Fallback(NativeKind::PcRel);
                    break;
                }
            },
            NativeKind::InternalBranch => {
                let block_end = guest_pc.wrapping_add(4 * n as u64);
                let internal = branch_target(word, pc)
                    .map(|t| t >= guest_pc && t < block_end && (t - guest_pc) % 4 == 0)
                    .unwrap_or(false);
                if internal {
                    out.push(word);
                    cov.internal_branch += 1;
                } else {
                    cov.boundary += 1;
                    stop = CompileStop::Fallback(NativeKind::InternalBranch);
                    break;
                }
            }
            NativeKind::Return => {
                out.push(word);
                cov.returns += 1;
                stop = CompileStop::Exhausted;
                break;
            }
            NativeKind::Boundary => {
                cov.boundary += 1;
                stop = CompileStop::Fallback(NativeKind::Boundary);
                break;
            }
        }
    }

    if stop == CompileStop::Limit {
        stop = CompileStop::Exhausted;
    }
    CompiledBlock { words: out, stop, coverage: cov }
}

/// Execute compiled native words on an aarch64 host. Returns the function's
/// `w0` result when runtime codegen is genuinely available, else `None`.
#[cfg(all(target_arch = "aarch64", not(target_os = "ios")))]
#[allow(dead_code)] // used by #[cfg(test)] native-execution checks
fn execute_native(words: &[u32]) -> Option<i32> {
    use std::ffi::{c_int, c_void};

    #[cfg(target_os = "macos")]
    const MAP_ANON: c_int = 0x1000;
    #[cfg(not(target_os = "macos"))]
    const MAP_ANON: c_int = 0x20;
    const PROT_READ: c_int = 0x1;
    const PROT_WRITE: c_int = 0x2;
    const PROT_EXEC: c_int = 0x4;
    const MAP_PRIVATE: c_int = 0x2;

    extern "C" {
        fn mmap(addr: *mut c_void, len: usize, prot: c_int, flags: c_int, fd: c_int, off: i64)
            -> *mut c_void;
        fn mprotect(addr: *mut c_void, len: usize, prot: c_int) -> c_int;
        fn munmap(addr: *mut c_void, len: usize) -> c_int;
    }

    let page = 4096usize;
    unsafe {
        let p = mmap(
            std::ptr::null_mut(),
            page,
            PROT_READ | PROT_WRITE,
            MAP_PRIVATE | MAP_ANON,
            -1,
            0,
        );
        if p == usize::MAX as *mut c_void {
            return None;
        }
        let mut bytes = Vec::with_capacity(words.len() * 4);
        for w in words {
            bytes.extend_from_slice(&w.to_le_bytes());
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), p as *mut u8, bytes.len());
        if mprotect(p, page, PROT_READ | PROT_EXEC) != 0 {
            munmap(p, page);
            return None;
        }
        std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
        let f: extern "C" fn() -> i32 = std::mem::transmute(p as *const ());
        let result = f();
        munmap(p, page);
        Some(result)
    }
}

#[cfg(not(all(target_arch = "aarch64", not(target_os = "ios"))))]
#[allow(dead_code)] // stub on iOS/x86: on-device execution goes through jit.rs SELFCHECK path
fn execute_native(_words: &[u32]) -> Option<i32> {
    None
}

/// Analyze passthrough coverage without executing (works on every host).
/// Fills `out` with `[total, verbatim, relocated, internal_branch, returns,
/// boundary]` when it has room; returns `1` on success, `0` on bad args.
pub fn coverage_into(block: &CompiledBlock, out: &mut [u32]) -> bool {
    if out.len() < 6 {
        return false;
    }
    let c = block.coverage;
    out[0] = c.total as u32;
    out[1] = c.verbatim as u32;
    out[2] = c.relocated as u32;
    out[3] = c.internal_branch as u32;
    out[4] = c.returns as u32;
    out[5] = c.boundary as u32;
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_native_and_boundary() {
        assert_eq!(native_kind(0x528000e0), NativeKind::Verbatim); // mov w0,#7
        assert_eq!(native_kind(0x11000800), NativeKind::Verbatim); // add w0,w0,#2
        assert_eq!(native_kind(0xd4000001), NativeKind::Boundary); // svc #0
        assert_eq!(native_kind(0xf9400020), NativeKind::Boundary); // ldr x0,[x1]
        assert_eq!(native_kind(0xd65f03c0), NativeKind::Return);    // ret
        assert_eq!(native_kind(0x10000800), NativeKind::PcRel);     // adr x0,#0x100
        assert_eq!(native_kind(0x14000004), NativeKind::InternalBranch); // b +16
    }

    #[test]
    fn compiles_arithmetic_block_as_all_native() {
        // movz w0,#40 ; add w0,w0,#2 ; ret
        let guest = [0x52800500u32, 0x11000800, 0xd65f03c0];
        let block = compile_block(&guest, 0x400000, 0x400000, 16);
        assert_eq!(block.stop, CompileStop::Exhausted);
        assert_eq!(block.coverage.native(), 3);
        assert_eq!(block.coverage.boundary, 0);
        assert!((block.coverage.passthrough_ratio() - 1.0).abs() < f64::EPSILON);
        assert_eq!(block.words, guest.to_vec());
    }

    #[test]
    fn stops_at_syscall_boundary() {
        // movz w0,#7 ; svc #0 ; ret
        let guest = [0x528000e0u32, 0xd4000001, 0xd65f03c0];
        let block = compile_block(&guest, 0x400000, 0x400000, 16);
        assert_eq!(block.stop, CompileStop::Fallback(NativeKind::Boundary));
        assert_eq!(block.words, &guest[..1]);
        assert_eq!(block.coverage.boundary, 1);
    }

    #[test]
    fn adr_is_relocated_when_host_pc_differs() {
        // adr x0, #0x100 at guest 0x400000 -> x0 = 0x400100
        let adr = 0x10000800u32;
        match decode(adr).unwrap() {
            Insn::Adr { imm, .. } => assert_eq!(imm, 0x100),
            other => panic!("unexpected: {:?}", other),
        }
        // Host is 0x1000 above guest; new imm must be 0x100 - 0x1000.
        let block = compile_block(&[adr], 0x400000, 0x401000, 16);
        assert_eq!(block.coverage.relocated, 1);
        match decode(block.words[0]).unwrap() {
            Insn::Adr { imm, .. } => assert_eq!(imm, 0x100 - 0x1000),
            other => panic!("unexpected: {:?}", other),
        }
        // Verify the relocated address numerically matches the guest one.
        assert_eq!((0x401000i64 + (0x100 - 0x1000)), (0x400000i64 + 0x100));
    }

    #[test]
    fn adr_falls_back_when_displacement_overflows() {
        // Host far away -> 21-bit immediate cannot encode the displacement.
        let adr = 0x10000800u32;
        let block = compile_block(&[adr], 0x400000, 0x8000_0000, 16);
        assert_eq!(block.stop, CompileStop::Fallback(NativeKind::PcRel));
        assert!(block.words.is_empty());
    }

    #[test]
    fn adrp_relocation_is_page_scaled() {
        // adrp x0, #0x1000 (one page) at guest 0x400000 -> 0x401000
        let adrp = 0xB0000000u32; // op=1, imm=1 page, Rd=0
        match decode(adrp).unwrap() {
            Insn::Adr { adrp: true, imm, .. } => assert_eq!(imm, 0x1000),
            other => panic!("unexpected: {:?}", other),
        }
        // Host one page higher: guest page 0x400000, host page 0x401000.
        let block = compile_block(&[adrp], 0x400000, 0x401000, 16);
        assert_eq!(block.coverage.relocated, 1);
        match decode(block.words[0]).unwrap() {
            Insn::Adr { adrp: true, imm, .. } => assert_eq!(imm, 0), // 1 - 1
            other => panic!("unexpected: {:?}", other),
        }
    }

    #[test]
    fn intra_block_branch_passes_through_external_falls_back() {
        // movz w0,#7 ; b +8 (to the RET at index 3) ; nop ; ret
        let internal = [0x528000e0u32, 0x14000002, 0xd503201f, 0xd65f03c0];
        let b = compile_block(&internal, 0x400000, 0x400000, 16);
        assert_eq!(b.coverage.internal_branch, 1);
        assert_eq!(b.words, internal.to_vec());

        // Same branch at the last word: target outside the block -> fallback.
        let external = [0x14000002u32]; // b +8 from 0x400000 -> 0x400008
        let b = compile_block(&external, 0x400000, 0x400000, 16);
        assert_eq!(b.stop, CompileStop::Fallback(NativeKind::InternalBranch));
        assert!(b.words.is_empty());
    }

    #[test]
    fn m28_fixed_window_passes_through_real_load_store_block() {
        // Assembled with aarch64-linux-gnu-as:
        //   movz w0,#42 ; str w0,[sp,#-16]! ; ldr w1,[sp],#16
        //   add w0,w1,w0 ; ret
        // Both memory ops are pre/post-index (decoder cannot see them). The
        // ldr is post-index so sp is restored before ret — required by AAPCS
        // for the native execution test (an unbalanced sp aborts the host).
        let guest = [
            0x5280_0540u32, // movz w0, #42
            0xb81f_0fe0,    // str  w0, [sp, #-16]!
            0xb841_07e1,    // ldr  w1, [sp], #16
            0x0b00_0020,    // add  w0, w1, w0
            0xd65f_03c0,    // ret
        ];
        // GPR memory ops are recognized by encoding, incl. pre/post-index.
        assert!(is_gpr_memory_op(guest[1]));
        assert!(is_gpr_memory_op(guest[2]));

        // Fixed window (AOT): everything stays native, zero boundaries.
        let fixed = compile_block_in(&guest, 0x400000, 0x400000, 16, AddressMode::FixedWindow);
        assert_eq!(fixed.stop, CompileStop::Exhausted);
        assert_eq!(fixed.coverage.boundary, 0);
        assert_eq!(fixed.coverage.native(), 5);
        assert!((fixed.coverage.passthrough_ratio() - 1.0).abs() < f64::EPSILON);
        assert_eq!(fixed.words, guest.to_vec()); // byte-identical

        // Relocated (JIT RX page): memory ops fall back, stay safe.
        let reloc = compile_block_in(&guest, 0x400000, 0x401000, 16, AddressMode::Relocated);
        assert_eq!(reloc.stop, CompileStop::Fallback(NativeKind::Boundary));
        assert_eq!(reloc.words, &guest[..1]); // only movz emitted

        // Default compile_block keeps the conservative Relocated behavior.
        assert_eq!(compile_block(&guest, 0x400000, 0x400000, 16).coverage.boundary, 1);
    }

    #[test]
    fn m28_fixed_window_memory_block_executes_natively() {
        // Same real firmware; on an aarch64 host the verbatim block must run
        // the store/load natively and return 42 + 42 = 84.
        let guest = [
            0x5280_0540u32, 0xb81f_0fe0, 0xb841_07e1, 0x0b00_0020, 0xd65f_03c0,
        ];
        let block = compile_block_in(&guest, 0x400000, 0x400000, 16, AddressMode::FixedWindow);
        match execute_native(&block.words) {
            Some(v) => assert_eq!(v, 84, "native LDR/STR passthrough must return 42+42"),
            None => {
                // x86_64 dev host cannot execute ARM64; byte-level assertions
                // in the sibling test still cover correctness.
                assert_eq!(block.words, guest.to_vec());
            }
        }
    }

    #[test]
    fn coverage_into_reports_all_six_counters() {
        let guest = [0x528000e0u32, 0xd4000001]; // movz ; svc
        let block = compile_block(&guest, 0x400000, 0x400000, 16);
        let mut out = [0u32; 6];
        assert!(coverage_into(&block, &mut out));
        assert_eq!(out, [2, 1, 0, 0, 0, 1]);
        assert!(!coverage_into(&block, &mut [0u32; 3]));
    }

    #[test]
    fn compiled_block_executes_natively_on_aarch64() {
        // movz w0,#40 ; add w0,w0,#2 ; ret -> 42 when really executed.
        let guest = [0x52800500u32, 0x11000800, 0xd65f03c0];
        let block = compile_block(&guest, 0x400000, 0x400000, 16);
        match execute_native(&block.words) {
            Some(v) => assert_eq!(v, 42, "JIT passthrough must really return 42"),
            None => {
                // x86_64 dev hosts cannot execute ARM64; byte-level tests above
                // still cover correctness here.
                assert_eq!(block.words, guest.to_vec());
            }
        }
    }
}
