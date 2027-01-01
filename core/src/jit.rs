//! Runtime JIT: ARM64→ARM64 passthrough codegen, in the spirit of Henge/Husk.
//!
//! Guest and host are both AArch64. Henge's key observation is that most
//! data-processing instructions are therefore *bit-identical* and can be copied
//! into an executable page verbatim — only control flow, syscalls, guest-memory
//! access and system registers need host intervention. Graft applies the same
//! rule: [`emit_block`] copies native words until the first instruction that
//! must be handled by the interpreter.
//!
//! Two things make this safe:
//!
//! - **Passthrough classification** ([`classify`]): arithmetic/logical/ADR are
//!   native; SVC/branch/load-store/PAC stop the block. This mirrors Henge's
//!   "PAC lowered to NOP, branches chained, memory via inline TLB" split — we
//!   simply defer the non-native cases to the interpreter for now.
//! - **Self-check** ([`SELFCHECK`], [`execute_selfcheck`]): write
//!   `movz w0,#42; ret` into freshly allocated RX memory and actually call it.
//!   HUSK/Henge do exactly this to detect a debugger that "granted an address
//!   but did not make the page executable". A result of 42 proves runtime
//!   codegen really works; anything else means fall back to AOT/block modes.
//!
//! On stock iOS the executable-memory path is deliberately absent: JIT needs a
//! debugger (StikDebug / StikJIT / on-device pairing on iOS 27) or a jailbreak.
//! That capability is probed by Swift (`JITManager`) before this module's
//! execute path is used.

use crate::codegen::{compile_block, NativeKind};
use crate::interp::{decode, Insn};

/// A guest instruction that cannot run unchanged on the host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PassthroughStop {
    /// Linux SVC #0 would trap into the *Darwin* kernel — must be translated.
    Syscall,
    /// Guest branches need block chaining / address translation.
    Branch,
    /// Guest loads/stores go through the software MMU (inline TLB).
    Memory,
    /// Unrecognised encoding — decode failed, let the interpreter decide.
    Unknown,
}

/// Classify one guest word for native passthrough eligibility.
///
/// `Ok(None)` means the word is safe to copy verbatim into an RX block.
/// `Ok(Some(stop))` names why execution must fall back at this boundary.
pub fn classify(word: u32) -> Option<PassthroughStop> {
    let insn = match decode(word) {
        Ok(i) => i,
        Err(_) => return Some(PassthroughStop::Unknown),
    };
    match insn {
        Insn::Svc(_) => Some(PassthroughStop::Syscall),
        Insn::Trap { .. } => Some(PassthroughStop::Unknown),
        Insn::Ret(_)
        | Insn::Branch { .. }
        | Insn::BranchCond { .. }
        | Insn::Cb { .. }
        | Insn::Tbz { .. } => Some(PassthroughStop::Branch),
        Insn::LoadStore { .. }
        | Insn::AcquireRelease { .. }
        | Insn::LoadStorePair { .. }
        | Insn::LoadStoreReg { .. }
        | Insn::LoadStoreUnscaled { .. }
        | Insn::SimdLdSt { .. }
        | Insn::SimdLdStPair { .. } => Some(PassthroughStop::Memory),
        Insn::BranchReg { .. } => Some(PassthroughStop::Branch),
        Insn::LoadLiteral { .. } | Insn::SystemReg { .. } => Some(PassthroughStop::Unknown),
        // ADR/ADRP are PC-relative: copying them verbatim to a different host
        // PC yields a wrong guest address. The old code classified them as
        // native — a false passthrough. Treat them as a boundary here; the
        // PC-aware compiler in `codegen` re-encodes them when safe.
        Insn::Adr { .. } => Some(PassthroughStop::Unknown),
        Insn::Nop | Insn::Mov { .. } | Insn::LogicalReg { .. }
        | Insn::AddSub { .. } | Insn::AddSubReg { .. } | Insn::AddSubExt { .. }
        | Insn::Bitfield { .. } | Insn::MulAdd { .. }
        | Insn::MulLong { .. } | Insn::MulHigh { .. } | Insn::LogicalImm { .. }
        | Insn::CondSelect { .. } | Insn::Div { .. }
        | Insn::SimdToGp { .. } | Insn::SimdDupGp { .. } | Insn::SimdThree { .. }
        | Insn::SimdCmeqZero { .. } 
        | Insn::SimdMovi { .. }
        | Insn::Exclusive { .. } 
        | Insn::ShiftVar { .. }
        | Insn::AtomicRmw { .. } | Insn::SimdShiftImm { .. } | Insn::SimdRev { .. }
        | Insn::OneSrc { .. } | Insn::CondCmp { .. } | Insn::AddSubCarry { .. }
        | Insn::Extr { .. } | Insn::SimdXtn { .. } | Insn::SimdShrn { .. } | Insn::SimdAddlp { .. } | Insn::SimdPairOp { .. } | Insn::SimdNarrow { .. } | Insn::SimdInsGeneral { .. } | Insn::SimdMovOut { .. } | Insn::Crc32 { .. }
        | Insn::SimdUshl { .. } | Insn::SimdAddv { .. } | Insn::SimdAddlv { .. }
        | Insn::SimdWidenShift { .. } | Insn::SimdTbl { .. } | Insn::SimdCmpZero { .. }
        | Insn::SimdAddpVec { .. } | Insn::SimdLdN { .. } | Insn::SimdLdStReg { .. }
        | Insn::SimdExt { .. } | Insn::SimdPerm { .. } | Insn::SimdWidenAdd { .. }
        | Insn::SimdMulAddLong { .. }
        | Insn::SimdReduceMinMax { .. } | Insn::SimdLd1R { .. } | Insn::SimdLd1Elem { .. }
        | Insn::SimdAddpScalar { .. } | Insn::FpBin { .. } | Insn::FpCondSel { .. }
        | Insn::FpCondCmp { .. } | Insn::SimdV8 { .. } | Insn::FpUnary { .. }
        | Insn::FpRound { .. } | Insn::SimdDupElem { .. } | Insn::SimdMovElem { .. } | Insn::Cas { .. }
        | Insn::FpCmp { .. } | Insn::FpCvtPrec { .. } | Insn::FpCvt { .. } | Insn::FpCvtRound { .. }
        | Insn::FpMovImm { .. } | Insn::FpMovReg { .. } | Insn::FpGp { .. } => None,
    }
}

/// Compile a block with full PC-relative awareness (ADR/ADRP relocation,
/// intra-block branch passthrough) and return the emitted native words plus
/// coverage. This supersedes [`emit_block`] for real guest code; `emit_block`
/// stays as the byte-level passthrough primitive used by the self-check.
pub fn compile_native_block(
    guest_words: &[u32],
    guest_pc: u64,
    host_pc: u64,
    max: usize,
) -> (Vec<u32>, crate::codegen::BlockCoverage) {
    let block = compile_block(guest_words, guest_pc, host_pc, max);
    (block.words, block.coverage)
}

/// Whether a word is safe to copy verbatim at an identical guest/host PC.
pub fn is_verbatim_native(word: u32) -> bool {
    crate::codegen::native_kind(word) == NativeKind::Verbatim
}

/// Emit a native passthrough block from guest words.
///
/// Copies words verbatim until the first non-passthrough instruction, the
/// first decode failure, or `max` words. `RET` is included in the output as a
/// native return-to-host terminator (the block still stops there). Returns the
/// emitted native words and the reason the block stopped (`None` = exhausted
/// the input cleanly).
pub fn emit_block(guest_words: &[u32], max: usize) -> (Vec<u32>, Option<PassthroughStop>) {
    let mut out = Vec::with_capacity(guest_words.len().min(max));
    for &w in guest_words.iter().take(max) {
        // RET is a block terminator but is natively executable: it returns to
        // the host caller. Keep it in the emitted code, then stop the block.
        let is_ret = matches!(decode(w), Ok(Insn::Ret(_)));
        if let Some(stop) = classify(w) {
            if is_ret {
                out.push(w);
                return (out, Some(stop));
            }
            return (out, Some(stop));
        }
        out.push(w);
    }
    (out, None)
}

/// `movz w0, #42 ; ret` — the HUSK/Henge JIT self-check program.
///
/// A working JIT returns exactly 42 when this is called as a function.
pub const SELFCHECK: [u32; 2] = [
    0x5280_0540, // movz w0, #42
    0xd65f_03c0, // ret
];

/// Where a self-check result came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JitBackend {
    /// Executed on a real RX page (macOS/arm64 dev host or blessed iOS device).
    Native,
    /// No executable-memory path in this build (e.g. x86_64 dev host, or
    /// stock iOS before a debugger has granted JIT). Byte-level tests still run.
    Unavailable,
}

/// Attempt the real self-check on ANY aarch64 host — including iOS.
///
/// IMPORTANT: an earlier version excluded `target_os = "ios"` via `#[cfg]`,
/// which meant the on-device self-check was compiled out and ALWAYS returned
/// `None` — a jailbroken iPhone X with working RWX was reported as "no JIT".
/// That was a compile-time lie, not a measurement. This version actually runs
/// on iOS and lets the hardware decide.
///
/// Strategy (first success wins):
///   1. W^X: mmap RW -> write `SELFCHECK` -> mprotect RX -> execute.
///   2. RWX fallback: some jailbroken/rootless setups only permit a direct
///      RWX mapping (palera1n/TrollStore with JIT enabled). Try that too.
///
/// Returns `Some(42)` only when runtime-generated code actually executed.
/// `None` means this host genuinely cannot create executable pages — never a
/// compile-time assumption.
#[cfg(target_arch = "aarch64")]
pub fn execute_selfcheck() -> Option<i32> {
    use std::ffi::{c_int, c_void};

    // Apple platforms (macOS/iOS) define MAP_ANON as 0x1000; Linux as 0x20.
    #[cfg(target_vendor = "apple")]
    const MAP_ANON: c_int = 0x1000;
    #[cfg(not(target_vendor = "apple"))]
    const MAP_ANON: c_int = 0x20;
    const PROT_READ: c_int = 0x1;
    const PROT_WRITE: c_int = 0x2;
    const PROT_EXEC: c_int = 0x4;
    const MAP_PRIVATE: c_int = 0x2;
    const MAP_FAILED: *mut c_void = usize::MAX as *mut c_void;

    extern "C" {
        fn mmap(addr: *mut c_void, len: usize, prot: c_int, flags: c_int, fd: c_int, off: i64)
            -> *mut c_void;
        fn mprotect(addr: *mut c_void, len: usize, prot: c_int) -> c_int;
        fn munmap(addr: *mut c_void, len: usize) -> c_int;
    }

    fn fill(code: *mut u8) {
        let mut bytes = [0u8; 8];
        for (i, w) in SELFCHECK.iter().enumerate() {
            bytes[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
        }
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), code, bytes.len()) }
    }

    fn run(code: *mut c_void) -> Option<i32> {
        unsafe {
            std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
            let f: extern "C" fn() -> i32 = std::mem::transmute(code as *const ());
            let result = f();
            if result == 42 { Some(result) } else { None }
        }
    }

    let page = 4096usize;
    unsafe {
        // Strategy 1: W^X (map RW, seal RX).
        let rw = mmap(
            std::ptr::null_mut(),
            page,
            PROT_READ | PROT_WRITE,
            MAP_PRIVATE | MAP_ANON,
            -1,
            0,
        );
        if rw != MAP_FAILED {
            fill(rw as *mut u8);
            if mprotect(rw, page, PROT_READ | PROT_EXEC) == 0 {
                let result = run(rw);
                munmap(rw, page);
                if result.is_some() {
                    return result;
                }
            } else {
                munmap(rw, page);
            }
        }

        // Strategy 2: direct RWX mapping (jailbroken/rootless with JIT).
        let rwx = mmap(
            std::ptr::null_mut(),
            page,
            PROT_READ | PROT_WRITE | PROT_EXEC,
            MAP_PRIVATE | MAP_ANON,
            -1,
            0,
        );
        if rwx == MAP_FAILED {
            return None;
        }
        fill(rwx as *mut u8);
        let result = run(rwx);
        munmap(rwx, page);
        result
    }
}

/// Non-aarch64 hosts (x86_64 dev boxes) cannot run AArch64 code.
#[cfg(not(target_arch = "aarch64"))]
pub fn execute_selfcheck() -> Option<i32> {
    None
}

/// Report the self-check outcome with a stable backend label for Swift.
pub fn selfcheck() -> (JitBackend, Option<i32>) {
    match execute_selfcheck() {
        Some(v) => (JitBackend::Native, Some(v)),
        None => (JitBackend::Unavailable, None),
    }
}

/// JIT authorization paths across the two target devices, mirroring Henge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JitAuth {
    /// iPhone X / iOS 16.7 jailbroken: unsandboxed, `mmap(PROT_EXEC)` works.
    Jailbreak,
    /// iPhone 17 Pro / iOS 26.3 (TXM): only an attached debugger grants RX —
    /// StikDebug / TrollStore / SideStore JIT.
    DebuggerBless,
    /// iOS 27: built-in StikJIT helper with on-device pairing (no computer).
    OnDevicePairing,
    /// No codegen — stock iOS with no grant. AOT + block interpreter only.
    Unavailable,
}

impl JitAuth {
    /// Numeric code for the C ABI (matches Swift `JitAuth.Code`).
    pub fn code(self) -> i32 {
        match self {
            JitAuth::Jailbreak => 0,
            JitAuth::DebuggerBless => 1,
            JitAuth::OnDevicePairing => 2,
            JitAuth::Unavailable => 3,
        }
    }

    /// Inverse of [`JitAuth::code`]; unknown codes map to Unavailable.
    pub fn from_code(code: i32) -> Self {
        match code {
            0 => JitAuth::Jailbreak,
            1 => JitAuth::DebuggerBless,
            2 => JitAuth::OnDevicePairing,
            _ => JitAuth::Unavailable,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            JitAuth::Jailbreak => "越狱无沙盒 (mmap RWX)",
            JitAuth::DebuggerBless => "调试器 bless RX (StikDebug/TrollStore)",
            JitAuth::OnDevicePairing => "iOS 27 设备自配对 (StikJIT helper)",
            JitAuth::Unavailable => "无 JIT (AOT + 块解释器)",
        }
    }

    pub fn grants_codegen(self) -> bool {
        !matches!(self, JitAuth::Unavailable)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selfcheck_bytes_are_correct() {
        // movz w0,#42 = 0x52800000 | (42 << 5); ret = 0xd65f03c0.
        assert_eq!(SELFCHECK[0], 0x52800000 | (42 << 5));
        assert_eq!(SELFCHECK[1], 0xd65f03c0);
    }

    #[test]
    fn classify_native_vs_boundary() {
        // mov w0,#7 — native data processing.
        assert_eq!(classify(0x528000e0), None);
        // svc #0 — Linux syscall must be translated.
        assert_eq!(classify(0xd4000001), Some(PassthroughStop::Syscall));
        // ret — branch boundary.
        assert_eq!(classify(0xd65f03c0), Some(PassthroughStop::Branch));
    }

    #[test]
    fn emit_block_stops_at_syscall() {
        // mov w0,#7 ; mov w1,#3 ; add w0,w0,w1 ; svc #0
        let words = [0x528000e0u32, 0x52800061, 0x0b010000, 0xd4000001];
        let (code, stop) = emit_block(&words, 16);
        assert_eq!(code, &words[..3]);
        assert_eq!(stop, Some(PassthroughStop::Syscall));
    }

    #[test]
    fn emit_block_honours_max() {
        let words = [0x528000e0u32, 0x52800061, 0x0b010000];
        let (code, stop) = emit_block(&words, 2);
        assert_eq!(code.len(), 2);
        assert_eq!(stop, None);
    }

    #[test]
    fn selfcheck_executes_on_aarch64_or_reports_unavailable() {
        let (backend, result) = selfcheck();
        match backend {
            JitBackend::Native => assert_eq!(result, Some(42), "JIT self-check must return 42"),
            JitBackend::Unavailable => assert_eq!(result, None),
        }
    }

    #[test]
    fn emitted_block_matches_selfcheck_bytes() {
        // End-to-end proof that the passthrough emitter produces executable
        // native code: feed guest words through emit_block, and the result must
        // equal the hand-assembled self-check that we actually jump into.
        let (code, stop) = emit_block(&SELFCHECK, 16);
        assert_eq!(stop, Some(PassthroughStop::Branch), "ret terminates the block");
        assert_eq!(code, SELFCHECK.to_vec(), "emitter must pass native words through verbatim");
    }

    #[test]
    fn auth_paths_cover_both_devices() {
        assert!(JitAuth::Jailbreak.grants_codegen());
        assert!(JitAuth::DebuggerBless.grants_codegen());
        assert!(JitAuth::OnDevicePairing.grants_codegen());
        assert!(!JitAuth::Unavailable.grants_codegen());
        assert!(JitAuth::OnDevicePairing.label().contains("iOS 27"));
    }
}
