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
    // Optional second filter: only stop when x0 also matches. Enough to pick
    // one futex out of a million identical syscalls.
    let break_x0: u64 = std::env::var("GRAFT_BREAK_X0")
        .ok()
        .and_then(|v| u64::from_str_radix(v.trim_start_matches("0x"), 16).ok())
        .unwrap_or(0);
    // Second optional filter on x2; used to catch only FATAL LogMessages
    // (x2 carries the severity) out of thousands of INFO ones.
    let break_x2: u64 = std::env::var("GRAFT_BREAK_X2")
        .ok()
        .and_then(|v| u64::from_str_radix(v.trim_start_matches("0x"), 16).ok())
        .unwrap_or(0);
    let break_pc: u64 = std::env::var("GRAFT_BREAK")
        .ok()
        .and_then(|v| u64::from_str_radix(v.trim_start_matches("0x"), 16).ok())
        .unwrap_or(0);
    let hexvar = |k: &str| {
        std::env::var(k)
            .ok()
            .and_then(|v| u64::from_str_radix(v.trim_start_matches("0x"), 16).ok())
            .unwrap_or(0)
    };
    graft_core::mem::WATCH_LO.store(hexvar("GRAFT_WATCH_LO"), std::sync::atomic::Ordering::Relaxed);
    graft_core::mem::WATCH_HI.store(hexvar("GRAFT_WATCH_HI"), std::sync::atomic::Ordering::Relaxed);
    let mut break_hits = 0u32;
    let mut snap_hits = 0u32;
    let mut peek_hits = 0u32;
    let mut bt_hits = 0u32;
    let bt_pc: Option<u64> = std::env::var("GRAFT_BT")
        .ok()
        .and_then(|v| u64::from_str_radix(v.trim_start_matches("0x"), 16).ok());
    // GRAFT_PEEK=<pc>:<reg|->:<addr>:<count> — at guest `pc`, dump `count`
    // words starting at `addr`, or at the value of register `reg` (r0..r30)
    // plus `addr`. A fixed address is not enough: the LocalCache the guest
    // hands to scudo lives on its own heap.
    let peek: Option<(u64, Option<usize>, u64, u64)> = std::env::var("GRAFT_PEEK")
        .ok()
        .and_then(|v| {
            let p: Vec<&str> = v.split(':').collect();
            if p.len() != 4 {
                return None;
            }
            let n = |s: &str| {
                if s == "-" {
                    Some(0u64)
                } else {
                    u64::from_str_radix(s.trim_start_matches("0x"), 16).ok()
                }
            };
            let reg = if p[1] == "-" {
                None
            } else {
                Some(p[1].trim_start_matches('r').parse::<usize>().ok()?)
            };
            Some((n(p[0])?, reg, n(p[2])?, n(p[3])?))
        });
    let snap_pc = hexvar("GRAFT_SNAP");
    let trace_out = std::env::var("GRAFT_TRACE_OUT").ok();
    let mut trace_file = trace_out.as_ref().map(|p| {
        std::fs::File::create(p).expect("create trace file")
    });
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

    // Android's init dispatches on argv[1] ("second_stage", "selinux_setup",
    // ...) and aborts when argc < 2. The probe names the mode through
    // GRAFT_ARGV so a single binary can be started several ways.
    {
        let spec = std::env::var("GRAFT_ARGV").unwrap_or_default();
        let argv: Vec<String> = if spec.trim().is_empty() {
            let base = program.rsplit('/').next().unwrap_or("init").to_string();
            vec![base]
        } else {
            spec.split_whitespace().map(str::to_string).collect()
        };
        let _ = graft_core::loader::INIT_ARGV.set(argv);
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

    // Synthetic files a real Android device gets from a mounted `/vendor`
    // partition and from procfs. Without them init aborts early: the SELinux
    // version file is a hard requirement before any service starts, and the
    // kernel command line decides whether SELinux is permissive at all.
    for (path, body) in [
        ("/vendor/etc/selinux/plat_sepolicy_vers.txt", "33.0
"),
        ("/vendor/build.prop", "ro.vendor.build.version.sdk=33\n"),
        ("/proc/cmdline", "androidboot.selinux=permissive androidboot.hardware=graft\n"),
        ("/proc/bootconfig", ""),
        ("/sys/fs/selinux/policyvers", "33\n"),
        ("/sys/fs/selinux/enforce", "0\n"),
        ("/sys/fs/selinux/mls", "1\n"),
        ("/sys/fs/selinux/checkreqprot", "1\n"),
    ] {
        linked.vm.fs.add_file(path, body.as_bytes().to_vec());
    }
    println!("vm.cpu.tls={:#x} vm.tls={:#x}", linked.vm.cpu.tls, linked.vm.tls);

    let mut last_pc = linked.vm.cpu.pc;
    let mut steps = 0u64;
    let mut trace: std::collections::VecDeque<(u64, u32, u64, u64, u64, u64, u64)> =
        std::collections::VecDeque::with_capacity(256);
    loop {
        if steps >= max_steps {
            println!("step budget exhausted at {last_pc:#x}");
            println!(
                "stxr ok={} fail={}",
                graft_core::interp::STXR_OKS.load(std::sync::atomic::Ordering::Relaxed),
                graft_core::interp::STXR_FAILS.load(std::sync::atomic::Ordering::Relaxed)
            );
            break;
        }
        last_pc = linked.vm.cpu.pc;
        if let Some(f) = trace_file.as_mut() {
            use std::io::Write;
            let c = &linked.vm.cpu;
            let _ = write!(f, "{:x}", last_pc);
            for i in 0..31 {
                let _ = write!(f, " {:x}", c.x[i]);
            }
            let nzcv = (c.n as u64) << 3 | (c.z as u64) << 2 | (c.c as u64) << 1 | c.v as u64;
            let _ = write!(f, " {:x} {:x}", c.sp, nzcv);
            for i in 0..32 {
                let _ = write!(f, " {:x}", c.q[i]);
            }
            let _ = writeln!(f);
        }
        if snap_pc != 0 && last_pc == snap_pc {
            snap_hits += 1;
            let want: u32 = std::env::var("GRAFT_SNAP_HIT")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(1);
            if snap_hits == want {
                let path = std::env::var("GRAFT_SNAP_OUT").expect("GRAFT_SNAP_OUT");
                dump_snapshot(&linked.vm, &path);
                println!("snapshot written to {path} at {last_pc:#x} (hit {snap_hits})");
                return;
            }
        }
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
        // GRAFT_PEEK=<pc>:<addr>:<count> — when the guest reaches `pc`, print
        // `count` 64-bit words at `addr`. Enough to see a small array (a
        // freelist batch of compact pointers, a PerClass cache, ...) at the
        // moment it is consumed, without writing a 20k-line trace.
        if let Some(spec) = peek.as_ref() {
            if last_pc == spec.0
                && peek_hits < 8
                && (break_x0 == 0 || linked.vm.cpu.x[0] == break_x0)
            {
                peek_hits += 1;
                let base = spec.1.map_or(spec.2, |r| linked.vm.cpu.x[r] + spec.2);
                eprintln!("== peek #{peek_hits} at {last_pc:#x}: {base:#x} ==");
                for i in 0..spec.3 * 2 {
                    match linked.vm.mem.read_u32(base + i * 4) {
                        Ok(v) => eprint!("[{i:02}]={v:08x} "),
                        Err(_) => eprint!("[{i:02}]=?? "),
                    }
                    if i % 8 == 7 {
                        eprintln!();
                    }
                }
                eprintln!();
            }
        }
        // GRAFT_BT=<pc>: walk the frame-pointer chain once at `pc`. The
        // crashing address alone does not say *who* asked for the operation.
        if let Some(p) = bt_pc {
            if last_pc == p && bt_hits < 3 {
                bt_hits += 1;
                eprintln!("== backtrace at {last_pc:#x} sp={:#x} ==", linked.vm.cpu.sp);
                for i in 0..16u64 {
                    match linked.vm.mem.read_u64(linked.vm.cpu.sp + i * 8) {
                        Ok(v) => eprint!("stk[{i:02}]={v:012x} "),
                        Err(_) => eprint!("stk[{i:02}]=?? "),
                    }
                    if i % 4 == 3 {
                        eprintln!();
                    }
                }
                let mut fp = linked.vm.cpu.x[29];
                for i in 0..14 {
                    match linked.vm.mem.read_u64(fp + 8) {
                        Ok(ret) => eprintln!("  bt[{i:02}] {ret:#x}"),
                        Err(_) => break,
                    }
                    match linked.vm.mem.read_u64(fp) {
                        Ok(next) if next > fp && next - fp < 0x100000 => fp = next,
                        _ => break,
                    }
                }
            }
        }
        if break_pc != 0
            && last_pc == break_pc
            && (break_x0 == 0 || linked.vm.cpu.x[0] == break_x0)
            && (break_x2 == 0 || linked.vm.cpu.x[2] == break_x2)
        {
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
                for r in [4usize, 9, 19, 21, 22, 24, 25] {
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
                if let Ok(spec) = std::env::var("GRAFT_STOP_DUMP") {
                    if let Some((a, l)) = spec.split_once(':') {
                        let a = u64::from_str_radix(a.trim_start_matches("0x"), 16).unwrap_or(0);
                        let l = u64::from_str_radix(l.trim_start_matches("0x"), 16).unwrap_or(0);
                        for off in (0..l).step_by(8) {
                            match linked.vm.mem.read_u64(a + off) {
                                Ok(v) if v != 0 => println!("  dump +{off:03x} = {v:016x}"),
                                _ => {}
                            }
                        }
                    }
                }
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
    if let Some(path) = std::env::var_os("GRAFT_DUMP_FINAL") {
        use std::io::Write;
        let mut f = std::io::BufWriter::new(std::fs::File::create(&path).expect("create dump"));
        let mut n = 0u64;
        for (addr, data) in linked.vm.mem.snapshot_pages() {
            if addr >= 0x2000_0000_0000 && addr < 0x2000_b000_0000 {
                f.write_all(&addr.to_le_bytes()).unwrap();
                f.write_all(&data).unwrap();
                n += 1;
            }
        }
        f.flush().unwrap();
        println!("final dump written to {:?} ({n} pages)", path);
    }
    let out = String::from_utf8_lossy(&linked.vm.output).to_string();
    if !out.is_empty() {
        println!("--- guest output ({} bytes) ---", linked.vm.output.len());
        println!("{}", out.chars().take(4000).collect::<String>());
    }
}

/// Serialise CPU state plus every materialised page so a reference emulator
/// (Unicorn) can replay the same instruction stream from an identical state.
fn dump_snapshot(vm: &graft_core::interp::Vm, path: &str) {
    use std::io::Write;
    let mut f = std::io::BufWriter::new(std::fs::File::create(path).expect("create snapshot"));
    let c = &vm.cpu;
    let nzcv = (c.n as u64) << 3 | (c.z as u64) << 2 | (c.c as u64) << 1 | c.v as u64;
    f.write_all(b"GRAFTSNP1").unwrap();
    f.write_all(&c.pc.to_le_bytes()).unwrap();
    f.write_all(&c.sp.to_le_bytes()).unwrap();
    f.write_all(&nzcv.to_le_bytes()).unwrap();
    f.write_all(&c.tls.to_le_bytes()).unwrap();
    f.write_all(&c.fpcr.to_le_bytes()).unwrap();
    for i in 0..31 {
        f.write_all(&c.x[i].to_le_bytes()).unwrap();
    }
    for i in 0..32 {
        f.write_all(&c.q[i].to_le_bytes()).unwrap();
    }
    let pages = vm.mem.snapshot_pages();
    f.write_all(&(pages.len() as u64).to_le_bytes()).unwrap();
    for (addr, data) in pages {
        f.write_all(&addr.to_le_bytes()).unwrap();
        f.write_all(&data).unwrap();
    }
    f.flush().unwrap();
}
