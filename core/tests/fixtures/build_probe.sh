#!/bin/sh
# Rebuild probe.elf (the interpreter's compiler-output test fixture).
#
# Requires clang with the AArch64 backend and ld.lld. Vectorisation is
# disabled because the interpreter does not implement FP/SIMD yet; the
# integer ISA exercised here is exactly what real compiled code uses.
set -e
cd "$(dirname "$0")"
clang --target=aarch64-linux-gnu \
    -O2 -fno-vectorize -fno-slp-vectorize -fno-unroll-loops \
    -ffreestanding -nostdlib -static -fuse-ld=lld -Wl,-e,_start \
    -o probe.elf probe.c
echo "built probe.elf"
