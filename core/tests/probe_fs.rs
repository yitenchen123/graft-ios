//! End-to-end VFS test: a real clang-built AArch64 program opens, stats, reads
//! and lists files that live inside a mounted EROFS image.
//!
//! `probe_fs.elf` is built by `tests/fixtures/build_probe_fs.sh`. It issues raw
//! Linux syscalls (`openat`, `fstat`, `read`, `pread64`, `getdents64`, `close`)
//! against `/system/bin/hello` and `/system`, which only exist in the mounted
//! `system-test.erofs` fixture. Passing this means the guest sees a filesystem,
//! not a hard-coded fd table.

use graft_core::loader;
use graft_core::vfs::ErofsSource;

#[test]
fn guest_reads_a_mounted_erofs_image() {
    let elf = include_bytes!("fixtures/probe_fs.elf");
    let image = std::fs::read("tests/fixtures/system-test.erofs").expect("erofs fixture");

    let mut vm = loader::load(elf).expect("ELF load");
    vm.fs.mount("/", std::sync::Arc::new(ErofsSource::from_vec(image)), true);
    vm.run(4_000_000).expect("guest run");

    assert_eq!(String::from_utf8_lossy(&vm.output), "fs ok\n");
    assert_eq!(vm.exited, Some(0));
}
