//! Extract a file from an EROFS image by path (raw bytes) to stdout.
use std::env;
fn main() {
    let path = env::args().nth(1).unwrap();
    let inner = env::args().nth(2).unwrap();
    let data = std::fs::read(&path).unwrap();
    let fs = graft_core::image::Erofs::open(&data).unwrap();
    let bytes = fs.read_path(&inner).unwrap_or_else(|e| { eprintln!("read {inner} failed: {e:?}"); std::process::exit(1); });
    eprintln!("[graft] {inner}: {} bytes", bytes.len());
    use std::io::Write;
    std::io::stdout().write_all(&bytes).unwrap();
}
