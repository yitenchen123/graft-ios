//! Runs a real clang -O2 vectorised program (auto-vectorisation enabled).
//! Exercises the FP/SIMD path: LDP/STP q, vector add, SMOV, UADDL/UADDL2
//! widening, REV64/EXT, scalar FP (FMOV imm, FCVT, SCVTF fixed-point, FMUL,
//! FCVTZS).

use graft_core::loader;

#[test]
fn runs_vectorised_clang_program() {
    let elf = include_bytes!("fixtures/simd.elf");
    let mut vm = loader::load(elf).expect("ELF load");
    vm.run(5_000_000).expect("guest run");
    assert_eq!(vm.exited, Some(0));
    assert_eq!(String::from_utf8_lossy(&vm.output), "simd 14949\n");
}
