#!/usr/bin/env bash
# Produce an enterprise-signed Android 17 IPA from the upstream Andarium 1.2
# prebuilt, WITHOUT the two EVA entitlements (enterprise certs cannot sign them).
#
# Why this works:
#   extended-virtual-addressing / increased-memory-limit only raise the guest
#   RAM ceiling to ~9152 MiB. They are NOT a boot gate — Andarium boots Android
#   on a free Apple ID without them, just with less RAM. Removing them from the
#   signature keeps the system bootable in low-memory mode.
#
# Usage (on macOS, needs Xcode CLT):
#   ./tools/resign-android17.sh <cert.p12> <p12-password> <profile.mobileprovision> [out.ipa]
#
# The script downloads the upstream IPA itself if not already present.

set -euo pipefail

P12="${1:?usage: resign-android17.sh <p12> <password> <provision> [out.ipa]}"
PASSWORD="${2:?p12 password required}"
PROVISION="${3:?mobileprovision path required}"
OUT="${4:-Graft-Android17-enterprise.ipa}"

IPA_URL="https://github.com/imxieyi/Kernarium/releases/download/andarium-1.2/Andarium-1.2-19.ipa"
SRC_IPA="${ANDARIUM_IPA:-/tmp/Andarium-1.2-19.ipa}"

for f in "$P12" "$PROVISION"; do
  [ -f "$f" ] || { echo "missing file: $f" >&2; exit 1; }
done

if [ ! -f "$SRC_IPA" ]; then
  echo "==> downloading upstream Andarium 1.2 IPA (~1.27 GB)"
  curl -L --retry 3 -o "$SRC_IPA" "$IPA_URL"
fi
echo "==> source IPA: $(du -h "$SRC_IPA" | cut -f1) $SRC_IPA"

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

echo "==> unpacking"
( cd "$WORK" && unzip -q "$SRC_IPA" -d payload )
APP=$(find "$WORK/payload/Payload" -maxdepth 1 -name '*.app' -type d | head -1)
[ -n "$APP" ] || { echo "no .app in IPA" >&2; exit 1; }
echo "==> app: $(basename "$APP")"

echo "==> temporary keychain"
KC="$WORK/sign.keychain-db"
security create-keychain -p graft-local "$KC"
security set-keychain-settings -t 1800 -u "$KC"
security unlock-keychain -p graft-local "$KC"
security import "$P12" -k "$KC" -P "$PASSWORD" -T /usr/bin/codesign
security set-key-partition-list -S apple-tool:,apple: -s -k graft-local "$KC" >/dev/null 2>&1 || true

echo "==> provisioning profile"
PDIR="$HOME/Library/MobileDevice/Provisioning Profiles"
mkdir -p "$PDIR"
UUID=$(security cms -D -i "$PROVISION" | plutil -extract UUID raw -o - -)
cp "$PROVISION" "$PDIR/$UUID.mobileprovision"
echo "    profile UUID=$UUID"

# Build a sanitized entitlements plist: take the profile's own entitlements and
# explicitly STRIP the two EVA keys so the signature is valid for an enterprise
# cert. Everything else the profile allows is preserved.
ENT="$WORK/entitlements.plist"
security cms -D -i "$PROVISION" | plutil -extract Entitlements xml1 -o "$ENT" - 2>/dev/null \
  || echo '<?xml version="1.0" encoding="UTF-8"?><plist version="1.0"><dict></dict></plist>' > "$ENT"
plutil -remove 'com.apple.developer.kernel.extended-virtual-addressing' "$ENT" 2>/dev/null || true
plutil -remove 'com.apple.developer.kernel.increased-memory-limit' "$ENT" 2>/dev/null || true
echo "==> entitlements after stripping EVA:"
plutil -p "$ENT" | sed 's/^/    /'

IDENTITY=$(security find-identity -v -p codesigning "$KC" \
  | awk -F'"' '/iPhone Distribution/{print $2; exit}')
[ -n "$IDENTITY" ] || { echo "no iPhone Distribution identity in p12" >&2; exit 1; }
echo "==> identity: $IDENTITY"

# Replace embedded profile and strip all existing signatures (inner first).
echo "==> re-signing all nested frameworks/dylibs, then the app"
cp "$PROVISION" "$APP/embedded.mobileprovision"
find "$APP" -depth -type d \( -name '*.framework' -o -name '*.appex' \) -print0 \
  | while IFS= read -r -d '' bundle; do
      [ -d "$bundle/_CodeSignature" ] && rm -rf "$bundle/_CodeSignature"
      codesign --force --timestamp=none --sign "$IDENTITY" \
        --entitlements "$ENT" "$bundle" 2>/dev/null || true
    done
find "$APP" -depth -type f -name '*.dylib' -print0 \
  | while IFS= read -r -d '' dylib; do
      codesign --force --timestamp=none --sign "$IDENTITY" "$dylib" 2>/dev/null || true
    done
rm -rf "$APP/_CodeSignature"
codesign --force --timestamp=none --sign "$IDENTITY" --entitlements "$ENT" "$APP"

echo "==> verifying (deep)"
codesign --verify --deep --strict "$APP" || echo "WARNING: verify reported issues"

echo "==> repacking"
rm -f "$OUT"
( cd "$WORK/payload" && zip -qry "$OUT" Payload )
[ -f "$WORK/payload/$OUT" ] && mv "$WORK/payload/$OUT" "$OUT"

echo "==> DONE: $OUT  ($(du -h "$OUT" | cut -f1))"
echo "Boot note: no EVA -> low-memory Android mode. If boot is tight, lower the"
echo "guest RAM in the app's VM settings. Install via Apple Devices / AltStore / 爱思助手."
