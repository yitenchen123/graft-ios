//! End-to-end proof of the missing execution-chain link:
//!   real ELF from EROFS image -> mmap at guest VA -> patch svc -> jump entry
//!   -> guest write() svc -> userspace dispatcher answers -> guest resumes.
//!
//! Unlike native_exec_check.rs (a self-contained 6-byte stub), this executes
//! a REAL program extracted from the guest system image — the same thing the
//! boot pipeline needs to do with /system/bin/init.
//!
//! Usage: cargo run --release --example image_native_exec -- <system.erofs> [program]

use std::ffi::{c_int, c_void};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use graft_core::elf::ElfImage;
use graft_core::image::Erofs;
use graft_core::native::{self, Region};

static DISPATCH_CALLS: AtomicU64 = AtomicU64::new(0);
static LAST_SYSCALL: AtomicU64 = AtomicU64::new(0);
static OUTPUT: Mutex<Vec<u8>> = Mutex::new(Vec::new());

/// Userspace-kernel syscall dispatcher. The patched stub saves the guest
/// register frame on the stack: [0]=x0 ... [2]=x2, [8]=x8 (syscall number).
extern "C" fn dispatch(syscall_num: u64, frame: *const u64) -> u64 {
    DISPATCH_CALLS.fetch_add(1, Ordering::SeqCst);
    LAST_SYSCALL.store(syscall_num, Ordering::SeqCst);
    if frame.is_null() {
        return 0;
    }
    let arg = |i: usize| unsafe { *frame.add(i) };
    match syscall_num {
        64 => { // SYS_WRITE
            let buf = arg(1) as *const u8;
            let len = arg(2) as usize;
            if !buf.is_null() && len <= 64 * 1024 {
                let bytes = unsafe { std::slice::from_raw_parts(buf, len) };
                if let Ok(mut o) = OUTPUT.lock() { o.extend_from_slice(bytes); }
                len as u64
            } else { (-9i64) as u64 }
        }
        93 | 94 => 1, // exit / exit_group — stub tail is redirected to a ret sentinel.
        172 | 178 => 1, // getpid / gettid
        _ => (-38i64) as u64, // ENOSYS
    }
}

#[cfg(target_vendor = "apple")]
const MAP_ANON: c_int = 0x1000;
#[cfg(not(target_vendor = "apple"))]
const MAP_ANON: c_int = 0x20;
const MAP_PRIVATE: c_int = 0x2;
const MAP_FIXED: c_int = 0x10;
const PROT_READ: c_int = 0x1;
const PROT_WRITE: c_int = 0x2;
const PROT_EXEC: c_int = 0x4;

extern "C" {
    fn mmap(addr: *mut c_void, len: usize, prot: c_int, flags: c_int, fd: c_int, off: i64) -> *mut c_void;
    fn mprotect(addr: *mut c_void, len: usize, prot: c_int) -> c_int;
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let image_path = args.get(1).cloned().unwrap_or_default();
    let program = args.get(2).cloned().unwrap_or_else(|| "/system/bin/hello".into());

    let image_data = match std::fs::read(&image_path) {
        Ok(d) => d,
        Err(e) => { eprintln!("FAIL: read image: {e}"); std::process::exit(1); }
    };
    let fs = match Erofs::open(&image_data) {
        Ok(f) => f,
        Err(e) => { eprintln!("FAIL: open erofs: {e:?}"); std::process::exit(2); }
    };
    let elf = match fs.read_path(&program) {
        Ok(e) => e,
        Err(e) => { eprintln!("FAIL: read {program}: {e:?}"); std::process::exit(3); }
    };
    let parsed = match ElfImage::parse(&elf) {
        Ok(p) => p,
        Err(e) => { eprintln!("FAIL: parse elf: {e:?}"); std::process::exit(4); }
    };
    println!("image program: {program}, {} bytes, entry={:#x}", elf.len(), parsed.header.entry);
    for s in &parsed.loads {
        println!("  PT_LOAD vaddr={:#x} off={:#x} filesz={:#x} memsz={:#x} flags={}",
                 s.vaddr, s.offset, s.filesz, s.memsz, s.flags);
    }

    // Executable PT_LOAD segments, with their real guest virtual addresses.
    let exec = native::exec_regions(&parsed, &elf);
    if exec.is_empty() { eprintln!("FAIL: no executable segments"); std::process::exit(5); }

    // Map one RWX region covering all exec segments at their guest VAs.
    // guest VA == host VA: use MAP_FIXED at the lowest segment page.
    let page = 4096usize;
    let lo = exec.iter().map(|(s, _)| (s.vaddr / page as u64) * page as u64).min().unwrap();
    let hi = exec.iter().map(|(s, b)| s.vaddr + b.len() as u64).max().unwrap();
    let span = (hi - lo) as usize;
    let map_len = (span + page - 1) / page * page + 8 * page; // + stub room
    unsafe {
        let base = mmap(lo as *mut c_void, map_len, PROT_READ | PROT_WRITE | PROT_EXEC,
                        MAP_PRIVATE | MAP_ANON | MAP_FIXED, -1, 0);
        if base == usize::MAX as *mut c_void {
            eprintln!("FAIL: mmap MAP_FIXED at {lo:#x}"); std::process::exit(6);
        }
        // Copy real program bytes into their guest VA (== host VA).
        for (seg, bytes) in &exec {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), seg.vaddr as *mut u8, bytes.len());
        }
        // Patch every svc site to the userspace dispatcher.
        let regions: Vec<Region<'_>> = exec.iter().map(|(s, b)| Region { vaddr: s.vaddr, bytes: b }).collect();
        let stub_base = native::default_stub_base(&regions);
        eprintln!("dbg: lo={lo:#x} hi={hi:#x} map_len={map_len:#x} stub_base={stub_base:#x} base={base:?}");
        let plan = match native::plan(&regions, stub_base, dispatch as *const () as u64) {
            Ok(p) => p,
            Err(e) => { eprintln!("FAIL: plan: {e:?}"); std::process::exit(7); }
        };
        eprintln!("dbg: svc sites={} stub_size={}", plan.patches.len(), plan.stub_size());
        let mut patched: Vec<Vec<u8>> = exec.iter().map(|(_, b)| b.to_vec()).collect();
        for (i, bytes) in patched.iter_mut().enumerate() { plan.apply(i, bytes); }
        if !plan.verify_stubs(dispatch as *const () as u64) {
            eprintln!("FAIL: stub verify"); std::process::exit(8);
        }
        // Write patched bytes back over the mapped segments.
        for ((seg, _), bytes) in exec.iter().zip(patched.iter()) {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), seg.vaddr as *mut u8, bytes.len());
        }
        let mut stubs = plan.stub_bytes();
        // Terminal sentinel: the last svc in a minimal ELF is exit(); a real
        // kernel never returns from it. Redirect its stub tail to a `ret`
        // placed just past the stub region, so guest exits cleanly instead of
        // resuming into the data area (which would fault).
        let mut terminal_ret = stubs.len() as u64;
        terminal_ret = (terminal_ret + 15) & !15;
        let ret_addr = stub_base + terminal_ret; // the ret instruction we append below
        stubs.extend_from_slice(&0xd65f_03c0u32.to_le_bytes()); // at stub_base+terminal_ret
        if let Some(last) = plan.sites.last() {
            let idx = plan.sites.len() - 1;
            let tail_slot = idx * native::STUB_WORDS + native::STUB_TAIL_SLOT;
            if let Some(word) = native::encode_b(stub_base + (tail_slot as u64) * 4, ret_addr).ok() {
                let off = tail_slot * 4;
                stubs[off..off + 4].copy_from_slice(&word.to_le_bytes());
                eprintln!("dbg: redirected last svc @ {:#x} stub tail -> ret @ {:#x}", last.vaddr, ret_addr);
            }
        }
        std::ptr::copy_nonoverlapping(stubs.as_ptr(), stub_base as *mut u8, stubs.len());
        std::sync::atomic::fence(Ordering::SeqCst);

        DISPATCH_CALLS.store(0, Ordering::SeqCst);
        LAST_SYSCALL.store(0, Ordering::SeqCst);
        OUTPUT.lock().unwrap().clear();

        // Dump the whole exec segment (pre-patch source bytes) as words.
        let ep = parsed.header.entry as *const u32;
        eprintln!("dbg: entry words: {:#010x} {:#010x} {:#010x}",
                  *ep, *ep.add(1), *ep.add(2));
        for (seg, bytes) in &exec {
            eprintln!("dbg: seg vaddr={:#x} words:", seg.vaddr);
            for off in (0..bytes.len()).step_by(4) {
                let w = u32::from_le_bytes([bytes[off], bytes.get(off+1).copied().unwrap_or(0),
                          bytes.get(off+2).copied().unwrap_or(0), bytes.get(off+3).copied().unwrap_or(0)]);
                eprintln!("  {:#08x}: {:#010x}", seg.vaddr + off as u64, w);
            }
        }
        eprintln!("dbg: about to jump to entry {:#x}", parsed.header.entry);
        let entry: extern "C" fn() -> i32 = std::mem::transmute(ep);
        entry();
        eprintln!("dbg: entry returned");

        let calls = DISPATCH_CALLS.load(Ordering::SeqCst);
        let seen = LAST_SYSCALL.load(Ordering::SeqCst);
        let out = String::from_utf8_lossy(&OUTPUT.lock().unwrap()).into_owned();
        println!("entry executed: dispatch_calls={calls} last_syscall={seen} guest_output={out:?}");
        if calls > 0 && out.to_lowercase().contains("hello") {
            println!("PASS: real ELF from image executed natively, write() svc answered by userspace kernel");
        } else {
            println!("FAIL: guest did not reach userspace write()");
            std::process::exit(9);
        }
    }
}
