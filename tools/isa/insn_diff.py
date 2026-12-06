#!/usr/bin/env python3
"""Differential instruction tester: interpreter vs Unicorn.

`core/examples/insn_diff.rs` executes one instruction from a deterministic seed
and prints the resulting state; this script does the same on Unicorn (the
reference) and reports the first field that disagrees. That turns "the
interpreter is wrong somewhere in bionic" into an exact encoding plus an exact
register, which is how the boot failures become tractable.

Usage:
    insn_diff.py <words-file> [--limit N] [--seed N]

The words file holds one 32-bit hex instruction per line.
"""

import argparse
import struct
import subprocess
import sys

from unicorn import Uc, UcError, UC_ARCH_ARM64, UC_MODE_ARM
from unicorn import arm64_const as A

try:
    from capstone import Cs, CS_ARCH_ARM64, CS_MODE_ARM

    _MD = Cs(CS_ARCH_ARM64, CS_MODE_ARM)
except ImportError:  # pragma: no cover - capstone only filters control flow
    _MD = None

# One instruction is executed from a fixed PC, so any control-flow transfer
# leaves the mapped window and faults in the reference. Those encodings are
# covered by the unit tests instead of here.
CONTROL_FLOW = {
    "b", "bl", "br", "blr", "ret", "cbz", "cbnz", "tbz", "tbnz", "eret",
    "svc", "hvc", "smc", "brk", "hlt", "udf",
}


def is_control_flow(word):
    if _MD is None:
        return False
    ins = next(_MD.disasm(word.to_bytes(4, "little"), 0), None)
    return ins is not None and ins.mnemonic.split(".")[0] in CONTROL_FLOW

BASE = 0x1000_0000
SIZE = 0x8000
PC = BASE + 0x4000
EXE = "core/target/release/examples/insn_diff"

M64 = (1 << 64) - 1


def splitmix(state):
    state = (state + 0x9E3779B97F4A7C15) & M64
    z = state
    z = ((z ^ (z >> 30)) * 0xBF58476D1CE4E5B9) & M64
    z = ((z ^ (z >> 27)) * 0x94D049BB133111EB) & M64
    return state, (z ^ (z >> 31)) & M64


def fnv(data):
    h = 0xCBF29CE484222325
    for b in data:
        h ^= b
        h = (h * 0x100000001B3) & M64
    return h


def seed_state(seed):
    """Mirror of `run()` in examples/insn_diff.rs."""
    blob = bytearray(SIZE)
    fill = seed
    for off in range(0, SIZE, 8):
        fill, v = splitmix(fill)
        blob[off:off + 8] = struct.pack("<Q", v)

    rng = seed
    xs = []
    for _ in range(31):
        rng, v = splitmix(rng)
        xs.append(v)
    sp = (BASE + SIZE - 0x100) & ~0xF
    rng, flags = splitmix(rng)
    nzcv = (1 if flags & 1 else 0) << 3 | (2 if flags & 2 else 0) << 1
    nzcv = ((1 if flags & 1 else 0) << 3) | ((1 if flags & 2 else 0) << 2) \
        | ((1 if flags & 4 else 0) << 1) | (1 if flags & 8 else 0)
    qs = []
    for _ in range(32):
        rng, hi = splitmix(rng)
        rng, lo = splitmix(rng)
        qs.append((hi << 64) | lo)
    return blob, xs, sp, nzcv, qs


XFIELDS = [("x%d" % i, getattr(A, "UC_ARM64_REG_X%d" % i)) for i in range(29)]
XFIELDS += [("x29", A.UC_ARM64_REG_X29), ("x30", A.UC_ARM64_REG_X30)]
QFIELDS = [("q%d" % i, getattr(A, "UC_ARM64_REG_Q%d" % i)) for i in range(32)]


def reference(word, index):
    seed = 0x5EED000000000000 ^ ((index * 0x9E3779B9) & M64)
    blob, xs, sp, nzcv, qs = seed_state(seed)
    uc = Uc(UC_ARCH_ARM64, UC_MODE_ARM)
    uc.mem_map(BASE, SIZE)
    uc.mem_write(BASE, bytes(blob))
    for i, name_reg in enumerate(XFIELDS):
        uc.reg_write(name_reg[1], xs[i])
    uc.reg_write(A.UC_ARM64_REG_SP, sp)
    uc.reg_write(A.UC_ARM64_REG_NZCV, nzcv << 28)
    for i, (_, reg) in enumerate(QFIELDS):
        hi, lo = qs[i] >> 64, qs[i] & M64
        uc.reg_write(reg, (hi << 64) | lo)
    uc.mem_write(PC, struct.pack("<I", word))
    try:
        uc.emu_start(PC, PC + 4, count=1)
    except UcError as exc:
        return None, "uc: %s" % exc
    out = {
        "pc": uc.reg_read(A.UC_ARM64_REG_PC),
        "sp": uc.reg_read(A.UC_ARM64_REG_SP),
        "nzcv": uc.reg_read(A.UC_ARM64_REG_NZCV) >> 28,
    }
    for name, reg in XFIELDS:
        out[name] = uc.reg_read(reg)
    for i, (name, reg) in enumerate(QFIELDS):
        v = uc.reg_read(reg)
        out[name] = (v >> 64, v & M64)
    out["memhash"] = fnv(bytes(uc.mem_read(BASE, SIZE)))
    return out, None


def run_interpreter(words):
    proc = subprocess.run(
        [EXE, "-"], input="\n".join("%08x" % w for w in words) + "\n",
        capture_output=True, text=True, check=True,
    )
    return proc.stdout.strip().splitlines()


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("words")
    ap.add_argument("--limit", type=int, default=0)
    ap.add_argument("--out", default="")
    args = ap.parse_args()

    words = []
    for line in open(args.words):
        line = line.strip()
        if not line or line.startswith("#"):
            continue
        word = int(line, 16)
        if is_control_flow(word):
            continue
        words.append(word)
        if args.limit and len(words) >= args.limit:
            break

    lines = run_interpreter(words)
    bad = 0
    report = []
    for index, (word, line) in enumerate(zip(words, lines)):
        parts = line.split()
        if parts[0] != "ok":
            # Interpreter faulted: the reference must fault too, else it is a
            # divergence in itself.
            ref, err = reference(word, index)
            if err is None:
                bad += 1
                report.append("%08x  interp=%s  uc=ok pc=%x" % (word, line, ref["pc"]))
            continue
        ref, err = reference(word, index)
        if err is not None:
            bad += 1
            report.append("%08x  interp=ok  uc=%s" % (word, err))
            continue
        got = {
            "pc": int(parts[1], 16),
            "sp": int(parts[2], 16),
            "nzcv": int(parts[3], 16),
        }
        o = 4
        for name, _ in XFIELDS:
            got[name] = int(parts[o], 16)
            o += 1
        for name, _ in QFIELDS:
            hi = int(parts[o], 16)
            lo = int(parts[o + 1], 16)
            got[name] = (hi, lo)
            o += 2
        got["memhash"] = int(parts[o], 16)

        diffs = [k for k in got if got[k] != ref[k]]
        if diffs:
            bad += 1
            detail = ", ".join(
                "%s interp=%x uc=%x" % (k, got[k] if isinstance(got[k], int) else got[k][0] << 64 | got[k][1],
                                        ref[k] if isinstance(ref[k], int) else ref[k][0] << 64 | ref[k][1])
                for k in diffs[:4]
            )
            report.append("%08x  %s" % (word, detail))

    for line in report:
        print(line)
    print("\nchecked %d instructions, %d diverged" % (len(words), bad))
    if args.out:
        with open(args.out, "w") as f:
            f.write("\n".join(report) + "\n")


if __name__ == "__main__":
    sys.exit(main())
