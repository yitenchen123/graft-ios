#!/usr/bin/env bash
# Build a minimal Android system.erofs image for Graft's guest boot.
#
# This is the M5 image pipeline. A full AOSP rootfs is a multi-year effort;
# this script produces a *valid, minimal* EROFS image from a directory tree so
# the guest boot path (magic validation -> read-only mount -> overlay) can be
# developed and tested end-to-end today. Swap in a real AOSP `out/target/
# product/generic_arm64/system/` tree to build a production image.
#
# Requires: mkfs.erofs (from erofs-utils). On Ubuntu: apt install erofs-utils.
# Usage: build-rootfs.sh <source-dir> <output.erofs>
set -euo pipefail

SRC="${1:?usage: build-rootfs.sh <source-dir> <output.erofs>}"
OUT="${2:?usage: build-rootfs.sh <source-dir> <output.erofs>}"

if ! command -v mkfs.erofs >/dev/null; then
  echo "error: mkfs.erofs not found (apt install erofs-utils / brew install erofs-utils)" >&2
  exit 1
fi
if [[ ! -d "$SRC" ]]; then
  echo "error: source directory not found: $SRC" >&2
  exit 1
fi

# EROFS with zlib-compressed, fixed-endian layout for deterministic images.
mkfs.erofs -zlz4hc -E noinline_data -T 0 --all-root "$OUT" "$SRC"

MAGIC=$(od -An -tx4 -N4 "$OUT" | tr -d ' \n')
SIZE=$(wc -c < "$OUT" | tr -d ' ')
echo "built $OUT"
echo "  magic=0x$MAGIC (expect e0f5e1e2)"
echo "  size=$SIZE bytes"
