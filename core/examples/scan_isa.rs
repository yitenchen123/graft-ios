//! ISA coverage scanner: report every instruction word `decode` rejects.
//!
//! Usage: scan_isa <image.erofs> [dir...]
//! Walks executable PT_LOAD segments of each ELF under the given dirs and
//! prints undecodable words sorted by frequency, so the interpreter's gaps are
//! measured instead of discovered one crash at a time.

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

    let mut bad: HashMap<u32, u64> = HashMap::new();
    let mut total = 0u64;
    let mut word_count = 0u64;

    for path in &files {
        let Ok(bytes) = fs.read_path(path) else { continue };
        let Ok(elf) = ElfImage::parse(&bytes) else { continue };
        for ph in &elf.loads {
            if ph.flags & 1 == 0 {
                continue;
            }
            let start = ph.offset as usize;
            let end = (ph.offset + ph.filesz) as usize;
            if end > bytes.len() {
                continue;
            }
            let mut i = (start + 3) & !3;
            while i + 4 <= end {
                let w = u32::from_le_bytes([bytes[i], bytes[i + 1], bytes[i + 2], bytes[i + 3]]);
                word_count += 1;
                let printable = bytes[i..i + 4].iter().all(|b| (0x20..0x7f).contains(b));
                if w == 0 || printable {
                    i += 4;
                    continue;
                }
                if decode(w).is_err() {
                    *bad.entry(w).or_default() += 1;
                    total += 1;
                }
                i += 4;
            }
        }
    }

    let mut v: Vec<(u32, u64)> = bad.into_iter().collect();
    v.sort_by(|a, b| b.1.cmp(&a.1));
    println!(
        "words={word_count} undecodable={total} distinct={}",
        v.len()
    );
    for (w, n) in v.iter().take(60) {
        println!("{w:#010x} {n:8}");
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
