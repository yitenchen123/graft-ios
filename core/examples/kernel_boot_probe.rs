//! REAL kernel boot probe — runs the self-built Android UML/Darwin vmlinux on
//! an AArch64 host (Apple Silicon / iPhone-class CPU). This is the honest
//! end-to-end test: it maps + relocates the kernel, then calls its `main()` on
//! a pthread and drives guest execution through the interpreter bridge.
//!
//! On x86 hosts we print an explicit SKIP (AArch64 code cannot execute there).
//! On AArch64 we print the REAL KernelBootReport so the result is factual:
//! how many guest entries/steps ran, the exit code, and whether boot_completed
//! was ever observed. Nothing here is fabricated.

use graft_core::kernel::{boot_kernel, kernel_progress_snapshot};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

// When the guest stops taking timer interrupts the kernel cannot report where
// it is, so sample the host CPU instead: walk this task's Mach threads and
// read the arm64 register state of whichever one is executing kernel code.
#[cfg(all(target_arch = "aarch64", target_vendor = "apple"))]
mod mach_sample {
    #[repr(C)]
    pub struct ArmThreadState64 {
        pub x: [u64; 29],
        pub fp: u64,
        pub lr: u64,
        pub sp: u64,
        pub pc: u64,
        pub cpsr: u32,
        pub flags: u32,
    }

    extern "C" {
        static mach_task_self_: u32;
        fn task_threads(task: u32, list: *mut *mut u32, count: *mut u32) -> i32;
        fn thread_get_state(thread: u32, flavor: i32, state: *mut u32, count: *mut u32) -> i32;
        fn vm_deallocate(task: u32, address: usize, size: usize) -> i32;
    }

    const ARM_THREAD_STATE64: i32 = 6;
    const ARM_THREAD_STATE64_COUNT: u32 = 68;

    /// Print the pc/sp/lr of every thread currently executing the kernel image.
    pub fn sample(lo: u64, hi: u64) {
        let mut list: *mut u32 = std::ptr::null_mut();
        let mut count = 0u32;
        let mut found = 0;
        unsafe {
            if task_threads(mach_task_self_, &mut list, &mut count) != 0 { return }
            for index in 0..count as usize {
                let thread = *list.add(index);
                let mut state: ArmThreadState64 = std::mem::zeroed();
                let mut size = ARM_THREAD_STATE64_COUNT;
                let kr = thread_get_state(thread, ARM_THREAD_STATE64,
                                          &mut state as *mut ArmThreadState64 as *mut u32,
                                          &mut size);
                if kr == 0 && state.pc >= lo && state.pc < hi {
                    found += 1;
                    eprintln!("[wd] kernel-thread pc={:#x} sp={:#x} lr={:#x} fp={:#x}",
                              state.pc, state.sp, state.lr, state.fp);
                    // The kernel stack above sp still holds the caller chain:
                    // print the words that look like image return addresses.
                    let mut at = state.sp & !7;
                    let end = (state.sp + 0x300) & !7;
                    let mut words = String::new();
                    while at < end {
                        let word = std::ptr::read_volatile(at as *const u64);
                        if word >= lo && word < hi {
                            words.push_str(&format!(" +{:#x}={:#x}", at - state.sp, word));
                        }
                        at += 8;
                    }
                    if !words.is_empty() { eprintln!("[wd]   stack:{}\n", words) }
                }
            }
            vm_deallocate(mach_task_self_, list as usize, count as usize * 4);
        }
        if found == 0 { eprintln!("[wd] kernel-thread: none of {} threads is in the image", count) }
    }
}

// Read a symbol's link-time address straight out of the kernel's static
// symbol table. The image is mapped at its link address in this process, so
// that address is also a live host pointer into the running kernel.
#[cfg(target_arch = "aarch64")]
fn kernel_symbol(bytes: &[u8], want: &str) -> Option<u64> {
    let u16_at = |o: usize| -> Option<u16> { Some(u16::from_le_bytes(bytes.get(o..o + 2)?.try_into().ok()?)) };
    let u32_at = |o: usize| -> Option<u32> { Some(u32::from_le_bytes(bytes.get(o..o + 4)?.try_into().ok()?)) };
    let u64_at = |o: usize| -> Option<u64> { Some(u64::from_le_bytes(bytes.get(o..o + 8)?.try_into().ok()?)) };

    if bytes.get(..4)? != b"\x7fELF".as_slice() || bytes.get(4)? != &2 { return None; }
    let shoff = u64_at(0x28)? as usize;
    let shentsize = u16_at(0x3a)? as usize;
    let shnum = u16_at(0x3c)? as usize;
    for index in 0..shnum {
        let sh = shoff + index * shentsize;
        if u32_at(sh + 4)? != 2 { continue }              // SHT_SYMTAB
        let offset = u64_at(sh + 0x18)? as usize;
        let size = u64_at(sh + 0x20)? as usize;
        let str_sh = shoff + u32_at(sh + 0x28)? as usize * shentsize;
        let str_off = u64_at(str_sh + 0x18)? as usize;
        let str_size = u64_at(str_sh + 0x20)? as usize;
        let strs = bytes.get(str_off..str_off.checked_add(str_size)?)?;
        let entsize = match u64_at(sh + 0x38)? as usize { 0 => 24, v => v };
        let mut entry = 0usize;
        while entry + 24 <= size {
            let sym = offset + entry;
            let name_off = u32_at(sym)? as usize;
            if let Some(tail) = strs.get(name_off..) {
                let end = tail.iter().position(|&c| c == 0).unwrap_or(tail.len());
                if &tail[..end] == want.as_bytes() { return u64_at(sym + 8) }
            }
            entry += entsize;
        }
    }
    None
}

// The kernel's printk ring holds every message, including those the host
// console hook never saw. Records are NUL-separated printable runs.
#[cfg(target_arch = "aarch64")]
fn ring_text(buf: &[u8]) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for &c in buf {
        match c {
            b'\n' | 0 => {
                let line = cur.trim_end();
                if line.trim().len() >= 8 { out.push(line.to_string()) }
                cur.clear();
            }
            0x20..=0x7e => cur.push(c as char),
            _ => cur.clear(),
        }
    }
    let line = cur.trim_end();
    if line.trim().len() >= 8 { out.push(line.to_string()) }
    out
}

// Field offsets from this build's DWARF. current->thread.regs.gp[] is the
// arm64 register file saved by the last trap: gp[30]=lr, gp[31]=sp, gp[32]=pc.
#[cfg(target_arch = "aarch64")]
const TASK_STATE_OFF: u64 = 0x10;
#[cfg(target_arch = "aarch64")]
const TASK_PID_OFF: u64 = 0x470;
#[cfg(target_arch = "aarch64")]
const TASK_COMM_OFF: u64 = 0x620;
#[cfg(target_arch = "aarch64")]
const TASK_REGS_OFF: u64 = 0xa20;
#[cfg(target_arch = "aarch64")]
const REGS_IS_USER_OFF: u64 = 0x138;

#[cfg(target_arch = "aarch64")]
fn dump_current_task(cpu_tasks: u64) {
    let task = unsafe { std::ptr::read_volatile(cpu_tasks as *const u64) };
    if task == 0 { return }
    let read64 = |at: u64| unsafe { std::ptr::read_volatile(at as *const u64) };
    let read32 = |at: u64| unsafe { std::ptr::read_volatile(at as *const u32) };
    let comm = unsafe {
        let bytes = std::slice::from_raw_parts((task + TASK_COMM_OFF) as *const u8, 16);
        let end = bytes.iter().position(|&c| c == 0).unwrap_or(bytes.len());
        String::from_utf8_lossy(&bytes[..end]).to_string()
    };
    eprintln!("[wd] current={}({}) state={} user={} pc={:#x} sp={:#x} lr={:#x}",
        read32(task + TASK_PID_OFF) as i32, comm,
        read32(task + TASK_STATE_OFF), read32(task + TASK_REGS_OFF + REGS_IS_USER_OFF),
        read64(task + TASK_REGS_OFF + 0x100),
        read64(task + TASK_REGS_OFF + 0xf8),
        read64(task + TASK_REGS_OFF + 0xf0));
}

// struct clocksource.name is at +0x38; curr_clocksource says which time base
// the guest's timekeeping is actually using.
#[cfg(target_arch = "aarch64")]
fn clocksource_name(sym: u64) -> String {
    let cs = unsafe { std::ptr::read_volatile(sym as *const u64) };
    if cs == 0 { return String::from("<none>") }
    let name = unsafe { std::ptr::read_volatile((cs + 0x38) as *const u64) };
    if name == 0 { return String::from("<unreadable>") }
    let mut bytes = Vec::new();
    for index in 0..32u64 {
        let c = unsafe { std::ptr::read_volatile((name + index) as *const u8) };
        if c == 0 { break }
        bytes.push(c);
    }
    String::from_utf8_lossy(&bytes).to_string()
}

// struct ubd: file@0x0, fd@0x10, size@0x18. A zero size or a negative fd means
// the block device never really attached the host image, which would explain
// erofs failing to find its superblock without any I/O error.
#[cfg(target_arch = "aarch64")]
fn dump_ubd(sym: u64) {
    // ubd_devs is an array of structs, so its address is ubd_devs[0].
    let base = sym;
    let file = unsafe { std::ptr::read_volatile((base + 0x0) as *const u64) };
    let fd = unsafe { std::ptr::read_volatile((base + 0x10) as *const i32) };
    let size = unsafe { std::ptr::read_volatile((base + 0x18) as *const u64) };
    let mut path = String::new();
    if file != 0 {
        for index in 0..64u64 {
            let c = unsafe { std::ptr::read_volatile((file + index) as *const u8) };
            if c == 0 { break }
            path.push(c as char);
        }
    }
    eprintln!("[wd] ubd0 file='{}' fd={} size={}", path, fd, size);
}

// Call the kernel's own host-layer os_file_size() on the guest image path, so
// a zero ubd size can be pinned on that helper instead of the block layer.
#[cfg(target_arch = "aarch64")]
fn probe_os_file_size(sym: u64, path: &str) {
    let Ok(path) = std::ffi::CString::new(path) else { return };
    let mut size: u64 = 0;
    let f: extern "C" fn(*const std::os::raw::c_char, *mut u64) -> i32 =
        unsafe { std::mem::transmute(sym as *const ()) };
    let rc = f(path.as_ptr(), &mut size);
    eprintln!("[wd] os_file_size -> rc={} size={}", rc, size);
}

// EROFS superblock magic (EROFS_SUPER_MAGIC_V1) sits 1024 bytes into block 0.
// If the ubd read really landed in guest RAM, that page is somewhere in the
// guest-RAM window; if it is nowhere, the host read wrote into the wrong place.
#[cfg(target_arch = "aarch64")]
fn scan_guest_ram_for_erofs(base: u64, len: u64) {
    const MAGIC: u32 = 0xe0f5_e1e2;
    let mut page = base;
    let end = base + len;
    let mut hits = 0;
    while page + 2048 < end {
        let at = (page + 1024) as *const u32;
        let word = unsafe { std::ptr::read_volatile(at) };
        if word == MAGIC {
            hits += 1;
            let mut hex = String::new();
            for index in 0..16u64 {
                let c = unsafe { std::ptr::read_volatile((at as u64 + index) as *const u8) };
                hex.push_str(&format!("{:02x}", c));
            }
            eprintln!("[wd] erofs superblock found at page={:#x} head={}", page, hex);
            if hits >= 3 { break }
        }
        page += 4096;
    }
    eprintln!("[wd] erofs scan: {} page(s) carry the magic", hits);
}

// Replay the read ubd would issue, into a host buffer the probe owns: if the
// magic shows up here, the host pread path works and ubd's own buffer is the
// problem; if not, the read path itself returns nothing.
#[cfg(target_arch = "aarch64")]
fn replay_ubd_read(sym: u64) {
    extern "C" {
        fn pread(fd: i32, buf: *mut u8, n: usize, off: i64) -> isize;
        fn dlsym(handle: *mut std::ffi::c_void, sym: *const i8) -> *mut std::ffi::c_void;
    }
    #[cfg(target_vendor = "apple")]
    extern "C" { fn __error() -> *mut i32; }
    #[cfg(not(target_vendor = "apple"))]
    extern "C" { fn __errno_location() -> *mut i32; }
    let mut buf = vec![0x5au8; 4096];
    let resolved = unsafe { dlsym(std::ptr::null_mut(), b"pread\0".as_ptr() as *const i8) };
    eprintln!("[wd] dlsym(\"pread\")={:#x}", resolved as usize);
    let n_libc = unsafe { pread(8, buf.as_mut_ptr(), buf.len(), 0) };
    let err_libc = unsafe {
        #[cfg(target_vendor = "apple")] { *__error() }
        #[cfg(not(target_vendor = "apple"))] { *__errno_location() }
    };
    let magic_libc = u32::from_le_bytes([buf[1024], buf[1025], buf[1026], buf[1027]]);
    eprintln!("[wd] libc pread fd=8 n={} errno={} magic@1024={:#x}", n_libc, err_libc, magic_libc);

    buf.fill(0x5a);
    let f: extern "C" fn(i32, *mut u8, usize, u64) -> isize =
        unsafe { std::mem::transmute(sym as *const ()) };
    let n = f(8, buf.as_mut_ptr(), buf.len(), 0);
    let magic = u32::from_le_bytes([buf[1024], buf[1025], buf[1026], buf[1027]]);
    eprintln!("[wd] os_pread_file fd=8 n={} magic@1024={:#x} first={:#x}",
              n, magic,
              u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]));
}

fn main() {
    let is_arm64 = cfg!(target_arch = "aarch64");
    // The guest clock only advances when SIGALRM is taken on the thread that
    // owns the virtual CPU. A delivery to any other host thread is recorded
    // and left for that CPU's next checkpoint, which a kernel-side spin never
    // reaches. Keep the probe's own threads (and the ones it spawns) out of
    // the way; the carrier installs its own mask.
    #[cfg(all(target_arch = "aarch64", target_vendor = "apple"))]
    unsafe {
        extern "C" { fn pthread_sigmask(how: i32, set: *const u32, old: *mut u32) -> i32; }
        let mask: u32 = 1 << (14 - 1); // Darwin sigset_t is a u32; SIGALRM is 14
        pthread_sigmask(1 /* SIG_BLOCK */, &mask, std::ptr::null_mut());
    }
    #[cfg(all(target_arch = "aarch64", not(target_vendor = "apple")))]
    unsafe {
        extern "C" { fn pthread_sigmask(how: i32, set: *const u8, old: *mut u8) -> i32; }
        // Linux sigset_t is 128 bytes; SIGALRM is 14 on both platforms.
        let mut mask = [0u8; 128];
        mask[(14 - 1) / 8] |= 1 << ((14 - 1) % 8);
        pthread_sigmask(1 /* SIG_BLOCK */, mask.as_ptr(), std::ptr::null_mut());
    }

    // Locate the kernel: explicit arg > GRAFT_VMLINUX env > known CI paths.
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(a) = std::env::args().nth(1) { candidates.push(PathBuf::from(a)); }
    if let Ok(p) = std::env::var("GRAFT_VMLINUX") { candidates.push(PathBuf::from(p)); }
    candidates.push(PathBuf::from("/tmp/vmlinux"));
    candidates.push(PathBuf::from("../app/Graft/Resources/vmlinux.bin"));
    let kernel = candidates.into_iter().find(|p| p.exists());

    let Some(kernel) = kernel else {
        println!("SKIP: no vmlinux supplied (arg / GRAFT_VMLINUX / /tmp/vmlinux)");
        return;
    };

    if !is_arm64 {
        println!("SKIP: host is not aarch64 — cannot execute AArch64 kernel code");
        println!("kernel={} size={}", kernel.display(),
                 std::fs::metadata(&kernel).map(|m| m.len()).unwrap_or(0));
        return;
    }

    eprintln!("[probe] loading kernel {}", kernel.display());
    let bytes = match std::fs::read(&kernel) {
        Ok(b) => b,
        Err(e) => { println!("FAIL: read kernel: {}", e); return }
    };
    eprintln!("[probe] kernel size {} bytes — invoking main() on pthread", bytes.len());

    // Rootfs path is passed to the kernel cmdline; the real init lives in the
    // EROFS image the user imported. A placeholder path is still informative.
    let rootfs = std::env::var("GRAFT_ROOTFS")
        .unwrap_or_else(|_| "erofs://system.erofs".to_string());

    // Watchdog: the kernel main() enters the idle loop and never returns, so
    // boot_kernel blocks in pthread_join forever. Periodically dump the live
    // kernel printk buffer + guest progress so CI captures REAL boot output.
    // GRaft watchdog interval (seconds) is tunable; 0 disables it.
    #[cfg(target_arch = "aarch64")]
    let (log_buf, jiffies, cpu_tasks) = (kernel_symbol(&bytes, "__log_buf"),
                                         kernel_symbol(&bytes, "jiffies"),
                                         kernel_symbol(&bytes, "cpu_tasks"));
    #[cfg(target_arch = "aarch64")]
    let clocksource = kernel_symbol(&bytes, "curr_clocksource");
    #[cfg(target_arch = "aarch64")]
    let ubd_devs = kernel_symbol(&bytes, "ubd_devs");
    #[cfg(target_arch = "aarch64")]
    let os_file_size = kernel_symbol(&bytes, "os_file_size");
    #[cfg(target_arch = "aarch64")]
    let os_pread_file = kernel_symbol(&bytes, "os_pread_file");
    #[cfg(target_arch = "aarch64")]
    eprintln!("[probe] symbols: __log_buf={:x?} jiffies={:x?} cpu_tasks={:x?}",
              log_buf, jiffies, cpu_tasks);
    let wd_secs: u64 = std::env::var("GRAFT_WD_SECS")
        .ok().and_then(|s| s.parse().ok()).unwrap_or(5);
    let done = Arc::new(AtomicBool::new(false));
    if wd_secs > 0 {
        let done_w = done.clone();
        std::thread::spawn(move || {
            let mut last = 0usize;
            let mut tick = 0u64;
            // The ring wraps, so the physical tail is not always the newest
            // records. Collect every message that names a mount/root problem
            // once, in the order they are discovered.
            let mut seen: Vec<String> = Vec::new();
            while !done_w.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_secs(wd_secs));
                tick += 1;
                let (steps, entries, log) = kernel_progress_snapshot();
                let new_bytes = if log.len() > last { &log[last..] } else { &[] };
                last = log.len();
                let text = String::from_utf8_lossy(new_bytes);
                eprintln!("[wd] tick={} steps={} entries={} log_total={}",
                          tick, steps, entries, log.len());
                // One pass over guest RAM: is the image's superblock there?
                #[cfg(target_arch = "aarch64")]
                if tick == 2 {
                    scan_guest_ram_for_erofs(0xc01c0_0000, 0x7e60_0000);
                }
                if tick == 3 {
                    if let Some(at) = os_pread_file { replay_ubd_read(at) }
                    scan_guest_ram_for_erofs(0xc01c0_0000, 0x7e60_0000);
                }
                if !text.is_empty() {
                    eprintln!("[wd] --- kernel printk since last tick ---\n{}", text);
                }
                // The host console hook only sees writes that reached it; the
                // kernel's own printk ring is the ground truth while booting.
                #[cfg(target_arch = "aarch64")]
                {
                    if let Some(at) = jiffies {
                        let value = unsafe { std::ptr::read_volatile(at as *const u64) };
                        eprintln!("[wd] jiffies={}", value);
                    }
                    if let Some(at) = cpu_tasks { dump_current_task(at) }
                    if let Some(at) = clocksource {
                        eprintln!("[wd] clocksource={}", clocksource_name(at));
                    }
                    if let Some(at) = ubd_devs { dump_ubd(at) }
                    if let (Some(fs), Ok(root)) = (os_file_size, std::env::var("GRAFT_ROOTFS")) {
                        probe_os_file_size(fs, &root);
                    }
                    #[cfg(target_vendor = "apple")]
                    mach_sample::sample(0xc0000_0000, 0xc0200_0000);
                    if let Some(at) = log_buf {
                        let raw = unsafe { std::slice::from_raw_parts(at as *const u8, 0x20000) };
                        let lines = ring_text(raw);
                        if tick == 2 {
                            for line in &lines {
                                eprintln!("[ring-all] {}", line);
                            }
                        }
                        const KEYS: &[&str] = &["erofs", "ubd", "vfs", "mount", "failed",
                                                "error", "panic", "filesystem", "unknown-block"];
                        for line in &lines {
                            let low = line.to_ascii_lowercase();
                            if KEYS.iter().any(|k| low.contains(k)) && !seen.contains(line) {
                                eprintln!("[wd] ring| {}", line);
                                seen.push(line.clone());
                            }
                        }
                        eprintln!("[wd] --- kernel ring tail ({} lines) ---", lines.len());
                        for line in lines.iter().rev().take(20).rev() {
                            eprintln!("{}", line);
                        }
                    }
                }
            }
        });
    }

    let report = boot_kernel(&bytes, &rootfs);
    done.store(true, Ordering::SeqCst);

    println!("=== KERNEL BOOT REPORT ===");
    println!("{}", report.to_json());
    println!("ok={} boot_completed={} guest_entries={} steps={} exit={} shutdown={}",
             report.ok, report.boot_completed, report.guest_entries,
             report.steps, report.exit_code, report.shutdown);
    if !report.log.is_empty() {
        println!("--- kernel log (tail) ---");
        println!("{}", report.log);
    }
    if report.boot_completed {
        println!("PASS: kernel boot reached boot_completed");
    } else if report.guest_entries > 0 {
        println!("PARTIAL: kernel main() ran and guest executed {} entries / {} steps, but no boot_completed",
                 report.guest_entries, report.steps);
    } else {
        println!("FAIL: kernel main() did not reach guest execution (reason: {})", report.reason);
    }
}
