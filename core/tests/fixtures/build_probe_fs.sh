#!/bin/sh
# Rebuild probe_fs.elf (the VFS end-to-end guest fixture).
#
# Requires clang with the AArch64 backend and ld.lld. Freestanding and
# nostdlib: the program issues raw Linux syscalls so it validates Graft's
# syscall/VFS layer rather than a libc port.
set -e
cd "$(dirname "$0")"
clang --target=aarch64-linux-gnu \
    -O2 -fno-vectorize -fno-slp-vectorize -fno-unroll-loops \
    -ffreestanding -nostdlib -static -fuse-ld=lld -Wl,-e,_start \
    -o probe_fs.elf probe_fs.c
echo "built probe_fs.elf"
