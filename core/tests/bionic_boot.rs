//! Boot a real Android bionic `libc` — not a toy libc.
//!
//! `hello_bionic.elf` is built by `tests/fixtures/build_hello_bionic.sh` with
//! the Android NDK, statically linked against bionic. Running it exercises the
//! actual `__libc_init` path: TLS allocation from PT_TLS, aux-vector parsing,
//! arc4random seeding from AT_RANDOM, bionic's SIMD memcpy/memset, and printf.

use graft_core::loader;

fn dump(vm: &graft_core::interp::Vm) -> String {
    let c = &vm.cpu;
    format!(
        "pc={:#x} sp={:#x} lr={:#x} x0={:#x} x1={:#x} x2={:#x} exited={:?} steps={} out={:?}",
        c.pc,
        c.sp,
        c.x[30],
        c.x[0],
        c.x[1],
        c.x[2],
        vm.exited,
        vm.steps,
        String::from_utf8_lossy(&vm.output),
    )
}

#[test]
fn boots_real_bionic_and_prints() {
    let elf = include_bytes!("fixtures/hello_bionic.elf");
    let mut vm = loader::load(elf).expect("ELF load");
    if let Err(e) = vm.run(400_000_000) {
        panic!("guest stopped: {:?}\n{}", e, dump(&vm));
    }
    assert_eq!(vm.exited, Some(0), "{}", dump(&vm));
    let out = String::from_utf8_lossy(&vm.output);
    assert!(
        out.contains("hello from bionic argc=1 pagesz=4096"),
        "unexpected output {:?}\n{}",
        out,
        dump(&vm)
    );
}
