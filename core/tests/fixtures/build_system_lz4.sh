#!/bin/sh
# Build system-lz4.erofs: a *real* LZ4-compressed EROFS image.
#
# The plain fixture (system-test.erofs) only exercises uncompressed inodes, so
# it cannot catch bugs in the compressed layouts that every real Android
# system image uses. This one is produced by erofs-utils' mkfs.erofs with
# `-zlz4`, so it contains genuinely compressed pclusters, compacted lcluster
# indexes, and PLAIN (incompressible) lclusters.
#
# Requires: python3 and a mkfs.erofs built with LZ4 support.
#   git clone https://github.com/erofs/erofs-utils && ./autogen.sh \
#     && ./configure --enable-lz4 && make
set -e
cd "$(dirname "$0")"

MKFS="${MKFS_EROFS:-mkfs.erofs}"
if ! command -v "$MKFS" >/dev/null 2>&1; then
    echo "mkfs.erofs not found; set MKFS_EROFS=/path/to/mkfs.erofs" >&2
    exit 1
fi

rm -rf .lz4tree
mkdir -p .lz4tree/bin .lz4tree/lib .lz4tree/etc

cp hello.elf .lz4tree/bin/hello
cp hello_big.elf .lz4tree/bin/hello_big
cp dyn.so .lz4tree/lib/libc.so
printf 'graft\n' > .lz4tree/etc/small.txt

# Deterministic contents. The Rust tests regenerate the exact same bytes, so
# nothing large has to live in git.
python3 - <<'PY'
from pathlib import Path

root = Path(".lz4tree/lib")

# Highly compressible: 64-byte runs, so LZ4 finds long matches and mkfs packs
# many logical clusters into one physical cluster.
big = bytes(((i >> 6) % 251) & 0xFF for i in range(40_000))
(root / "big.bin").write_bytes(big)

# Incompressible: forces mkfs.erofs to emit PLAIN lclusters.
MASK = (1 << 64) - 1
s = 0x243F6A8885A308D3
out = bytearray()
while len(out) < 20_000:
    s ^= (s << 13) & MASK
    s ^= s >> 7
    s ^= (s << 17) & MASK
    out.append((s >> 24) & 0xFF)
(root / "rand.bin").write_bytes(bytes(out))

# Mixed: compressible head + incompressible tail, so a single compressed
# inode ends up holding both compressed and PLAIN logical clusters.
mix = bytearray()
mix += bytes(((i >> 6) % 251) & 0xFF for i in range(32_768))
s = 0x9E3779B97F4A7C15
tail = bytearray()
while len(tail) < 32_768:
    s ^= (s << 13) & MASK
    s ^= s >> 7
    s ^= (s << 17) & MASK
    tail.append((s >> 24) & 0xFF)
mix += tail
(root / "mix.bin").write_bytes(bytes(mix))
PY

"$MKFS" -zlz4 -T0 --all-time --all-root -L graft-lz4 \
    system-lz4.erofs .lz4tree
# A second image with a large physical cluster: different pcluster packing,
# and typically the non-compacted (full) lcluster index layout.
"$MKFS" -zlz4 -C65536 -T0 --all-time --all-root -L graft-lz4c \
    system-lz4-bigpcl.erofs .lz4tree
# A third image that forces the non-compacted ("full") 8-byte lcluster index
# array, so the classic index reader is exercised too.
"$MKFS" -zlz4 -Elegacy-compress -T0 --all-time --all-root -L graft-lz4f \
    system-lz4-full.erofs .lz4tree

rm -rf .lz4tree
ls -l system-lz4.erofs system-lz4-bigpcl.erofs system-lz4-full.erofs
