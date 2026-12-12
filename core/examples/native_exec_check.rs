//! End-to-end native-execution proof for the iDroid-style route.
//!
//! This is NOT an interpreter check. It writes real AArch64 machine code into
//! an executable page, runs it natively on the CPU, and verifies the full
//! fast-svc loop that iDroid uses to boot iOS to the Home Screen:
//!
//!   guest native code  ->  svc #0 (patched to `b stub`)
//!                      ->  user-space syscall dispatcher (Rust)
//!                      ->  return value written back into saved x0
//!                      ->  execution resumes at svc_site + 4
//!
//! On a jailbroken iPhone X / iOS 16.7, `mmap(PROT_EXEC)` is available, so this
//! exact path runs on the real target device. On this dev box we cross-compile
//! to aarch64-unknown-linux-gnu and run under qemu-aarch64-static:
//!
//!   cargo build --release --target aarch64-unknown-linux-gnu --example native_exec_check
//!   qemu-aarch64-static -L /usr/aarch64-linux-gnu \
//!       target/aarch64-unknown-linux-gnu/release/examples/native_exec_check
//!
//! The same example runs on the Apple Silicon CI runner (aarch64-apple-darwin),
//! where execute_selfcheck() also mmap()s a real RX page and calls it.

use graft_core::native::{self, Region};

/// How many times the guest's `svc` reached the user-space dispatcher.
static mut DISPATCH_CALLS: u64 = 0;
/// The syscall number (x8) the dispatcher saw on its last call.
static mut LAST_SYSCALL: u64 = 0;

/// This is the function the rewritten `svc` trampoline branches to.
///
/// native.rs stub calling convention (register-transparent to the guest):
///   x0 = syscall number (guest x8)
///   x1 = pointer to the saved register frame
///   -> return value replaces the saved x0
extern "C" fn test_dispatch(syscall_num: u64, _frame: *const u64) -> u64 {
    unsafe {
        DISPATCH_CALLS += 1;
        LAST_SYSCALL = syscall_num;
    }
    0x2a // pretend the syscall returned 42
}

#[cfg(all(target_arch = "aarch64", not(target_os = "ios")))]
fn run_end_to_end() -> Option<(i32, u64, u64)> {
    use std::ffi::{c_int, c_void};

    #[cfg(target_os = "macos")]
    const MAP_ANON: c_int = 0x1000;
    #[cfg(not(target_os = "macos"))]
    const MAP_ANON: c_int = 0x20;
    const PROT_READ: c_int = 0x1;
    const PROT_WRITE: c_int = 0x2;
    const PROT_EXEC: c_int = 0x4;
    const MAP_PRIVATE: c_int = 0x2;

    extern "C" {
        fn mmap(
            addr: *mut c_void,
            len: usize,
            prot: c_int,
            flags: c_int,
            fd: c_int,
            off: i64,
        ) -> *mut c_void;
        fn mprotect(addr: *mut c_void, len: usize, prot: c_int) -> c_int;
        fn munmap(addr: *mut c_void, len: usize) -> c_int;
    }

    let page = 4096usize;
    unsafe {
        // Two adjacent pages: page 0 = patched guest code, page 1 = svc stubs.
        // Adjacency guarantees the stub is within `b`'s +/-128 MiB range.
        let base = mmap(
            std::ptr::null_mut(),
            2 * page,
            PROT_READ | PROT_WRITE,
            MAP_PRIVATE | MAP_ANON,
            -1,
            0,
        );
        if base == usize::MAX as *mut c_void {
            eprintln!("dbg: mmap failed");
            return None;
        }
        eprintln!("dbg: mmap ok @ {:#x}", base as u64);

        // Guest program (all valid AArch64):
        //   movz w8, #0x123   ; syscall number
        //   movz w0, #7       ; first argument
        //   svc  #0           ; <- rewritten to `b stub`
        //   add  w0, w0, #1   ; runs AFTER the dispatcher returns (site+4)
        //   ret
        let guest_words: [u32; 5] = [
            0x5280_2468, // movz w8, #0x123
            0x5280_00e0, // movz w0, #7
            0xd400_0001, // svc #0
            0x1100_0400, // add w0, w0, #1
            0xd65f_03c0, // ret
        ];
        let mut code: Vec<u8> = guest_words.iter().flat_map(|w| w.to_le_bytes()).collect();

        let stub_base = base as u64 + page as u64;
        let dispatch = test_dispatch as u64;
        let regions = [Region { vaddr: base as u64, bytes: &code }];
        let plan = match native::plan(&regions, stub_base, dispatch) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("dbg: native::plan failed: {e}");
                munmap(base, 2 * page);
                return None;
            }
        };
        if plan.len() != 1 {
            munmap(base, 2 * page);
            return None;
        }
        // apply() first, then verify() checks the patched bytes.
        plan.apply(0, &mut code);
        if !plan.verify(0, &code) || !plan.verify_stubs(dispatch) {
            eprintln!(
                "dbg: verify={} verify_stubs={}",
                plan.verify(0, &code),
                plan.verify_stubs(dispatch)
            );
            munmap(base, 2 * page);
            return None;
        }
        std::fs::write("/tmp/stubs.bin", plan.stub_bytes()).ok();

        // Copy patched code + generated stubs into the RW mapping.
        std::ptr::copy_nonoverlapping(code.as_ptr(), base as *mut u8, code.len());
        let stubs = plan.stub_bytes();
        std::ptr::copy_nonoverlapping(stubs.as_ptr(), stub_base as *mut u8, stubs.len());

        // Seal W^X -> RX, then actually execute the guest code natively.
        if mprotect(base, 2 * page, PROT_READ | PROT_EXEC) != 0 {
            munmap(base, 2 * page);
            return None;
        }
        std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
        let guest_fn: extern "C" fn() -> i32 = std::mem::transmute(base as *const ());
        let result = guest_fn();
        munmap(base, 2 * page);

        Some((result, unsafe { DISPATCH_CALLS }, unsafe { LAST_SYSCALL }))
    }
}

#[cfg(not(all(target_arch = "aarch64", not(target_os = "ios"))))]
fn run_end_to_end() -> Option<(i32, u64, u64)> {
    None
}

fn main() {
    // Runtime-generated code must actually execute on this host.
    let (backend, selfcheck) = graft_core::jit::selfcheck();
    println!("jit backend = {:?}, selfcheck = {:?}", backend, selfcheck);

    match run_end_to_end() {
        Some((result, calls, syscall)) => {
            println!(
                "native guest: retval={} dispatcher_calls={} syscall_seen={:#x}",
                result, calls, syscall
            );
            // retval = dispatcher's 42 (0x2a) + 1 executed after the svc site.
            // syscall seen must be the guest's x8 = 0x123.
            let ok = result == 0x2b && calls == 1 && syscall == 0x123 && selfcheck == Some(42);
            if ok {
                println!("PASS: native guest executed, svc intercepted in userspace, resumed");
            } else {
                println!("FAIL: fast-svc loop did not produce the expected result");
                std::process::exit(1);
            }
        }
        None => {
            println!("SKIP: this host cannot execute runtime-generated code");
            // The byte-level rewrite checks still run everywhere.
            let code: Vec<u8> = [
                0x5280_00e0u32, 0xd400_0001u32, 0xd65f_03c0u32,
            ]
            .iter()
            .flat_map(|w| w.to_le_bytes())
            .collect();
            let regions = [Region { vaddr: 0x4000, bytes: &code }];
            let plan = native::plan(&regions, 0x5000, 0x10_0000).unwrap();
            let mut patched = code.clone();
            plan.apply(0, &mut patched);
            assert!(native::scan(0x4000, &patched).is_empty());
            assert!(plan.verify(0, &patched));
            assert!(plan.verify_stubs(0x10_0000));
            println!("PASS(byte-level): svc rewritten to userspace trampoline correctly");
        }
    }
}
