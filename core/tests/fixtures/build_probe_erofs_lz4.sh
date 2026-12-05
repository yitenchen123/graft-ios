#!/bin/sh
# Rebuild probe_erofs_lz4.elf and hello_big.elf (compressed-image fixtures).
set -e
cd "$(dirname "$0")"
clang --target=aarch64-linux-gnu \
    -O2 -fno-vectorize -fno-slp-vectorize -fno-unroll-loops \
    -ffreestanding -nostdlib -static -fuse-ld=lld -Wl,-e,_start \
    -o probe_erofs_lz4.elf probe_erofs_lz4.c
clang --target=aarch64-linux-gnu -nostdlib -static -fuse-ld=lld -Wl,-e,_start \
    -o hello_big.elf hello_big.s
echo "built probe_erofs_lz4.elf, hello_big.elf"
