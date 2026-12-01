#!/usr/bin/env python3
"""Generate a minimal, valid EROFS image for Graft's bundled guest boot.

Why a placeholder?
    A real Android 17 system image is ~1.1 GiB (or ~132 MiB AOT-stripped),
    which is large for CI but shippable inside a sideloaded IPA (Andarium
    does exactly this). This script emits a
    tiny image that passes the exact same validation path as a real one
    (EROFS superblock at byte 1024, classic magic 0xE05F2447), so the whole
    "image bundled in IPA -> validate -> mount plan -> overlay" chain is
    exercised end to end today. Swap in a real AOSP EROFS at the same path
    to boot the full system; no code changes required.

The output is deterministic (fixed timestamp / zeroed body), so CI and local
builds produce byte-identical files.

Usage:
    make_placeholder.py <output.erofs> [--size BYTES]
"""

import argparse
import struct
import sys

EROFS_MAGIC = 0xE05F2447
EROFS_SUPER_OFFSET = 1024
SUPERBLOCK_BYTES = 128
DEFAULT_SIZE = 16 * 1024  # > 4096 minimum, small enough to bundle freely


def build_image(size: int) -> bytes:
    if size < EROFS_SUPER_OFFSET + SUPERBLOCK_BYTES:
        raise ValueError(
            f"size {size} too small; need at least "
            f"{EROFS_SUPER_OFFSET + SUPERBLOCK_BYTES}"
        )

    image = bytearray(size)  # zero-filled body = deterministic

    # Classic EROFS v1 superblock at byte 1024. core::image::validate() reads
    # the first 12 bytes here: magic at +0 (>=4), rest zero is accepted.
    sb = bytearray(SUPERBLOCK_BYTES)
    struct.pack_into("<I", sb, 0, EROFS_MAGIC)       # s_magic
    struct.pack_into("<I", sb, 4, 0)                 # s_checksum (unused)
    sb[12] = 12                                       # s_blkszbits -> 4096
    struct.pack_into("<I", sb, 16, size // 4096)     # s_blocks (approx)
    image[EROFS_SUPER_OFFSET:EROFS_SUPER_OFFSET + SUPERBLOCK_BYTES] = sb

    return bytes(image)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", help="path to write the .erofs image")
    parser.add_argument(
        "--size", type=int, default=DEFAULT_SIZE, help=f"image size in bytes (default {DEFAULT_SIZE})"
    )
    args = parser.parse_args()

    data = build_image(args.size)
    with open(args.output, "wb") as f:
        f.write(data)

    magic = struct.unpack_from("<I", data, EROFS_SUPER_OFFSET)[0]
    print(f"wrote {args.output}: {len(data)} bytes, magic=0x{magic:08X} (expect 0x{EROFS_MAGIC:08X})")
    return 0 if magic == EROFS_MAGIC else 1


if __name__ == "__main__":
    sys.exit(main())
