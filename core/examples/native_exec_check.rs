//! Real native-execution smoke test for the iDroid-style path.
//!
//! Cross-compile to aarch64-unknown-linux-gnu and run under qemu-aarch64-static:
//!
//!   cargo build --release --target aarch64-unknown-linux-gnu --example native_exec_check
//!   qemu-aarch64-static -L /usr/aarch64-linux-gnu \
//!       target/aarch64-unknown-linux-gnu/release/examples/native_exec_check
//!
//! Two things must pass for the "native execution + userspace syscall interception"
//! architecture (the one iDroid uses to boot iOS to the Home Screen) to be viable:
//!
//!   1. Runtime codegen actually executes: write machine code into an RX page,
//!      call it, and get the expected value back (jit::selfcheck).
//!   2. An `svc #0` site can be rewritten into a register-transparent branch to
//!      a userspace dispatcher, then return to the next instruction (native::plan).

use graft_core::jit;
use graft_core::native::{self, Region};

fn main() {
    // (1) Can this host execute runtime-generated AArch64 code?
    let (backend, result) = jit::selfcheck();
    println!("jit backend = {:?}, selfcheck = {:?}", backend, result);

    // (2) Can we rewrite svc #0 into a userspace trampoline and verify it?
    //     movz w0,#7 ; svc #0 ; movz w0,#9 ; ret
    let code: Vec<u8> = [
        0x528000e0u32, // movz w0, #7
        0xd4000001u32, // svc #0   <- the interception site
        0x52800120u32, // movz w0, #9
        0xd65f03c0u32, // ret
    ]
    .iter()
    .flat_map(|w| w.to_le_bytes())
    .collect();
    let regions = [Region { vaddr: 0x4000, bytes: &code }];
    let base = native::default_stub_base(&regions);
    let dispatch = 0x10_0000u64; // arbitrary: embedded as a 64-bit literal
    let plan = match native::plan(&regions, base, dispatch) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("native::plan failed: {e}");
            std::process::exit(2);
        }
    };
    let mut patched = code.clone();
    plan.apply(0, &mut patched);

    let svc_gone = native::scan(0x4000, &patched).is_empty();
    let sites_ok = plan.verify(0, &patched);
    let stubs_ok = plan.verify_stubs(dispatch);
    println!(
        "native rewrite: {} sites, svc_eliminated={}, patches_ok={}, stubs_ok={}",
        plan.len(),
        svc_gone,
        sites_ok,
        stubs_ok
    );

    let jit_ok = result == Some(42);
    let native_ok = plan.len() == 1 && svc_gone && sites_ok && stubs_ok;

    if jit_ok && native_ok {
        println!("PASS: native execution path is live on this host");
    } else {
        println!("FAIL: jit_ok={jit_ok} native_ok={native_ok}");
        std::process::exit(1);
    }
}
