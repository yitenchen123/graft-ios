//! End-to-end boot from a *real* z_erofs LZ4-compressed image.
//!
//! Two things have to work before a real LineageOS `system.erofs` can be
//! booted:
//!
//! 1. the guest must be able to `open`/`read` compressed inodes through the
//!    normal syscall + VFS path (`probe_erofs_lz4.elf`); and
//! 2. the runtime must be able to *load and execute* an ELF that itself lives
//!    inside a compressed inode (`hello_big`, which self-verifies its 32 KiB
//!    blob before printing `hello`).
//!
//! All three fixtures are produced by erofs-utils' `mkfs.erofs -zlz4` with
//! different pcluster/index settings (see `fixtures/build_system_lz4.sh`).

use std::sync::Arc;

use graft_core::image::{Erofs, LAYOUT_COMPRESSED_COMPACT, LAYOUT_COMPRESSED_FULL};
use graft_core::loader;
use graft_core::vfs::ErofsSource;

const IMAGES: [&str; 3] = [
    "tests/fixtures/system-lz4.erofs",
    "tests/fixtures/system-lz4-bigpcl.erofs",
    "tests/fixtures/system-lz4-full.erofs",
];

fn load_image(name: &str) -> Arc<[u8]> {
    let bytes = std::fs::read(name).expect("compressed erofs fixture");
    Arc::from(bytes)
}

/// The guest reads three compressed files (compressible, incompressible and
/// mixed) plus a cross-pcluster `pread64`, all through real syscalls.
#[test]
fn guest_reads_compressed_inodes_through_syscalls() {
    let elf = include_bytes!("fixtures/probe_erofs_lz4.elf");

    for name in IMAGES {
        let mut vm = loader::load(elf).expect("ELF load");
        vm.fs.mount("/", std::sync::Arc::new(ErofsSource::new(load_image(name))), true);
        vm.run(60_000_000).expect("guest run");

        assert_eq!(
            String::from_utf8_lossy(&vm.output),
            "lz4 ok\n",
            "guest failed against {name}"
        );
        assert_eq!(vm.exited, Some(0), "guest exit status against {name}");
    }
}

/// Boot straight out of the image: `hello_big` is stored as a compressed
/// inode, so this fails unless the loader can decompress an ELF's own text.
#[test]
fn guest_elf_is_loaded_and_run_from_a_compressed_inode() {
    for name in IMAGES {
        let image = load_image(name);
        let mut vm =
            loader::boot_from_erofs(Arc::clone(&image), "/bin/hello_big").expect("boot from erofs");
        vm.run(60_000_000).expect("guest run");

        assert_eq!(
            String::from_utf8_lossy(&vm.output),
            "hello\n",
            "guest blob self-check failed against {name}"
        );
        assert_eq!(vm.exited, Some(0), "guest exit status against {name}");
    }
}

/// Guard: the fixtures really do store the booted ELF compressed, otherwise
/// the tests above would pass without ever touching the z_erofs reader.
#[test]
fn booted_elf_really_is_a_compressed_inode() {
    for name in IMAGES {
        let image = load_image(name);
        let fs = Erofs::open(&image).expect("open image");
        let inode = fs.lookup("/bin/hello_big").expect("lookup hello_big");
        assert!(
            inode.layout == LAYOUT_COMPRESSED_FULL || inode.layout == LAYOUT_COMPRESSED_COMPACT,
            "{name}: expected a compressed layout, found layout {}",
            inode.layout
        );
        assert_eq!(inode.size, 34088, "{name}: unexpected hello_big size");
    }
}
