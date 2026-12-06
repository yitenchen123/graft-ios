//! Differential instruction probe.
//!
//! Executes exactly one instruction on a deterministic seed state and prints the
//! resulting architectural state. `tools/isa/insn_diff.py` runs the same
//! instruction on Unicorn from the same seed and diffs the two, which turns
//! "the interpreter disagrees with hardware somewhere" into a specific
//! encoding plus a specific field.
//!
//! Usage: `insn_diff <word-hex>...` (one instruction per argument), or
//! `insn_diff -` to read words from stdin, one per line.
//!
//! Output: one line per word,
//! `ok <pc> <sp> <nzcv> <x0..x30> <q0..q31 as two u64> <memhash>`
//! or `err <detail>` when the engine faulted.

use graft_core::interp::Vm;
use graft_core::mem::Prot;
use std::io::BufRead;

/// Scratch window: 32 KiB of deterministic bytes, with the instruction in the
/// middle so that both backward and forward offsets stay in range.
const BASE: u64 = 0x1000_0000;
const SIZE: u64 = 0x8000;
const PC: u64 = BASE + 0x4000;

fn splitmix(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

fn fnv(bytes: &[u8]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x100_0000_01b3);
    }
    h
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let words: Vec<String> = if args.first().map(|s| s.as_str()) == Some("-") {
        std::io::stdin()
            .lock()
            .lines()
            .filter_map(|l| l.ok())
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect()
    } else {
        args
    };

    for (index, word) in words.iter().enumerate() {
        let Ok(insn) = u32::from_str_radix(word.trim_start_matches("0x"), 16) else {
            println!("bad {word}");
            continue;
        };
        let seed = 0x5EED_0000_0000_0000u64 ^ (index as u64).wrapping_mul(0x9E37_79B9);
        match run(insn, seed) {
            Ok(line) => println!("{line}"),
            Err(e) => println!("err {e}"),
        }
    }
}

fn run(insn: u32, seed: u64) -> Result<String, String> {
    let mut rng = seed;
    let mut vm = Vm::new();
    vm.mem
        .map_zeroed(BASE, SIZE, Prot::RWX)
        .map_err(|e| format!("map {e:?}"))?;

    // Fill the window with deterministic bytes.
    let mut blob = vec![0u8; SIZE as usize];
    let mut fill = rng;
    for chunk in blob.chunks_mut(8) {
        let v = splitmix(&mut fill).to_le_bytes();
        let n = chunk.len();
        chunk.copy_from_slice(&v[..n]);
    }
    vm.mem.write(BASE, &blob).map_err(|e| format!("fill {e:?}"))?;

    // Deterministic register state.
    for i in 0..31 {
        vm.cpu.x[i] = splitmix(&mut rng);
    }
    vm.cpu.sp = BASE + SIZE - 0x100;
    // Keep sp aligned and inside the window.
    vm.cpu.sp &= !0xf;
    let flags = splitmix(&mut rng);
    vm.cpu.n = flags & 1 != 0;
    vm.cpu.z = flags & 2 != 0;
    vm.cpu.c = flags & 4 != 0;
    vm.cpu.v = flags & 8 != 0;
    for i in 0..32 {
        let hi = splitmix(&mut rng);
        let lo = splitmix(&mut rng);
        vm.cpu.q[i] = ((hi as u128) << 64) | lo as u128;
    }
    vm.cpu.pc = PC;

    // Plant the instruction.
    vm.mem
        .write(PC, &insn.to_le_bytes())
        .map_err(|e| format!("plant {e:?}"))?;

    vm.step().map_err(|e| format!("{e:?}"))?;

    let mut out = String::with_capacity(1400);
    out.push_str("ok");
    out.push_str(&format!(
        " {:x} {:x} {:x}",
        vm.cpu.pc,
        vm.cpu.sp,
        (vm.cpu.n as u64) << 3
            | (vm.cpu.z as u64) << 2
            | (vm.cpu.c as u64) << 1
            | vm.cpu.v as u64
    ));
    for i in 0..31 {
        out.push_str(&format!(" {:x}", vm.cpu.x[i]));
    }
    for i in 0..32 {
        let v = vm.cpu.q[i];
        out.push_str(&format!(" {:x} {:x}", (v >> 64) as u64, v as u64));
    }
    let after = vm.mem.read(BASE, SIZE as usize).map_err(|e| format!("read {e:?}"))?;
    out.push_str(&format!(" {:x}", fnv(&after)));
    Ok(out)
}
