#!/usr/bin/env python3
"""Generate a real, minimal EROFS image for Graft's bundled guest boot.

The bundled image is a *placeholder*: it is a structurally valid EROFS that the
runtime's own reader (`core/src/image.rs`) walks exactly like a LineageOS 24
`system.erofs` — superblock, inodes, directory blocks and flat data — but its
content is only the directory skeleton Android expects plus a note saying so.
It deliberately contains **no** `/system/bin/init` and **no** `libc.so`, so the
app reports them as missing instead of pretending a guest could boot from it.

Replace it with a real LineageOS 24 image (settings -> system image -> import)
or build one with `build-rootfs.sh`; no code changes are needed.

Layout: 4096-byte blocks, `meta_blkaddr = 0` (inodes live right after the
superblock, `nid * 32` from offset 0), every inode compact (32 bytes) with the
`FLAT_PLAIN` data layout, so no compression and no tail packing is involved.

The output is deterministic, so CI and local builds produce identical files.

Usage:
    make_placeholder.py <output.erofs>
"""

import argparse
import struct
import sys

EROFS_MAGIC = 0xE0F5E1E2
SUPERBLOCK_OFFSET = 1024
SUPERBLOCK_SIZE = 128
BLOCK_SIZE = 4096
INODE_SIZE = 32
FIRST_INODE_OFFSET = SUPERBLOCK_OFFSET + SUPERBLOCK_SIZE  # 1152
FIRST_NID = FIRST_INODE_OFFSET // INODE_SIZE              # 36

S_IFDIR = 0o040000
S_IFREG = 0o100000

PLACEHOLDER_NOTE = (
    "This is Graft's placeholder guest image.\n"
    "It is a valid EROFS with the Android directory skeleton only.\n"
    "Import a real LineageOS 24 (Android 17) system.erofs to boot Android.\n"
)


def align_up(value: int, alignment: int) -> int:
    return (value + alignment - 1) // alignment * alignment


class Node:
    def __init__(self, name: str, is_dir: bool, data: bytes = b"", children=None):
        self.name = name
        self.is_dir = is_dir
        self.data = data
        self.children = children or []
        self.nid = 0
        self.ino = 0
        self.blkaddr = 0
        self.size = 0


def build_tree() -> Node:
    system = Node(
        "system",
        True,
        children=[
            Node("bin", True),
            Node("lib64", True),
            Node("build.prop", False, b"# placeholder: no real Android properties\n"),
        ],
    )
    return Node(
        "",
        True,
        children=[
            system,
            Node("vendor", True),
            Node("apex", True),
            Node("GRAFT-PLACEHOLDER.txt", False, PLACEHOLDER_NOTE.encode()),
        ],
    )


def assign_ids(root: Node) -> list:
    """Depth-first id assignment: nid = FIRST_NID + index, ino = index + 1."""
    order = []

    def walk(node: Node) -> None:
        node.ino = len(order) + 1
        node.nid = FIRST_NID + len(order)
        order.append(node)
        for child in node.children:
            walk(child)

    walk(root)
    return order


def dir_content(node: Node) -> bytes:
    """One directory block: dirents first, then NUL-terminated names."""
    entries = sorted(node.children, key=lambda c: c.name)
    count = len(entries)
    names = b""
    dirents = b""
    name_base = count * 12
    for index, child in enumerate(entries):
        nameoff = name_base + len(names)
        file_type = 2 if child.is_dir else 1
        dirents += struct.pack("<QHBB", child.nid, nameoff, file_type, 0)
        names += child.name.encode() + b"\0"
    content = dirents + names
    if len(content) > BLOCK_SIZE:
        raise ValueError(f"directory {node.name!r} does not fit one block")
    return content.ljust(BLOCK_SIZE, b"\0")


def build_image() -> bytes:
    root = build_tree()
    order = assign_ids(root)

    # Lay out data blocks after the metadata area.
    meta_end = FIRST_INODE_OFFSET + len(order) * INODE_SIZE
    next_block = align_up(meta_end, BLOCK_SIZE) // BLOCK_SIZE

    blocks = []  # (blkaddr, content)
    for node in order:
        if node.is_dir:
            content = dir_content(node)
            node.size = len(content)
        else:
            content = node.data
            node.size = len(content)
        node.blkaddr = next_block
        blocks.append((next_block, content))
        next_block += max(1, align_up(len(content), BLOCK_SIZE) // BLOCK_SIZE)

    total_blocks = next_block
    image = bytearray(total_blocks * BLOCK_SIZE)

    for node in order:
        offset = node.nid * INODE_SIZE
        mode = (S_IFDIR | 0o755) if node.is_dir else (S_IFREG | 0o644)
        nlink = 2 if node.is_dir else 1
        # i_format = 0 -> compact inode, FLAT_PLAIN data layout.
        struct.pack_into(
            "<HHHHIIIIHHI",
            image,
            offset,
            0,          # i_format
            0,          # i_xattr_icount
            mode,
            nlink,
            node.size,  # i_size
            0,          # i_reserved
            node.blkaddr,
            node.ino,
            0,          # i_uid
            0,          # i_gid
            0,          # i_reserved2
        )

    for blkaddr, content in blocks:
        start = blkaddr * BLOCK_SIZE
        image[start:start + len(content)] = content

    sb = bytearray(SUPERBLOCK_SIZE)
    struct.pack_into("<I", sb, 0, EROFS_MAGIC)     # s_magic
    struct.pack_into("<I", sb, 4, 0)               # s_checksum (unused)
    struct.pack_into("<I", sb, 8, 0)               # s_feature_compat
    sb[12] = 12                                    # s_blkszbits -> 4096
    sb[13] = 0                                     # s_sb_extslots
    struct.pack_into("<H", sb, 14, root.nid)       # s_root_nid
    struct.pack_into("<Q", sb, 16, len(order))     # s_inos
    struct.pack_into("<Q", sb, 24, 0)              # s_build_time
    struct.pack_into("<I", sb, 32, 0)              # s_build_time_nsec
    struct.pack_into("<I", sb, 36, total_blocks)   # s_blocks
    struct.pack_into("<I", sb, 40, 0)              # s_meta_blkaddr
    struct.pack_into("<I", sb, 44, 0)              # s_xattr_blkaddr
    sb[64:80] = b"graft-placeholder"[:16].ljust(16, b"\0")
    struct.pack_into("<I", sb, 80, 0)              # s_feature_incompat
    image[SUPERBLOCK_OFFSET:SUPERBLOCK_OFFSET + SUPERBLOCK_SIZE] = sb

    return bytes(image)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", help="path to write the .erofs image")
    args = parser.parse_args()

    data = build_image()
    with open(args.output, "wb") as f:
        f.write(data)

    magic = struct.unpack_from("<I", data, SUPERBLOCK_OFFSET)[0]
    print(f"wrote {args.output}: {len(data)} bytes, magic=0x{magic:08X} (expect 0x{EROFS_MAGIC:08X})")
    return 0 if magic == EROFS_MAGIC else 1


if __name__ == "__main__":
    sys.exit(main())
