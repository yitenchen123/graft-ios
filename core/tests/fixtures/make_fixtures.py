#!/usr/bin/env python3
"""Build the AArch64 ELF test fixtures used by M1/M2 tests.

Reproducible alternative to keeping opaque binaries in git. Requires the
aarch64 binutils (`aarch64-linux-gnu-as` / `-ld`) for hello.elf.
"""
import struct
import subprocess
from pathlib import Path

HERE = Path(__file__).parent


def build_asm(name):
    """Assemble+link one .s fixture into a static ELF."""
    src = HERE / f"{name}.s"
    obj = HERE / f"{name}.o"
    subprocess.run(["aarch64-linux-gnu-as", "-o", str(obj), str(src)], check=True)
    subprocess.run(["aarch64-linux-gnu-ld", "-o", str(HERE / f"{name}.elf"), str(obj)], check=True)
    obj.unlink(missing_ok=True)


def build_dyn():
    """Hand-assembled ET_DYN with PT_DYNAMIC -> DT_NEEDED 'libc.so'.

    Layout:
      ELF header (64B) + 2 phdrs (56B each)
      PT_LOAD covers whole file, RX
      PT_DYNAMIC at offset 0x100 with 2 entries: DT_NEEDED(off=1), DT_NULL
      .dynstr at 0x140: b'\\0libc.so\\0'
    """
    ehsize, phentsize, phnum = 64, 56, 2
    dyn_entries = 4  # NEEDED, STRTAB, STRSZ, NULL
    dyn_off, dynsz = 0x100, dyn_entries * 16
    str_off = 0x180
    dynstr = b"\x00libc.so\x00"
    total = str_off + len(dynstr)

    # Program headers
    def phdr(p_type, offset, vaddr, filesz, memsz, flags, align):
        return struct.pack("<IIQQQQQQ", p_type, flags, offset, vaddr, vaddr,
                           filesz, memsz, align)

    ph = b""
    ph += phdr(1, 0, 0, total, total, 5, 0x10000)              # PT_LOAD RX
    ph += phdr(2, dyn_off, dyn_off, dynsz, dynsz, 6, 8)         # PT_DYNAMIC RW

    # e_ident + header: ET_DYN(3), EM_AARCH64(183), no entry
    ident = b"\x7fELF" + bytes([2, 1, 1, 0]) + b"\x00" * 8
    eh = ident + struct.pack(
        "<HHIQQQIHHHHHH",
        3, 183, 1,             # e_type, e_machine, e_version
        0,                      # e_entry
        ehsize,                 # e_phoff
        0,                      # e_shoff
        0,                      # e_flags
        ehsize, phentsize, phnum,
        0, 0, 0,                # shnum/shentsize/shstrndx (no sections)
    )

    buf = bytearray(total)
    buf[:len(eh)] = eh
    buf[ehsize:ehsize + len(ph)] = ph
    # DT_NEEDED(1, off=1), DT_STRTAB(5, vaddr), DT_STRSZ(10, 9), DT_NULL(0)
    buf[dyn_off + 0 * 16:dyn_off + 1 * 16] = struct.pack("<QQ", 1, 1)
    buf[dyn_off + 1 * 16:dyn_off + 2 * 16] = struct.pack("<QQ", 5, str_off)
    buf[dyn_off + 2 * 16:dyn_off + 3 * 16] = struct.pack("<QQ", 10, len(dynstr))
    buf[dyn_off + 3 * 16:dyn_off + 4 * 16] = struct.pack("<QQ", 0, 0)
    buf[str_off:str_off + len(dynstr)] = dynstr

    (HERE / "dyn.so").write_bytes(buf)


if __name__ == "__main__":
    build_asm("hello")
    build_asm("syscalls")
    build_dyn()
    print("fixtures rebuilt:", ", ".join(p.name for p in HERE.glob("*.elf")) + ", dyn.so")
