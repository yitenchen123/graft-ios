//! Decode-coverage probe over a real AArch64 ELF.
//!
//! Instead of discovering missing instructions one crash at a time, this walks
//! every executable PT_LOAD of a real binary, feeds each 4-byte word to
//! `graft_core::interp::decode` and prints a histogram of the encodings that
//! fail. It never fails the suite — it is a measurement tool.
//!
//! Run with output:
//! `cargo test --test decode_coverage -- --nocapture --ignored`

use graft_core::interp::decode;

fn read_u16(b: &[u8], o: usize) -> u64 {
    u16::from_le_bytes([b[o], b[o + 1]]) as u64
}
fn read_u32(b: &[u8], o: usize) -> u64 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]) as u64
}
fn read_u64(b: &[u8], o: usize) -> u64 {
    let mut v = 0u64;
    for i in 0..8 {
        v |= (b[o + i] as u64) << (8 * i);
    }
    v
}

#[test]
#[ignore = "measurement tool, not a pass/fail check"]
fn decode_coverage() {
    let path = std::env::var("GRAFT_PROBE_ELF")
        .unwrap_or_else(|_| "tests/fixtures/hello_bionic.elf".to_string());
    let Ok(bytes) = std::fs::read(&path) else {
        eprintln!("skip: cannot read {path}");
        return;
    };
    assert_eq!(&bytes[0..4], b"\x7fELF", "not an ELF");
    let phoff = read_u64(&bytes, 0x20) as usize;
    let phentsize = read_u16(&bytes, 0x36) as usize;
    let phnum = read_u16(&bytes, 0x38) as usize;

    let mut total = 0u64;
    let mut bad = 0u64;
    // Histogram keyed by the coarse encoding fields that identify a family.
    let mut hist: std::collections::BTreeMap<u32, (u64, u32)> = Default::default();
    for i in 0..phnum {
        let o = phoff + i * phentsize;
        let p_type = read_u32(&bytes, o);
        let p_flags = read_u32(&bytes, o + 4);
        if p_type != 1 || p_flags & 1 == 0 {
            continue;
        }
        let p_offset = read_u64(&bytes, o + 8) as usize;
        let p_vaddr = read_u64(&bytes, o + 16);
        let p_filesz = read_u64(&bytes, o + 32) as usize;
        let mut k = 0usize;
        while k + 4 <= p_filesz {
            let word = u32::from_le_bytes([
                bytes[p_offset + k],
                bytes[p_offset + k + 1],
                bytes[p_offset + k + 2],
                bytes[p_offset + k + 3],
            ]);
            total += 1;
            if decode(word).is_err() {
                bad += 1;
                // op0 class: bits[28:25]; keep the rest of the top byte.
                let key = word & 0xff00_0000 | ((word >> 19) & 0x7f) << 16;
                let e = hist.entry(key).or_insert((0, word));
                e.0 += 1;
                if word != 0 {
                    e.1 = word;
                }
                if bad <= 40 {
                    println!("miss @0x{:x}: insn=0x{word:08x}", p_vaddr + k as u64);
                }
            }
            k += 4;
        }
    }
    println!("\n=== decode coverage over {path} ===");
    println!("words={total} undecodable={bad} ({:.3}%)", 100.0 * bad as f64 / total as f64);
    let mut rows: Vec<_> = hist.into_iter().collect();
    rows.sort_by(|a, b| b.1 .0.cmp(&a.1 .0));
    for (key, (n, sample)) in rows.iter().take(40) {
        println!("  count={n:<8} key=0x{key:08x} sample=0x{sample:08x}");
    }

    // Dump every distinct undecodable word so an external disassembler can
    // name the missing instruction families in one pass.
    if let Ok(out) = std::env::var("GRAFT_PROBE_MISS") {
        let mut seen = std::collections::BTreeSet::new();
        for i in 0..phnum {
            let o = phoff + i * phentsize;
            if read_u32(&bytes, o) != 1 || read_u32(&bytes, o + 4) & 1 == 0 {
                continue;
            }
            let p_offset = read_u64(&bytes, o + 8) as usize;
            let p_filesz = read_u64(&bytes, o + 32) as usize;
            let mut k = 0usize;
            while k + 4 <= p_filesz {
                let word = u32::from_le_bytes([
                    bytes[p_offset + k],
                    bytes[p_offset + k + 1],
                    bytes[p_offset + k + 2],
                    bytes[p_offset + k + 3],
                ]);
                if word != 0 && decode(word).is_err() {
                    seen.insert(word);
                }
                k += 4;
            }
        }
        let text: String =
            seen.iter().map(|w| format!(".inst 0x{w:08x}\n")).collect();
        std::fs::write(&out, text).expect("write miss list");
        println!("wrote {} distinct undecodable words to {out}", seen.len());
    }
}
