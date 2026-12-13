//! Link the REAL init with bionic libs supplied from an extracted APEX dir.
//! Proves the full DT_NEEDED graph closes when APEX libs are available.
use std::env;
use std::path::PathBuf;
use graft_core::link::LibraryProvider;

struct Hybrid<'a, 'd> {
    erofs: graft_core::link::ErofsProvider<'a, 'd>,
    apex_dir: PathBuf,
}
impl LibraryProvider for Hybrid<'_, '_> {
    fn provide(&self, soname: &str) -> Option<Vec<u8>> {
        // Bionic core libs live in the runtime APEX; prefer extracted copies.
        let p = self.apex_dir.join(soname);
        if let Ok(b) = std::fs::read(&p) {
            if b.len() >= 64 && &b[0..4] == b"\x7fELF" { return Some(b); }
        }
        self.erofs.provide(soname)
    }
}

fn main() {
    let img_path = env::args().nth(1).unwrap();
    let apex_dir = PathBuf::from(env::args().nth(2).unwrap());
    let data = std::fs::read(&img_path).unwrap();
    let fs = graft_core::image::Erofs::open(&data).unwrap();
    let elf = fs.read_path("/system/bin/init").unwrap();
    eprintln!("[graft] init {} bytes", elf.len());

    let provider = Hybrid { erofs: graft_core::link::ErofsProvider(&fs), apex_dir };
    use graft_core::loader::NoSymbols;
    const SLIDE: u64 = 0x0000_0180_0000_0000;
    match graft_core::link::link_with_resolver_at(&elf, &provider, &NoSymbols, SLIDE) {
        Ok(linked) => {
            println!("LINK OK: {} libraries", linked.libraries.len());
            for lib in linked.libraries.iter() {
                println!("  {} @ {:#x} ({} syms)", lib.soname, lib.base, lib.symbols);
            }
            let mut svc = 0;
            let mut check = |b: &[u8]| {
                if let Ok(im) = graft_core::elf::ElfImage::parse(b) {
                    if let Ok(p) = graft_core::native::plan_image(&im, b, 0x10_0000) { svc += p.len(); }
                }
            };
            check(&elf);
            for lib in linked.libraries.iter().skip(1) {
                if let Some(b) = provider.provide(&lib.soname) { check(&b); }
            }
            println!("SVC_SITES: {svc}");
            println!("RESULT: READY_TO_EXECUTE_INIT");
        }
        Err(e) => {
            eprintln!("[graft] LINK FAILED: {e:?}");
            println!("RESULT: LINK_FAIL {e:?}");
            std::process::exit(5);
        }
    }
}
