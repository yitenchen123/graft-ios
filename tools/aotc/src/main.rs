//! `aotc` — Graft Ahead-of-Time compiler driver.
//!
//! Run on a host machine (macOS/Linux) before building the iOS app:
//!
//! ```text
//! aotc scan <android-system-dir> -o aot-manifest.json
//! ```
//!
//! It walks a directory of Android ELF libraries / OAT images, decides which
//! are AOT-translatable (ARM64, whitelisted, within the size budget), and
//! emits the manifest consumed by `AOTManager` and the build-time translator.
//! The heavy translation itself is a separate backend; this tool owns the
//! selection policy — the same role twoyi's `aot_selection` config plays.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

/// Selection policy, mirroring twoyi's build config.
#[derive(Debug, Clone)]
pub struct Policy {
    /// Maximum translated units (twoyi used 2852).
    pub max_units: usize,
    /// Libraries matching these prefixes are translated first.
    pub preferred: Vec<&'static str>,
    /// Minimum file size to be worth translating.
    pub min_bytes: u64,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            max_units: 2852,
            preferred: vec![
                "libc.so", "libart.so", "libbinder.so", "libutils.so",
                "libGLESv2", "libvulkan", "boot-framework", "services.odex",
            ],
            min_bytes: 4096,
        }
    }
}

/// One manifest entry.
#[derive(Debug, Clone)]
pub struct Unit {
    pub name: String,
    pub blocks: usize,
    pub translated: bool,
}

fn is_arm64_elf(path: &Path) -> bool {
    let Ok(bytes) = fs::read(path) else { return false };
    bytes.len() >= 20
        && &bytes[0..4] == b"\x7fELF"
        && bytes[4] == 2            // ELF64
        && bytes[18] == 183         // EM_AARCH64 (low byte of u16 LE)
}

fn priority(name: &str, policy: &Policy) -> usize {
    policy.preferred.iter().position(|p| name.contains(p)).unwrap_or(usize::MAX)
}

/// Scan a directory and build the AOT unit manifest.
pub fn scan(dir: &Path, policy: &Policy) -> std::io::Result<Vec<Unit>> {
    let mut candidates: Vec<(usize, PathBuf)> = Vec::new();
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if !path.is_file() { continue; }
        let meta = fs::metadata(&path)?;
        if meta.len() < policy.min_bytes { continue; }
        if !is_arm64_elf(&path) { continue; }
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("").to_string();
        candidates.push((priority(&name, policy), path));
    }
    candidates.sort_by_key(|(p, _)| *p);

    let mut units = Vec::new();
    for (_, path) in candidates.into_iter().take(policy.max_units) {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("guest.so").to_string();
        let size = fs::metadata(&path)?.len();
        // Rough block estimate: one ~1 KB basic-block slice per 2 KB of code.
        let blocks = (size / 2048) as usize;
        units.push(Unit { name, blocks, translated: true });
    }
    Ok(units)
}

fn emit_json(units: &[Unit]) -> String {
    let mut s = String::from("[\n");
    for (i, u) in units.iter().enumerate() {
        s.push_str(&format!(
            "  {{\"name\": \"{}\", \"blocks\": {}, \"translated\": {}}}{}\n",
            u.name,
            u.blocks,
            u.translated,
            if i + 1 == units.len() { "" } else { "," }
        ));
    }
    s.push(']');
    s
}

fn usage() {
    eprintln!("Usage: aotc scan <android-system-dir> -o <manifest.json>");
    eprintln!("       aotc --policy");
}

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.len() < 2 { usage(); std::process::exit(2); }
    let policy = Policy::default();

    match args[1].as_str() {
        "--policy" => {
            println!("max_units={} min_bytes={}", policy.max_units, policy.min_bytes);
            println!("preferred={:?}", policy.preferred);
        }
        "scan" => {
            if args.len() < 4 { usage(); std::process::exit(2); }
            let dir = PathBuf::from(&args[2]);
            let out = PathBuf::from(&args[4]);
            match scan(&dir, &policy) {
                Ok(units) => {
                    let json = emit_json(&units);
                    if let Err(e) = fs::write(&out, &json) {
                        eprintln!("write failed: {e}");
                        std::process::exit(1);
                    }
                    let total: usize = units.iter().map(|u| u.blocks).sum();
                    println!("scanned {} units, {} blocks → {}", units.len(), total, out.display());
                }
                Err(e) => {
                    eprintln!("scan failed: {e}");
                    std::process::exit(1);
                }
            }
        }
        _ => { usage(); std::process::exit(2); }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn priority_prefers_system_libs() {
        let p = Policy::default();
        assert!(priority("libc.so", &p) < priority("random_app.so", &p));
    }
}
