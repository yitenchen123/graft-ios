#!/bin/sh
# Rebuild probe_threads.elf (the clone/pipe/futex guest fixture).
set -e
cd "$(dirname "$0")"
clang --target=aarch64-linux-gnu \
    -O2 -fno-vectorize -fno-slp-vectorize -fno-unroll-loops \
    -ffreestanding -nostdlib -static -fuse-ld=lld -Wl,-e,_start \
    -o probe_threads.elf probe_threads.c
echo "built probe_threads.elf"
