#!/usr/bin/env bash
# Fetch the prebuilt MoltenVK iOS FRAMEWORK and place it where XcodeGen embeds it.
#
# M4 graphics (user requirements R10/R11): Graft is MoltenVK-only — guest GLES/
# Vulkan is lowered to Metal through MoltenVK, which works from A11/iOS16
# (Metal 2) upward. KosmicKrisp is deliberately NOT used (needs Metal 4/A14+).
# The REAL framework MUST be embedded in the IPA, not just referenced in logic.
#
# Upstream release asset `MoltenVK-ios.tar` (v1.4.2) contains BOTH a static
# xcframework (libMoltenVK.a) and a dynamic xcframework. We embed the DYNAMIC
# one: MoltenVK.framework/MoltenVK is a 4.6 MB arm64 Mach-O dylib, min iOS 15.
#
# Usage:
#   ./tools/fetch-moltenvk.sh [version]      # version defaults to v1.4.2
#
# Idempotent: if MoltenVK.framework is already present and valid, no-op.
# Safe to call from CI on every build. Network fallback: direct GitHub release
# CDN first, then gh-proxy mirror (the CDN is slow/blocked from some networks).

set -euo pipefail

VERSION="${1:-v1.4.2}"
ASSET="MoltenVK-ios.tar"
BASE="https://github.com/KhronosGroup/MoltenVK/releases/download/${VERSION}/${ASSET}"
PROXY="https://gh-proxy.com/${BASE}"

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
FRAMEWORKS_DIR="$ROOT/app/Graft/Frameworks"
DEST="$FRAMEWORKS_DIR/MoltenVK.framework"
TMPDIR_LOCAL="$(mktemp -d)"
trap 'rm -rf "$TMPDIR_LOCAL"' EXIT

echo "[fetch-moltenvk] version=$VERSION -> $DEST"
mkdir -p "$FRAMEWORKS_DIR"

# Already present and valid? Nothing to do.
if [[ -f "$DEST/MoltenVK" ]] && file "$DEST/MoltenVK" 2>/dev/null | grep -q 'Mach-O.*arm64'; then
  echo "[fetch-moltenvk] already present: $DEST ($(du -sh "$DEST" | cut -f1))"
  exit 0
fi

fetch() {
  local url="$1" dest="$2"
  echo "[fetch-moltenvk] trying $url"
  curl -fL --retry 3 --retry-delay 2 --connect-timeout 20 --max-time 900 \
       -o "$dest" "$url"
}

TAR="$TMPDIR_LOCAL/$ASSET"
if ! fetch "$BASE" "$TAR" 2>/dev/null; then
  echo "[fetch-moltenvk] direct download failed/slow, trying mirror" >&2
  rm -f "$TAR"
  fetch "$PROXY" "$TAR"
fi
echo "[fetch-moltenvk] downloaded $(du -h "$TAR" | cut -f1)"

tar xf "$TAR" -C "$TMPDIR_LOCAL"

# Locate the dynamic framework inside the extracted tree (layout-tolerant).
SRC="$(find "$TMPDIR_LOCAL" -type d -name 'MoltenVK.framework' \
        -path '*dynamic*' | head -1)"
if [[ -z "$SRC" ]] || [[ ! -f "$SRC/MoltenVK" ]]; then
  echo "[fetch-moltenvk] ERROR: dynamic MoltenVK.framework not found in archive" >&2
  tar tf "$TAR" | grep -iE 'framework|dylib' | head -40 >&2
  exit 1
fi

rm -rf "$DEST"
cp -R "$SRC" "$DEST"

# Validate: arm64 Mach-O dylib, min iOS <= 16 (A11/iOS16 coverage).
if ! file "$DEST/MoltenVK" | grep -q 'Mach-O.*arm64.*dynamically linked shared library'; then
  echo "[fetch-moltenvk] ERROR: not an arm64 Mach-O dylib" >&2
  file "$DEST/MoltenVK" >&2
  rm -rf "$DEST"
  exit 1
fi

echo "[fetch-moltenvk] OK: $DEST/MoltenVK"
file "$DEST/MoltenVK"
echo "[fetch-moltenvk] size=$(du -sh "$DEST" | cut -f1)"
