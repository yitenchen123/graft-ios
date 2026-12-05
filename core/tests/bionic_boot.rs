//! Boot a *real* Android binary: a statically linked bionic executable built
//! from the NDK's `libc.a`.
//!
//! Every other guest fixture is freestanding and issues raw syscalls. This one
//! runs bionic's own startup path — auxv parsing, TLS self-initialisation,
//! scudo malloc, stdio — so it is the first test that exercises a production
//! Android libc rather than our own test code.

use graft_core::loader;

/// Render the guest register file around a fault so the failing call site can
/// be identified with `llvm-objdump` without re-running under a debugger.
fn dump(vm: &graft_core::interp::Vm) -> String {
    let c = &vm.cpu;
    let mut out = format!("pc={:#x} sp={:#x} lr={:#x}\n", c.pc, c.sp, c.x[30]);
    for i in 0..6 {
        out += &format!("  x{i}={:#x}", c.x[i]);
    }
    out += "\n  stack:";
    for i in 0..8 {
        let at = c.sp + i * 8;
        match vm.mem.read(at, 8) {
            Ok(b) => {
                let mut buf = [0u8; 8];
                buf.copy_from_slice(&b);
                out += &format!(" {:#x}", u64::from_le_bytes(buf));
            }
            Err(_) => out += " ??",
        }
    }
    out
}

#[test]
fn static_bionic_executable_reaches_main_and_exits_cleanly() {
    let elf = include_bytes!("fixtures/hello_bionic.elf");
    let mut vm = loader::load(elf).expect("load static bionic ELF");
    match vm.run(400_000_000) {
        Ok(()) => {}
        Err(e) => panic!(
            "guest stopped: {e:?}\noutput so far: {:?}\n{}",
            String::from_utf8_lossy(&vm.output),
            dump(&vm)
        ),
    }

    assert_eq!(
        String::from_utf8_lossy(&vm.output),
        "hello from bionic argc=1 pagesz=4096\n"
    );
    assert_eq!(vm.exited, Some(0));
}
