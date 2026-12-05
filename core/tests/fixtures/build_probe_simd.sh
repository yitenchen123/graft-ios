#!/bin/sh
# Rebuild simd.elf (vectorised FP/SIMD interpreter fixture).
# Auto-vectorisation is intentionally ON: this is real clang -O2 output.
set -e
cd "$(dirname "$0")"
clang --target=aarch64-linux-gnu -O2 \
    -ffreestanding -nostdlib -static -fuse-ld=lld -Wl,-e,_start \
    -o simd.elf probe_simd.c
echo "built simd.elf"
