//! Rewrite real Android libraries for direct (non-translated) execution and
//! report what the rewrite costs.
//!
//! Usage: aot_rewrite <file-or-dir>...
//!
//! For every `*.so` it:
//!   1. parses the ELF and collects the executable `PT_LOAD` segments,
//!   2. plans the `svc` -> `b stub` rewrite,
//!   3. applies it in memory and re-scans, asserting zero `svc` survive,
//!   4. asserts every byte outside a patch is untouched,
//!   5. prints the veneer footprint (16 bytes per syscall site).

use std::path::{Path, PathBuf};

use graft_core::elf::ElfImage;
use graft_core::native;

fn collect(path: &Path, out: &mut Vec<PathBuf>) {
    if path.is_dir() {
        if let Ok(rd) = std::fs::read_dir(path) {
            let mut entries: Vec<PathBuf> = rd.filter_map(|e| e.ok().map(|e| e.path())).collect();
            entries.sort();
            for e in entries {
                collect(&e, out);
            }
        }
    } else if path.extension().map(|e| e == "so").unwrap_or(false) {
        out.push(path.to_path_buf());
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        eprintln!("usage: aot_rewrite <file-or-dir>...");
        std::process::exit(2);
    }
    let mut files = Vec::new();
    for a in &args {
        collect(Path::new(a), &mut files);
    }
    files.sort();

    // The dispatcher lives in the app's own __TEXT; any address works for a
    // dry run because it is only reached through a literal.
    let dispatch = 0x1_0000_0000u64;
    let mut total_sites = 0usize;
    let mut total_stubs = 0u64;
    let mut worst: Vec<(usize, String)> = Vec::new();

    for path in &files {
        let bytes = match std::fs::read(path) {
            Ok(b) => b,
            Err(e) => {
                eprintln!("skip {}: {e}", path.display());
                continue;
            }
        };
        let image = match ElfImage::parse(&bytes) {
            Ok(i) => i,
            Err(e) => {
                eprintln!("skip {}: {e:?}", path.display());
                continue;
            }
        };
        let plan = match native::plan_image(&image, &bytes, dispatch) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("skip {}: {e}", path.display());
                continue;
            }
        };
        if plan.is_empty() {
            continue;
        }

        // Apply to a copy of the file and prove the rewrite is surgical.
        let mut patched = bytes.clone();
        let mut original_words = 0usize;
        let mut changed = 0usize;
        for (index, (_seg, code)) in native::exec_regions(&image, &bytes).iter().enumerate() {
            let base = code.as_ptr() as usize - bytes.as_ptr() as usize;
            original_words += code.len() / 4;
            let before = code.to_vec();
            let mut after = before.clone();
            plan.apply(index, &mut after);
            changed += before
                .chunks_exact(4)
                .zip(after.chunks_exact(4))
                .filter(|(a, b)| a != b)
                .count();
            patched[base..base + after.len()].copy_from_slice(&after);
            assert!(plan.verify(index, &after), "{}: patch did not verify", path.display());
            assert!(
                native::scan(0, &after).is_empty(),
                "{}: an svc survived the rewrite",
                path.display()
            );
        }
        assert_eq!(changed, plan.len(), "{}: changed words != sites", path.display());

        // Nothing outside the executable segments moved.
        assert_eq!(patched.len(), bytes.len());
        assert_eq!(plan.stub_size(), plan.len() as u64 * native::STUB_SIZE);
        assert!(plan.verify_stubs(dispatch));

        total_sites += plan.len();
        total_stubs += plan.stub_size();
        worst.push((
            plan.len(),
            path.file_name().unwrap_or_default().to_string_lossy().into_owned(),
        ));

        if plan.len() >= 20 {
            println!(
                "{:>5} sites  {:>6} B stubs  {:>7} words  {}",
                plan.len(),
                plan.stub_size(),
                original_words,
                path.file_name().unwrap_or_default().to_string_lossy()
            );
        }
    }

    worst.sort_by(|a, b| b.0.cmp(&a.0));
    println!("\n--- top syscall-bearing libraries ---");
    for (n, name) in worst.iter().take(10) {
        println!("{n:>5}  {name}");
    }
    println!("\n{libraries} libraries, {total_sites} svc sites, {total_stubs} stub bytes ({:.1} KiB)",
        total_stubs as f64 / 1024.0,
        libraries = files.len());
    println!(
        "per-instruction overhead: 0 instructions translated, 0 bytes of dispatch code per instruction"
    );
}
