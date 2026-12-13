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

fn main() {
    let is_arm64 = cfg!(target_arch = "aarch64");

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
    let wd_secs: u64 = std::env::var("GRAFT_WD_SECS")
        .ok().and_then(|s| s.parse().ok()).unwrap_or(5);
    let done = Arc::new(AtomicBool::new(false));
    if wd_secs > 0 {
        let done_w = done.clone();
        std::thread::spawn(move || {
            let mut last = 0usize;
            let mut tick = 0u64;
            while !done_w.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_secs(wd_secs));
                tick += 1;
                let (steps, entries, log) = kernel_progress_snapshot();
                let new_bytes = if log.len() > last { &log[last..] } else { &[] };
                last = log.len();
                let text = String::from_utf8_lossy(new_bytes);
                eprintln!("[wd] tick={} steps={} entries={} log_total={}",
                          tick, steps, entries, log.len());
                if !text.is_empty() {
                    eprintln!("[wd] --- kernel printk since last tick ---\n{}", text);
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
