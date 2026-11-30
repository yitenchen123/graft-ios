#!/usr/bin/env bash
# Local build helper. Requires macOS + Xcode + XcodeGen + Rust iOS target.
# On Linux this runs the Rust host tests only (the iOS app needs Xcode).
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"

echo "==> Rust core (host tests)"
(cd "$ROOT/core" && cargo test)

echo "==> aotc host tool"
(cd "$ROOT/tools/aotc" && cargo build --release)

if [[ "$(uname)" == "Darwin" ]]; then
  echo "==> Rust core (iOS staticlib)"
  (cd "$ROOT/core" && rustup target add aarch64-apple-ios && cargo build --release --target aarch64-apple-ios)

  echo "==> Generate Xcode project"
  (cd "$ROOT/app" && xcodegen generate)

  echo "==> Build unsigned IPA"
  (cd "$ROOT/app" && \
    xcodebuild -project Graft.xcodeproj -scheme Graft -configuration Release \
      -sdk iphoneos -derivedDataPath build CODE_SIGNING_ALLOWED=NO build && \
    mkdir -p Payload ipa && \
    cp -R build/Build/Products/Release-iphoneos/Graft.app Payload/ && \
    zip -qry ipa/Graft.ipa Payload)
  echo "IPA: $ROOT/app/ipa/Graft.ipa"
else
  echo "==> Linux host: skipping iOS app build (needs Xcode). Rust core + aotc verified."
fi
