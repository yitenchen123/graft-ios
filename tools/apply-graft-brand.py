#!/usr/bin/env python3
"""Apply the Graft product identity to a freshly checked-out Kernarium tree.

The 1.2 build line checks out the upstream `andarium-1.2` tag into
`vendor/kernarium-1.2` and then runs this script, so the tree that gets
compiled is Graft: our bundle id, our display name, no EVA entitlements, and
the user's signed MoltenVK dylib staged as a resource.

Idempotent: running it twice changes nothing the second time.

Usage:
    python3 tools/apply-graft-brand.py <kernarium-root> [--moltenvk <dylib>]
"""

from __future__ import annotations

import argparse
import plistlib
import re
import shutil
import sys
from pathlib import Path

BUNDLE_ID = "com.graft.graft"
DISPLAY_NAME = "Graft"

# The two EVA keys. Graft does not request them: the 1.2 runtime probes the
# real host memory ceiling through TASK_VM_INFO and boots without them.
EVA_KEYS = (
    "com.apple.developer.kernel.extended-virtual-addressing",
    "com.apple.developer.kernel.increased-memory-limit",
)

# `CMMotionManager.authorizationStatus` only exists in the iOS 27.2 SDK. The
# xcode-27 image ships an earlier 27.x SDK, so the member is not declared at
# all and even an `#available(iOS 27.2, *)` guard fails to compile
# ("type 'CMMotionManager' has no member 'authorizationStatus'"). The value is
# diagnostic only — it reports whether iOS states a motion permission — so we
# report "not stated" and leave the compass assessment otherwise untouched.
MOTION_OLD = """            authorization: {
                if #available(iOS 27.2, *) { return CMMotionManager.authorizationStatus }
                return nil
            })"""
MOTION_NEW = """            // Graft: CMMotionManager.authorizationStatus is declared in the
            // iOS 27.2 SDK, which the xcode-27 image does not ship.
            authorization: { nil })"""


def patch_xcodeproj(path: Path) -> None:
    text = path.read_text(encoding="utf-8")
    before = text
    text = re.sub(r"com\.imxieyi\.[A-Za-z0-9_]+", BUNDLE_ID, text)
    text = text.replace(
        f'"INFOPLIST_KEY_CFBundleDisplayName": "Andarium"',
        f'"INFOPLIST_KEY_CFBundleDisplayName": "{DISPLAY_NAME}"',
    )
    if text != before:
        path.write_text(text, encoding="utf-8")
    leftover = text.count("com.imxieyi")
    print(f"  xcodeproj: bundle id -> {BUNDLE_ID}, display name -> {DISPLAY_NAME}"
          f"{'' if not leftover else f' ({leftover} com.imxieyi references remain)'}")


def patch_info_plist(path: Path) -> None:
    with path.open("rb") as handle:
        data = plistlib.load(handle)
    changed = False
    for key in ("CFBundleDisplayName", "CFBundleName"):
        if data.get(key) == "Andarium":
            data[key] = DISPLAY_NAME
            changed = True
    if changed:
        with path.open("wb") as handle:
            plistlib.dump(data, handle)
    print(f"  Info.plist: {'updated' if changed else 'already Graft'}")


def patch_entitlements(path: Path) -> None:
    with path.open("rb") as handle:
        data = plistlib.load(handle)
    removed = [key for key in EVA_KEYS if data.pop(key, None) is not None]
    with path.open("wb") as handle:
        plistlib.dump(data, handle)
    print(f"  entitlements: removed {removed or 'nothing (already absent)'}")


def patch_motion_sensors(path: Path) -> None:
    text = path.read_text(encoding="utf-8")
    if MOTION_OLD in text:
        path.write_text(text.replace(MOTION_OLD, MOTION_NEW), encoding="utf-8")
        print("  MotionSensors.swift: iOS 27.2 SDK API call neutralised")
    elif "authorization: { nil }" in text:
        print("  MotionSensors.swift: already patched")
    else:
        print("  MotionSensors.swift: pattern not found — check the 1.2 source", file=sys.stderr)
        sys.exit(1)


def stage_moltenvk(root: Path, dylib: Path) -> None:
    if not dylib.is_file():
        print(f"  MoltenVK: {dylib} missing", file=sys.stderr)
        sys.exit(1)
    target = root / "Andarium/Resources/MoltenVK"
    target.mkdir(parents=True, exist_ok=True)
    destination = target / "libMoltenVK.dylib"
    if destination.exists() and destination.samefile(dylib):
        print("  MoltenVK: already staged")
        return
    shutil.copy2(dylib, destination)
    print(f"  MoltenVK: staged {dylib.name} ({destination.stat().st_size} bytes)")


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("root", type=Path, help="checked-out Kernarium tree")
    parser.add_argument("--moltenvk", type=Path, help="signed libMoltenVK.dylib to stage")
    args = parser.parse_args()

    root: Path = args.root.resolve()
    print(f"==> applying the Graft identity to {root}")

    patch_xcodeproj(root / "Andarium/Andarium.xcodeproj/project.xcproj")
    info = root / "Andarium/Config/Info.plist"
    if info.is_file():
        patch_info_plist(info)
    entitlements = root / "Andarium/Config/Andarium.entitlements"
    if entitlements.is_file():
        patch_entitlements(entitlements)
    motion = root / "Andarium/Andarium/Live/MotionSensors.swift"
    if motion.is_file():
        patch_motion_sensors(motion)
    if args.moltenvk:
        stage_moltenvk(root, args.moltenvk.resolve())

    print("==> done")


if __name__ == "__main__":
    main()
