//! Diagnose which bionic dependency of real init fails to load from EROFS.
use std::env;
fn main() {
    let path = env::args().nth(1).unwrap();
    let data = std::fs::read(&path).unwrap();
    let fs = graft_core::image::Erofs::open(&data).unwrap();
    use graft_core::link::LibraryProvider;
    let provider = graft_core::link::ErofsProvider(&fs);
    let init = fs.read_path("/system/bin/init").unwrap();
    let image = graft_core::elf::ElfImage::parse(&init).unwrap();
    println!("init needs {} libs", image.needed.len());
    let dirs = ["/system/lib64","/apex/com.android.runtime/lib64","/system/lib","/vendor/lib64"];
    for soname in &image.needed {
        // Try provider (bionic search order) first
        let via_provider = provider.provide(soname);
        let (src, size) = match via_provider {
            Some(b) => ("provider".to_string(), b.len()),
            None => {
                let mut found = ("MISSING".to_string(), 0usize);
                for d in dirs {
                    let p = format!("{d}/{soname}");
                    if fs.exists(&p) {
                        match fs.read_path(&p) {
                            Ok(b) => { found = (p, b.len()); break; }
                            Err(e) => { found = (format!("{p} ERR {e:?}"), 0); break; }
                        }
                    }
                }
                found
            }
        };
        let parse = if size >= 4 {
            match &data[0..4] { _ => "" }
        } else { "" };
        println!("  {soname:28} -> {src:55} {size} bytes {parse}");
    }
}
