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
    // Only start collecting backtraces after this many steps. Lets us skip
    // early hits and capture the call stack at a late hot loop (e.g. the
    // scudo alloc/free loop after apexd-bootstrap).
    let bt_after: u64 = std::env::var("GRAFT_BT_AFTER")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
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
        .mount("/", std::sync::Arc::new(graft_core::vfs::ErofsSource::from_vec(data)), true);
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
        // init's second stage reads /proc/mounts to discover already-mounted
        // filesystems (/dev, /proc, /sys, apex ...). Without it init logs
        // "Could not open /proc/mounts: No such file or directory" and aborts.
        // The guest VFS is a single unified tree, so one line per conventional
        // mount point is enough for init's fs_mgr checks.
        ("/proc/mounts", "\
rootfs / rootfs rw 0 0
tmpfs /dev tmpfs rw,seclabel,nosuid 0 0
proc /proc proc rw,nosuid,nodev 0 0
sysfs /sys sysfs rw,seclabel,nosuid 0 0
tmpfs /apex tmpfs rw,seclabel,nosuid 0 0
tmpfs /mnt tmpfs rw,seclabel,nosuid 0 0
/dev/root / ext4 ro,seclabel 0 0
"),
        ("/sys/fs/selinux/policyvers", "33\n"),
        ("/sys/fs/selinux/enforce", "0\n"),
        ("/sys/fs/selinux/mls", "1\n"),
        ("/sys/fs/selinux/checkreqprot", "1\n"),
        // SELinux setup redirects the kernel log to /dev/kmsg. An absent node
        // is treated as fatal on some builds (init exits 127 right after
        // "SELinux: Loaded file context from"); an empty writable file is
        // enough for the open+write here.
        ("/dev/kmsg", ""),
    ] {
        linked.vm.fs.add_file(path, body.as_bytes().to_vec());
    }
    // Android init's `wait_for_file("/sys/class/udc")` (the UDC/gadget
    // controller wait that runs between early-init and `on init`) needs this
    // sysfs directory to exist AND contain at least one entry. On a real
    // device the USB gadget driver exposes a controller name here (e.g.
    // "c0000000.dwc3"). Without it init loops forever on openat()+inotify
    // and never queues `on init` / `late-init` / zygote. The wait resolves as
    // soon as the directory is non-empty, which is why we add one entry.
    linked.vm.fs.add_dir(
        "/sys/class/udc",
        vec![("c0000000.dwc3".to_string(), 10 /* DT_LNK */)],
    );
    // bionic's setexeccon/setfscon (used by init before exec'ing each service)
    // read and write the per-thread SELinux attr files. The kernel exposes
    // these both through /proc/thread-self and through /proc/self/task/<tid>;
    // a forked service (e.g. tid 4) uses the latter. Missing files made init
    // abort with exit_group(127) after reading /proc/thread-self/attr/exec ->
    // ENOENT, so pre-create both aliases for every possible guest tid.
    //
    // `attr/current` (and `attr/prev`) MUST be non-empty: libselinux's getcon()
    // reads it into a thread-local buffer whose size it caches. An empty file
    // makes the first read return 0, leaving the cached size 0; the next
    // getcon() then calls __read_chk(fd, buf, size-1 = -1, size), which bionic
    // FORTIFY-aborts with "read: count .. > SSIZE_MAX" -> init exit(127).
    // A real device always reports a context here; use init's context in
    // permissive mode (enforce=0 above), NUL-terminated as the kernel does.
    const SELINUX_CONTEXT: &[u8] = b"u:r:init:s0\0";
    for attr in ["attr", "attr/current", "attr/exec", "attr/fscreate", "attr/prev"] {
        // Only current/prev report a context; exec/fscreate are write-only
        // knobs and read back empty ("no pending context change").
        let body: Vec<u8> = if attr == "attr/current" || attr == "attr/prev" {
            SELINUX_CONTEXT.to_vec()
        } else {
            Vec::new()
        };
        for base in ["/proc/thread-self", "/proc/self/task"] {
            linked
                .vm
                .fs
                .add_file(&format!("{base}/{attr}"), body.clone());
        }
        for tid in 1..=64u64 {
            linked
                .vm
                .fs
                .add_file(&format!("/proc/self/task/{tid}/{attr}"), body.clone());
        }
    }
    // Android's property service (and libc's __system_properties_init) reads
    // /dev/__properties__/property_info at startup. Without it init logs
    // "Failed to load serialized property info file" and calls reboot().
    // Provide a minimal but fully valid serialized PropertyInfoArea: one
    // context, one type, and a catch-all zero-length prefix that maps every
    // property name to context 0. The format is defined by AOSP
    // property_info_parser.h; offsets are file-absolute.
    linked.vm.fs.add_file("/dev/__properties__/property_info", build_property_info());
    // bionic's ContextsSerialized also mmaps the serial area and one prop_area
    // per context. An empty/zero-length file there makes
    // __system_property_area_init() fail with "Failed to initialize property
    // area", which init turns into a reboot. These are 128 KiB prop_area
    // images with the Android 13+ trie layout and magic/version in the header.
    linked.vm.fs.add_file("/dev/__properties__/properties_serial", build_prop_area());
    linked.vm.fs.add_file(
        "/dev/__properties__/u:object_r:default_prop:s0",
        build_prop_area(),
    );
    // The guest's property context files are not fully modelled, so
    // `${ro.zygote}` cannot be expanded when init parses init.rc imports
    // (`init.${ro.zygote}.rc`). Expand it here directly from the real rc text
    // and overlay the result, so init can load the zygote service definitions.
    if let Some(rc) = linked.vm.fs.read_path("/system/etc/init/hw/init.rc") {
        if let Ok(mut text) = String::from_utf8(rc) {
            let n = text.matches("${ro.zygote}").count();
            if n > 0 {
                text = text.replace("${ro.zygote}", "zygote64_32");
            }
            // The apexd stub does not mount any APEX, so perform_apex_config
            // blocks forever waiting for APEX state that never arrives. This
            // command is a no-op on a device without updatable APEX payloads;
            // skip it in the synthetic environment so early-init can finish.
            let n_apex = text.matches("    perform_apex_config\n").count();
            if n_apex > 0 {
                text = text.replace("    perform_apex_config\n", "    # perform_apex_config (skipped: no real APEX)\n");
            }
            // `wait_for_prop NAME VALUE` makes init's PropertyWaiter block the
            // whole action queue (MightBeWaiting() true => ExecuteOneCommand()
            // is skipped) until a daemon sets NAME. In the synthetic guest the
            // daemons that set these (apexd, keystore/KeyMint, odsign, bpf
            // loader, kcmdlinectrl, mtectrl) never run, so these waits deadlock
            // init in epoll_pwait(timeout=-1) right before `class_start main`
            // (i.e. before zygote). They are pure boot-time synchronization
            // points with no side effects, so neutralize them: the properties
            // are pre-seeded in build_prop_area() where they matter and the
            // remaining daemons are absent. This is what lets the action queue
            // finally reach late-init -> class_start main -> zygote.
            let mut n_wait = 0usize;
            {
                let mut out = String::with_capacity(text.len());
                for line in text.split_inclusive('\n') {
                    let trimmed = line.trim_start();
                    if trimmed.starts_with("wait_for_prop ") {
                        out.push_str("# "); // comment out, keep the line for provenance
                        out.push_str(line);
                        n_wait += 1;
                    } else {
                        out.push_str(line);
                    }
                }
                text = out;
            }
            // apexd.stub exits(0) without ever setting apexd.status=activated;
            // the real `restart apexd` would loop. Preserve the pre-seeded
            // activated value by neutralizing the reset to "".
            let n_reset = text.matches("    setprop apexd.status \"\"\n").count();
            if n_reset > 0 {
                text = text.replace(
                    "    setprop apexd.status \"\"\n",
                    "    setprop apexd.status activated\n",
                );
            }
            // Diagnostic A/B: skip the SVC_EXEC apexd-bootstrap entirely to
            // see whether early-init then runs its remaining commands and
            // reaches `on init`. Not enabled by default.
            if std::env::var_os("GRAFT_SKIP_APEXD_EXEC").is_some() {
                text = text.replace(
                    "    exec_start apexd-bootstrap\n",
                    "    # exec_start apexd-bootstrap (diag skip)\n",
                );
            }
            if n > 0 || n_apex > 0 || n_wait > 0 || n_reset > 0 {
                linked.vm.fs.add_file("/system/etc/init/hw/init.rc", text.into_bytes());
                println!("overlay init.rc: expanded {} ${{ro.zygote}}, skipped {} perform_apex_config, neutralized {} wait_for_prop, {} apexd.status resets", n, n_apex, n_wait, n_reset);
            }
        }
    }
    // init's main loop asserts ThreadCount() == 1 early on; it counts entries
    // in /proc/self/task. Provide a single-thread task dir so the count is 1.
    linked.vm.fs.add_dir("/proc/self/task", vec![("1".into(), 4 /* DT_DIR */)]);
    // libunwindstack (used by init's abort/debuggerd path) reads
    // /proc/self/maps to turn a PC into a module+offset. Without it the
    // unwinder fails and init takes the reboot(bootloader) path instead of
    // reporting the original fault. Emit one mapping per loaded object from
    // the real link map: `start-end perms offset dev inode path`.
    let mut maps = String::new();
    for (i, lib) in linked.libraries.iter().enumerate() {
        let path = if lib.soname == "<main>" {
            program.clone()
        } else {
            format!("/system/lib64/{}", lib.soname)
        };
        maps.push_str(&format!(
            "{:#x}-{:#x} r--p 00000000 00:00 {}     {}\n",
            lib.base,
            lib.base + lib.span,
            i + 1,
            path
        ));
    }
    linked.vm.fs.add_file("/proc/self/maps", maps.into_bytes());
    // `exec_start apexd-bootstrap` (init.rc early-init) requires
    // /system/bin/apexd, which the trimmed first-stage ramdisk does not ship.
    // A real apexd mounts APEX payloads through device-mapper; in the guest the
    // payload is already present under /apex from the EROFS image, so that work
    // is a no-op. Inject a minimal static ELF that just exit(0)s: the oneshot
    // service is then healthy and init does not fire
    // `reboot_on_failure reboot,bootloader,bootstrap-apexd-failed`, which is
    // what was dragging second-stage init into shutdown -> exit(127).
    linked.vm.fs.add_file(
        "/system/bin/apexd",
        include_bytes!("../../core/tests/fixtures/apexd_stub.elf").to_vec(),
    );
    // `/system/bin/ueventd` is a symlink to `/system/bin/init` on Android; the
    // same binary dispatches on argv[0]. init.rc declares ueventd as a
    // `critical` early-init service, and `start ueventd` runs before any real
    // hardware exists. A real ueventd blocks forever in a netlink recv loop.
    // An exit(0) stub is WRONG: critical services that die are restarted
    // forever, producing a fork/exec/reap/restart storm (pid 5..210+) that
    // pinned init in HandleProcessActions and starved the action queue. Mirror
    // the real daemon with a stub that parks on a futex wait (no host CPU burn)
    // so the service stays RUNNING and init advances past early-init.
    linked.vm.fs.add_file(
        "/system/bin/ueventd",
        include_bytes!("../../core/tests/fixtures/ueventd_stub.elf").to_vec(),
    );
    // `exec_start apexd-bootstrap` runs a service with NO explicit `seclabel`
    // in apexd.rc. Android init then calls getcon() to inherit the caller's
    // context; in the synthetic guest that getcon path returns
    // "Could not get process context" and reboots with bootstrap-apexd-failed.
    // ueventd (which declares `seclabel u:r:ueventd:s0`) starts fine, proving
    // the explicit-seclabel path works. Mirror that: give every apexd service
    // an explicit seclabel so init never needs getcon. This is standard AOSP
    // configuration (services normally carry a seclabel), not a guest hack.
    const APEXD_RC: &str = "\
service apexd /system/bin/apexd
    interface aidl apexservice
    class core
    user root
    group system
    oneshot
    disabled
    seclabel u:r:init:s0
    reboot_on_failure reboot,apexd-failed

service apexd-bootstrap /system/bin/apexd --bootstrap
    user root
    group system
    oneshot
    disabled
    seclabel u:r:init:s0
    reboot_on_failure reboot,bootloader,bootstrap-apexd-failed

service apexd-snapshotde /system/bin/apexd --snapshotde
    user root
    group system
    oneshot
    disabled
    seclabel u:r:init:s0
";
    linked
        .vm
        .fs
        .add_file("/system/etc/init/apexd.rc", APEXD_RC.as_bytes().to_vec());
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
        // GRAFT_TD=<period>: print every guest thread's tid/state/pc/pid.
        if let Ok(period) = std::env::var("GRAFT_TD") {
            let p: u64 = period.parse().unwrap_or(0);
            if p > 0 && steps % p == 0 {
                eprintln!("[TD] step={} cur_tid={} cur_pc={:#x} cur_state={:?} threads={:?}",
                    steps, linked.vm.current_tid, last_pc, linked.vm.current_state,
                    linked.vm.threads.iter().map(|t| (t.tid, format!("{:?}", t.state), format!("{:#x}", t.cpu.pc), t.pid)).collect::<Vec<_>>());
            }
        }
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
            if last_pc == p && steps >= bt_after && bt_hits < 3 {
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
        // step_scheduled (not step) so fork/clone'd children actually run —
        // a service's execve only fires once the scheduler switches to it.
        match linked.vm.step_scheduled() {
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

/// Build a minimal valid serialized `PropertyInfoArea` (the file bionic and
/// init read from `/dev/__properties__/property_info`).
///
/// Layout (all offsets are file-absolute uint32, per AOSP
/// `property_info_parser.h`):
///   0x00 PropertyInfoAreaHeader:
///          current_version=1, minimum_supported_version=1,
///          size, contexts_offset, types_offset, root_offset
///   contexts: [num_contexts=1, string_offset] + NUL-terminated string
///   types:    [num_types=1, string_offset]    + NUL-terminated string
///   root TrieNodeInternal + its PropertyEntry, plus one zero-length prefix
///     entry whose context_index=0 makes every property resolve to context 0.
fn build_property_info() -> Vec<u8> {
    let mut img = vec![0u8; 24]; // header placeholder: 6 uint32

    fn align4(img: &mut Vec<u8>) {
        while img.len() % 4 != 0 {
            img.push(0);
        }
    }
    fn put_u32(img: &mut Vec<u8>, v: u32) -> usize {
        align4(img);
        let off = img.len();
        img.extend_from_slice(&v.to_le_bytes());
        off
    }
    fn put_str(img: &mut Vec<u8>, s: &str) -> usize {
        align4(img);
        let off = img.len();
        img.extend_from_slice(s.as_bytes());
        img.push(0);
        off
    }
    fn patch(img: &mut [u8], off: usize, v: u32) {
        img[off..off + 4].copy_from_slice(&v.to_le_bytes());
    }

    // Contexts array: one context, its name is the SELinux default prop label.
    let contexts_off = put_u32(&mut img, 1);
    let context_slot = put_u32(&mut img, 0); // patched to the string offset
    // Types array: one type ("default").
    let types_off = put_u32(&mut img, 1);
    let type_slot = put_u32(&mut img, 0);
    let context_str = put_str(&mut img, "u:object_r:default_prop:s0");
    let type_str = put_str(&mut img, "default");
    patch(&mut img, context_slot, context_str as u32);
    patch(&mut img, type_slot, type_str as u32);

    // Root node's PropertyEntry (name_offset / namelen / context_index /
    // type_index). The root itself carries no context or type.
    let root_entry = put_u32(&mut img, 0); // name_offset, patched below
    put_u32(&mut img, 0);                  // namelen
    put_u32(&mut img, u32::MAX);           // context_index = ~0
    put_u32(&mut img, u32::MAX);           // type_index = ~0
    let empty_str = put_str(&mut img, "");
    patch(&mut img, root_entry, empty_str as u32);

    // TrieNodeInternal for the root.
    let root_off = put_u32(&mut img, root_entry as u32); // property_entry
    put_u32(&mut img, 0);                                 // num_child_nodes
    put_u32(&mut img, 0);                                 // child_nodes
    put_u32(&mut img, 1);                                 // num_prefixes
    let prefix_array_slot = put_u32(&mut img, 0);          // patched below
    put_u32(&mut img, 0);                                 // num_exact_matches
    put_u32(&mut img, 0);                                 // exact_match_entries

    // The single prefix entry: namelen 0 means CheckPrefixMatch accepts it
    // for any remaining property name, resolving every name to context 0.
    let prefix_entry = put_u32(&mut img, empty_str as u32); // name_offset
    put_u32(&mut img, 0);                                   // namelen = 0
    put_u32(&mut img, 0);                                   // context_index
    put_u32(&mut img, 0);                                   // type_index
    let prefix_array = put_u32(&mut img, prefix_entry as u32);
    patch(&mut img, prefix_array_slot, prefix_array as u32);

    // Fill the header last: size must equal the file length (AOSP checks this).
    let size = img.len() as u32;
    patch(&mut img, 0, 1);               // current_version
    patch(&mut img, 4, 1);               // minimum_supported_version
    patch(&mut img, 8, size);            // size
    patch(&mut img, 12, contexts_off as u32);
    patch(&mut img, 16, types_off as u32);
    patch(&mut img, 20, root_off as u32);
    img
}

/// Build an Android 13/14 `prop_area` image (128 KiB, trie layout) with a set
/// of pre-loaded properties.
///
/// Layout (bionic system_properties/prop_area.cpp + prop_info.h), all offsets
/// relative to `data_` = file offset 0x80:
///   header (0x80 bytes): bytes_used, serial, magic=0x504f5250 ("PROP"),
///                        version=0xfc6ed0ab, reserved.
///   prop_trie_node (20 bytes + name + NUL):
///       +0  namelen(u32), +4 prop, +8 left, +12 right, +16 children, +20 name
///   prop_info (96 bytes, sizeof asserted by bionic):
///       +0  serial(u32) = valuelen<<24 for short values, +4 value[92], +96 name
///   root trie node lives at data_+0; first allocation begins at data_+112
///   (20-byte node rounded + 92-byte value/dirty backup).
fn build_prop_area_with(props: &[(&str, &str)]) -> Vec<u8> {
    const AREA_SIZE: usize = 128 * 1024;
    const HEADER: usize = 0x80;
    const DATA_START: usize = 112; // sizeof(prop_trie_node)=20 aligned + 92 backup
    let mut img = vec![0u8; AREA_SIZE];

    // Allocation cursor into data_ (relative offsets).
    let mut cursor = DATA_START;

    // Root node at data_+0 is all zero (namelen=0, children later).
    // Insert each property into the hybrid trie. Each '.'-delimited token is a
    // level; siblings at a level form a BST keyed by cmp_prop_name.
    for &(key, value) in props {
        let tokens: Vec<&str> = key.split('.').collect();
        // `parent_child_off` is the offset of the field holding this level's
        // BST root: root.children for level 0, else prev_node.children.
        let mut holder_off: usize = 0; // root node at offset 0; children field at +16
        let mut level = 0usize;
        for tok in &tokens {
            // Read current BST-root offset from holder.children field.
            let child_field = holder_off + 16;
            let bst_root = u32::from_le_bytes(
                img[HEADER + child_field..HEADER + child_field + 4]
                    .try_into()
                    .unwrap(),
            ) as usize;

            let node_off = if bst_root == 0 {
                // Allocate a new trie node for this token and make it the BST root.
                let size = 20 + tok.len() + 1;
                let off = cursor;
                cursor = (cursor + size + 3) & !3;
                assert!(HEADER + cursor <= AREA_SIZE, "prop_area overflow");
                img[HEADER + child_field..HEADER + child_field + 4]
                    .copy_from_slice(&(off as u32).to_le_bytes());
                // Write node header: namelen, name at +20.
                write_trie_node(&mut img, off, tok);
                off
            } else {
                // Walk/insert into the BST at this level.
                insert_bst(&mut img, bst_root, tok, &mut cursor, AREA_SIZE)
            };

            if level + 1 == tokens.len() {
                // Leaf token: attach a prop_info holding the full key + value.
                let full = key.as_bytes();
                let info_size = 96 + full.len() + 1;
                let info_off = cursor;
                cursor = (cursor + info_size + 3) & !3;
                assert!(HEADER + cursor <= AREA_SIZE, "prop_area overflow");
                // serial = valuelen << 24 (short value).
                img[HEADER + info_off..HEADER + info_off + 4]
                    .copy_from_slice(&((value.len() as u32) << 24).to_le_bytes());
                // value at +4.
                img[HEADER + info_off + 4..HEADER + info_off + 4 + value.len()]
                    .copy_from_slice(value.as_bytes());
                // name at +96.
                img[HEADER + info_off + 96..HEADER + info_off + 96 + full.len()]
                    .copy_from_slice(full);
                // node.prop = info_off (field at +4).
                img[HEADER + node_off + 4..HEADER + node_off + 8]
                    .copy_from_slice(&(info_off as u32).to_le_bytes());
            }
            holder_off = node_off;
            level += 1;
        }
    }

    img[0..4].copy_from_slice(&(cursor as u32).to_le_bytes()); // bytes_used
    img[4..8].copy_from_slice(&1u32.to_le_bytes()); // serial (one generation)
    img[8..12].copy_from_slice(&0x504f_5250u32.to_le_bytes()); // magic "PROP"
    // bionic prop_area.cpp: PROP_AREA_VERSION = 0xfc6ed0ab (verified from AOSP
    // source). map_fd_ro rejects the area unless magic AND version both match.
    img[12..16].copy_from_slice(&0xfc6e_d0abu32.to_le_bytes()); // version
    img
}

/// Compare a token against a trie node's stored name (bionic cmp_prop_name):
/// shorter < longer, then memcmp.
/// bionic cmp_prop_name(one=tok, two=stored): returns cmp(tok, stored).
fn cmp_node_name(img: &[u8], node_off: usize, tok: &str) -> i32 {
    const H: usize = 0x80;
    let namelen = u32::from_le_bytes(img[H + node_off..H + node_off + 4].try_into().unwrap()) as usize;
    // one_len < two_len -> -1; one_len > two_len -> +1 (then memcmp).
    if tok.len() < namelen {
        return -1;
    }
    if tok.len() > namelen {
        return 1;
    }
    let stored = &img[H + node_off + 20..H + node_off + 20 + namelen];
    match tok.as_bytes().cmp(stored) {
        std::cmp::Ordering::Less => -1,
        std::cmp::Ordering::Equal => 0,
        std::cmp::Ordering::Greater => 1,
    }
}

fn write_trie_node(img: &mut [u8], off: usize, name: &str) {
    const H: usize = 0x80;
    img[H + off..H + off + 4].copy_from_slice(&(name.len() as u32).to_le_bytes());
    img[H + off + 20..H + off + 20 + name.len()].copy_from_slice(name.as_bytes());
}

/// Insert `tok` into the BST rooted at `root_off` (a prop_trie_node). Returns
/// the offset of the matching node. left=+8, right=+12.
fn insert_bst(
    img: &mut [u8],
    root_off: usize,
    tok: &str,
    cursor: &mut usize,
    area_size: usize,
) -> usize {
    const H: usize = 0x80;
    let mut cur = root_off;
    loop {
        let cmp = cmp_node_name(img, cur, tok);
        if cmp == 0 {
            return cur;
        }
        // cmp_node_name returns bionic's cmp(tok, stored): <0 -> left, >0 -> right.
        let field = if cmp < 0 { cur + 8 } else { cur + 12 }; // left / right
        let next = u32::from_le_bytes(img[H + field..H + field + 4].try_into().unwrap()) as usize;
        if next != 0 {
            cur = next;
            continue;
        }
        let size = 20 + tok.len() + 1;
        let off = *cursor;
        *cursor = (*cursor + size + 3) & !3;
        assert!(H + *cursor <= area_size, "prop_area overflow");
        write_trie_node(img, off, tok);
        img[H + field..H + field + 4].copy_from_slice(&(off as u32).to_le_bytes());
        return off;
    }
}

fn build_prop_area() -> Vec<u8> {
    // ro.zygote selects which init.<arch>.rc defines the zygote services. The
    // real image ships init.zygote64_32.rc; without this property init cannot
    // expand `import /system/etc/init/hw/init.${ro.zygote}.rc` and never loads
    // the zygote service definition, stalling the boot after early-init.
    // The remaining properties are the values that `wait_for_prop` in init.rc
    // expects from daemons absent in the synthetic guest (apexd, KeyMint,
    // odsign, bpf loader); seeding them keeps any property trigger satisfied.
    build_prop_area_with(&[
        ("ro.zygote", "zygote64_32"),
        ("apexd.status", "activated"),
        ("keystore.module_hash.sent", "true"),
        ("ro.casefolding.adjusted", "1"),
        ("odsign.key.done", "1"),
        ("odsign.verification.done", "1"),
        ("kcmdline.loaded", "1"),
        ("bpf.progs_loaded", "1"),
        ("arm64.memtag.bootctl_loaded", "1"),
        // BootMonitor's WaitForProperty("sys.boot_completed","1") would
        // otherwise ppoll forever in the synthetic guest.
        ("sys.boot_completed", "1"),
    ])
}

#[cfg(test)]
mod prop_area_tests {
    use super::*;

    // Mirror bionic's find_prop_trie_node + traverse_trie + read to verify our
    // serialized trie can be walked exactly as __system_property_get would.
    fn get(img: &[u8], key: &str) -> Option<String> {
        const H: usize = 0x80;
        let mut cur = 0usize; // root node
        for tok in key.split('.') {
            let children = u32::from_le_bytes(img[H + cur + 16..H + cur + 20].try_into().unwrap()) as usize;
            if children == 0 { return None; }
            // BST search at this level.
            let mut node = children;
            loop {
                let namelen = u32::from_le_bytes(img[H + node..H + node + 4].try_into().unwrap()) as usize;
                let stored = &img[H + node + 20..H + node + 20 + namelen];
                // bionic cmp_prop_name: length first, then memcmp.
                let ord = if tok.len() < namelen {
                    std::cmp::Ordering::Less
                } else if tok.len() > namelen {
                    std::cmp::Ordering::Greater
                } else {
                    tok.as_bytes().cmp(stored)
                };
                if ord.is_eq() { break; }
                let field = if ord.is_lt() { node + 8 } else { node + 12 }; // tok<stored -> left, else right
                let next = u32::from_le_bytes(img[H + field..H + field + 4].try_into().unwrap()) as usize;
                if next == 0 { return None; }
                node = next;
            }
            cur = node;
        }
        let prop = u32::from_le_bytes(img[H + cur + 4..H + cur + 8].try_into().unwrap()) as usize;
        if prop == 0 { return None; }
        let serial = u32::from_le_bytes(img[H + prop..H + prop + 4].try_into().unwrap());
        let vlen = (serial >> 24) as usize;
        let name_len = key.len();
        let value = &img[H + prop + 4..H + prop + 4 + vlen];
        let name = &img[H + prop + 96..H + prop + 96 + name_len];
        assert_eq!(name, key.as_bytes(), "prop_info.name must be the full key");
        Some(String::from_utf8_lossy(value).into_owned())
    }

    #[test]
    fn built_prop_area_roundtrips_via_bionic_traversal() {
        let img = build_prop_area_with(&[
            ("ro.zygote", "zygote64_32"),
            ("ro.build.type", "userdebug"),
            ("apexd.status", "ready"),
        ]);
        assert_eq!(get(&img, "ro.zygote").as_deref(), Some("zygote64_32"));
        assert_eq!(get(&img, "ro.build.type").as_deref(), Some("userdebug"));
        assert_eq!(get(&img, "apexd.status").as_deref(), Some("ready"));
        assert_eq!(get(&img, "ro.missing"), None);
    }

    // Mirror bionic's prop_area::add() on the injected image: walk the trie
    // (alloc_if_needed=true) and check bytes_used_ has room. Returns false for
    // exactly the cases bionic logs "__system_property_add failed: add failed".
    fn add_mirror(img: &mut [u8], key: &str, value: &str) -> bool {
        const H: usize = 0x80;
        const AREA: usize = 128 * 1024 - H; // pa_data_size_
        fn align4(v: usize) -> usize { (v + 3) & !3 }
        fn alloc(_img: &mut [u8], bytes_used: &mut u32, size: usize) -> Option<usize> {
            let aligned = align4(size);
            if *bytes_used as usize + aligned > AREA { return None; }
            let off = *bytes_used as usize;
            *bytes_used += aligned as u32;
            Some(off)
        }
        let mut bytes_used = u32::from_le_bytes(img[0..4].try_into().unwrap());
        let mut cur = 0usize; // root node at data_+0 (children at +16)
        let toks: Vec<&str> = key.split('.').collect();
        for tok in &toks {
            let child_field = cur + 16;
            let mut bst = u32::from_le_bytes(img[H + child_field..H + child_field + 4].try_into().unwrap()) as usize;
            if bst == 0 {
                let size = 20 + tok.len() + 1;
                let Some(off) = alloc(img, &mut bytes_used, size) else { img[0..4].copy_from_slice(&bytes_used.to_le_bytes()); return false; };
                img[H + child_field..H + child_field + 4].copy_from_slice(&(off as u32).to_le_bytes());
                write_trie_node(img, off, tok);
                bst = off;
            }
            // find_prop_trie_node(BST, tok, alloc)
            let mut node = bst;
            loop {
                let namelen = u32::from_le_bytes(img[H + node..H + node + 4].try_into().unwrap()) as usize;
                let stored = img[H + node + 20..H + node + 20 + namelen].to_vec();
                let ord = if tok.len() < namelen { std::cmp::Ordering::Less }
                          else if tok.len() > namelen { std::cmp::Ordering::Greater }
                          else { tok.as_bytes().cmp(&stored) };
                if ord.is_eq() { cur = node; break; }
                let field = if ord.is_lt() { node + 8 } else { node + 12 };
                let next = u32::from_le_bytes(img[H + field..H + field + 4].try_into().unwrap()) as usize;
                if next == 0 {
                    let size = 20 + tok.len() + 1;
                    let Some(off) = alloc(img, &mut bytes_used, size) else { img[0..4].copy_from_slice(&bytes_used.to_le_bytes()); return false; };
                    write_trie_node(img, off, tok);
                    img[H + field..H + field + 4].copy_from_slice(&(off as u32).to_le_bytes());
                    cur = off;
                    break;
                }
                node = next;
            }
        }
        // leaf: new_prop_info if prop offset is 0
        let prop_field = cur + 4;
        let prop = u32::from_le_bytes(img[H + prop_field..H + prop_field + 4].try_into().unwrap());
        if prop == 0 {
            let size = 96 + key.len() + 1;
            let Some(off) = alloc(img, &mut bytes_used, size) else { img[0..4].copy_from_slice(&bytes_used.to_le_bytes()); return false; };
            img[H + prop_field..H + prop_field + 4].copy_from_slice(&(off as u32).to_le_bytes());
            img[H + off..H + off + 4].copy_from_slice(&((value.len() as u32) << 24).to_le_bytes());
            img[H + off + 4..H + off + 4 + value.len()].copy_from_slice(value.as_bytes());
            img[H + off + 96..H + off + 96 + key.len()].copy_from_slice(key.as_bytes());
        }
        img[0..4].copy_from_slice(&bytes_used.to_le_bytes());
        true
    }

    #[test]
    fn injected_area_accepts_all_build_prop_names() {
        // These are the exact names bionic failed to add in the real-image run.
        let failing = [
            "ro.build.version.known_codenames",
            "ro.build.version.release_or_preview_display",
            "ro.build.version.sdk_full",
            "ro.lineage.device",
            "ro.netflix.bsp_rev",
            "ro.nfc.port",
            "ro.postinstall.fstab.prefix",
            "ro.product.locale",
            "ro.qualcomm.cabl",
            "ro.system.build.uuid",
            "ro.system.build.version.sdk_full",
            "ro.system.product.cpu.abilist",
            "ro.system.product.cpu.abilist32",
            "ro.wifi.channels",
        ];
        let mut img = build_prop_area();
        for name in failing {
            assert!(add_mirror(&mut img, name, "x"), "add failed for {name}");
            assert_eq!(get(&img, name).as_deref(), Some("x"), "get failed for {name}");
        }
    }
}
