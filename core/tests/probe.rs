//! Runs real, clang-generated AArch64 guest programs through the interpreter.
//!
//! `probe.elf` is built by `tests/fixtures/build_probe.sh`: a freestanding,
//! statically linked program written directly against Linux syscalls. It
//! exercises the integer ISA a compiler actually emits — STP/LDP prologues,
//! loops with conditional branches, multiplication/division, bitfields,
//! logical immediates, conditional selects and nested calls.
//!
//! Passing this test means the interpreter runs compiler output, not just
//! hand-written assembly.

use graft_core::loader;

#[test]
fn runs_a_clang_built_guest_program() {
    let elf = include_bytes!("fixtures/probe.elf");
    let mut vm = loader::load(elf).expect("ELF load");
    vm.run(2_000_000).expect("guest run");
    assert_eq!(vm.exited, Some(0));
    assert_eq!(String::from_utf8_lossy(&vm.output), "probe 1301\n");
}
