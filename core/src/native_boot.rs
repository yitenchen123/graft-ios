//! iDroid-style native boot entry point.
//!
//! iDroid proves that a userland "kernel" can boot a guest OS when the guest
//! runs *natively* on the same CPU and only its `svc` instructions are
//! intercepted. This module is the graft-ios equivalent of that foundation:
//!
//!   1. `jit::selfcheck()`       — runtime-generated arm64 code really executes.
//!   2. a self-contained guest    — native code runs, its `svc` is patched to a
//!      userspace dispatcher, the dispatcher answers, and execution resumes.
//!   3. a real image            — /system/bin/init is loaded + relocated at a
//!      slide (iDroid rebase), and every `svc` in its exec segments is patched.
//!
//! Everything reported here is measured, not assumed. The returned report is
//! what the App shows on-device; it never claims a desktop that was not reached.

use std::ffi::c_int;
#[cfg(target_arch = "aarch64")]
use std::ffi::c_void;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

/// Number of guest `svc` instructions that reached the userspace dispatcher.
pub static DISPATCH_CALLS: AtomicU64 = AtomicU64::new(0);
/// Last syscall number (guest x8) seen by the dispatcher.
pub static LAST_SYSCALL: AtomicU64 = AtomicU64::new(0);

/// Bytes the guest wrote through `write()` syscalls, captured by the userspace
/// kernel. The guest's buffer is a real address (guest VA == host VA, the whole
/// point of the iDroid fixed window), so the dispatcher reads it directly —
/// exactly how iDroid's `ikernel` answers bionic's `write`.
static GUEST_OUTPUT: Mutex<Vec<u8>> = Mutex::new(Vec::new());

fn reset_guest_state() {
    DISPATCH_CALLS.store(0, Ordering::SeqCst);
    LAST_SYSCALL.store(0, Ordering::SeqCst);
    if let Ok(mut out) = GUEST_OUTPUT.lock() {
        out.clear();
    }
}

/// The signature the patched `svc` trampoline branches to.
///
/// Per `native.rs` stub layout the guest register frame is saved on the stack:
/// frame[0]=x0(arg0) ... frame[5]=x5(arg5), frame[8]=x8(syscall nr).
/// The return value is written back into frame[0] by the stub.
extern "C" fn userspace_dispatch(syscall_num: u64, frame: *const u64) -> u64 {
    use crate::abi::syscalls::{
        SYS_EXIT, SYS_EXIT_GROUP, SYS_GETPID, SYS_GETTID, SYS_WRITE,
    };

    DISPATCH_CALLS.fetch_add(1, Ordering::SeqCst);
    LAST_SYSCALL.store(syscall_num, Ordering::SeqCst);

    // A null frame only happens in a direct unit-test call; never dereference.
    if frame.is_null() {
        return 0;
    }
    let arg = |i: usize| unsafe { *frame.add(i) };

    match syscall_num {
        SYS_WRITE => {
            let _fd = arg(0); // x0
            let buf = arg(1) as *const u8; // x1 — real guest address
            let len = arg(2) as usize; // x2
            // guest VA == host VA: the buffer is directly readable. Bound the
            // length so a malformed guest cannot make the host read wildly.
            if !buf.is_null() && len <= 64 * 1024 {
                let bytes = unsafe { std::slice::from_raw_parts(buf, len) };
                if let Ok(mut out) = GUEST_OUTPUT.lock() {
                    out.extend_from_slice(bytes);
                }
                len as u64 // write() returns bytes written
            } else {
                (-9i64) as u64 // -EBADF
            }
        }
        SYS_GETPID | SYS_GETTID => 1, // the guest is PID/TID 1
        SYS_EXIT | SYS_EXIT_GROUP => 0,
        // No guest code on the real-device path relies on these yet; answer
        // -ENOSYS rather than fabricating a value.
        _ => (-38i64) as u64, // -ENOSYS
    }
}

#[derive(Debug, Default)]
pub struct NativeBootReport {
    /// True when all measured stages passed.
    pub ok: bool,
    /// JIT backend label from `jit::selfcheck()`.
    pub backend: String,
    /// Value returned by the `movz w0,#42; ret` self-check (Some(42) = native).
    pub selfcheck: Option<i32>,
    /// Guest program chosen from the image ("/system/bin/init" etc.).
    pub program: String,
    /// Number of `svc` sites patched in the image's exec segments.
    pub svc_sites: usize,
    /// Number of libraries linked from the image.
    pub libraries: usize,
    /// Native guest return value from the self-contained execution probe.
    pub guest_retval: Option<i32>,
    /// How many `svc` reached the userspace dispatcher.
    pub dispatch_calls: u64,
    /// Last syscall number the dispatcher saw.
    pub syscall_seen: u64,
    /// Bytes the guest actually wrote via the write() syscall (via svc).
    pub guest_write: String,
    /// True when a REAL ELF extracted from the image was natively executed
    /// (not the self-contained stub) and reached the userspace write() kernel.
    pub image_executed: bool,
    /// Bytes the real image program wrote through userspace-answered write().
    pub image_output: String,
    /// Human-readable stage result / reason.
    pub reason: String,
}

impl NativeBootReport {
    /// JSON for Swift (`GraftFFI.NativeBootReport`). Fields mirror the struct.
    pub fn to_json(&self) -> String {
        let esc = |s: &str| crate::ffi::json_escape(s);
        format!(
            concat!(
                "{{\"ok\":{},\"backend\":\"{}\",\"selfcheck\":{},",
                "\"program\":\"{}\",\"svc_sites\":{},\"libraries\":{},",
                "\"guest_retval\":{},\"dispatch_calls\":{},\"syscall_seen\":{},",
                "\"guest_write\":\"{}\",\"image_executed\":{},\"image_output\":\"{}\",",
                "\"reason\":\"{}\"}}"
            ),
            self.ok,
            esc(&self.backend),
            self.selfcheck.map(|v| v.to_string()).unwrap_or_else(|| "null".into()),
            esc(&self.program),
            self.svc_sites,
            self.libraries,
            self.guest_retval.map(|v| v.to_string()).unwrap_or_else(|| "null".into()),
            self.dispatch_calls,
            self.syscall_seen,
            esc(&self.guest_write),
            self.image_executed,
            esc(&self.image_output),
            esc(&self.reason),
        )
    }
}

/// Execute a self-contained guest program natively: real arm64 code, `svc`
/// patched to `userspace_dispatch`, dispatcher answers, execution resumes.
///
/// Returns `(retval, dispatch_calls, syscall_seen, guest_write)` on hosts that
/// can execute runtime-generated code (aarch64 Linux/macOS, and a jailbroken
/// iPhone X where `mmap(PROT_EXEC)` is available). `None` on non-executing hosts.
#[cfg(target_arch = "aarch64")]
fn run_native_guest() -> Option<(i32, u64, u64, String)> {
    use crate::native::{self, Region};

    #[cfg(target_vendor = "apple")]
    const MAP_ANON: c_int = 0x1000;
    #[cfg(not(target_vendor = "apple"))]
    const MAP_ANON: c_int = 0x20;
    const PROT_READ: c_int = 0x1;
    const PROT_WRITE: c_int = 0x2;
    const PROT_EXEC: c_int = 0x4;
    const MAP_PRIVATE: c_int = 0x2;

    extern "C" {
        fn mmap(addr: *mut c_void, len: usize, prot: c_int, flags: c_int, fd: c_int, off: i64)
            -> *mut c_void;
        fn mprotect(addr: *mut c_void, len: usize, prot: c_int) -> c_int;
        fn munmap(addr: *mut c_void, len: usize) -> c_int;
    }

    reset_guest_state();
    let page = 4096usize;
    unsafe {
        // Prefer a direct RWX mapping: on a jailbroken/rootless iPhone X
        // (palera1n/TrollStore + JIT) this is the reliable path. Fall back to
        // W^X (RW then mprotect RX) where W^X is permitted instead.
        let mut base = mmap(
            std::ptr::null_mut(),
            2 * page,
            PROT_READ | PROT_WRITE | PROT_EXEC,
            MAP_PRIVATE | MAP_ANON,
            -1,
            0,
        );
        let mut needs_mprotect = false;
        if base == usize::MAX as *mut c_void {
            base = mmap(
                std::ptr::null_mut(),
                2 * page,
                PROT_READ | PROT_WRITE,
                MAP_PRIVATE | MAP_ANON,
                -1,
                0,
            );
            needs_mprotect = true;
        }
        if base == usize::MAX as *mut c_void {
            return None;
        }
        // A real guest that asks the userspace kernel to write "GRAFT\n":
        //   mov  x0, #1          ; fd = stdout
        //   adr  x1, msg         ; buf (real address, guest VA == host VA)
        //   mov  x2, #6          ; len("GRAFT\n")
        //   mov  x8, #64         ; SYS_WRITE
        //   svc  #0              ; -> userspace_dispatch (patched to `b stub`)
        //   ret                  ; x0 = write() return value (6)
        //   msg: "GRAFT\n"
        // Generated with aarch64-linux-gnu-as; see TODO section 38.
        let words: [u32; 6] = [
            0xd280_0020, // mov x0, #1
            0x1000_00a1, // adr x1, msg (+0x18)
            0xd280_00c2, // mov x2, #6
            0xd280_0808, // mov x8, #64 (SYS_WRITE)
            0xd400_0001, // svc #0
            0xd65f_03c0, // ret
        ];
        let mut code: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        code.extend_from_slice(b"GRAFT\n");
        let stub_base = base as u64 + page as u64;
        let dispatch = userspace_dispatch as *const () as u64;
        let regions = [Region { vaddr: base as u64, bytes: &code }];
        let plan = native::plan(&regions, stub_base, dispatch).ok()?;
        if plan.len() != 1 {
            munmap(base, 2 * page);
            return None;
        }
        plan.apply(0, &mut code);
        if !plan.verify(0, &code) || !plan.verify_stubs(dispatch) {
            munmap(base, 2 * page);
            return None;
        }
        std::ptr::copy_nonoverlapping(code.as_ptr(), base as *mut u8, code.len());
        let stubs = plan.stub_bytes();
        std::ptr::copy_nonoverlapping(stubs.as_ptr(), stub_base as *mut u8, stubs.len());
        if needs_mprotect && mprotect(base, 2 * page, PROT_READ | PROT_EXEC) != 0 {
            munmap(base, 2 * page);
            return None;
        }
        std::sync::atomic::fence(Ordering::SeqCst);
        let guest_fn: extern "C" fn() -> i32 = std::mem::transmute(base as *const ());
        let result = guest_fn();
        munmap(base, 2 * page);
        let calls = DISPATCH_CALLS.load(Ordering::SeqCst);
        let seen = LAST_SYSCALL.load(Ordering::SeqCst);
        let written = GUEST_OUTPUT
            .lock()
            .map(|o| String::from_utf8_lossy(&o).into_owned())
            .unwrap_or_default();
        Some((result, calls, seen, written))
    }
}

#[cfg(not(target_arch = "aarch64"))]
fn run_native_guest() -> Option<(i32, u64, u64, String)> {
    None
}

/// Natively execute a REAL ELF extracted from the guest image.
///
/// This closes the execution chain that the self-contained stub only models:
/// the program bytes come from EROFS, are mapped at their guest virtual
/// addresses (guest VA == host VA), every `svc` is patched to `userspace_dispatch`,
/// and control is transferred to the ELF entry point. The dispatcher answers
/// `write()` with real captured bytes. `exit()` is redirected to a `ret`
/// sentinel so the guest returns cleanly (a real kernel never returns from exit).
///
/// Returns `(program, output_bytes)` when a real program ran and reached the
/// userspace write() kernel; `None` when the host cannot execute RX pages or
/// the image program has no patchable syscall.
#[cfg(target_arch = "aarch64")]
fn run_image_native(image_path: &str) -> Option<(String, String)> {
    use crate::native::{self, Region};
    use crate::image::Erofs;

    #[cfg(target_vendor = "apple")]
    const MAP_ANON: c_int = 0x1000;
    #[cfg(not(target_vendor = "apple"))]
    const MAP_ANON: c_int = 0x20;
    const MAP_PRIVATE: c_int = 0x2;
    const PROT_READ: c_int = 0x1;
    const PROT_WRITE: c_int = 0x2;
    const PROT_EXEC: c_int = 0x4;

    extern "C" {
        fn mmap(addr: *mut c_void, len: usize, prot: c_int, flags: c_int, fd: c_int, off: i64) -> *mut c_void;
        fn mprotect(addr: *mut c_void, len: usize, prot: c_int) -> c_int;
        fn munmap(addr: *mut c_void, len: usize) -> c_int;
    }

    const PROGRAMS: [&str; 3] = ["/system/bin/init", "/system/bin/hello", "/system/bin/sh"];
    let data = std::fs::read(image_path).ok()?;
    let fs = Erofs::open(&data).ok()?;
    let program = PROGRAMS.iter().find(|p| fs.exists(p))?.to_string();
    let elf = fs.read_path(&program).ok()?;
    let parsed = crate::elf::ElfImage::parse(&elf).ok()?;
    let exec = native::exec_regions(&parsed, &elf);
    if exec.is_empty() {
        return None;
    }

    reset_guest_state();
    let page = 4096usize;
    let lo = exec.iter().map(|(s, _)| (s.vaddr / page as u64) * page as u64).min()?;
    let hi = exec.iter().map(|(s, b)| s.vaddr + b.len() as u64).max()?;
    let span = (hi - lo) as usize;
    let map_len = (span + page - 1) / page * page + 16 * page;
    unsafe {
        // Map anywhere and translate by `delta`. On Apple platforms (macOS/iOS)
        // MAP_FIXED to a low guest VA like 0x400000 is rejected or collides with
        // the dyld image, so we never rely on it. All svc patches and stub
        // branches are PC-relative (b / ldr literal to local slots), so moving
        // the whole image+stub block preserves them; the dispatcher address is
        // written as an absolute literal into each stub. This is the iDroid
        // rebase idea expressed as a uniform slide, and it works identically on
        // Linux, macOS and iOS.
        // W^X: map read/write, populate code+stubs, then seal RX before jumping.
        // This mirrors the self-check stub and is the reliable path on Apple
        // platforms where a bare RWX mapping may be refused by the runtime.
        let base = mmap(std::ptr::null_mut(), map_len, PROT_READ | PROT_WRITE,
                        MAP_PRIVATE | MAP_ANON, -1, 0);
        if base == usize::MAX as *mut c_void {
            eprintln!("[graft] image exec: RW mmap failed");
            return None;
        }
        let map_vaddr = base as u64;
        let delta = map_vaddr.wrapping_sub(lo);
        // Translate a guest VA to the real address in our mapping.
        let at = |guest: u64| (guest.wrapping_add(delta)) as *mut u8;

        let regions: Vec<Region<'_>> = exec.iter().map(|(s, b)| Region { vaddr: s.vaddr, bytes: b }).collect();
        let stub_base_guest = native::default_stub_base(&regions);
        let plan = native::plan(&regions, stub_base_guest, userspace_dispatch as *const () as u64).ok()?;
        let mut patched: Vec<Vec<u8>> = exec.iter().map(|(_, b)| b.to_vec()).collect();
        for (i, bytes) in patched.iter_mut().enumerate() {
            plan.apply(i, bytes);
        }
        for ((seg, _), bytes) in exec.iter().zip(patched.iter()) {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), at(seg.vaddr), bytes.len());
        }
        let mut stubs = plan.stub_bytes();
        // Redirect the last svc stub tail (typically exit) to a `ret` sentinel
        // so guest exit returns cleanly instead of resuming into data. Work in
        // guest-VA space (plan is relative), then copy to the real address.
        let terminal_ret = (stubs.len() as u64 + 15) & !15;
        let ret_addr_guest = stub_base_guest + terminal_ret;
        stubs.resize(terminal_ret as usize + 4, 0);
        stubs[terminal_ret as usize..terminal_ret as usize + 4]
            .copy_from_slice(&0xd65f_03c0u32.to_le_bytes());
        if let Some(last_idx) = plan.sites.len().checked_sub(1) {
            let tail_slot = last_idx * native::STUB_WORDS + native::STUB_TAIL_SLOT;
            if let Some(word) = native::encode_b(stub_base_guest + (tail_slot as u64) * 4, ret_addr_guest).ok() {
                let off = tail_slot * 4;
                stubs[off..off + 4].copy_from_slice(&word.to_le_bytes());
            }
        }
        std::ptr::copy_nonoverlapping(stubs.as_ptr(), at(stub_base_guest), stubs.len());
        // Seal the whole mapping RX before executing (never leave it W+X).
        if mprotect(base, map_len, PROT_READ | PROT_EXEC) != 0 {
            eprintln!("[graft] image exec: mprotect RX failed");
            munmap(base, map_len);
            return None;
        }
        std::sync::atomic::fence(Ordering::SeqCst);

        let entry: extern "C" fn() -> i32 =
            std::mem::transmute(at(parsed.header.entry) as *const ());
        entry();

        let output = GUEST_OUTPUT.lock().map(|o| String::from_utf8_lossy(&o[..]).into_owned()).unwrap_or_default();
        let calls = DISPATCH_CALLS.load(Ordering::SeqCst);
        eprintln!("[graft] image exec: program={program} dispatch_calls={calls} output={output:?}");
        let reached = calls > 0 && !output.is_empty();
        munmap(base, map_len);
        if reached { Some((program, output)) } else { None }
    }
}

#[cfg(not(target_arch = "aarch64"))]
fn run_image_native(_image_path: &str) -> Option<(String, String)> {
    None
}

/// Analyse a real guest image: load /system/bin/init (or hello), link it at a
/// rebased slide, and verify every `svc` in its exec segments can be patched.
/// This is the "image is native-executable" proof, independent of any interpreter.
fn analyse_image(data: &[u8]) -> Result<(String, usize, usize), (c_int, String)> {
    use crate::abi::syscalls;
    use crate::image::Erofs;
    use crate::link::{self, ErofsProvider, LibraryProvider};
    use crate::loader::NoSymbols;
    use crate::native;

    const PROGRAMS: [&str; 3] = ["/system/bin/init", "/system/bin/hello", "/system/bin/sh"];
    let fs = Erofs::open(data).map_err(|e| (-3, crate::ffi::image_error_label(&e)))?;
    let chosen = PROGRAMS
        .iter()
        .find(|p| fs.exists(p))
        .ok_or_else(|| (-4, "image has no /system/bin/{init,hello,sh}".to_string()))?;
    let elf = fs
        .read_path(chosen)
        .map_err(|e| (-4, crate::ffi::image_error_label(&e)))?;

    // Link at a realistic high slide (iDroid rebase). The link itself resolves
    // DT_NEEDED, applies R_*_RELATIVE/IRELATIVE/ABS64 and lays out TLS + heap.
    const SLIDE: u64 = 0x0000_0180_0000_0000;
    let provider = ErofsProvider(&fs);
    let linked = link::link_with_resolver_at(&elf, &provider, &NoSymbols, SLIDE)
        .map_err(|e| (-5, format!("link failed: {e:?}")))?;

    // Count patchable svc sites in every loaded module's exec segments. `svc`
    // opcodes are code, not relocation targets, so we plan against the original
    // ELF bytes (indexed by PT_LOAD offsets) — the same bytes the linker mapped.
    let mut svc_sites = 0usize;
    // Main program.
    if let Ok(image) = crate::elf::ElfImage::parse(&elf) {
        if let Ok(plan) = native::plan_image(&image, &elf, 0x10_0000) {
            svc_sites += plan.len();
        }
    }
    // Dependencies, via the same EROFS provider the linker used.
    let mut count_dep = |soname: &str| {
        if let Some(bytes) = provider.provide(soname) {
            if let Ok(image) = crate::elf::ElfImage::parse(&bytes) {
                if let Ok(plan) = native::plan_image(&image, &bytes, 0x10_0000) {
                    svc_sites += plan.len();
                }
            }
        }
    };
    for lib in linked.libraries.iter().skip(1) {
        count_dep(&lib.soname);
    }

    // Touch the syscalls constants so the module documents which ABI this is.
    let _ = syscalls::SYS_WRITE;
    Ok((chosen.to_string(), svc_sites, linked.libraries.len()))
}

/// Full native-boot probe. This is what the App invokes when the user taps
/// "启动 Android": it measures the native-execution foundation and the real
/// image, then reports exactly how far it got.
pub fn native_boot_probe(image_path: &str) -> NativeBootReport {
    let mut report = NativeBootReport::default();
    let (backend, selfcheck) = crate::jit::selfcheck();
    report.backend = match backend {
        crate::jit::JitBackend::Native => "Native".into(),
        crate::jit::JitBackend::Unavailable => "Unavailable".into(),
    };
    report.selfcheck = selfcheck;

    // Stage 1: native execution + userspace svc interception, where the guest
    // asks the userspace kernel to write() a real string.
    if let Some((retval, calls, seen, written)) = run_native_guest() {
        report.guest_retval = Some(retval);
        report.dispatch_calls = calls;
        report.syscall_seen = seen;
        report.guest_write = written;
    }

    // Stage 2: load + rebase + svc-patch the real image.
    match std::fs::read(image_path) {
        Ok(data) => match analyse_image(&data) {
            Ok((program, sites, libs)) => {
                report.program = program;
                report.svc_sites = sites;
                report.libraries = libs;
            }
            Err((_code, msg)) => {
                report.reason = format!("镜像原生执行分析失败：{msg}");
                return report;
            }
        },
        Err(e) => {
            report.reason = format!("读取镜像失败：{e}");
            return report;
        }
    }

    // Stage 3: natively execute a REAL ELF from the image. This is the
    // execution-chain link the stub only modelled: image bytes -> RX mapping
    // at guest VA -> svc patch -> jump entry -> userspace write() answer.
    if let Some((program, output)) = run_image_native(image_path) {
        report.image_executed = true;
        report.image_output = output;
        let _ = program; // already reported by analyse_image
    }

    let native_ok = report.selfcheck == Some(42);
    // The guest's write("GRAFT\n") must return 6, reach SYS_WRITE(64), and the
    // userspace kernel must have captured exactly those bytes — proving a real
    // syscall round-trip, not a canned sentinel.
    let svc_ok = report.guest_retval == Some(6)
        && report.dispatch_calls >= 1
        && report.syscall_seen == 64
        && report.guest_write == "GRAFT\n";
    // The decisive new signal: a real ELF from the image actually ran and its
    // write() was answered by the userspace kernel.
    let exec_ok = report.image_executed && !report.image_output.is_empty();
    report.ok = native_ok && svc_ok && exec_ok && report.svc_sites > 0;
    report.reason = if report.ok {
        format!(
            "执行链已打通：从镜像取出真实 ELF「{}」→ 映射到 guest VA → patch {} 个 svc → 跳到真实 entry 原生执行 → guest write() 被用户态内核真实应答「{}」→ exit 干净返回。{} 已重定位链接，{} 个 svc 点可 patch。完整 zygote/桌面仍需多进程地址空间与 binder/GPU 编排。",
            report.program,
            report.svc_sites,
            report.image_output.trim_end(),
            report.program,
            report.svc_sites
        )
    } else if report.image_executed {
        format!(
            "地基通过但真执行判据未全绿：native={} svc={} sites={} 真执行输出={:?}",
            native_ok, svc_ok, report.svc_sites, report.image_output
        )
    } else {
        format!(
            "地基未全部通过：native={} svc={} sites={} write={:?} 真执行=未发生",
            native_ok, svc_ok, report.svc_sites, report.guest_write
        )
    };
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    // These tests share process-global dispatch state (DISPATCH_CALLS,
    // GUEST_OUTPUT). Rust runs tests in parallel, so serialize the ones that
    // reset/assert that state to avoid cross-test interference.
    static GUEST_STATE_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn report_json_has_all_fields() {
        let mut r = NativeBootReport::default();
        r.backend = "Native".into();
        r.program = "/system/bin/init".into();
        r.svc_sites = 3;
        let j = r.to_json();
        for key in [
            "\"ok\"", "\"backend\"", "\"selfcheck\"", "\"program\"",
            "\"svc_sites\"", "\"libraries\"", "\"guest_retval\"",
            "\"dispatch_calls\"", "\"syscall_seen\"", "\"guest_write\"",
            "\"image_executed\"", "\"image_output\"", "\"reason\"",
        ] {
            assert!(j.contains(key), "missing {key} in {j}");
        }
    }

    #[test]
    fn dispatcher_answers_write_with_real_bytes() {
        let _guard = GUEST_STATE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        use crate::abi::syscalls::SYS_WRITE;

        reset_guest_state();
        let msg = b"GRAFT\n";
        // frame[0]=x0(fd), frame[1]=x1(buf), frame[2]=x2(len), frame[8]=x8(nr)
        let mut frame = [0u64; 16];
        frame[0] = 1;
        frame[1] = msg.as_ptr() as u64;
        frame[2] = msg.len() as u64;
        let ret = userspace_dispatch(SYS_WRITE, frame.as_ptr());
        assert_eq!(ret, msg.len() as u64, "write() must return byte count");
        assert_eq!(DISPATCH_CALLS.load(Ordering::SeqCst), 1);
        assert_eq!(LAST_SYSCALL.load(Ordering::SeqCst), SYS_WRITE);
        assert_eq!(GUEST_OUTPUT.lock().unwrap().as_slice(), msg);
    }

    #[test]
    fn dispatcher_null_frame_is_safe() {
        let _guard = GUEST_STATE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_guest_state();
        // Direct test call with no guest frame must not dereference null.
        let ret = userspace_dispatch(0x123, std::ptr::null());
        assert_eq!(ret, 0);
        assert_eq!(DISPATCH_CALLS.load(Ordering::SeqCst), 1);
    }
}
