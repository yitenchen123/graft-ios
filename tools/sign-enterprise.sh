#!/usr/bin/env bash
# Re-sign an unsigned Graft IPA with an enterprise distribution certificate.
#
# No EVA / extended-virtual-addressing entitlement is requested — only
# get-task-allow — so this works with a standard Enterprise Distribution cert.
#
# Usage:
#   ./tools/sign-enterprise.sh \
#       <unsigned.ipa> <cert.p12> <p12-password> <profile.mobileprovision> [output.ipa]
#
# Example:
#   ./tools/sign-enterprise.sh \
#       Graft.ipa ~/certs/enterprise.p12 'mypass' ~/certs/graft.mobileprovision \
#       Graft-enterprise.ipa
#
# Requirements (macOS): security, codesign, xcrun, plutil — all in Xcode CLT.

set -euo pipefail

IPA="${1:?usage: sign-enterprise.sh <ipa> <p12> <password> <provision> [output]}"
P12="${2:?p12 path required}"
PASSWORD="${3:?p12 password required}"
PROVISION="${4:?mobileprovision path required}"
OUT="${5:-${IPA%.ipa}-enterprise.ipa}"

for f in "$IPA" "$P12" "$PROVISION"; do
  [ -f "$f" ] || { echo "missing file: $f" >&2; exit 1; }
done

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

echo "==> unpacking IPA"
cp "$IPA" "$WORK/in.ipa"
( cd "$WORK" && unzip -q in.ipa -d payload )

APP=$(find "$WORK/payload/Payload" -maxdepth 1 -name '*.app' -type d | head -1)
[ -n "$APP" ] || { echo "no .app found in IPA" >&2; exit 1; }
echo "==> app: $(basename "$APP")"

echo "==> importing certificate into temporary keychain"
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

# 提前取出签名身份：嵌套 framework 重签与主 app 签名都要用。
IDENTITY=$(security find-identity -v -p codesigning "$KC" \
  | awk -F'"' '/iPhone Distribution/{print $2; exit}')
[ -n "$IDENTITY" ] || { echo "no iPhone Distribution identity in p12" >&2; exit 1; }
echo "    identity: $IDENTITY"

echo "==> stripping any existing signature"
rm -rf "$APP/_CodeSignature"

# E1 图形栈：MesaEGL/MesaGallium 经 patch 后无签名，framework 又来自 Andarium
# （旧的 team ID）。codesign --deep 对嵌套 framework 不可靠，必须先逐个重签
# 所有 embedded framework / dylib，再签主 app，否则 verify --deep --strict 失败。
echo "==> re-signing embedded frameworks / dylibs (one by one)"
FWROOT="$APP/Frameworks"
if [ -d "$FWROOT" ]; then
  while IFS= read -r -d '' bin; do
    echo "    signing $(basename "$bin")"
    codesign --force --timestamp=none --sign "$IDENTITY" "$bin"
  done < <(find "$FWROOT" -type f \( -name 'MesaEGL' -o -name 'MesaGallium' \
            -o -name 'MoltenVK' -o -name 'libMoltenVK.dylib' \
            -o -name 'KRuntime_Android_6_18_4K' -o -name 'UmlArm64Aot' \) -print0)
  # 逐个签 framework bundle 本身（含 Info.plist / _CodeSignature）
  while IFS= read -r -d '' fw; do
    echo "    signing framework bundle $(basename "$fw")"
    codesign --force --timestamp=none --sign "$IDENTITY" "$fw"
  done < <(find "$FWROOT" -type d -name '*.framework' -print0)
fi

echo "==> embedding provisioning profile"
cp "$PROVISION" "$APP/embedded.mobileprovision"

# Build a minimal entitlements plist from the profile's entitlements so the
# signature matches what the profile actually allows (no EVA requested).
ENT="$WORK/entitlements.plist"
security cms -D -i "$PROVISION" \
  | plutil -extract Entitlements xml1 -o "$ENT" - 2>/dev/null \
  || cat > "$ENT" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>get-task-allow</key><false/>
</dict></plist>
PLIST

echo "==> signing main app"
BUNDLE=$(/usr/libexec/PlistBuddy -c 'Print :CFBundleIdentifier' "$APP/Info.plist")
echo "    bundle id: $BUNDLE"

codesign --force --timestamp=none --sign "$IDENTITY" \
  --identifier "$BUNDLE" \
  --entitlements "$ENT" \
  "$APP"

echo "==> verifying"
codesign --verify --deep --strict "$APP"

echo "==> repacking IPA"
rm -f "$OUT"
( cd "$WORK/payload" && zip -qry "$OUT" Payload )
mv "$OUT" "$OUT.tmp" 2>/dev/null || true
[ -f "$OUT.tmp" ] && mv "$OUT.tmp" "$OUT"
# zip wrote into payload cwd; move it out if needed
if [ -f "$WORK/payload/$OUT" ]; then mv "$WORK/payload/$OUT" "$OUT"; fi

echo "==> DONE: $OUT"
echo "Install with: ios-deploy --bundle '$OUT' --justlaunch -w"
echo "  or drag into Apple Devices /爱思助手."
