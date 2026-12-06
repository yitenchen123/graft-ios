//! ISA coverage scanner: report every instruction word `decode` rejects.
//!
//! Usage: scan_isa <image.erofs> [dir...]
//!
//! Walks **STT_FUNC symbol ranges** of each ELF, not whole PT_LOAD segments.
//! An RX segment also holds literal pools, jump tables and inline data, which
//! made the previous version report those data words as undecodable and
//! inflated the gap by an order of magnitude. Each rejected word is printed
//! with the first function it was seen in, so a gap can be traced to whoever
//! needs it.

use std::collections::HashMap;

use graft_core::elf::ElfImage;
use graft_core::image::Erofs;
use graft_core::interp::decode;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 2 {
        eprintln!("usage: scan_isa <image.erofs> [dir...]");
        return;
    }
    let data = std::fs::read(&args[1]).expect("read image");
    let fs = Erofs::open(&data).expect("erofs");
    let dirs: Vec<String> = if args.len() > 2 {
        args[2..].to_vec()
    } else {
        vec!["/system/lib64".into(), "/system/bin".into()]
    };

    let mut files = Vec::new();
    for d in &dirs {
        collect(&fs, d, &mut files);
    }
    println!("{} files", files.len());

    // word -> (count, first function, first file)
    let mut bad: HashMap<u32, (u64, String, String)> = HashMap::new();
    let mut total_bad = 0u64;
    let mut word_count = 0u64;
    let mut stripped = 0usize;

    for path in &files {
        let Ok(bytes) = fs.read_path(path) else { continue };
        let Ok(elf) = ElfImage::parse(&bytes) else { continue };

        // Prefer STT_FUNC ranges: those are real code by definition.
        let mut ranges: Vec<(u64, u64, String)> = Vec::new();
        if let Ok(syms) = elf.symbols(&bytes) {
            for s in syms {
                if s.typ == 2 && s.size > 0 && s.is_defined() {
                    ranges.push((s.value, s.size, s.name));
                }
            }
        }
        ranges.sort_unstable();
        ranges.dedup_by(|a, b| a.0 == b.0 && a.1 == b.1);

        if ranges.is_empty() {
            // Stripped library: fall back to executable segments, but say so.
            stripped += 1;
            for ph in &elf.loads {
                if ph.flags & 1 == 0 {
                    continue;
                }
                ranges.push((ph.vaddr, ph.filesz, format!("<seg {:#x}>", ph.vaddr)));
            }
        }

        for (vaddr, size, name) in ranges {
            let Some(start) = elf.vaddr_to_offset(vaddr) else { continue };
            let end = start.saturating_add(size as usize).min(bytes.len());
            let mut i = (start + 3) & !3;
            while i + 4 <= end {
                let w = u32::from_le_bytes([bytes[i], bytes[i + 1], bytes[i + 2], bytes[i + 3]]);
                word_count += 1;
                if w != 0 && decode(w).is_err() {
                    total_bad += 1;
                    let e = bad.entry(w).or_insert((0, name.clone(), path.clone()));
                    e.0 += 1;
                }
                i += 4;
            }
        }
    }

    let mut v: Vec<(u32, (u64, String, String))> = bad.into_iter().collect();
    v.sort_by(|a, b| b.1 .0.cmp(&a.1 .0));
    let pct = if word_count == 0 {
        0.0
    } else {
        total_bad as f64 * 100.0 / word_count as f64
    };
    println!(
        "words={word_count} undecodable={total_bad} ({pct:.3}%) distinct={} stripped_libs={stripped}",
        v.len()
    );
    for (w, (n, func, file)) in v.iter().take(80) {
        println!("{w:#010x} {n:9}  {func}  [{file}]");
    }
}

fn collect(fs: &Erofs, dir: &str, out: &mut Vec<String>) {
    let Ok(inode) = fs.lookup(dir) else { return };
    let Ok(entries) = fs.read_dir(&inode) else { return };
    for e in entries {
        if e.name == "." || e.name == ".." {
            continue;
        }
        let p = format!("{}/{}", dir.trim_end_matches('/'), e.name);
        if e.file_type == 2 {
            collect(fs, &p, out);
        } else if p.ends_with(".so") || p.contains("/bin/") {
            out.push(p);
        }
    }
}
