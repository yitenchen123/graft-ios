#!/usr/bin/env python3
"""Patch Andarium's Mesa frameworks so Graft can run them on iOS 16 / A11.

This is an in-place Mach-O 64-bit (arm64, little-endian) load-command editor.
It performs two edits that are needed because the binaries were built for
Andarium (min iOS 26, Vulkan driver = KosmicKrisp):

  1. Lower LC_BUILD_VERSION / LC_VERSION_MIN_IPHONEOS minos to 16.0, so dyld
     on iOS 16.7 (iPhone X / A11) will load them at all.
  2. Rename a LC_LOAD_DYLIB path (e.g. swap KosmicKrisp for the user-provided
     signed libMoltenVK.dylib). The replacement must fit in the original
     command slot; the remainder is zero-padded. cmdsize never changes.

No code bytes are touched, only load-command metadata. Code signing is done
later at install time on the unsigned IPA (see tools/sign-enterprise.sh).

Usage:
  python3 patch_graphics.py <binary> [--min-ios 16.0] \
      [--replace OLD NEW] [--print]
"""

import argparse
import struct
import sys

LC_REQ_DYLD = 0x80000000
LC_LOAD_DYLIB = 0x0C
LC_ID_DYLIB = 0x0D
LC_VERSION_MIN_IPHONEOS = 0x25
LC_BUILD_VERSION = 0x32
MH_MAGIC_64 = 0xFEEDFACF
MH_CIGAM_64 = 0xCFFAEDFE


class MachOError(Exception):
    pass


def parse_version(s):
    parts = s.strip().split(".")
    while len(parts) < 3:
        parts.append("0")
    major, minor, patch = (int(p) for p in parts[:3])
    return (major << 16) | (minor << 8) | patch


def version_str(v):
    return f"{(v >> 16) & 0xFF}.{(v >> 8) & 0xFF}.{v & 0xFF}"


class MachO:
    def __init__(self, path):
        self.path = path
        with open(path, "r+b") as f:
            self.data = bytearray(f.read())
        d = self.data
        if len(d) < 32:
            raise MachOError("file too small")
        magic = struct.unpack_from("<I", d, 0)[0]
        if magic == MH_MAGIC_64:
            self.endian = "<"
        elif magic == MH_CIGAM_64:
            self.endian = ">"
        else:
            raise MachOError(f"not a 64-bit Mach-O (magic={magic:#x})")
        self.ncmds = struct.unpack_from(self.endian + "I", d, 16)[0]
        self.sizeofcmds = struct.unpack_from(self.endian + "I", d, 20)[0]
        self.cmds = []
        off = 32
        for _ in range(self.ncmds):
            cmd, cmdsize = struct.unpack_from(self.endian + "II", d, off)
            if cmdsize < 8 or off + cmdsize > len(d):
                raise MachOError(f"bad cmdsize {cmdsize} at {off}")
            self.cmds.append((off, cmd, cmdsize))
            off += cmdsize

    def minos(self):
        e = self.endian
        for off, cmd, size in self.cmds:
            if cmd == LC_BUILD_VERSION and size >= 16:
                _platform, minv = struct.unpack_from(e + "II", self.data, off + 8)
                return ("LC_BUILD_VERSION", version_str(minv))
            if cmd == LC_VERSION_MIN_IPHONEOS and size >= 12:
                (minv,) = struct.unpack_from(e + "I", self.data, off + 8)
                return ("LC_VERSION_MIN_IPHONEOS", version_str(minv))
        return (None, None)

    def set_min_ios(self, ver):
        e = self.endian
        target = parse_version(ver)
        changed = False
        for off, cmd, size in self.cmds:
            if cmd == LC_BUILD_VERSION and size >= 16:
                struct.pack_into(e + "I", self.data, off + 12, target)
                changed = True
            elif cmd == LC_VERSION_MIN_IPHONEOS and size >= 12:
                struct.pack_into(e + "I", self.data, off + 8, target)
                changed = True
        return changed

    def dylibs(self):
        e = self.endian
        out = []
        for off, cmd, size in self.cmds:
            if cmd not in (LC_LOAD_DYLIB, LC_ID_DYLIB):
                continue
            (nameoff,) = struct.unpack_from(e + "I", self.data, off + 8)
            start = off + nameoff
            end = off + size
            raw = bytes(self.data[start:end])
            name = raw.split(b"\0", 1)[0].decode("utf-8", "replace")
            out.append((name, off, nameoff, size))
        return out

    def replace_dylib(self, old, new):
        e = self.endian
        nb = new.encode("utf-8") + b"\0"
        for name, off, nameoff, size in self.dylibs():
            if name != old:
                continue
            slot = size - nameoff
            if len(nb) > slot:
                raise MachOError(
                    f"replacement too long: {len(nb)} > {slot} slot for {old!r}"
                )
            start = off + nameoff
            self.data[start:start + slot] = nb + b"\0" * (slot - len(nb))
            return True
        return False

    def save(self):
        with open(self.path, "wb") as f:
            f.write(self.data)

    def report(self):
        kind, minv = self.minos()
        print(f"  min iOS : {minv}  ({kind})")
        for name, _off, _noff, _sz in self.dylibs():
            print(f"  dylib   : {name}")


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("binary")
    ap.add_argument("--min-ios", default=None)
    ap.add_argument("--replace", nargs=2, action="append", metavar=("OLD", "NEW"))
    ap.add_argument("--print", action="store_true", dest="do_print")
    args = ap.parse_args()

    m = MachO(args.binary)
    if args.do_print:
        print(args.binary)
        m.report()
        return

    if args.min_ios:
        if not m.set_min_ios(args.min_ios):
            raise MachOError("no min-OS load command found")
    for old, new in args.replace or []:
        if not m.replace_dylib(old, new):
            raise MachOError(f"dylib not found for replacement: {old}")
    m.save()
    print(args.binary + "  (patched)")
    m.report()


if __name__ == "__main__":
    try:
        main()
    except MachOError as e:
        print(f"ERROR: {e}", file=sys.stderr)
        sys.exit(1)
