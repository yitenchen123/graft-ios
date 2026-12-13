//! End-to-end check of the exact FFI path the App calls: native_boot_probe().
use std::env;
fn main() {
    let path = env::args().nth(1).unwrap_or_default();
    let r = graft_core::native_boot::native_boot_probe(&path);
    println!("ok={} image_executed={} image_output={:?} program={} svc_sites={} guest_write={:?}",
             r.ok, r.image_executed, r.image_output, r.program, r.svc_sites, r.guest_write);
    println!("reason={}", r.reason);
    if r.image_executed && !r.image_output.is_empty() {
        println!("PASS: native_boot_probe executed a real image ELF via userspace kernel");
    } else {
        println!("FAIL: probe did not execute image ELF");
        std::process::exit(1);
    }
}
