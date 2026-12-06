//! Boot probe: read a real program out of an EROFS image, link it against the
//! libraries in the same image, mount the image as guest root, and run it.
//!
//! Usage: cargo run --release --example boot_image -- <system.erofs> [program] [max_steps]

use std::env;

fn main() {
    let args: Vec<String> = env::args().collect();
    let image = args.get(1).cloned().unwrap_or_default();
    let program = args
        .get(2)
        .cloned()
        .unwrap_or_else(|| "/system/bin/init".to_string());
    if let Ok(v) = std::env::var("GRAFT_WATCH") {
        let a = u64::from_str_radix(v.trim_start_matches("0x"), 16).unwrap_or(0);
        graft_core::mem::WATCH_ADDR.store(a, std::sync::atomic::Ordering::Relaxed);
        eprintln!("watching writes to {a:#x}");
    }
    let break_pc: u64 = std::env::var("GRAFT_BREAK")
        .ok()
        .and_then(|v| u64::from_str_radix(v.trim_start_matches("0x"), 16).ok())
        .unwrap_or(0);
    let mut break_hits = 0u32;
    if std::env::var_os("GRAFT_WRITELOG").is_some() {
        graft_core::mem::WRITE_LOG.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    let max_steps: u64 = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(200_000);

    if image.is_empty() {
        eprintln!("usage: boot_image <system.erofs> [program] [max_steps]");
        std::process::exit(2);
    }

    let data = std::fs::read(&image).expect("read image");
    println!("image: {} ({} bytes)", image, data.len());

    let fs = match graft_core::image::Erofs::open(&data) {
        Ok(f) => f,
        Err(e) => {
            println!("open: FAILED {e:?}");
            return;
        }
    };
    println!("erofs: block={} inodes={} root={}", fs.block_size(), fs.inode_count(), fs.root_nid());

    let elf = match fs.read_path(&program) {
        Ok(v) => v,
        Err(e) => {
            println!("read {program}: FAILED {e:?}");
            // List candidate programs that do exist.
            for p in ["/system/bin/init", "/system/bin/bootstrap/linker64", "/system/bin/sh"] {
                println!("  exists {p}: {}", fs.exists(p));
            }
            return;
        }
    };
    println!("program {program}: {} bytes magic={:02x?}", elf.len(), &elf[..4.min(elf.len())]);
    if let Ok(e) = graft_core::elf::ElfImage::parse(&elf) {
        println!("  elf: type={} entry={:#x} phnum={} needed={:?}", e.header.etype, e.header.entry, e.header.phnum, e.needed);
    } else {
        println!("  elf parse: FAILED {:?}", graft_core::elf::ElfImage::parse(&elf).err());
    }
    for dir in ["/system/bin","/system/etc","/system/lib64"] {
        match fs.lookup(dir) {
            Ok(i) => match fs.read_dir(&i) {
                Ok(v) => println!("  dir {dir}: {} entries", v.len()),
                Err(e) => println!("  dir {dir}: read_dir FAILED {e:?}"),
            },
            Err(e) => println!("  dir {dir}: inode FAILED {e:?}"),
        }
    }
    if let Ok(libc) = fs.read_path("/system/lib64/libc.so") {
        if let Ok(img) = graft_core::elf::ElfImage::parse(&libc) {
            println!("libc PT_TLS: {:?}", img.tls);
        }
    }
    for soname in ["libbase.so","libcutils.so","liblog.so","libc++.so","libc.so","libm.so","libdl.so"] {
        let p = format!("/system/lib64/{soname}");
        match fs.read_path(&p) {
            Ok(v) => println!("  lib {p}: {} bytes", v.len()),
            Err(e) => println!("  lib {p}: FAILED {e:?}"),
        }
    }

    let provider = graft_core::link::ErofsProvider(&fs);
    let mut linked = match graft_core::link::link(&elf, &provider) {
        Ok(l) => l,
        Err(e) => {
            println!("link: FAILED {e:?}");
            return;
        }
    };
    let libs: Vec<String> = linked.libraries.iter().map(|l| l.soname.clone()).collect();
    println!("linked {} libraries: {:?}", libs.len(), libs);
    for l in &linked.libraries {
        if true {
            println!("  base {:<12} {:#x}..{:#x}", l.soname, l.base, l.base + l.span);
        }
    }
    println!("entry={:#x}", linked.vm.cpu.pc);

    linked
        .vm
        .fs
        .mount("/", Box::new(graft_core::vfs::ErofsSource::from_vec(data)), true);
    linked.vm.exe_path = program.clone();
    println!("vm.cpu.tls={:#x} vm.tls={:#x}", linked.vm.cpu.tls, linked.vm.tls);

    let mut last_pc = linked.vm.cpu.pc;
    let mut steps = 0u64;
    let mut trace: std::collections::VecDeque<(u64, u32, u64, u64, u64, u64, u64)> =
        std::collections::VecDeque::with_capacity(256);
    loop {
        if steps >= max_steps {
            println!("step budget exhausted at {last_pc:#x}");
            break;
        }
        last_pc = linked.vm.cpu.pc;
        if let Ok(w) = linked.vm.mem.fetch_u32(last_pc) {
            if std::env::var_os("GRAFT_TRACE_PC").is_some() {
                eprintln!(
                    "PC {last_pc:#x} {w:#010x} x0={:#x} x1={:#x} x2={:#x} x3={:#x} x8={:#x} x22={:#x} x24={:#x} x26={:#x} x27={:#x}",
                    linked.vm.cpu.x[0], linked.vm.cpu.x[1], linked.vm.cpu.x[2],
                    linked.vm.cpu.x[3], linked.vm.cpu.x[8], linked.vm.cpu.x[22], linked.vm.cpu.x[24], linked.vm.cpu.x[26], linked.vm.cpu.x[27]
                );
            }
            if trace.len() >= 256 { trace.pop_front(); }
            trace.push_back((
                last_pc, w, linked.vm.cpu.x[0], linked.vm.cpu.x[1],
                linked.vm.cpu.x[2], linked.vm.cpu.x[30], linked.vm.cpu.sp,
            ));
        }
        if break_pc != 0 && last_pc == break_pc {
            break_hits += 1;
            if break_hits <= 40 {
                eprintln!("== break #{break_hits} at {last_pc:#x} ==");
                for i in 0..31 {
                    eprint!("x{i}={:#x} ", linked.vm.cpu.x[i]);
                    if i % 4 == 3 {
                        eprintln!();
                    }
                }
                eprintln!("sp={:#x}", linked.vm.cpu.sp);
                for r in [19usize, 21, 22, 24, 25] {
                    let p = linked.vm.cpu.x[r];
                    if p == 0 {
                        continue;
                    }
                    let mut hex = String::new();
                    for i in 0..8u64 {
                        match linked.vm.mem.read_u64(p + i * 8) {
                            Ok(v) => hex.push_str(&format!("+{:02x}={:016x} ", i * 8, v)),
                            Err(_) => hex.push_str(&format!("+{:02x}=?? ", i * 8)),
                        }
                    }
                    eprintln!("mem[x{r}={p:#x}]: {hex}");
                    if r == 19 {
                        let mut line = String::new();
                        for off in (0..0xc0).step_by(8) {
                            match linked.vm.mem.read_u64(p + off) {
                                Ok(v) if v != 0 => line.push_str(&format!("+{off:02x}={v:x} ")),
                                _ => {}
                            }
                        }
                        eprintln!("  regionfields: {line}");
                    }
                }
            }
        }
        match linked.vm.step() {
            Ok(()) => {}
            Err(e) => {
                let es = match &e {
                    graft_core::interp::InterpError::InvalidInstruction(w) => {
                        format!("InvalidInstruction({w:#010x})")
                    }
                    other => format!("{other:?}"),
                };
                println!("STOP exec at {last_pc:#x}: {es} prot={:?}", linked.vm.mem.prot_at(last_pc));
                for l in &linked.libraries {
                    if last_pc >= l.base && last_pc < l.base + l.span {
                        println!("  at {} +{:#x}", l.soname, last_pc - l.base);
                        break;
                    }
                }
                for (i, v) in linked.vm.cpu.x.iter().enumerate() {
                    eprint!("x{i}={v:#x} ");
                    if i % 4 == 3 { eprintln!(); }
                }
                eprintln!("sp={:#x} lr={:#x}", linked.vm.cpu.sp, linked.vm.cpu.x[30]);
                for r in [3usize, 21, 22] {
                    let p = linked.vm.cpu.x[r];
                    if p == 0 {
                        continue;
                    }
                    let mut hex = String::new();
                    for i in 0..8u64 {
                        match linked.vm.mem.read_u64(p + i * 8) {
                            Ok(v) => hex.push_str(&format!("+{:02x}={:016x} ", i * 8, v)),
                            Err(_) => hex.push_str(&format!("+{:02x}=?? ", i * 8)),
                        }
                    }
                    eprintln!("mem[x{r}={p:#x}]: {hex}");
                }
                if let Ok(g) = graft_core::mem::WRITE_RING.lock() {
                    if let Some(ring) = g.as_ref() {
                        println!("--- last {} writes (pc addr len value) ---", ring.len());
                        for (pc, a, n, v) in ring.iter().rev().take(40) {
                            println!("  w {a:#x}+{n} = {v:#x}  pc={pc:#x}");
                        }
                    }
                }
                println!("--- last {} instructions ---", trace.len());
                for (pc, w, x0, x1, x2, lr, sp) in trace.iter() {
                    println!(
                        "  {pc:#012x}: {w:#010x}  x0={x0:#x} x1={x1:#x} x2={x2:#x} lr={lr:#x} sp={sp:#x}"
                    );
                }
                break;
            }
        }
        steps += 1;
        if steps % 2_000 == 0 {
            eprintln!(
                "[{steps}] pc={last_pc:#x} sp={:#x} x0={:#x} rss={}MB",
                linked.vm.cpu.sp,
                linked.vm.cpu.x[0],
                std::fs::read_to_string("/proc/self/statm")
                    .ok()
                    .and_then(|s| s.split_whitespace().nth(1).and_then(|v| v.parse::<u64>().ok()))
                    .map(|p| p * 4096 / 1024 / 1024)
                    .unwrap_or(0)
            );
        }
        if let Some(code) = linked.vm.exited {
            println!("guest exit({code}) after {steps} steps, last_pc={last_pc:#x}");
            break;
        }
    }

    if let Some(code) = linked.vm.exited {
        println!("exit_code={code}");
    } else {
        println!("steps={steps} last_pc={last_pc:#x} (no exit)");
    }
    let out = String::from_utf8_lossy(&linked.vm.output).to_string();
    if !out.is_empty() {
        println!("--- guest output ({} bytes) ---", linked.vm.output.len());
        println!("{}", out.chars().take(4000).collect::<String>());
    }
}
