//! REAL kernel boot probe — runs the self-built Android UML/Darwin vmlinux on
//! an AArch64 host (Apple Silicon / iPhone-class CPU). This is the honest
//! end-to-end test: it maps + relocates the kernel, then calls its `main()` on
//! a pthread and drives guest execution through the interpreter bridge.
//!
//! On x86 hosts we print an explicit SKIP (AArch64 code cannot execute there).
//! On AArch64 we print the REAL KernelBootReport so the result is factual:
//! how many guest entries/steps ran, the exit code, and whether boot_completed
//! was ever observed. Nothing here is fabricated.

use graft_core::kernel::boot_kernel;
use std::path::PathBuf;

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

    let report = boot_kernel(&bytes, &rootfs);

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
