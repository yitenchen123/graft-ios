//! Measure how much of a real guest binary the decoder understands.
//!
//! Walks every 4-byte word of each executable PT_LOAD and reports the words
//! `decode` rejects, grouped by their encoding. `#[ignore]` so it never blocks
//! CI; run explicitly:
//!
//! ```sh
//! GRAFT_PROBE_ELF=path/to/elf cargo test --test decode_coverage -- --nocapture --ignored
//! GRAFT_PROBE_MISS=/tmp/miss.s ... # also dump `.inst` lines for objdump
//! ```

use std::collections::HashMap;

use graft_core::elf::ElfImage;
use graft_core::interp::decode;

#[test]
#[ignore]
fn reports_undecodable_words() {
    let path = std::env::var("GRAFT_PROBE_ELF")
        .unwrap_or_else(|_| "tests/fixtures/hello_bionic.elf".to_string());
    let bytes = std::fs::read(&path).expect("read ELF");
    let image = ElfImage::parse(&bytes).expect("parse ELF");

    let mut words = 0usize;
    let mut undecodable = 0usize;
    let mut histogram: HashMap<u32, (usize, u32)> = HashMap::new();
    for seg in &image.loads {
        if seg.flags & 1 == 0 {
            continue; // not executable
        }
        let start = seg.offset as usize;
        let end = (seg.offset + seg.filesz) as usize;
        let mut off = start;
        while off + 4 <= end {
            let word = u32::from_le_bytes([bytes[off], bytes[off + 1], bytes[off + 2], bytes[off + 3]]);
            words += 1;
            if decode(word).is_err() {
                undecodable += 1;
                let key = (word & 0xff00_0000) | (((word >> 19) & 0x7f) << 16);
                let entry = histogram.entry(key).or_insert((0, word));
                entry.0 += 1;
            }
            off += 4;
        }
    }

    println!(
        "words={} undecodable={} ({:.3}%)",
        words,
        undecodable,
        undecodable as f64 * 100.0 / words.max(1) as f64
    );
    let mut entries: Vec<_> = histogram.into_iter().collect();
    entries.sort_by_key(|(_, (count, _))| std::cmp::Reverse(*count));
    for (key, (count, sample)) in entries.iter().take(60) {
        println!("  key={:#010x} count={:5} sample={:#010x}", key, count, sample);
    }

    if let Ok(miss_path) = std::env::var("GRAFT_PROBE_MISS") {
        let mut out = String::new();
        let mut seen = std::collections::HashSet::new();
        for seg in &image.loads {
            if seg.flags & 1 == 0 {
                continue;
            }
            let start = seg.offset as usize;
            let end = (seg.offset + seg.filesz) as usize;
            let mut off = start;
            while off + 4 <= end {
                let word = u32::from_le_bytes([
                    bytes[off],
                    bytes[off + 1],
                    bytes[off + 2],
                    bytes[off + 3],
                ]);
                if decode(word).is_err() && seen.insert(word) {
                    out.push_str(&format!(".inst 0x{:08x}\n", word));
                }
                off += 4;
            }
        }
        std::fs::write(&miss_path, out).expect("write miss list");
    }
}
