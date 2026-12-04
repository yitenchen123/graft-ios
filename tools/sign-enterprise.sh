#!/usr/bin/env bash
# Re-sign the unsigned Graft IPA (built by .github/workflows/build-graft-ios.yml)
# with an enterprise / ad-hoc distribution certificate so it can be installed.
#
# CI deliberately does NOT sign — signing happens here, on your machine, right
# before installation.
#
# Usage:
#   ./tools/sign-enterprise.sh \
#       <unsigned.ipa> <cert.p12> <p12-password> <profile.mobileprovision> [output.ipa]
#
# Example:
#   ./tools/sign-enterprise.sh \
#       Graft-ios26.2-unsigned.ipa ~/certs/enterprise.p12 'mypass' \
#       ~/certs/graft.mobileprovision Graft-ios26.2-signed.ipa
#
# Requirements (macOS): security, codesign, plutil — all in Xcode CLT.

set -euo pipefail

IPA="${1:?usage: sign-enterprise.sh <unsigned.ipa> <p12> <password> <profile.mobileprovision> [output.ipa]}"
P12="${2:?p12 path required}"
PASSWORD="${3:?p12 password required}"
PROVISION="${4:?mobileprovision path required}"
OUT="${5:-${IPA%.ipa}-signed.ipa}"

for f in "$IPA" "$P12" "$PROVISION"; do
  [ -f "$f" ] || { echo "missing file: $f" >&2; exit 1; }
done

# Absolute output path: zip runs with a different cwd below.
OUT="$(cd "$(dirname "$OUT")" && pwd)/$(basename "$OUT")"

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

echo "==> unpacking IPA"
cp "$IPA" "$WORK/in.ipa"
( cd "$WORK" && unzip -q in.ipa -d payload )

APP=$(find "$WORK/payload/Payload" -maxdepth 1 -name '*.app' -type d | head -1)
[ -n "$APP" ] || { echo "no .app found in IPA" >&2; exit 1; }
echo "    app: $(basename "$APP")"

echo "==> importing certificate into a temporary keychain"
KC="$WORK/signing.keychain-db"
security create-keychain -p graft-local "$KC"
security set-keychain-settings -t 900 -u "$KC"
security unlock-keychain -p graft-local "$KC"
security import "$P12" -k "$KC" -P "$PASSWORD" -T /usr/bin/codesign
security set-key-partition-list -S apple-tool:,apple: -s -k graft-local "$KC" >/dev/null 2>&1 || true

echo "==> installing provisioning profile"
PDIR="$HOME/Library/MobileDevice/Provisioning Profiles"
mkdir -p "$PDIR"
UUID=$(security cms -D -i "$PROVISION" | plutil -extract UUID raw -o - -)
TEAM=$(security cms -D -i "$PROVISION" | plutil -extract TeamIdentifier.0 raw -o - - 2>/dev/null || true)
cp "$PROVISION" "$PDIR/$UUID.mobileprovision"
echo "    profile UUID=$UUID team=${TEAM:-unknown}"

IDENTITY=$(security find-identity -v -p codesigning "$KC" \
  | awk -F'"' '/iPhone Distribution/{print $2; exit}')
[ -n "$IDENTITY" ] || { echo "no iPhone Distribution identity in p12" >&2; exit 1; }
echo "    identity: $IDENTITY"

echo "==> stripping the build-time signature"
rm -rf "$APP/_CodeSignature"

# Every embedded framework / dylib must be re-signed with OUR identity, in
# inside-out order: first each Mach-O binary, then each .framework bundle, and
# only then the app itself. codesign --deep is unreliable for nested bundles,
# so nothing here relies on it.
echo "==> re-signing embedded frameworks / dylibs (inside-out)"
FWROOT="$APP/Frameworks"
if [ -d "$FWROOT" ]; then
  # 1) Mach-O binaries inside .framework bundles.
  while IFS= read -r -d '' bin; do
    echo "    binary  $(basename "$bin")"
    codesign --force --timestamp=none --sign "$IDENTITY" "$bin"
  done < <(find "$FWROOT" -type d -name '*.framework' -prune -o \
             -type f -perm +111 -print0 2>/dev/null | while IFS= read -r -d '' f; do
               [ -f "$f" ] && printf '%s\0' "$f"
             done)

  # 2) The .framework bundles themselves (Info.plist + resources + seal).
  while IFS= read -r -d '' fw; do
    echo "    bundle  $(basename "$fw")"
    codesign --force --timestamp=none --sign "$IDENTITY" "$fw"
  done < <(find "$FWROOT" -type d -name '*.framework' -print0)

  # 3) Loose dylibs (e.g. libMoltenVK.dylib).
  while IFS= read -r -d '' dl; do
    echo "    dylib   $(basename "$dl")"
    codesign --force --timestamp=none --sign "$IDENTITY" "$dl"
  done < <(find "$FWROOT" -maxdepth 1 -type f -name '*.dylib' -print0)
fi

echo "==> embedding provisioning profile"
cp "$PROVISION" "$APP/embedded.mobileprovision"

# Entitlements: start from what the profile actually grants, then strip the
# two EVA keys. Graft boots without them (the runtime probes the real memory
# ceiling via TASK_VM_INFO), and stripping them keeps the signature valid on
# certificates that do not carry EVA.
ENT="$WORK/entitlements.plist"
security cms -D -i "$PROVISION" | plutil -extract Entitlements xml1 -o "$ENT" - 2>/dev/null || cat > "$ENT" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>get-task-allow</key><false/>
</dict></plist>
PLIST
for key in com.apple.developer.kernel.extended-virtual-addressing \
           com.apple.developer.kernel.increased-memory-limit; do
  plutil -remove "$key" "$ENT" 2>/dev/null || true
done
echo "    entitlements:"
plutil -p "$ENT" | sed 's/^/      /'

BUNDLE=$(/usr/libexec/PlistBuddy -c 'Print :CFBundleIdentifier' "$APP/Info.plist")
echo "==> signing main app (bundle id: $BUNDLE)"
codesign --force --timestamp=none --sign "$IDENTITY" \
  --identifier "$BUNDLE" \
  --entitlements "$ENT" \
  "$APP"

echo "==> verifying"
codesign --verify --deep --strict --verbose=2 "$APP"

echo "==> repacking IPA"
rm -f "$OUT"
( cd "$WORK/payload" && zip -qry "$OUT" Payload )
ls -lh "$OUT"

echo "==> DONE: $OUT"
echo "Install with:  ios-deploy --bundle '$OUT' --justlaunch -w"
echo "  or drag it into Apple Devices / 爱思助手 / Sideloadly."
