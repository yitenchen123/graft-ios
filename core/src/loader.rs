//! ELF → guest VM loader.
//!
//! Maps a real AArch64 ELF's `PT_LOAD` segments into the interpreter's guest
//! memory and sets the entry point. This is the first concrete step of the
//! execution chain: without it the ELF parser in `elf.rs` only produced a
//! plan that nothing consumed.

use crate::elf::ElfImage;
use crate::interp::{InterpError, Vm};

/// Load an AArch64 ELF image into a fresh VM ready to execute.
pub fn load(bytes: &[u8]) -> Result<Vm, InterpError> {
    let image = ElfImage::parse(bytes)?;
    let mut vm = Vm::new();
    for seg in &image.loads {
        let start = seg.offset as usize;
        let end = start.checked_add(seg.filesz as usize)
            .ok_or(InterpError::Unsupported("segment offset overflow"))?;
        if end > bytes.len() {
            return Err(InterpError::Unmapped(seg.vaddr + seg.filesz));
        }
        // Zero-fill the bss tail (memsz > filesz) to mirror ELF semantics.
        let mut data = bytes[start..end].to_vec();
        if seg.memsz > seg.filesz {
            data.resize(seg.memsz as usize, 0);
        }
        vm.mem.map(seg.vaddr, data)?;
    }
    vm.cpu.pc = image.header.entry;
    // Place a small stack at a conventional guest address.
    vm.cpu.sp = 0x0000_7fff_fff0_0000;
    Ok(vm)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_hello_fixture() {
        let elf = include_bytes!("../tests/fixtures/hello.elf");
        let mut vm = load(elf).unwrap();
        assert_eq!(vm.cpu.pc, 0x400078);
        vm.run(100).unwrap();
        assert_eq!(vm.output, b"hello\n");
        assert_eq!(vm.exited, Some(0));
    }

    #[test]
    fn runs_m2_syscall_chain() {
        // Real ARM64 firmware: brk(0) -> openat("/hello") -> read -> write -> exit.
        let elf = include_bytes!("../tests/fixtures/syscalls.elf");
        let mut vm = load(elf).unwrap();
        vm.fs.add_file("/hello", b"M2-OK\n".to_vec());
        vm.run(200).unwrap();
        assert_eq!(vm.output, b"M2-OK\n");
        assert_eq!(vm.exited, Some(0));
        // The chain exercised brk(0) query, openat, read, write and exit;
        // reaching a correct output proves all of them resolved.
    }
}
