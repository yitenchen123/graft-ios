//! End-to-end thread test: a real clang-built AArch64 program calls
//! `clone(CLONE_VM|CLONE_THREAD)`, hands a message to its parent over a pipe,
//! and synchronises with a futex word.
//!
//! `probe_threads.elf` is built by `tests/fixtures/build_probe_threads.sh`.
//! Passing this means Graft runs genuine in-process guest threads in one shared
//! address space — the prerequisite for bionic `pthread_create`, zygote and
//! ART, none of which can work on a single-threaded interpreter.

use graft_core::loader;

#[test]
fn guest_runs_real_threads() {
    let elf = include_bytes!("fixtures/probe_threads.elf");
    let mut vm = loader::load(elf).expect("ELF load");
    vm.run(4_000_000).expect("guest run");

    assert_eq!(String::from_utf8_lossy(&vm.output), "thread ok\n");
    assert_eq!(vm.exited, Some(0));
    // The child thread exited; only the main thread is left.
    assert_eq!(vm.thread_count(), 1);
}
