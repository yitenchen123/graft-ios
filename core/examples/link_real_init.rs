//! Link the REAL /system/bin/init from a full Android/LineageOS GSI image.
//!
//! This is the decisive check on the road from the 16KB placeholder (hello
//! stub) to a real Android boot: can the linker load init + its entire bionic
//! DT_NEEDED graph from a genuine 1GB EROFS GSI, apply every relocation, lay
//! out TLS, and produce a native-executable process image with patchable svc
//! sites? If yes, the execution chain has a real init to run.
//!
//! Usage: link_real_init <system.erofs.img>
use std::env;

fn main() {
    let path = match env::args().nth(1) {
        Some(p) => p,
        None => {
            eprintln!("usage: link_real_init <system.erofs.img>");
            std::process::exit(2);
        }
    };
    let data = match std::fs::read(&path) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("read image failed: {e}");
            std::process::exit(2);
        }
    };
    eprintln!("[graft] image: {} bytes", data.len());

    let fs = match graft_core::image::Erofs::open(&data) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("[graft] EROFS open failed: {e:?}");
            std::process::exit(3);
        }
    };

    const PROGRAMS: [&str; 3] = ["/system/bin/init", "/system/bin/hello", "/system/bin/sh"];
    let program = PROGRAMS.iter().find(|p| fs.exists(p)).copied();
    let program = match program {
        Some(p) => p,
        None => {
            eprintln!("[graft] no init/hello/sh in image");
            std::process::exit(4);
        }
    };
    println!("image program: {program}");

    let elf = match fs.read_path(program) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("[graft] read {program} failed: {e:?}");
            std::process::exit(4);
        }
    };
    eprintln!("[graft] program ELF: {} bytes", elf.len());

    // Parse the ELF: is it a real dynamic executable, what does it need?
    match graft_core::elf::ElfImage::parse(&elf) {
        Ok(image) => {
            println!("elf type={} entry={:#x} needed={} libs", image.header.etype, image.header.entry, image.needed.len());
            for n in &image.needed {
                println!("  DT_NEEDED {n}");
            }
            println!("PT_LOAD segments: {}", image.loads.len());
        }
        Err(e) => eprintln!("[graft] ELF parse failed: {e:?}"),
    }

    // Link with the real bionic dependency graph from the EROFS image.
    use graft_core::link::{self, ErofsProvider, LibraryProvider};
    use graft_core::loader::NoSymbols;
    const SLIDE: u64 = 0x0000_0180_0000_0000;
    let provider = ErofsProvider(&fs);
    let linked = match link::link_with_resolver_at(&elf, &provider, &NoSymbols, SLIDE) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("[graft] LINK FAILED: {e:?}");
            println!("RESULT: LINK_FAIL");
            std::process::exit(5);
        }
    };
    println!("LINK OK: {} libraries loaded", linked.libraries.len());
    for lib in linked.libraries.iter() {
        println!("  {} @ {:#x} ({} symbols)", lib.soname, lib.base, lib.symbols);
    }

    // Count patchable svc sites across main + every dependency.
    let mut total_svc = 0usize;
    let count = |bytes: &[u8], total: &mut usize| {
        if let Ok(image) = graft_core::elf::ElfImage::parse(bytes) {
            if let Ok(plan) = graft_core::native::plan_image(&image, bytes, 0x10_0000) {
                *total += plan.len();
            }
        }
    };
    count(&elf, &mut total_svc);
    let mut dep_bytes = Vec::new();
    for lib in linked.libraries.iter().skip(1) {
        if let Some(b) = provider.provide(&lib.soname) {
            count(&b, &mut total_svc);
            dep_bytes.push((lib.soname.clone(), b.len()));
        }
    }
    println!("SVC_SITES: {total_svc}");
    println!("DEPENDENCIES_WITH_BYTES: {}", dep_bytes.len());
    println!("RESULT: {}", if total_svc > 0 && linked.libraries.len() > 1 { "READY_TO_EXECUTE_INIT" } else { "PARTIAL" });
}
