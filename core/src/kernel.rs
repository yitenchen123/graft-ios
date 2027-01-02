//! Self-built Android UML/Darwin kernel carrier.
//!
//! Loads the compiled `vmlinux` ELF at its linked address, resolves its
//! Darwin-host bridge symbols, and runs the kernel's `main()` on a dedicated
//! pthread. Guest EL0 code is executed by the existing AArch64 interpreter
//! through `darwin_uml_enter_guest`; Linux syscalls stay with the real kernel
//! (the interpreter stops before `svc` and reports a syscall event).
#![allow(non_snake_case)]

use crate::interp::{decode, Insn, Vm};
use crate::mem::{Prot, GUEST_PAGE};
use std::ffi::{c_char, c_int, c_ulong, c_void, CStr, CString};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering};

// Syscall trace for the very first user process (Android init): the index of
// the syscall awaiting its return value, and that syscall's number.
static SYSCALL_PENDING: AtomicI32 = AtomicI32::new(-1);
static SYSCALL_PENDING_NR: AtomicU64 = AtomicU64::new(0);
static SYSCALL_PENDING_A1: AtomicU64 = AtomicU64::new(0);
static SYSCALL_PENDING_FD: AtomicU64 = AtomicU64::new(0);
static SYSCALL_PENDING_A2: AtomicU64 = AtomicU64::new(0);
// Sequence number of the most recent user syscall, used to correlate call
// ring entries with the exact point where a C++ exception is thrown.
static SYSCALL_SEQ: AtomicU32 = AtomicU32::new(0);
// Unique guest PCs executed around the BoringSSL FIPS AES-GCM KAT, dumped on
// fatal signal so the exact GHASH instruction stream can be cross-checked
// against qemu-aarch64-static.
static KAT_PCS: Mutex<Option<std::collections::HashSet<u64>>> = Mutex::new(None);
// Long call history (BL/BLR) tagged with the syscall sequence, dumped when
// libc++abi terminates so the ORIGINAL throw site is not pushed out by the
// thousands of BLs executed while unwinding through personality routines.
static BL_RING: Mutex<Vec<(u64, u64, u32)>> = Mutex::new(Vec::new());
use std::sync::Mutex;

// MAP_ANON is 0x1000 on Darwin (iOS/macOS) but 0x20 on Linux. Select by
// target so the same mapping code works on the real device and on the Linux
// test host that verifies loading/relocation.
#[cfg(any(target_os = "macos", target_os = "ios"))]
const MAP_ANON_APPLE: c_int = 0x1000;
#[cfg(not(any(target_os = "macos", target_os = "ios")))]
const MAP_ANON_APPLE: c_int = 0x20;
const MAP_PRIVATE: c_int = 0x2;
const MAP_FIXED: c_int = 0x10;
const PROT_READ: c_int = 0x1;
const PROT_WRITE: c_int = 0x2;
const PROT_EXEC: c_int = 0x4;

const EVENT_SYSCALL: i32 = 1;
const EVENT_FAULT: i32 = 2;
const EVENT_INTERRUPT: i32 = 3;
const EVENT_ILLEGAL: i32 = 4;
const EVENT_BREAKPOINT: i32 = 5;
const EVENT_STOP: i32 = 9;
const EVENT_FATAL: i32 = -1;

const FAULT_WRITE: i32 = 2;
const FAULT_EXECUTE: i32 = 16;
// A guest user-space pc below this bound is not a legitimate mmap address
// on Android (ET_DYN images load at 0x5555... or 0x7fff...). Such a value is
// a link-time VA that missed its load base; see LINKVA-RESCUE below.
const LINKVA_MAX: u64 = 0x1_0000_0000;
// Separate the native UML kernel's host address space from guest TTBR0 user
// VAs. The guest physmem window starts at UML_PHYSMEM_BASE=0xc00000000 (48 GB)
// and the kernel image/vmalloc slots sit below 1 TB, while Linux ASLR puts
// user ELF/stack/mmap mappings at 0x5555... (93 TB) or 0x7fff... (140 TB).
// Using 0x7000_0000_0000 (112 TB) as the cutoff silently excluded 0x5555...
// mappings from uaccess shadow publishing, GOT/RELRO preservation, unmap
// rescue and anonymous-page handling; /init then lost its re-linked
// .init_array on mprotect and jumped to the unrelocated VA 0x7b2c4.
const GUEST_USER_MIN: u64 = 0x0000_0100_0000_0000;
#[inline]
fn is_guest_user_addr(addr: u64) -> bool {
    addr >= GUEST_USER_MIN && addr < 0xffff_8000_0000_0000
}
// UML_ARM64_FAULT_PAGE (arch/arm64/um/shared/sysdep/faultinfo.h). UML's segv()
// only demand-pages a fault when SEGV_IS_FIXABLE(fi) is true, i.e.
// fi.trap_no == 14. The interpreter's fault_event must set trap_number to
// this value, otherwise every guest page fault (including exec'd ELF code
// pages) is treated as unfixable and init is killed with SIGSEGV before Linux
// ever gets to demand-page the file-backed page in.
const UML_ARM64_FAULT_PAGE: i32 = 14;

const QUANTUM: usize = 200_000;
const BOOT_TIMEOUT_MS: u64 = 240_000;

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct FaultInfo {
    error_code: i32,
    padding: i32,
    address: u64,
    trap_number: i32,
    trailing_padding: i32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct GuestRegisters {
    x: [u64; 29],
    fp: u64,
    lr: u64,
    sp: u64,
    pc: u64,
    pstate: u32,
    dispatch_flags: u32,
    original_x0: u64,
    fault: FaultInfo,
    syscall: i64,
    is_user: i32,
    padding: i32,
    fpmr: u64,
    svcr: u64,
    compat_tls: [[u64; 2]; 3],
    tpidrro: u64,
}

struct KernelState {
    vm: Vm,
}

static KERNEL_STATE: Mutex<Option<KernelState>> = Mutex::new(None);
static KERNEL_LOG: Mutex<Vec<u8>> = Mutex::new(Vec::new());
// RELRO GOT rescue: Bionic mprotect(.got, PROT_READ) is implemented by UML as
// unmap(VA) -> mmap(VA, prot=R). The linker's GOT/PLT relocations live only in
// the interpreter's shadow page table (guest user code writes via `str` ->
// vm.mem.write), so a plain unmap drops them and the subsequent file-backed
// re-map restores the pristine JUMP_SLOT / RELR value (0 or a link-time VA with
// no load base) -> jump-to-zero or SIGSEGV on a data pointer. Before unmapping
// a user-space page we snapshot its shadow bytes here; the following user-space
// re-map restores them.
//
// Keyed by GUEST_PAGE (4096) base VA, NOT by the raw unmap address: UML unmaps
// at HOST_PAGE (16384) granularity while mprotect re-maps each 4096-byte guest
// page separately. An exact-address key therefore misses every guest page
// after the first inside a host page. Observed on linker64's .data.rel.ro+GOT:
// 0x7fffa59d9000 hit its snapshot (nonzero=5643) but 0x7fffa59e2000 (same
// 16 KiB host page tail) missed, losing all RELR relocations incl. 0x1ad558
// (link-time VA 0x1b2668 -> __dl__GLOBAL__I_000101 SIGSEGV at 0x1b2658).
// Per-guest-page keys make the restore alignment-independent.
static GOT_RESCUE: Mutex<std::collections::BTreeMap<u64, Vec<u8>>> =
    Mutex::new(std::collections::BTreeMap::new());

/// Set when the guest first calls fork-style clone (no CLONE_VM). Before that,
/// linker64's program-name/auxv setup is sensitive to shadow preservation on
/// MAP_FIXED re-maps; after fork, each child's COW pages have fresh phys
/// offsets whose host backing is zero while the authoritative EL0 data lives
/// only in `vm.mem`, so aggressive preservation is required to keep the TLS
/// canary alive (klog30/32 vs klog33).
static FORK_SEEN: AtomicBool = AtomicBool::new(false);
/// Non-zero interpreter shadow pages snapshotted from the parent at fork().
/// Linux COW gives the child fresh physical offsets whose host backing is zero
/// while the authoritative EL0 bytes live only in `vm.mem`; the fork
/// unmap/remap sequence can drop individual pages (e.g. pthread_internal_t at
/// 0x...128 in klog35, whose fields were all zeroed after fork), so re-maps
/// of zero-backed user pages fall back to this snapshot.
static FORK_SHADOW: Mutex<std::collections::BTreeMap<u64, Vec<u8>>> =
    Mutex::new(std::collections::BTreeMap::new());

/// Host shadow VA (4 KiB quarter) -> guest physical offset it backs. Used by
/// `darwin_uml_vm_drop` to publish dirty quarters written through kernel-space
/// vmap/kmap aliases (EROFS decompression, io_uring/bvec copies) back into the
/// authoritative guest-RAM direct map at UML_PHYSMEM_BASE + phys.
static SHADOW_PHYS: Mutex<std::collections::BTreeMap<u64, u64>> =
    Mutex::new(std::collections::BTreeMap::new());

// ---- Version-independent IRELATIVE rescue -------------------------------
// Bionic's self-relocation of the bootstrap linker64 does not run in the
// interpreter, so its IRELATIVE (IFUNC) GOT slots stay 0. When guest code
// later calls one of them through its PLT (`blr x17` with [x16]==0), we land
// at pc==0. Instead of hard-coding slot->impl offsets (which change with every
// GSI / linker64 build), recover the implementation from the guest memory
// image itself:
//   1. find the ELF64 ET_DYN header owning the zero slot (scan down page by
//      page from the slot VA for `\x7fELF` + AArch64);
//   2. parse PT_DYNAMIC -> DT_RELA / DT_RELASZ;
//   3. find the RELA entry whose r_offset + base == slot and whose type is
//      R_AARCH64_IRELATIVE (1032); its r_addend points at the resolver;
//   4. statically decode the resolver's first `adr x0, #imm` (the default
//      IFUNC implementation) and return base + that target.
// Every offset is discovered at runtime from the running image, so this works
// for old/bootstrap/runtime linker64 and any future GSI without a table.

const DT_NULL: i64 = 0;
const DT_RELA: i64 = 7;
const DT_RELASZ: i64 = 8;
const DT_RELAENT: i64 = 9;
const PT_DYNAMIC: u32 = 2;
const R_AARCH64_IRELATIVE: u32 = 1032;

fn rd16(vm: &Vm, addr: u64) -> Option<u16> {
    let b = vm.mem.read(addr, 2).ok()?;
    Some(u16::from_le_bytes([b[0], b[1]]))
}
fn rd32(vm: &Vm, addr: u64) -> Option<u32> {
    let b = vm.mem.read(addr, 4).ok()?;
    Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}
fn rd64(vm: &Vm, addr: u64) -> Option<u64> {
    let b = vm.mem.read(addr, 8).ok()?;
    Some(u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]))
}

/// Scan down from `slot_va` (page-aligned) for an ELF64 little-endian ET_DYN
/// AArch64 image header. Returns its base VA. Bounded to 8 MiB / 2048 pages.
fn find_guest_elf_base(vm: &Vm, slot_va: u64) -> Option<u64> {
    let mut cur = slot_va & !(GUEST_PAGE - 1);
    for _ in 0..2048 {
        if let Ok(h) = vm.mem.read(cur, 20) {
            if h[0] == 0x7f && h[1] == b'E' && h[2] == b'L' && h[3] == b'F'
                && h[4] == 2 && h[5] == 1            // ELFCLASS64, ELFDATA2LSB
                && h[6] == 1                          // EV_CURRENT
                && u16::from_le_bytes([h[16], h[17]]) == 3  // ET_DYN
                && u16::from_le_bytes([h[18], h[19]]) == 183 // EM_AARCH64
            {
                return Some(cur);
            }
        }
        if cur < GUEST_PAGE { break; }
        cur -= GUEST_PAGE;
    }
    None
}

/// Decode an AArch64 `ADR X0, #imm` instruction and return the absolute target
/// `pc + sign_extend(imm)`. Returns None for ADRP or a different destination.
fn adr_x0_target(word: u32, pc: u64) -> Option<u64> {
    // ADR: 0b0 immlo(2) 10000 immhi(19) Rd(5). ADRP has bit31 == 1.
    if word & 0x8000_0000 != 0 { return None; }          // not ADR (ADRP/other)
    if word & 0x1f00_0000 != 0x1000_0000 { return None; } // opcode 10000
    if (word & 0x1f) != 0 { return None; }                // Rd must be X0
    let immlo = ((word >> 29) & 0x3) as i64;
    let immhi = ((word >> 5) & 0x7ffff) as i64;
    let imm = ((immhi << 2) | immlo) as i64;
    let imm = if imm & (1 << 20) != 0 { imm - (1 << 21) } else { imm };
    Some(pc.wrapping_add(imm as u64))
}

/// Recover the IFUNC implementation address for a zero GOT slot by parsing the
/// owning ELF image in guest memory. Fully version-independent.
fn irelative_impl_from_guest(vm: &Vm, slot_va: u64) -> Option<u64> {
    let base = find_guest_elf_base(vm, slot_va)?;
    let phoff = rd64(vm, base + 0x20)?;
    let phentsize = rd16(vm, base + 0x36)? as u64;
    let phnum = rd16(vm, base + 0x38)? as u64;
    if phentsize < 56 { return None; }

    let mut rela_vaddr = 0u64;
    let mut rela_size = 0u64;
    let mut rela_ent = 24u64;
    let mut found_dyn = false;
    for i in 0..phnum {
        let ph = base + phoff + i * phentsize;
        let p_type = rd32(vm, ph)?;
        if p_type != PT_DYNAMIC { continue; }
        let p_vaddr = rd64(vm, ph + 0x10)?;
        let p_filesz = rd64(vm, ph + 0x20)?;
        found_dyn = true;
        let mut d = base + p_vaddr;
        let end = d + p_filesz;
        while d + 16 <= end {
            let tag = match rd64(vm, d) { Some(v) => v as i64, None => break };
            let val = match rd64(vm, d + 8) { Some(v) => v, None => break };
            match tag {
                DT_NULL => break,
                DT_RELA => rela_vaddr = val,
                DT_RELASZ => rela_size = val,
                DT_RELAENT => rela_ent = val,
                _ => {}
            }
            d += 16;
        }
        break;
    }
    if !found_dyn || rela_vaddr == 0 || rela_size == 0 { return None; }
    if rela_ent < 24 { rela_ent = 24; }

    let target_off = slot_va.wrapping_sub(base);
    let mut r = base + rela_vaddr;
    let end = r + rela_size;
    while r + 24 <= end {
        let r_offset = match rd64(vm, r) { Some(v) => v, None => break };
        let r_info = match rd64(vm, r + 8) { Some(v) => v, None => break };
        let r_addend = match rd64(vm, r + 16) { Some(v) => v, None => break };
        let r_type = (r_info & 0xffff_ffff) as u32;
        if r_type == R_AARCH64_IRELATIVE && r_offset == target_off {
            let resolver = base.wrapping_add(r_addend);
            // Default IFUNC implementation: scan the first 32 instructions for
            // the first `adr x0, #imm` (bionic resolvers: bti c; ldrb/tbnz;
            // adr x0, impl; ret). Return its absolute target.
            for i in 0..32u64 {
                let pc = resolver + i * 4;
                if let Some(w) = rd32(vm, pc) {
                    if let Some(impl_va) = adr_x0_target(w, pc) {
                        return Some(impl_va);
                    }
                    if w == 0xd65f_03c0 { break; } // ret before any adr x0
                }
            }
            return None;
        }
        r += rela_ent;
    }
    None
}

static KERNEL_EXIT: AtomicI32 = AtomicI32::new(-1);
static KERNEL_SHUTDOWN: AtomicI32 = AtomicI32::new(0);
static KERNEL_STOP: AtomicBool = AtomicBool::new(false);
static KERNEL_START_MS: AtomicU64 = AtomicU64::new(0);
static KERNEL_ENTRY: AtomicU64 = AtomicU64::new(0);
static KERNEL_STEPS: AtomicU64 = AtomicU64::new(0);
/// Guest-physical base (`uml_physmem`): __va(phys) == UML_PHYSMEM_BASE + phys.
/// Captured from the big physmem-window mmap where address == __va(offset),
/// so base == address - offset. Used to read demand-paged guest code pages
/// from their real host location when the backing fd has no data (MAP_ANON).
static UML_PHYSMEM_BASE: AtomicU64 = AtomicU64::new(0);
static KERNEL_ENTRIES: AtomicU64 = AtomicU64::new(0);
static KERNEL_ROOT: Mutex<Option<String>> = Mutex::new(None);

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

extern "C" {
    fn write(fd: c_int, buf: *const c_void, n: usize) -> isize;
    fn read(fd: c_int, buf: *mut c_void, n: usize) -> isize;
    fn pread(fd: c_int, buf: *mut c_void, n: usize, off: i64) -> isize;
    fn open(path: *const c_char, flags: c_int, ...) -> c_int;
    fn close(fd: c_int) -> c_int;
    fn fcntl(fd: c_int, cmd: c_int, ...) -> c_int;
    fn ioctl(fd: c_int, req: c_ulong, ...) -> c_int;
    fn mmap(addr: *mut c_void, len: usize, prot: c_int, flags: c_int, fd: c_int, off: i64) -> *mut c_void;
    fn mprotect(addr: *mut c_void, len: usize, prot: c_int) -> c_int;
    fn munmap(addr: *mut c_void, len: usize) -> c_int;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    // Darwin libc stdio globals the UML kernel's console uses. Declared here
    // so the bridge can hand the kernel a valid FILE*-slot pointer.
    #[link_name = "__stdoutp"]
    static DARWIN_STDOUTP: *mut c_void;
    #[link_name = "__swbuf"]
    static DARWIN_SWBUF: *mut c_void;

    #[cfg(any(target_os = "macos", target_os = "ios"))]
    fn __error() -> *mut c_int;
    fn malloc(size: usize) -> *mut c_void;
    fn free(ptr: *mut c_void);
    fn abort() -> !;
    fn getpid() -> c_int;
    fn sched_yield() -> c_int;
    fn getentropy(buf: *mut c_void, len: usize) -> c_int;
    fn sysconf(name: c_int) -> i64;
    fn getpagesize() -> c_int;
    fn mincore(addr: *mut c_void, len: usize, vec: *mut u8) -> c_int;
    fn uname(buf: *mut c_void) -> c_int;
    fn getcwd(buf: *mut c_char, size: usize) -> *mut c_char;
    fn chdir(path: *const c_char) -> c_int;
    fn access(path: *const c_char, mode: c_int) -> c_int;
    fn unlink(path: *const c_char) -> c_int;
    fn lseek(fd: c_int, off: i64, whence: c_int) -> i64;
    fn ftruncate(fd: c_int, len: i64) -> c_int;
    fn fsync(fd: c_int) -> c_int;
    fn isatty(fd: c_int) -> c_int;
    fn tcgetattr(fd: c_int, termios: *mut c_void) -> c_int;
    fn tcsetattr(fd: c_int, action: c_int, termios: *const c_void) -> c_int;
    fn cfmakeraw(termios: *mut c_void);
    fn grantpt(fd: c_int) -> c_int;
    fn unlockpt(fd: c_int) -> c_int;
    fn pipe(fds: *mut c_int) -> c_int;
    fn socket(domain: c_int, kind: c_int, protocol: c_int) -> c_int;
    fn socketpair(domain: c_int, kind: c_int, protocol: c_int, fds: *mut c_int) -> c_int;
    fn shutdown(fd: c_int, how: c_int) -> c_int;
    fn bind(fd: c_int, addr: *const c_void, len: u32) -> c_int;
    fn connect(fd: c_int, addr: *const c_void, len: u32) -> c_int;
    fn accept(fd: c_int, addr: *mut c_void, len: *mut u32) -> c_int;
    fn recvfrom(fd: c_int, buf: *mut c_void, len: usize, flags: c_int, from: *mut c_void, fromlen: *mut u32) -> isize;
    fn sendto(fd: c_int, buf: *const c_void, len: usize, flags: c_int, to: *const c_void, tolen: u32) -> isize;
    fn recvmsg(fd: c_int, msg: *mut c_void, flags: c_int) -> isize;
    fn sendmsg(fd: c_int, msg: *const c_void, flags: c_int) -> isize;
    fn poll(fds: *mut c_void, nfds: u64, timeout: c_int) -> c_int;
    fn sigaction(sig: c_int, action: *const c_void, old: *mut c_void) -> c_int;
    fn signal(sig: c_int, handler: usize) -> usize;
    fn setitimer(which: c_int, value: *const c_void, old: *mut c_void) -> c_int;
    fn pause() -> c_int;
    fn kill(pid: c_int, sig: c_int) -> c_int;
    fn strlen(s: *const c_char) -> usize;
    fn strnlen(s: *const c_char, max: usize) -> usize;
    fn strcmp(a: *const c_char, b: *const c_char) -> c_int;
    fn strncmp(a: *const c_char, b: *const c_char, n: usize) -> c_int;
    fn strchr(s: *const c_char, c: c_int) -> *mut c_char;
    fn strtol(s: *const c_char, end: *mut *mut c_char, base: c_int) -> i64;
    fn strtoul(s: *const c_char, end: *mut *mut c_char, base: c_int) -> u64;
    fn strlcpy(dst: *mut c_char, src: *const c_char, size: usize) -> usize;
    fn memcpy(dst: *mut c_void, src: *const c_void, n: usize) -> *mut c_void;
    fn memmove(dst: *mut c_void, src: *const c_void, n: usize) -> *mut c_void;
    fn memset(dst: *mut c_void, c: c_int, n: usize) -> *mut c_void;
    fn memcmp(a: *const c_void, b: *const c_void, n: usize) -> c_int;
    fn memchr(s: *const c_void, c: c_int, n: usize) -> *mut c_void;

    fn pthread_create(thread: *mut *mut c_void, attr: *const c_void,
                      start: extern "C" fn(*mut c_void) -> *mut c_void,
                      arg: *mut c_void) -> c_int;
    fn pthread_join(thread: *mut c_void, retval: *mut *mut c_void) -> c_int;
    fn pthread_exit(retval: *mut c_void) -> !;
    fn pthread_self() -> *mut c_void;
    fn pthread_equal(a: *mut c_void, b: *mut c_void) -> c_int;
    fn pthread_cancel(thread: *mut c_void) -> c_int;
    fn pthread_kill(thread: *mut c_void, sig: c_int) -> c_int;
    fn pthread_setname_np(name: *const c_char) -> c_int;
    fn pthread_key_create(key: *mut u32, destructor: Option<extern "C" fn(*mut c_void)>) -> c_int;
    fn pthread_getspecific(key: u32) -> *mut c_void;
    fn pthread_setspecific(key: u32, value: *const c_void) -> c_int;
    fn pthread_mutex_lock(mutex: *mut c_void) -> c_int;
    fn pthread_mutex_unlock(mutex: *mut c_void) -> c_int;
    fn pthread_cond_signal(cond: *mut c_void) -> c_int;
    fn pthread_cond_broadcast(cond: *mut c_void) -> c_int;
    fn pthread_cond_wait(cond: *mut c_void, mutex: *mut c_void) -> c_int;
    fn pthread_cond_timedwait(cond: *mut c_void, mutex: *mut c_void, abstime: *const c_void) -> c_int;
    fn pthread_once(once: *mut c_void, init: extern "C" fn()) -> c_int;
    fn pthread_sigmask(how: c_int, set: *const c_void, old: *mut c_void) -> c_int;
}

#[no_mangle]
pub extern "C" fn graft_kernel_host_write(fd: c_int, buf: *const c_void, len: usize) -> isize {
    if !buf.is_null() && len <= 1024 * 1024 && (fd == 1 || fd == 2 || fd == 10) {
        let bytes = unsafe { std::slice::from_raw_parts(buf as *const u8, len) };
        if let Ok(mut log) = KERNEL_LOG.lock() {
            if log.len() < 8 * 1024 * 1024 {
                log.extend_from_slice(bytes);
            }
        }
    }
    unsafe { write(fd, buf, len) }
}

#[no_mangle]
pub extern "C" fn graft_kernel_host_read(fd: c_int, buf: *mut c_void, len: usize) -> isize {
    unsafe { read(fd, buf, len) }
}

#[no_mangle]
pub extern "C" fn graft_kernel_host_open(path: *const c_char, flags: c_int, mode: c_int) -> c_int {
    unsafe { open(path, flags, mode) }
}

#[no_mangle]
pub extern "C" fn graft_kernel_host_close(fd: c_int) -> c_int {
    unsafe { close(fd) }
}

#[no_mangle]
pub extern "C" fn graft_kernel_host_mmap(addr: *mut c_void, len: usize, prot: c_int,
                                          flags: c_int, fd: c_int, off: i64) -> *mut c_void {
    unsafe { mmap(addr, len, prot, flags, fd, off) }
}

static mut SBRK_ARENA: [u8; 32 * 1024 * 1024] = [0; 32 * 1024 * 1024];
static mut SBRK_POS: usize = 0;

#[no_mangle]
pub extern "C" fn graft_kernel_sbrk(incr: isize) -> *mut c_void {
    unsafe {
        let base = SBRK_ARENA.as_mut_ptr();
        if incr < 0 {
            return (base as usize).wrapping_add(SBRK_POS.wrapping_sub((-incr) as usize)) as *mut c_void;
        }
        let old = SBRK_POS;
        let need = incr as usize;
        if old + need > SBRK_ARENA.len() {
            return usize::MAX as *mut c_void;
        }
        SBRK_POS = old + need;
        (base as usize).wrapping_add(old) as *mut c_void
    }
}

#[no_mangle]
pub extern "C" fn graft_kernel_error_slot() -> *mut c_int {
    static mut ERRNO_SLOT: c_int = 0;
    unsafe { &mut ERRNO_SLOT as *mut c_int }
}

#[no_mangle]
pub extern "C" fn graft_kernel_memset_chk(dst: *mut c_void, c: c_int, len: usize, dstlen: usize) -> *mut c_void {
    if len > dstlen {
        unsafe { abort() }
    }
    unsafe { memset(dst, c, len) }
}

#[no_mangle]
pub extern "C" fn darwin_uml_abort() -> ! {
    KERNEL_EXIT.store(134, Ordering::SeqCst);
    KERNEL_STOP.store(true, Ordering::SeqCst);
    unsafe { pthread_exit(std::ptr::null_mut()) }
}

#[no_mangle]
pub extern "C" fn darwin_uml_exit(status: c_int, _caller: *mut c_void) -> ! {
    KERNEL_EXIT.store(status, Ordering::SeqCst);
    KERNEL_STOP.store(true, Ordering::SeqCst);
    unsafe { pthread_exit(std::ptr::null_mut()) }
}

#[no_mangle]
pub extern "C" fn darwin_uml_guest_shutdown(kind: c_int, _command: *const c_char) {
    KERNEL_SHUTDOWN.store(kind, Ordering::SeqCst);
}

#[no_mangle]
pub extern "C" fn darwin_uml_stop_fd() -> c_int { -1 }
#[no_mangle]
pub extern "C" fn darwin_uml_stop_requested() -> c_int {
    if KERNEL_STOP.load(Ordering::SeqCst) { 1 } else { 0 }
}

#[no_mangle]
pub extern "C" fn darwin_uml_open(path: *const c_char, flags: c_int, mode: c_int) -> c_int {
    unsafe { open(path, flags, mode) }
}
#[no_mangle]
pub extern "C" fn darwin_uml_close(fd: c_int) -> c_int { unsafe { close(fd) } }
#[no_mangle]
pub extern "C" fn darwin_uml_fcntl(fd: c_int, cmd: c_int, arg: i64) -> c_int {
    unsafe { fcntl(fd, cmd, arg) }
}
#[no_mangle]
pub extern "C" fn darwin_uml_ioctl(fd: c_int, req: c_ulong, arg: *mut c_void) -> c_int {
    unsafe { ioctl(fd, req, arg) }
}

#[no_mangle]
pub extern "C" fn darwin_uml_guest_hwcap() -> c_ulong { 0 }
#[no_mangle]
pub extern "C" fn darwin_uml_guest_hwcap2() -> c_ulong { 0 }
#[no_mangle]
pub extern "C" fn darwin_uml_guest_compat_hwcap() -> c_ulong { 0 }
#[no_mangle]
pub extern "C" fn darwin_uml_guest_compat_hwcap2() -> c_ulong { 0 }
#[no_mangle]
pub extern "C" fn darwin_uml_guest_top_byte_ignore() -> c_ulong { 0 }
#[no_mangle]
pub extern "C" fn darwin_uml_guest_sme_vector_length() -> c_ulong { 0 }
#[no_mangle]
pub extern "C" fn darwin_uml_guest_cpu_model_name() -> *const c_char {
    b"Apple A11\0".as_ptr() as *const c_char
}
#[no_mangle]
pub extern "C" fn darwin_uml_static_guest_interrupt_sequence(_seq: *const u32, _snapshot: u32) -> c_int { 0 }

#[no_mangle]
pub extern "C" fn darwin_uml_net_open(_mac: *mut u8, mtu: *mut u32) -> c_int {
    if !mtu.is_null() { unsafe { *mtu = 1500 } }
    -1
}
#[no_mangle]
pub extern "C" fn darwin_uml_net_irq_fd() -> c_int { -1 }
#[no_mangle]
pub extern "C" fn darwin_uml_net_read(_buf: *mut c_void, _cap: c_ulong) -> c_int { 0 }
#[no_mangle]
pub extern "C" fn darwin_uml_net_write(_buf: *const c_void, _len: c_ulong) -> c_int { 0 }

#[no_mangle]
pub extern "C" fn darwin_uml_physmem_release(_off: u64, _len: u64) -> c_int { 0 }
#[no_mangle]
pub extern "C" fn darwin_uml_physmem_commit(_off: u64, _len: u64) -> c_int { 0 }
#[no_mangle]
pub extern "C" fn darwin_uml_vm_batch_begin(_gen: c_ulong) -> c_int { 0 }
#[no_mangle]
pub extern "C" fn darwin_uml_vm_batch_end() -> c_int { 0 }
#[no_mangle]
pub extern "C" fn darwin_uml_vm_walker_lock(_gen: c_ulong) -> c_int { 0 }
#[no_mangle]
pub extern "C" fn darwin_uml_vm_walker_unlock(_gen: c_ulong) -> c_int { 0 }
#[no_mangle]
pub extern "C" fn darwin_uml_vm_destroy(_gen: c_ulong) -> c_int { 0 }
#[no_mangle]
pub extern "C" fn darwin_uml_vm_flush_generation(_gen: c_ulong) -> c_int { 0 }
#[no_mangle]
pub extern "C" fn darwin_uml_vm_activate(_gen: c_ulong) -> c_int { 0 }
#[no_mangle]
pub extern "C" fn darwin_uml_vm_drop(addr: *mut c_void, len: c_ulong) -> c_int {
    let start = addr as u64;
    let end = start.saturating_add(len as u64);
    let base = UML_PHYSMEM_BASE.load(Ordering::Relaxed);
    if base == 0 || end <= start { return 0 }
    let Ok(mut map) = SHADOW_PHYS.lock() else { return 0 };
    let mut page = start & !0xfff;
    while page < end {
        if let Some(phys) = map.remove(&page) {
            let dst = (base + phys) as *mut c_void;
            let mut src_res = 0u8;
            let mut dst_res = 0u8;
            // Publish whenever the kernel-space alias quarter has been touched.
            // Requiring the direct physmap quarter to be resident first is wrong
            // for freshly allocated pages: guest RAM is MAP_ANON, so a page that
            // EROFS LZ4 just decompressed through a vmap/kmap alias is NOT
            // resident at base+phys yet, and mincore(dst) == 0 skips the copy
            // entirely. That leaves the file's PT_DYNAMIC page all zeros
            // (observed as "empty/missing DT_HASH/DT_GNU_HASH" in libdl.so).
            // Writing to the anonymous destination below demands it in safely.
            // When dst is already resident, only overwrite it with non-zero
            // shadow data so an untouched 4 KiB quarter of a resident 16 KiB
            // host page cannot clobber live physical data with zeros.
            let src_resident =
                unsafe { mincore(page as *mut c_void, 4096, &mut src_res) } == 0
                && src_res & 1 != 0;
            let dst_resident =
                unsafe { mincore(dst, 4096, &mut dst_res) } == 0
                && dst_res & 1 != 0;
            let src_nonzero = src_resident && unsafe {
                std::slice::from_raw_parts(page as *const u8, 4096)
                    .iter()
                    .any(|&b| b != 0)
            };
            if src_resident && (!dst_resident || src_nonzero) {
                unsafe {
                    std::ptr::copy_nonoverlapping(page as *const u8, dst as *mut u8, 4096);
                }
            }
        }
        page = match page.checked_add(4096) { Some(p) => p, None => break };
    }
    0
}
#[no_mangle]
pub extern "C" fn darwin_uml_vm_flush_generation_code(_gen: c_ulong, _addr: c_ulong, _len: c_ulong) -> c_int { 0 }
#[no_mangle]
pub extern "C" fn darwin_uml_vm_invalidate_code(_gen: c_ulong, _addr: c_ulong, _len: c_ulong) -> c_int { 0 }
#[no_mangle]
pub extern "C" fn darwin_uml_vm_invalidate_code_frame(_gen: c_ulong, _addr: c_ulong, _len: c_ulong,
                                                     _fd: c_int, _off: u64) -> c_int { 0 }
#[no_mangle]
pub extern "C" fn darwin_uml_vm_invalidate_code_frames(_fd: c_int, _off: u64, _len: u64) -> c_int { 0 }
#[no_mangle]
pub extern "C" fn darwin_uml_vm_sync_from_backing(_addr: c_ulong) -> c_int { 0 }
/// Publish the interpreter's user-space shadow page for `addr` into the guest
/// physical page `off` before the kernel touches it through its own alias.
///
/// The interpreter executes guest EL0 code against `vm.mem` (4 KiB shadow
/// pages), while the guest kernel's uaccess reads/writes the same user address
/// through `page_address(page)` = `UML_PHYSMEM_BASE + phys`. A store from
/// interpreted code only updates the shadow, so without this publish the
/// kernel sees stale physical bytes: `copy_from_user()` of a pathname the
/// linker just built on its stack read the old stack content and openat()
/// returned -ENOENT for files that exist. uaccess.c calls this bridge function
/// from maybe_map() with (user VA, physmem fd, guest phys offset) right before
/// every copy_from_user/copy_to_user.
#[no_mangle]
pub extern "C" fn darwin_uml_vm_discard_if_stale(addr: c_ulong, fd: c_int, off: u64) -> c_int {
    if fd < 0 { return 0; }
    let base = UML_PHYSMEM_BASE.load(Ordering::Relaxed);
    if base == 0 || off >= 0x8_0000_0000 { return 0; }
    let va = (addr as u64) & !0xfff;
    if !is_guest_user_addr(va) { return 0; }

    // UML passes UMM_ANON (0x7ffff000) as the phys offset for EVERY anonymous
    // user mapping; it is a sentinel, not a distinct physical page. Writing
    // the shadow to UML_PHYSMEM_BASE + 0x7ffff000 aliases all anonymous pages
    // onto one physical page: a later remap of libc++.so's .bss reads whatever
    // anonymous page was published last and zeroes earlier writes (observed in
    // klog20: std::locale __imp_->facets[1..19] all NULL while [20..29] were
    // intact -> std::bad_cast -> Android init SIGABRT). For anonymous pages the
    // interpreter shadow stays authoritative (dirty bit kept so re-maps can
    // restore it) and we mirror the bytes to the host VA itself, which is what
    // copy_from_user() actually reads.
    let anon = off == 0x7ffff000;
    let bytes = {
        let Ok(st) = KERNEL_STATE.lock() else { return 0 };
        let Some(state) = st.as_ref() else { return 0 };
        // Only interpreter-written pages are authoritative over physical RAM.
        // During exec the kernel fills the initial stack through its own
        // mapping without a shadow sync; publishing such a partially synced
        // shadow wipes that data (observed: newfstatat("/init") -ENOENT).
        if !anon && !state.vm.mem.is_dirty(va) { return 0; }
        match state.vm.mem.read(va, GUEST_PAGE as usize) {
            Ok(b) => b,
            Err(_) => return 0,
        }
    };
    if !anon {
        // Clear dirty only after publishing to the real guest-physical page.
        if let Ok(mut st) = KERNEL_STATE.lock() {
            if let Some(state) = st.as_mut() {
                let _ = state.vm.mem.take_dirty(va);
            }
        }
    }
    let dst = if anon { va as *mut u8 } else { (base + off) as *mut u8 };
    let differs = unsafe {
        let cur = std::slice::from_raw_parts(dst as *const u8, GUEST_PAGE as usize);
        cur != &bytes[..]
    };
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), dst, GUEST_PAGE as usize);
    }
    if differs {
        static P: AtomicI32 = AtomicI32::new(0);
        if P.fetch_add(1, Ordering::SeqCst) < 16 {
            let nz = bytes.iter().filter(|&&b| b != 0).count();
            eprintln!("[diag] SHADOW-PUBLISH va={:#x} off={:#x} nonzero={} head={:02x?}",
                      va, off, nz, &bytes[..8]);
        }
    }
    0
}
/// Ensure every guest page covered by `[addr, addr+len)` is materialised in
/// the software interpreter page table before a copy_in. The UML kernel's
/// copy_to_user() writes guest ELF/code bytes into the *host* mapping and then
/// mirrors them here; without a materialised page the mirror silently failed
/// (write -> Unmapped), so exec'd userspace code never appeared in `vm.mem` and
/// the interpreter faulted on its first fetch. Pages are materialised RWX
/// (the shadow MMU is a simulator, not a security boundary): exec'd ELF pages
/// need EXEC for fetch and the Linux PTEs remain the authoritative permission
/// source. Widening here avoids one extra fault round-trip per code page.
fn ensure_pages_for_write(mem: &mut crate::mem::Memory, addr: u64, len: u64) {
    if len == 0 { return }
    let start = (addr / GUEST_PAGE) * GUEST_PAGE;
    let end = ((addr + len + GUEST_PAGE - 1) / GUEST_PAGE) * GUEST_PAGE;
    let mut p = start;
    while p < end {
        if mem.prot_at(p).is_none() {
            let _ = mem.map_zeroed(p, GUEST_PAGE, Prot::RWX);
        }
        p += GUEST_PAGE;
    }
}

#[no_mangle]
pub extern "C" fn darwin_uml_vm_retry_fault(addr: c_ulong, exec: c_int, write: c_int) -> c_int {
    // The kernel calls this only after Linux PTEs already grant the access:
    // the page is genuinely valid, it is merely missing from the interpreter's
    // shadow page table. guest VA == host VA, and the host page is backed by a
    // real anonymous mapping the kernel wrote through. Mirror one host page
    // into `vm.mem` so the interpreter can re-fetch/re-access it. Returning 1
    // tells userspace() to retry the faulting instruction.
    let page_base = (addr as u64 / GUEST_PAGE) * GUEST_PAGE;
    let mut residency = 0u8;
    let mc = unsafe { mincore(page_base as *mut c_void, GUEST_PAGE as usize, &mut residency) };
    {
        static N: AtomicI32 = AtomicI32::new(0);
        if N.fetch_add(1, Ordering::SeqCst) < 12 {
            eprintln!("[diag] retry_fault addr={:#x} exec={} write={} mincore={} residency={:#x}",
                      addr, exec, write, mc, residency);
        }
    }
    // Only trust pages the host confirms are resident; reading a genuinely
    // unmapped host address would crash the carrier with SIGSEGV.
    if mc != 0 || (residency & 1) == 0 {
        return 0;
    }
    let mut host_page = vec![0u8; GUEST_PAGE as usize];
    unsafe {
        std::ptr::copy_nonoverlapping(
            page_base as *const u8,
            host_page.as_mut_ptr(),
            GUEST_PAGE as usize,
        );
    }
    if let Ok(mut st) = KERNEL_STATE.lock() {
        if let Some(state) = st.as_mut() {
            let _ = state.vm.mem.unmap(page_base, GUEST_PAGE);
            // An execute fault needs EXEC on the shadow page; a data fault
            // needs WRITE for a store. Grant RWX to avoid a second fault —
            // the Linux PTEs remain the authoritative permission source.
            let prot = if exec != 0 || write != 0 { Prot::RWX } else { Prot::RW };
            if state.vm.mem.map_with_prot(page_base, host_page, prot).is_ok() {
                return 1;
            }
        }
    }
    0
}

#[no_mangle]
pub extern "C" fn darwin_uml_vm_sync_from_buffer(addr: c_ulong, buffer: *const c_void, len: c_ulong) -> c_int {
    if buffer.is_null() || len == 0 { return 0 }
    {
        static N: AtomicI32 = AtomicI32::new(0);
        if N.fetch_add(1, Ordering::SeqCst) < 12 {
            let first4 = unsafe { std::slice::from_raw_parts(buffer as *const u8, 4.min(len as usize)) };
            eprintln!("[diag] sync_from_buffer addr={:#x} len={:#x} first={:02x?}", addr, len, first4);
        }
    }
    let bytes = unsafe { std::slice::from_raw_parts(buffer as *const u8, len as usize) };
    if let Ok(mut st) = KERNEL_STATE.lock() {
        if let Some(state) = st.as_mut() {
            ensure_pages_for_write(&mut state.vm.mem, addr, len);
            let _ = state.vm.mem.write_from_kernel(addr, bytes);
            return 0;
        }
    }
    -1
}

#[no_mangle]
pub extern "C" fn darwin_uml_vm_map(address: *mut c_void, fd: c_int, offset: u64,
                                    length: c_ulong, protection: c_int,
                                    _guest_code: c_int, _guest_writable: c_int) -> c_int {
    let addr = address as u64;
    let len = length as u64;
    if len == 0 { return 0 }

    // Guest user-space mappings live at high VAs (0x7fff...). Trace those
    // specifically: exec'd ELF segments must be mirrored into vm.mem or the
    // interpreter faults on the first fetch.
    if is_guest_user_addr(addr) {
        static U: AtomicI32 = AtomicI32::new(0);
        if U.fetch_add(1, Ordering::SeqCst) < 1200 {
            eprintln!("[diag] vm_map USER addr={:#x} len={:#x} fd={} off={:#x} prot={:#x} guest_code={} guest_writable={}",
                      addr, len, fd, offset, protection, _guest_code, _guest_writable);
        }
    }

    // One-shot diagnostics: report the exact guest-RAM mapping requests so a
    // native-Darwin CI run can confirm the mapped window covers the addresses
    // paging_init() touches (SIGBUS here means an access fell outside it).
    {
        static VM_TRACE_N: AtomicI32 = AtomicI32::new(0);
        let n = VM_TRACE_N.fetch_add(1, Ordering::SeqCst);
        if n < 24 {
            eprintln!("[vmmap] n={} addr={:#x} len={:#x} fd={} off={:#x} prot={:#x}",
                      n, addr, len, fd, offset, protection);
        }
    }

    // The UML kernel runs NATIVELY on the host pthread, so its C code touches
    // guest-physical addresses as REAL host pointers (e.g. memset on
    // empty_zero_page in paging_init). We must therefore back `address` with a
    // real host mapping, not only with the software interpreter page table —
    // otherwise the first write to guest RAM raises SIGSEGV ("Segfault with
    // no mm" in paging_init). Map host page-aligned, MAP_FIXED at the exact VA.
    let page = { let v = unsafe { getpagesize() }; if v > 0 { v as usize } else { 4096 } };
    let aligned = (addr as usize / page) * page;
    let mut span = ((len as usize) + (addr as usize - aligned) + page - 1) / page * page;

    // With the kernel now loaded at its linked VA (bias == 0), __pa() is
    // correct and the guest RAM window sits at 48 GB+, far from the host
    // runtime and its dyld shared cache.
    // ROOT CAUSE of the end-1page fault, confirmed on a real Darwin runner:
    // the kernel-image mapping uses PROT_READ|PROT_WRITE and succeeds, while
    // guest RAM asked for prot=0x7 (RWX) and got MAP_FAILED. Darwin/iOS forbid
    // anonymous MAP_FIXED pages that are also PROT_EXEC (W^X / code signing):
    // an anonymous page cannot be made executable without a JIT entitlement.
    // Guest RAM is DATA memory only — the kernel's C code reads/writes it
    // natively, and guest instruction fetch goes through the software Vm
    // interpreter, so no host RX is needed. Always map guest RAM RW (never X).
    let prot = PROT_READ | PROT_WRITE;

    // memblock_alloc_low() can hand out a page slightly past the requested
    // physmem window (the iomem tail). The observed fault was at end+~252 KB.
    // A small 2 MB slack covers it; a huge 64 MB slack pushed the single
    // MAP_FIXED window across host mappings and made mmap fail outright.
    //
    // Only the large guest-RAM window may grow. The kernel also maps single
    // 16 KiB init_mm PTE slots here (vmalloc areas, which include every task's
    // VMAP stack). A MAP_FIXED span reaching 2 MB past such a slot silently
    // replaces the live kernel mappings that follow it — that wiped a
    // switched-out kthreadd stack and made the first resume jump to pc=0.
    if len >= 16 * 1024 * 1024 {
        span += 2 * 1024 * 1024;
        // setup_physmem maps the physical-memory window with
        // os_map_memory(reserve_end, physmem_fd, reserve, map_size, ...), i.e.
        // darwin_uml_vm_map(address=reserve_end, offset=reserve). Because
        // __va(reserve) = uml_physmem + reserve == reserve_end, we recover
        // uml_physmem = address - offset. This is the ONLY reliable way to
        // translate a guest physical page number into its host address here.
        if fd >= 0 && offset <= addr {
            let base = addr - offset;
            if UML_PHYSMEM_BASE.load(Ordering::Relaxed) == 0 {
                UML_PHYSMEM_BASE.store(base, Ordering::Relaxed);
                eprintln!("[diag] UML_PHYSMEM_BASE={:#x} (addr={:#x} off={:#x})",
                          base, addr, offset);
            }
        }
    }

    // macOS/iOS refuse a SINGLE MAP_FIXED|MAP_ANON mapping of ~2 GB (verified:
    // real=MAP_FAILED at both 0x10d400000 and 0xc01c00000), while the 22 MB
    // kernel-image mapping succeeds. Split the guest-RAM window into 32 MB
    // pieces and MAP_FIXED each one; the result is one contiguous RWX range.
    // Guest RAM is anonymous (never MAP_SHARED) so there is no file EOF to
    // SIGBUS on when the kernel touches the iomem tail.
    // Preserve the untouched quarters of a 16 KiB host page when the kernel
    // re-maps a single 4 KiB slot into it: MAP_FIXED|MAP_ANON otherwise wipes
    // the other three live quarters. This applies to USER mappings too —
    // mprotect/COW on a single 4 KiB guest page re-enters here with a 16 KiB
    // host-aligned span, and wiping the adjacent three quarters silently
    // zeroed live .data/.bss bytes (suspected in the libcrypto AES-GCM KAT).
    let saved_host_page: Option<(usize, Vec<u8>)> =
        if span <= page {
            let mut res = 0u8;
            if unsafe { mincore(aligned as *mut c_void, page, &mut res) } == 0 && res & 1 != 0 {
                let bytes = unsafe {
                    std::slice::from_raw_parts(aligned as *const u8, page).to_vec()
                };
                Some((aligned, bytes))
            } else { None }
        } else { None };

    const CHUNK: usize = 32 * 1024 * 1024;
    let mut off = 0usize;
    let mut all_ok = true;
    while off < span {
        let chunk = core::cmp::min(CHUNK, span - off);
        let at = aligned + off;
        let mut real = unsafe {
            mmap(at as *mut c_void, chunk, prot,
                 MAP_PRIVATE | MAP_ANON_APPLE | MAP_FIXED, -1, 0)
        };
        if real as usize == usize::MAX || real as usize != at {
            #[cfg(any(target_os = "macos", target_os = "ios"))]
            let eno = unsafe { *__error() };
            #[cfg(not(any(target_os = "macos", target_os = "ios")))]
            let eno = -1;
            eprintln!("[vmmap] chunk mmap FAILED at={:#x} chunk={:#x} real={:#x} errno={} prot={:#x}",
                      at, chunk, real as usize, eno, prot);
            // Darwin can reject MAP_FIXED over a pre-existing mapping in the
            // high user VA window (observed: errno=12 ENOMEM at 0x7ffffec64000
            // while mapping the exec'd /init stack). saved_host_page above has
            // already snapshotted the whole 16 KiB host page, so tearing the
            // conflicting quarter down and re-mapping it is safe.
            if eno == 12 {
                unsafe { munmap(at as *mut c_void, chunk); }
                real = unsafe {
                    mmap(at as *mut c_void, chunk, prot,
                         MAP_PRIVATE | MAP_ANON_APPLE | MAP_FIXED, -1, 0)
                };
                eprintln!("[vmmap] retry after munmap at={:#x} real={:#x}", at, real as usize);
            }
            if real as usize == usize::MAX || real as usize != at {
                all_ok = false;
                break;
            }
        }
        off += chunk;
    }
    eprintln!("[vmmap] segmented mmap want={:#x} span={:#x} page={} mapped={:#x} ok={}",
              aligned, span, page, off, all_ok);
    if !all_ok {
        // Returning -1 makes the UML kernel retry the same VA forever (a 524 MB
        // log of ENOMEM). Keep the interpreter shadow authoritative and let the
        // guest proceed instead of livelocking on an unmappable host quarter.
        if is_guest_user_addr(addr) {
            static G: AtomicI32 = AtomicI32::new(0);
            if G.fetch_add(1, Ordering::SeqCst) < 8 {
                eprintln!("[vmmap] USER-MAP-GIVEUP addr={:#x} len={:#x} off={:#x}", addr, len, offset);
            }
            return 0;
        }
        return -1;
    }

    if let Some((base_addr, saved)) = saved_host_page {
        let lo = (addr as usize).saturating_sub(base_addr);
        let hi = lo.saturating_add(len as usize).min(saved.len());
        let dst = unsafe { std::slice::from_raw_parts_mut(base_addr as *mut u8, saved.len()) };
        if lo > 0 { dst[..lo].copy_from_slice(&saved[..lo]); }
        if hi < saved.len() { dst[hi..].copy_from_slice(&saved[hi..]); }
    }

    // One-shot proof: paging_init() writes empty_zero_page at end-1page and
    // that exact access keeps faulting. Probe the tail page HERE, from Rust,
    // so the log states unambiguously whether the host mapping covers it.
    // This distinguishes "mmap silently failed" from "UML window check".
    {
        static TAIL_PROBE_N: AtomicI32 = AtomicI32::new(0);
        if len > 16 * 1024 * 1024 && TAIL_PROBE_N.fetch_add(1, Ordering::SeqCst) == 0 {
            let tail_page = (addr + len - 0x1000) & !0xfff;
            let r = unsafe { std::ptr::read_volatile(tail_page as *const u8) };
            unsafe { std::ptr::write_volatile(tail_page as *mut u8, r) };
            eprintln!("[vmmap] tail page {:#x} probed writable OK", tail_page);
        }
    }

    // Fill from the backing mem_fd when it is small (boot data, stub pages).
    // Large guest-RAM maps are left zero-filled (macOS faults pages in lazily).
    if len <= 16 * 1024 * 1024 && (fd >= 0 || !is_guest_user_addr(addr)) {
        let mut buf = vec![0u8; len as usize];
        // UMM_ANON (0x7ffff000) is a shared sentinel offset used for EVERY
        // anonymous user mapping, never a real file/physmap offset.
        let mut got = if fd >= 0 && offset != 0x7ffff000 {
            unsafe { pread(fd, buf.as_mut_ptr() as *mut c_void, buf.len(), offset as i64) }
        } else { -1 };

        // ROOT CAUSE of the /init SIGILL (insn=0x0) and the later PLT/GOT
        // jump-to-zero: guest RAM is MAP_ANON, so demand-paged ELF pages
        // (code AND data/GOT) live in the host page at __va(phys) =
        // UML_PHYSMEM_BASE + phys, NOT in the anonymous backing fd. pread()
        // on that fd returns 0, leaving the shadow page all zeros. When the
        // fd yielded nothing, read the bytes straight from the host mirror
        // of that physical page. Apply to all guest user-space mappings
        // (is_guest_user_addr(addr)); only adopt bytes that are non-zero so
        // a genuinely zero backing page never clobbers content already
        // written by sync_from_buffer (e.g. the initial stack).
        if got <= 0 || buf.iter().all(|&b| b == 0) {
            let base = UML_PHYSMEM_BASE.load(Ordering::Relaxed);
            if base != 0 && offset != 0x7ffff000 && offset < 0x8_0000_0000_0000 {
                let host = (base + offset) as *const u8;
                let page = { let v = unsafe { getpagesize() }; if v > 0 { v as usize } else { 4096 } };
                let mut residency = 0u8;
                // Probe just the first host page: the whole physical page is
                // present once Linux has demand-paged it in, and probing a
                // multi-page span can fail if any tail page is not resident.
                if unsafe { mincore(host as *mut c_void, page, &mut residency) } == 0
                    && residency & 1 != 0 {
                    let mut mirror = vec![0u8; buf.len()];
                    unsafe { std::ptr::copy_nonoverlapping(host, mirror.as_mut_ptr(), mirror.len()) }
                    if mirror.iter().any(|&b| b != 0) {
                        buf.copy_from_slice(&mirror);
                        got = buf.len() as isize;
                    }
                }
            }
        }
        // Track kernel-space shadow quarters so darwin_uml_vm_drop can publish
        // writes made through vmap/kmap aliases back to the direct physmap.
        if !is_guest_user_addr(addr) && UML_PHYSMEM_BASE.load(Ordering::Relaxed) != 0
            && offset < 0x8_0000_0000_0000
        {
            if let Ok(mut map) = SHADOW_PHYS.lock() {
                let mut q = addr & !0xfff;
                let end = addr.saturating_add(len);
                while q < end {
                    map.insert(q, offset.saturating_add(q - addr));
                    q = match q.checked_add(4096) { Some(p) => p, None => break };
                }
            }
        }
        {
            static G: AtomicI32 = AtomicI32::new(0);
            if is_guest_user_addr(addr) && G.fetch_add(1, Ordering::SeqCst) < 1200 {
                let head = &buf[..buf.len().min(8)];
                eprintln!("[diag] vm_map USER-FILL addr={:#x} fd={} off={:#x} len={:#x} got={} code={} head={:02x?} base={:#x}",
                          addr, fd, offset, len, got, _guest_code, head, UML_PHYSMEM_BASE.load(Ordering::Relaxed));
            }
        }
        // ---- RELRO re-map: preserve linker-written GOT pages ----
        // Bionic applies GOT/PLT relocations, then calls mprotect(.got, PROT_READ)
        // for RELRO. UML implements mprotect as a re-map of the SAME VA with
        // prot=0x5 (R-X) and guest_writable=0. The generic fill above re-reads
        // the PRISTINE file bytes — where every JUMP_SLOT is still 0 — and would
        // clobber the relocations the linker just wrote (this is the observed
        // jump-to-zero: shadow/host GOT slot both became 0, then `br x17` -> pc=0).
        // For an already-mapped user page being re-mapped read-only, snapshot the
        // live shadow content and reuse it instead of the file bytes, so the
        // relocated GOT values survive RELRO. The shadow MMU is a simulator; the
        // Linux PTEs remain the authoritative permission source, so re-mapping
        // with RWX here is unchanged.
        // Two rescue sources, in priority order:
        //   (1) GOT_RESCUE: bytes snapshotted by darwin_uml_vm_unmap just before
        //       the RELRO mprotect tore the page down (already_mapped is false
        //       in that case, so the old in-place snapshot missed it).
        //   (2) in-place shadow snapshot: covers kernels that re-map WITHOUT a
        //       preceding unmap.
        let mut live: Option<Vec<u8>> = None;
        // Preserve live EL0 shadow bytes across user re-maps when the backing
        // supplies nothing. Guest RAM is MAP_ANON on the host, so the backing
        // at UML_PHYSMEM_BASE + offset is frequently still zero: EL0 writes
        // only live in `vm.mem`, and an earlier uaccess publish clears the
        // dirty bit without guaranteeing the host mirror was populated (fork
        // re-maps the child's TLS VMA with a fresh physical offset whose
        // backing is zero). Gating preservation on dirty alone WIPES live
        // TLS/canary bytes — observed in klog30 as fork's child losing
        // `tpidr+40` canary 0x61b806579f617d63 -> 0 and aborting with
        // "stack corruption detected (-fstack-protector)". But unconditionally
        // preferring stale shadow over a populated backing corrupts fresh
        // MAP_FIXED / exec mappings (klog31), so only fall back to live shadow
        // for anonymous pages, read-only RELRO re-maps, or zero-backed pages.
        if is_guest_user_addr(addr) {
            let end = addr.saturating_add(len);
            let mut merged = buf.clone();
            let mut any = false;
            let mut page = addr & !0xfff;
            while page < end {
                let lo = page.max(addr);
                let hi = (page + GUEST_PAGE as u64).min(end);
                let doff = (lo - addr) as usize;
                let dlen = (hi - lo) as usize;
                let backing_zero = dlen == 0 || buf[doff..doff + dlen].iter().all(|&b| b == 0);
                if _guest_writable == 0 || offset == 0x7ffff000 || backing_zero
                    || FORK_SEEN.load(Ordering::Relaxed) {
                    let mut snap = match KERNEL_STATE.lock() {
                        Ok(st) => st.as_ref().and_then(|s| {
                            s.vm.mem.read(page, GUEST_PAGE as usize).ok()
                                .filter(|b| b.iter().any(|&x| x != 0))
                        }),
                        Err(_) => None,
                    };
                    if snap.is_none() && backing_zero && FORK_SEEN.load(Ordering::Relaxed) {
                        snap = FORK_SHADOW.lock().ok().and_then(|f| f.get(&page).cloned());
                        if snap.is_some() {
                            static F: AtomicI32 = AtomicI32::new(0);
                            if F.fetch_add(1, Ordering::SeqCst) < 16 {
                                eprintln!("[diag] FORK-RESTORE page={:#x}", page);
                            }
                        }
                    }
                    if let Some(bytes) = snap {
                        let so = (lo - page) as usize;
                        let eo = (hi - page) as usize;
                        let n = (eo - so).min(bytes.len().saturating_sub(so));
                        if n > 0 {
                            merged[doff..doff + n].copy_from_slice(&bytes[so..so + n]);
                            any = true;
                        }
                    }
                }
                page = match page.checked_add(GUEST_PAGE as u64) {
                    Some(p) => p,
                    None => break,
                };
            }
            if any {
                live = Some(merged);
            }
        }
        if live.is_none() && is_guest_user_addr(addr)
            && (_guest_writable == 0 || offset == 0x7ffff000
                || FORK_SEEN.load(Ordering::Relaxed)) {
            // Per-guest-page restore: the re-map comes in 4096-byte guest pages
            // while the preceding unmap was 16384-byte host-page aligned, so a
            // single exact-address lookup misses pages after the first in the
            // host page. Reassemble buf from every GUEST_PAGE snapshot in
            // [addr, addr+len), consuming each one-shot entry. Fork's child
            // unmap+remap of its TLS VMA takes exactly this path with
            // guest_writable=1 (klog30/32), so the rescue must not be gated on
            // read-only/anonymous re-maps.
            if let Ok(mut r) = GOT_RESCUE.lock() {
                let mut page = addr;
                let end = addr.saturating_add(len);
                let mut merged = buf.clone();
                let mut any = false;
                while page < end {
                    if let Some(bytes) = r.remove(&page) {
                        let off = (page - addr) as usize;
                        let n = core::cmp::min(bytes.len(), merged.len().saturating_sub(off));
                        merged[off..off + n].copy_from_slice(&bytes[..n]);
                        any = any || bytes[..n].iter().any(|&b| b != 0);
                    }
                    page = match page.checked_add(GUEST_PAGE) {
                        Some(p) => p,
                        None => break,
                    };
                }
                if any {
                    static R: AtomicI32 = AtomicI32::new(0);
                    if R.fetch_add(1, Ordering::SeqCst) < 16 {
                        eprintln!("[diag] GOT-RESCUE addr={:#x} len={:#x} nonzero={} head={:02x?}",
                                  addr, len, merged.iter().filter(|&&b| b != 0).count(),
                                  &merged[..merged.len().min(8)]);
                    }
                    live = Some(merged);
                }
            }
        }
        // In-place shadow snapshot: for ANY user-space read-only re-map, if the
        // shadow page still holds non-zero (linker-written) bytes, preserve them.
        // Do NOT gate on prot_at()/already_mapped: a re-map whose page was torn
        // down without going through darwin_uml_vm_unmap (e.g. a MAP_FIXED host
        // re-map) leaves prot_at()==None even though the data is still legible,
        // and gating here is exactly what missed the second GOT page.
        if live.is_none() && is_guest_user_addr(addr)
            && (_guest_writable == 0 || offset == 0x7ffff000
                || FORK_SEEN.load(Ordering::Relaxed)) {
            if let Ok(st) = KERNEL_STATE.lock() {
                if let Some(state) = st.as_ref() {
                    if let Ok(bytes) = state.vm.mem.read(addr, len as usize) {
                        if bytes.iter().any(|&b| b != 0) {
                            live = Some(bytes);
                        }
                    }
                }
            }
        }
        if let Some(bytes) = live {
            static P: AtomicI32 = AtomicI32::new(0);
            if P.fetch_add(1, Ordering::SeqCst) < 12 {
                let nz = bytes.iter().filter(|&&b| b != 0).count();
                let s = 0x8c8usize.min(bytes.len());
                let e = (0x8c8usize + 8).min(bytes.len());
                eprintln!("[diag] RELRO-PRESERVE addr={:#x} len={:#x} nonzero={} head={:02x?} slot8c8={:02x?}",
                          addr, len, nz, &bytes[..bytes.len().min(8)], &bytes[s..e]);
            }
            let need = core::cmp::min(buf.len(), bytes.len());
            if need == buf.len() {
                buf.copy_from_slice(&bytes[..need]);
                got = len as isize;
            }
        }
        if got > 0 {
            unsafe { std::ptr::copy_nonoverlapping(buf.as_ptr(), address as *mut u8, got as usize) }
        }
        // Mirror small mappings into the software interpreter page table too,
        // so guest instruction fetch/exec through the interpreter still works.
        if let Ok(mut st) = KERNEL_STATE.lock() {
            if let Some(state) = st.as_mut() {
                let _ = state.vm.mem.unmap(addr, len);
                let _ = state.vm.mem.map_with_prot(addr, buf, Prot::RWX);
            }
        }
    }
    0
}

#[no_mangle]
pub extern "C" fn darwin_uml_vm_map_generation(_gen: c_ulong, address: *mut c_void, fd: c_int,
                                               offset: u64, length: c_ulong, protection: c_int,
                                               guest_code: c_int, guest_writable: c_int) -> c_int {
    darwin_uml_vm_map(address, fd, offset, length, protection, guest_code, guest_writable)
}

#[no_mangle]
pub extern "C" fn darwin_uml_vm_protect(_address: *mut c_void, _length: c_ulong, _protection: c_int) -> c_int { 0 }

#[no_mangle]
pub extern "C" fn darwin_uml_vm_unmap(address: *mut c_void, length: c_ulong) -> c_int {
    let addr = address as u64;
    let len = length as u64;
    // RELRO rescue: snapshot user-space shadow bytes before the unmap destroys
    // them, so the immediate re-map (mprotect PROT_READ) can restore the
    // linker-written GOT. Only small user pages (<= 64 KiB) are snapshotted to
    // avoid capturing large mmap/unmap teardowns (stack/heap reservation) and
    // to keep the B-tree bounded.
    if is_guest_user_addr(addr) && len > 0 && len <= 64 * 1024 {
        if let Ok(st) = KERNEL_STATE.lock() {
            if let Some(state) = st.as_ref() {
                // Snapshot per GUEST_PAGE (4096) keyed by page base, matching
                // the per-page restore in darwin_uml_vm_map. A single bulk
                // insert keyed by the raw unmap address (16384-aligned) is
                // unreachable by the 4096-byte re-map for pages 2..4.
                let mut page = addr;
                let end = addr.saturating_add(len);
                while page < end {
                    if let Ok(bytes) = state.vm.mem.read(page, GUEST_PAGE as usize) {
                        if bytes.iter().any(|&b| b != 0) {
                            static U: AtomicI32 = AtomicI32::new(0);
                            if U.fetch_add(1, Ordering::SeqCst) < 16 {
                                eprintln!("[diag] UNMAP-RESCUE page={:#x} nonzero={} head={:02x?}",
                                          page, bytes.iter().filter(|&&b| b != 0).count(),
                                          &bytes[..bytes.len().min(8)]);
                            }
                            if let Ok(mut r) = GOT_RESCUE.lock() {
                                r.insert(page, bytes);
                            }
                        }
                    }
                    page = match page.checked_add(GUEST_PAGE) {
                        Some(p) => p,
                        None => break,
                    };
                }
            }
        }
    }
    if let Ok(mut st) = KERNEL_STATE.lock() {
        if let Some(state) = st.as_mut() {
            let _ = state.vm.mem.unmap(addr, len);
            return 0;
        }
    }
    -1
}

#[no_mangle]
pub extern "C" fn darwin_uml_vm_unmap_generation(_gen: c_ulong, address: *mut c_void, length: c_ulong) -> c_int {
    darwin_uml_vm_unmap(address, length)
}

fn load_regs(vm: &mut Vm, regs: &mut GuestRegisters, tls: *mut c_ulong, fp: *const c_void) {
    for i in 0..29 { vm.cpu.x[i] = regs.x[i]; }
    vm.cpu.x[29] = regs.fp;
    vm.cpu.x[30] = regs.lr;
    vm.cpu.sp = regs.sp;
    vm.cpu.pc = regs.pc;
    vm.cpu.n = regs.pstate & (1 << 31) != 0;
    vm.cpu.z = regs.pstate & (1 << 30) != 0;
    vm.cpu.c = regs.pstate & (1 << 29) != 0;
    vm.cpu.v = regs.pstate & (1 << 28) != 0;
    vm.cpu.tls = if tls.is_null() { 0 } else { unsafe { *tls } };
    if !fp.is_null() {
        let p = fp as *const u8;
        for i in 0..32 {
            let mut b = [0u8; 16];
            for j in 0..16 { b[j] = unsafe { *p.add(i * 16 + j) }; }
            // Vm CPU q is 128-bit little endian; copy raw bytes.
            let mut q = 0u128;
            for j in (0..16).rev() { q = (q << 8) | b[j] as u128; }
            unsafe { std::ptr::write_unaligned((&mut vm.cpu.q[i]) as *mut u128, q); }
        }
        vm.cpu.fpsr = unsafe { std::ptr::read_unaligned(p.add(512) as *const u32) } as u64;
        vm.cpu.fpcr = unsafe { std::ptr::read_unaligned(p.add(516) as *const u32) } as u64;
    }
}

fn store_regs(vm: &Vm, regs: &mut GuestRegisters, tls: *mut c_ulong, fp: *mut c_void) {
    for i in 0..29 { regs.x[i] = vm.cpu.x[i]; }
    regs.fp = vm.cpu.x[29];
    regs.lr = vm.cpu.x[30];
    regs.sp = vm.cpu.sp;
    regs.pc = vm.cpu.pc;
    regs.pstate &= !(0xf << 28);
    if vm.cpu.n { regs.pstate |= 1 << 31 }
    if vm.cpu.z { regs.pstate |= 1 << 30 }
    if vm.cpu.c { regs.pstate |= 1 << 29 }
    if vm.cpu.v { regs.pstate |= 1 << 28 }
    if !tls.is_null() { unsafe { *tls = vm.cpu.tls } }
    if !fp.is_null() {
        let p = fp as *mut u8;
        for i in 0..32 {
            let q = vm.cpu.q[i];
            for j in 0..16 {
                unsafe { *p.add(i * 16 + j) = (q >> (j * 8)) as u8 }
            }
        }
        unsafe {
            std::ptr::write_unaligned(p.add(512) as *mut u32, vm.cpu.fpsr as u32);
            std::ptr::write_unaligned(p.add(516) as *mut u32, vm.cpu.fpcr as u32);
        }
    }
}

fn diag_cstr(mem: &crate::mem::Memory, addr: u64, max: usize) -> String {
    let mut s = String::new();
    for i in 0..max {
        match mem.read(addr.wrapping_add(i as u64), 1) {
            Ok(b) => {
                let c = b[0];
                if c == 0 { break }
                if (0x20..0x7f).contains(&c) { s.push(c as char) } else { s.push('.') }
            }
            Err(_) => { s.push_str("<unmapped>"); break }
        }
    }
    s
}

/// Decode a writev() iovec array from guest memory into one printable string.
fn diag_iov(mem: &crate::mem::Memory, iov: u64, count: usize, max: usize) -> String {
    let mut out = String::new();
    for i in 0..count.min(8) {
        let base = match mem.read_u64(iov.wrapping_add((i * 16) as u64)) {
            Ok(v) => v,
            Err(_) => break,
        };
        let len = match mem.read_u64(iov.wrapping_add((i * 16 + 8) as u64)) {
            Ok(v) => v,
            Err(_) => break,
        };
        let take = (len as usize).min(max.saturating_sub(out.len()));
        if take == 0 { continue; }
        out.push_str(&diag_cstr(mem, base, take));
    }
    out
}

/// Raw hex dump of a write()/writev() payload, used to compare the expected
/// and calculated AES-GCM KAT bytes without string truncation.
fn diag_buf_hex(mem: &crate::mem::Memory, addr: u64, len: usize) -> String {
    let mut out = String::new();
    if let Ok(b) = mem.read(addr, len.min(160)) {
        for byte in b {
            out.push_str(&format!("{:02x}", byte));
        }
    }
    out
}

fn diag_iov_hex(mem: &crate::mem::Memory, iov: u64, count: usize, max: usize) -> String {
    let mut out = String::new();
    for i in 0..count.min(8) {
        let base = match mem.read_u64(iov.wrapping_add((i * 16) as u64)) {
            Ok(v) => v,
            Err(_) => break,
        };
        let len = match mem.read_u64(iov.wrapping_add((i * 16 + 8) as u64)) {
            Ok(v) => v,
            Err(_) => break,
        };
        let take = (len as usize).min(max.saturating_sub(out.len() / 2));
        if take == 0 { continue; }
        out.push_str(&format!("[{}]", diag_buf_hex(mem, base, take)));
    }
    out
}

fn fault_event(regs: &mut GuestRegisters, addr: u64, write: bool, exec: bool) -> i32 {
    regs.fault.address = addr;
    regs.fault.error_code = if write { FAULT_WRITE } else if exec { FAULT_EXECUTE } else { 0 };
    // Mark this as a fixable page fault so UML's segv() calls
    // handle_page_fault_access() to demand-page the ELF code/data in instead
    // of immediately delivering SIGSEGV to the guest task.
    regs.fault.trap_number = UML_ARM64_FAULT_PAGE;
    regs.syscall = -1;
    {
        static N: AtomicI32 = AtomicI32::new(0);
        if N.fetch_add(1, Ordering::SeqCst) < 64 {
            eprintln!("[diag] fault_event addr={:#x} write={} exec={} code={} trap={}",
                      addr, write, exec, regs.fault.error_code, regs.fault.trap_number);
        }
    }
    EVENT_FAULT
}

/// True when the decoded instruction performs a memory store. The interpreter
/// reports data faults without a write flag; without this the kernel demand-
/// pages the page read-only, the store re-faults forever and init finally gets
/// SIGSEGV (do_signal -> exit_group(11) -> "Attempted to kill init").
fn insn_is_store(insn: u32) -> bool {
    match decode(insn) {
        Ok(Insn::LoadStorePair { load: false, .. })
        | Ok(Insn::LoadStoreReg { store: true, .. })
        | Ok(Insn::LoadStoreUnscaled { store: true, .. })
        | Ok(Insn::LoadStore { store: true, .. })
        | Ok(Insn::SimdLdSt { store: true, .. })
        | Ok(Insn::SimdLdStReg { store: true, .. })
        | Ok(Insn::SimdLdStPair { store: true, .. })
        | Ok(Insn::SimdLdN { store: true, .. })
        | Ok(Insn::Exclusive { load: false, .. })
        | Ok(Insn::AcquireRelease { load: false, .. }) => true,
        _ => false,
    }
}

#[no_mangle]
pub extern "C" fn darwin_uml_enter_guest(register_ptr: *mut c_void, fp_registers: *mut c_void,
                                         _fp_size: c_ulong, _generation: c_ulong,
                                         tls: *mut c_ulong) -> c_int {
    if register_ptr.is_null() { return EVENT_FATAL }
    let regs = unsafe { &mut *(register_ptr as *mut GuestRegisters) };
    let start = KERNEL_START_MS.load(Ordering::Relaxed);
    if start != 0 && now_ms().saturating_sub(start) > BOOT_TIMEOUT_MS {
        store_regs_placeholder(regs);
        return EVENT_STOP;
    }
    KERNEL_ENTRIES.fetch_add(1, Ordering::Relaxed);
    let mut st = match KERNEL_STATE.lock() { Ok(s) => s, Err(_) => return EVENT_FATAL };
    let state = match st.as_mut() { Some(s) => s, None => return EVENT_FATAL };
    load_regs(&mut state.vm, regs, tls, fp_registers);
    {
        static M: AtomicI32 = AtomicI32::new(0);
        if regs.is_user != 0 {
            let pending = SYSCALL_PENDING.swap(-1, Ordering::SeqCst);
            let pending_nr = SYSCALL_PENDING_NR.load(Ordering::SeqCst) as i64;
            // The guest kernel starts init with fds 0/1/2 closed, so every
            // fprintf(stderr, ...) returns -EBADF and Android's own logs
            // (including BoringSSL's AES-GCM KAT expected/calculated hex) are
            // silently dropped. Bridge fd 2 writes by reporting the requested
            // length; the payload is already emitted by the syscall trace.
            if pending >= 0 && (pending_nr == 64 || pending_nr == 66)
                && SYSCALL_PENDING_FD.load(Ordering::SeqCst) == 2
                && (state.vm.cpu.x[0] as i64) == -9
            {
                let len = if pending_nr == 64 {
                    SYSCALL_PENDING_A2.load(Ordering::SeqCst)
                } else {
                    let mut sum = 0u64;
                    let iov = SYSCALL_PENDING_A1.load(Ordering::SeqCst);
                    let cnt = SYSCALL_PENDING_A2.load(Ordering::SeqCst).min(16);
                    for i in 0..cnt {
                        if let Ok(v) = state.vm.mem.read_u64(iov.wrapping_add(i * 16 + 8)) {
                            sum = sum.saturating_add(v);
                        }
                    }
                    sum
                };
                state.vm.cpu.x[0] = len;
            }
            if pending >= 0 && M.fetch_add(1, Ordering::SeqCst) < 4000 {
                let nr = pending_nr;
                eprintln!("[diag] SYSRET n={} nr={} x0={:#x}",
                          pending, nr, regs.x[0]);
                // mmap preview: show exactly what bytes the guest linker sees
                // in a file-backed ELF fragment right after the syscall.
                if nr == 222 && is_guest_user_addr(regs.x[0]) {
                    static MP: AtomicI32 = AtomicI32::new(0);
                    if MP.fetch_add(1, Ordering::SeqCst) < 260 {
                        if let Ok(head) = state.vm.mem.read(regs.x[0], 48) {
                            eprintln!("[diag] MMAP-HEAD n={} addr={:#x} len={:#x} head={:02x?}",
                                      pending, regs.x[0], SYSCALL_PENDING_A1.load(Ordering::SeqCst), &head);
                        }
                    }
                }
            }
        }
    }
    {
        static N: AtomicI32 = AtomicI32::new(0);
        if N.fetch_add(1, Ordering::SeqCst) < 12 {
            let pc = state.vm.cpu.pc;
            let fetched = match state.vm.mem.fetch_u32(pc) { Ok(v) => v as i64, Err(_) => -1 };
            eprintln!("[diag] enter_guest pc={:#x} sp={:#x} is_user={} prot_at_pc={:?} insn={:#x}",
                      pc, state.vm.cpu.sp, regs.is_user,
                      state.vm.mem.prot_at(pc), fetched);
        }
    }
    for _ in 0..QUANTUM {
        if KERNEL_STOP.load(Ordering::Relaxed) {
            store_regs(&mut state.vm, regs, tls, fp_registers);
            return EVENT_STOP;
        }
        let pc = state.vm.cpu.pc;
        let insn = match state.vm.mem.fetch_u32(pc) {
            Ok(insn) => {
                let seq = SYSCALL_SEQ.load(Ordering::SeqCst);
                if (990..=1007).contains(&seq) {
                    if let Ok(mut pcs) = KAT_PCS.lock() {
                        let set = pcs.get_or_insert_with(std::collections::HashSet::new);
                        if set.len() < 30000 {
                            set.insert(pc);
                        }
                    }
                }
                // Record direct/indirect calls to pinpoint the throw site of a
                // C++ exception without instrumenting guest binaries.
                let target = if insn & 0xfc000000 == 0x94000000 {
                    let imm = ((insn as i32) << 6) >> 6;
                    Some(pc.wrapping_add((imm as i64 * 4) as u64))
                } else if insn & 0xfffffc1f == 0xd63f0000 {
                    Some(state.vm.cpu.x[((insn >> 5) & 31) as usize])
                } else { None };
                if let Some(t) = target {
                    // libc++.so std::locale::use_facet (0xf138c) calls
                    // __cxa_bad_cast (0xc5bd4): the distance is ASLR-invariant.
                    // Dump the live locale/facet state at the exact throw site.
                    if pc.wrapping_sub(t) == 0x2b7b8 {
                        let c = &state.vm.cpu;
                        let rd = |a: u64| state.vm.mem.read_u64(a).unwrap_or(u64::MAX);
                        // At f138c, use_facet has already overwritten x0 with
                        // the NULL facet slot (f1348: ldr x0, [x8, x9, lsl #3]).
                        // x23 still holds locale::__imp_ loaded at f1268.
                        let imp = c.x[23];
                        let fb = rd(imp.wrapping_add(16));
                        let fe = rd(imp.wrapping_add(24));
                        let n = fe.wrapping_sub(fb) / 8;
                        let idx = rd(c.x[1].wrapping_add(8));
                        let slot = if idx > 0 && idx < 4096 {
                            rd(fb.wrapping_add((idx - 1) * 8))
                        } else { u64::MAX };
                        // use_facet: sub sp,#0x60; stp x29,x30,[sp,#32]
                        // -> saved caller return address lives at sp+40.
                        let caller = rd(c.sp.wrapping_add(40));
                        eprintln!("[diag] BADCAST-TRACE seq={} pc={:#x} caller={:#x} imp={:#x} imp0={:#x} imp8={:#x} facets=[{:#x}..{:#x}] n={} id={:#x} id_state={:#x} id_idx={} slot={:#x}",
                                  SYSCALL_SEQ.load(Ordering::SeqCst), pc, caller, imp,
                                  rd(imp), rd(imp.wrapping_add(8)), fb, fe, n,
                                  c.x[1], rd(c.x[1]), idx, slot);
                        // Full facet table: a single NULL means one uninstalled
                        // facet; a contiguous zero run means lost .bss writes.
                        for i in 0..n.min(48) {
                            eprintln!("[diag] FACET[{}]={:#x}", i + 1,
                                      rd(fb.wrapping_add(i * 8)));
                        }
                    }
                    if let Ok(mut ring) = BL_RING.lock() {
                        if ring.len() >= 200000 { ring.drain(..100000); }
                        ring.push((pc, t, SYSCALL_SEQ.load(Ordering::SeqCst)));
                    }
                }
                insn
            },
            Err(e) => {
                let mut addr = match e { crate::mem::MemError::Unmapped(a) | crate::mem::MemError::PermissionDenied(a) | crate::mem::MemError::BadAlignment(a) => a, _ => pc };
                {
                    static N: AtomicI32 = AtomicI32::new(0);
                    let n = N.fetch_add(1, Ordering::SeqCst);
                    if n < 40 {
                        eprintln!("[diag] FETCH-FAULT pc={:#x} addr={:#x} err={:?} is_user={} prot={:?}",
                                  pc, addr, e, regs.is_user, state.vm.mem.prot_at(addr));
                        // Jump-to-zero (PLT/GOT indirect call target == 0):
                        // dump lr and the volatile registers so the offending
                        // `blr xN` / GOT slot can be located offline.
                        if pc == 0 && regs.is_user != 0 {
                            let c = &state.vm.cpu;
                            let lr = c.x[30]; // AArch64 LR == X30
                            eprintln!("[diag] JMP0 lr={:#x} sp={:#x} x8={:#x} x16={:#x} x17={:#x} x0={:#x} x1={:#x}",
                                      lr, c.sp, c.x[8], c.x[16], c.x[17], c.x[0], c.x[1]);
                            let base = lr.wrapping_sub(16);
                            let mut words = Vec::with_capacity(8);
                            for i in 0..8i64 {
                                match state.vm.mem.read_u32(base.wrapping_add((i * 4) as u64)) {
                                    Ok(w) => words.push(w),
                                    Err(_) => words.push(0),
                                }
                            }
                            let hex: Vec<String> = words.iter().map(|w| format!("{:08x}", w)).collect();
                            eprintln!("[diag] JMP0-CODE at={:#x} words=[{}]", base, hex.join(", "));
                            // GOT slot value in both the host backing (what a
                            // kernel mprotect re-map would refill from) and the
                            // interpreter shadow page (what the linker wrote).
                            // x16 is the GOT slot address; x17 == [x16] == 0.
                            let got = c.x[16];
                            let shadow = state.vm.mem.read_u64(got).unwrap_or(0);
                            let host = unsafe { std::ptr::read_volatile(got as *const u64) };
                            eprintln!("[diag] JMP0-GOT slot={:#x} shadow={:#x} host={:#x} prot={:?}",
                                      got, shadow, host, state.vm.mem.prot_at(got));
                        }
                    }
                    // Version-independent IRELATIVE rescue: ONLY fire at a
                    // genuine jump-to-zero (pc==0 in user code). Refill the
                    // IFUNC GOT slot from the running ELF, point pc at the impl,
                    // then handle the impl page's mapping explicitly:
                    //   * impl page already executable -> continue (execute it);
                    //   * impl page not mapped -> fall through to fault_event()
                    //     with addr redirected to impl, so the kernel demand-pages
                    //     that page. Never `continue` on an unmapped impl — that
                    //     bypasses fault_event() and loops forever (probe 24x).
                    let mut rescued = false;
                    if pc == 0 && regs.is_user != 0 {
                        let slot = state.vm.cpu.x[16];
                        if let Some(impl_va) = irelative_impl_from_guest(&state.vm, slot) {
                            let _ = state.vm.mem.write_u64(slot, impl_va);
                            unsafe { std::ptr::write_volatile(slot as *mut u64, impl_va) };
                            state.vm.cpu.pc = impl_va;
                            state.vm.cpu.x[17] = impl_va;
                            if state.vm.mem.fetch_u32(impl_va).is_ok() {
                                rescued = true; // impl page mapped: execute now
                            } else {
                                addr = impl_va; // redirect fault to impl page
                            }
                            static R: AtomicI32 = AtomicI32::new(0);
                            if R.fetch_add(1, Ordering::SeqCst) < 24 {
                                eprintln!("[diag] IRELATIVE-RESCUE slot={:#x} impl={:#x} steps={} mapped={}",
                                          slot, impl_va, KERNEL_STEPS.load(Ordering::Relaxed), rescued);
                            }
                        }
                    }
                    if rescued {
                        KERNEL_STEPS.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                    // Link-time-VA escape rescue.  After bionic's relocation
                    // loop is skipped, some function pointers / return addresses
                    // retain a link-time VA (e.g. 0x197a00) with NO load base
                    // added.  Executing one lands pc far below the normal
                    // 0x7fff... user mapping and faults as Unmapped.  The
                    // correct VA is base + pc; infer `base` from LR (a live VA
                    // in the same ELF) and redirect.  This is version-
                    // independent: the ELF base is discovered from guest memory
                    // at runtime, not hard-coded.
                    if !rescued && regs.is_user != 0 && pc != 0 && pc < LINKVA_MAX {
                        let lr = state.vm.cpu.x[30];
                        if let Some(base) = find_guest_elf_base(&state.vm, lr) {
                            let fixed = base.wrapping_add(pc);
                            // Sanity: the redirected VA must be a plausible
                            // user address and must be executable/mappable.
                            if fixed > pc && is_guest_user_addr(fixed) {
                                // Guard against a rescue loop on the same bad
                                // pc resolving to the same fixed target with
                                // no forward progress: allow a bounded number
                                // of rescues per (pc,base) pair.
                                static LINKVA: std::sync::Mutex<std::collections::BTreeMap<u64, u32>> =
                                    std::sync::Mutex::new(std::collections::BTreeMap::new());
                                let key = pc;
                                let mut allow = true;
                                if let Ok(mut m) = LINKVA.lock() {
                                    let c = m.entry(key).or_insert(0);
                                    *c += 1;
                                    if *c > 8 { allow = false; }
                                }
                                if allow {
                                    state.vm.cpu.pc = fixed;
                                    if state.vm.mem.fetch_u32(fixed).is_ok() {
                                        rescued = true;
                                    } else {
                                        addr = fixed; // demand-page the redirected VA
                                    }
                                    static LV: AtomicI32 = AtomicI32::new(0);
                                    if LV.fetch_add(1, Ordering::SeqCst) < 24 {
                                        eprintln!("[diag] LINKVA-RESCUE pc={:#x} lr={:#x} base={:#x} fixed={:#x} steps={} mapped={}",
                                                  pc, lr, base, fixed, KERNEL_STEPS.load(Ordering::Relaxed), rescued);
                                    }
                                }
                            }
                        }
                    }
                    if rescued {
                        KERNEL_STEPS.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                }
                let ev = fault_event(regs, addr, false, true);
                store_regs(&mut state.vm, regs, tls, fp_registers);
                return ev;
            }
        };
        if let Ok(Insn::Svc(imm)) = decode(insn) {
            if imm == 0 {
                {
                    static N: AtomicI32 = AtomicI32::new(0);
                    if regs.is_user != 0 {
                        let n = N.fetch_add(1, Ordering::SeqCst);
                        SYSCALL_SEQ.store(n as u32, Ordering::SeqCst);
                        if n < 4000 {
                            let x = &state.vm.cpu.x;
                            let nr = x[8] as i64;
                            let extra = match nr {
                                // openat/newfstatat/faccessat/readlinkat: path in a1
                                56 | 79 | 48 | 78 => diag_cstr(&state.vm.mem, x[1], 200),
                                // write: buffer description
                                64 => diag_cstr(&state.vm.mem, x[1], (x[2] as usize).min(200)),
                                // writev: concatenate iovec buffers
                                66 => diag_iov(&state.vm.mem, x[1], x[2] as usize, 400),
                                // execve: path in a0
                                221 => diag_cstr(&state.vm.mem, x[0], 200),
                                // clone: decode TLS / SETTLS so thread-local
                                // initialization can be verified offline
                                220 => {
                                    let tp = state.vm.cpu.tls;
                                    let tinfo = state.vm.mem.read_u64(tp.wrapping_add(8)).unwrap_or(u64::MAX);
                                    let canary = state.vm.mem.read_u64(tp.wrapping_add(40)).unwrap_or(u64::MAX);
                                    let pcanary = state.vm.mem.read_u64(tinfo.wrapping_add(40)).unwrap_or(u64::MAX);
                                    format!("CLONE flags={:#x} newsp={:#x} parent_tid={:#x} tls={:#x} child_tid={:#x} settls={} x28={:#x} tpidr={:#x} tinfo={:#x} canary={:#x} pcanary={:#x}",
                                            x[0], x[1], x[2], x[3], x[4], (x[0] & 0x80000) != 0,
                                            state.vm.cpu.x[28], tp, tinfo, canary, pcanary)
                                }
                                _ => String::new(),
                            };
                            SYSCALL_PENDING.store(n, Ordering::SeqCst);
                            SYSCALL_PENDING_NR.store(x[8], Ordering::SeqCst);
                            SYSCALL_PENDING_A1.store(x[1], Ordering::SeqCst);
                            SYSCALL_PENDING_FD.store(x[0], Ordering::SeqCst);
                            SYSCALL_PENDING_A2.store(x[2], Ordering::SeqCst);
                            // BoringSSL FIPS KAT prints expected/calculated
                            // ciphertext as raw hex; dump it verbatim so a
                            // mismatch can be classified (zeroed vs corrupted).
                            if nr == 64 || nr == 66 {
                                static KAT_HEX: AtomicI32 = AtomicI32::new(0);
                                if extra.contains("AES-GCM-encrypt KAT failed") {
                                    KAT_HEX.store(10, Ordering::SeqCst);
                                }
                                if KAT_HEX.load(Ordering::SeqCst) > 0 {
                                    KAT_HEX.fetch_sub(1, Ordering::SeqCst);
                                    let hex = if nr == 66 {
                                        diag_iov_hex(&state.vm.mem, x[1], x[2] as usize, 160)
                                    } else {
                                        diag_buf_hex(&state.vm.mem, x[1], (x[2] as usize).min(160))
                                    };
                                    if !hex.is_empty() {
                                        eprintln!("[diag] KAT-HEX n={} nr={} {}", n, nr, hex);
                                    }
                                }
                            }
                            if extra.is_empty() {
                                eprintln!("[diag] SYSCALL n={} nr={} a0={:#x} a1={:#x} a2={:#x} a3={:#x} a4={:#x} a5={:#x} pc={:#x} lr={:#x}",
                                          n, nr, x[0], x[1], x[2], x[3], x[4], x[5], pc, x[30]);
                            } else {
                                eprintln!("[diag] SYSCALL n={} nr={} a0={:#x} a1={:#x} a2={:#x} a3={:#x} a4={:#x} a5={:#x} pc={:#x} lr={:#x} str=\"{}\"",
                                          n, nr, x[0], x[1], x[2], x[3], x[4], x[5], pc, x[30], extra);
                                if extra.contains("stack corruption detected") {
                                    let c = &state.vm.cpu;
                                    let rd = |a: u64| state.vm.mem.read_u64(a).unwrap_or(u64::MAX);
                                    let tp = c.tls;
                                    let tinfo = rd(tp.wrapping_add(8));
                                    let canary = rd(tp.wrapping_add(40));
                                    let pcanary = rd(tinfo.wrapping_add(40));
                                    let stack: Vec<u64> = (0..8).map(|i| rd(c.sp.wrapping_add(i * 8))).collect();
                                    let fp = c.x[29];
                                    let fp_words: Vec<u64> = (0..4).map(|i| rd(fp.wrapping_sub((i + 1) * 8))).collect();
                                    let tinfo_words: Vec<u64> = (0..8).map(|i| rd(tinfo.wrapping_add(i * 8))).collect();
                                    eprintln!("[diag] CANARY-FAIL n={} pc={:#x} lr={:#x} sp={:#x} fp={:#x} x28={:#x} tpidr={:#x} tinfo={:#x} canary={:#x} pcanary={:#x} stack={:016x?} fp_words={:016x?} tinfo_words={:016x?}",
                                              n, pc, c.x[30], c.sp, fp, c.x[28], tp, tinfo, canary, pcanary, stack, fp_words, tinfo_words);
                                }
                                if extra.contains("libc++abi: terminating") || extra.contains("Fatal signal") {
                                    static DUMPED: AtomicBool = AtomicBool::new(false);
                                    if !DUMPED.swap(true, Ordering::SeqCst) {
                                        if let Ok(ring) = BL_RING.lock() {
                                            let win: Vec<_> = ring.iter()
                                                .filter(|&&(_, _, s)| s >= 900 && s <= 1060)
                                                .collect();
                                            if let Ok(pcs) = KAT_PCS.lock() {
                                                if let Some(set) = pcs.as_ref() {
                                                    let mut v: Vec<u64> = set.iter().copied().collect();
                                                    v.sort_unstable();
                                                    let s: Vec<String> = v.iter().map(|p| format!("{:x}", p)).collect();
                                                    eprintln!("[diag] KAT-PC count={} pcs={}", v.len(), s.join(","));
                                                }
                                            }
                                            eprintln!("[diag] CALL-RING total={} window={} (syscall seq 900..1060)",
                                                      ring.len(), win.len());
                                            for (i, &(from, to, s)) in win.iter().take(2000).enumerate() {
                                                eprintln!("[diag] CALL {:03} seq={}: {:#x} -> {:#x}", i, s, from, to);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                if regs.is_user != 0 && state.vm.cpu.x[8] == 220
                    && (state.vm.cpu.x[0] & 0x100) == 0 {
                    let pages = state.vm.mem.snapshot_nonzero_pages();
                    if let Ok(mut f) = FORK_SHADOW.lock() {
                        *f = pages.into_iter().collect();
                    }
                    FORK_SEEN.store(true, Ordering::SeqCst);
                    if let Ok(mut r) = GOT_RESCUE.lock() { r.clear(); }
                    eprintln!("[diag] FORK-SEEN flags={:#x} steps={}",
                              state.vm.cpu.x[0], KERNEL_STEPS.load(Ordering::Relaxed));
                }
                state.vm.cpu.pc = pc.wrapping_add(4);
                regs.syscall = state.vm.cpu.x[8] as i64;
                regs.original_x0 = state.vm.cpu.x[0];
                store_regs(&mut state.vm, regs, tls, fp_registers);
                return EVENT_SYSCALL;
            }
        }
        match state.vm.step() {
            Ok(()) => { KERNEL_STEPS.fetch_add(1, Ordering::Relaxed); },
            Err(crate::interp::InterpError::InvalidInstruction(word)) => {
                {
                    static N: AtomicI32 = AtomicI32::new(0);
                    let n = N.fetch_add(1, Ordering::SeqCst);
                    if n < 12 {
                        eprintln!("[diag] ILLEGAL pc={:#x} insn={:#010x} is_user={} sp={:#x} lr={:#x} tpidr={:#x} x28={:#x} x0={:#x} x1={:#x}",
                                  pc, word, regs.is_user, regs.sp, state.vm.cpu.x[30],
                                  state.vm.cpu.tls, state.vm.cpu.x[28],
                                  state.vm.cpu.x[0], state.vm.cpu.x[1]);
                        // Dump the surrounding code words so an offline capstone
                        // pass can identify the whole loop and implement every
                        // missing SIMD instruction in one shot instead of one
                        // probe per instruction.
                        if n == 0 {
                            let mut words = Vec::with_capacity(8);
                            for i in -4i64..4i64 {
                                let at = pc.wrapping_add((i * 4) as u64);
                                match state.vm.mem.read_u32(at) {
                                    Ok(w) => words.push(w),
                                    Err(_) => words.push(0),
                                }
                            }
                            let hex: Vec<String> = words.iter().map(|w| format!("{:08x}", w)).collect();
                            eprintln!("[diag] ILLEGAL-CODE at={:#x} words=[{}]", pc.wrapping_sub(16), hex.join(", "));
                        }
                    }
                }
                store_regs(&mut state.vm, regs, tls, fp_registers);
                return EVENT_ILLEGAL;
            }
            Err(crate::interp::InterpError::Trap(imm)) => {
                regs.fault.trap_number = imm as i32;
                store_regs(&mut state.vm, regs, tls, fp_registers);
                return EVENT_BREAKPOINT;
            }
            Err(crate::interp::InterpError::Unmapped(addr))
            | Err(crate::interp::InterpError::PermissionDenied(addr))
            | Err(crate::interp::InterpError::BadAlignment(addr)) => {
                // Carry the real access direction: store faults were reported
                // as read faults, so Linux demand-paged read-only and the store
                // re-faulted until init was killed with SIGSEGV.
                let is_store = insn_is_store(insn);
                {
                    static N: AtomicI32 = AtomicI32::new(0);
                    if N.fetch_add(1, Ordering::SeqCst) < 40 {
                        eprintln!("[diag] DATA-FAULT pc={:#x} addr={:#x} insn={:#010x} store={} is_user={} prot={:?}",
                                  pc, addr, insn, is_store, regs.is_user, state.vm.mem.prot_at(addr));
                    }
                }
                // Scan-loop root-cause trace: when the SAME pc faults repeatedly
                // (e.g. `ldr d6,[x8,#8]!` walking a string table past its VMA end),
                // dump the pointer/length/return registers once per distinct
                // address. This is diagnostic-only — it never changes fault
                // handling — and lets the next CI log pin down which libc
                // routine / syscall length argument drove the scan out of bounds.
                {
                    static LAST_PC: AtomicU64 = AtomicU64::new(0);
                    static HITS: AtomicI32 = AtomicI32::new(0);
                    let same = LAST_PC.swap(pc, Ordering::SeqCst) == pc;
                    let n = if same { HITS.fetch_add(1, Ordering::SeqCst) + 1 } else { HITS.store(0, Ordering::SeqCst); 1 };
                    if n <= 16 {
                        let x = &state.vm.cpu.x;
                        eprintln!("[diag] SCAN-TRACE n={} pc={:#x} addr={:#x} insn={:#010x} x0={:#x} x1={:#x} x2={:#x} x8={:#x} x16={:#x} lr={:#x} sp={:#x}",
                                  n, pc, addr, insn,
                                  x[0], x[1], x[2], x[8], x[16], x[30], state.vm.cpu.sp);
                        // One-shot code dump around the faulting pc and its
                        // return address so the next CI log can be disassembled
                        // offline to identify the exact libc routine and its
                        // loop-termination condition. Code pages are mapped
                        // (fetch_u32 already succeeded at pc), so read_u32 is
                        // safe here; failures are simply skipped.
                        if n == 1 {
                            for (label, ctr) in [("PC", pc), ("LR", x[30])] {
                                let mut words = [0u32; 8];
                                let start = ctr.wrapping_sub(16);
                                for (i, w) in words.iter_mut().enumerate() {
                                    if let Ok(v) = state.vm.mem.read_u32(start + (i as u64) * 4) {
                                        *w = v;
                                    }
                                }
                                eprintln!("[diag] SCAN-CODE {} at={:#x} words={:08x?}",
                                          label, start, words);
                            }
                        }
                    }
                }
                // Data-link-time-VA escape rescue: a pointer loaded from an
                // unrelocated GOT/data slot can hold a link-time VA (e.g.
                // 0x1b2658 soinfo chain) that faults as Unmapped far below the
                // normal 0x7fff... user mapping. This is the DATA-side sibling
                // of the FETCH-side LINKVA-RESCUE. Redirect the access address
                // to base + addr (base inferred from the current pc's owning
                // ELF) so the kernel demand-pages the real location instead of
                // delivering SIGSEGV to init. Keep the diagnostic addr above
                // untouched so logs still show the original bad pointer.
                let mut effective_addr = addr;
                if regs.is_user != 0 && addr != 0 && addr < LINKVA_MAX && addr >= 0x1_0000 {
                    if let Some(base) = find_guest_elf_base(&state.vm, pc) {
                        let fixed = base.wrapping_add(addr);
                        if fixed > addr && is_guest_user_addr(fixed) {
                            static DATA_LV: std::sync::Mutex<std::collections::BTreeMap<u64, u32>> =
                                std::sync::Mutex::new(std::collections::BTreeMap::new());
                            let mut allow = true;
                            if let Ok(mut m) = DATA_LV.lock() {
                                let c = m.entry(addr).or_insert(0);
                                *c += 1;
                                if *c > 8 { allow = false; }
                            }
                            if allow {
                                effective_addr = fixed;
                                static DLV: AtomicI32 = AtomicI32::new(0);
                                if DLV.fetch_add(1, Ordering::SeqCst) < 24 {
                                    eprintln!("[diag] DATA-LINKVA-RESCUE pc={:#x} addr={:#x} base={:#x} fixed={:#x} store={} steps={}",
                                              pc, addr, base, fixed, is_store, KERNEL_STEPS.load(Ordering::Relaxed));
                                }
                            }
                        }
                    }
                }
                let ev = fault_event(regs, effective_addr, is_store, false);
                store_regs(&mut state.vm, regs, tls, fp_registers);
                return ev;
            }
            Err(_) => {
                store_regs(&mut state.vm, regs, tls, fp_registers);
                return EVENT_FATAL;
            }
        }
    }
    store_regs(&mut state.vm, regs, tls, fp_registers);
    EVENT_INTERRUPT
}

fn store_regs_placeholder(regs: &mut GuestRegisters) {
    regs.syscall = -1;
    regs.fault = FaultInfo::default();
}

/// Resolve a Darwin-only libc symbol at runtime. On a real iPhone these
/// exist in libSystem and are used directly; on a non-Darwin test host they
/// are absent, so we hand back a harmless noop (non-null) stub purely so
/// relocation tests can complete. Guest code never runs in that test path.
extern "C" fn darwin_libc_noop() -> c_int { 0 }
fn resolve_darwin_libc(name: &str) -> Option<u64> {
    let c = CString::new(name).ok()?;
    let p = unsafe { dlsym(DLSYM_DEFAULT, c.as_ptr()) };
    if !p.is_null() {
        return Some(p as usize as u64);
    }
    Some(darwin_libc_noop as usize as u64)
}

/// The kernel imports `__stdoutp`/`__swbuf` as GLOB_DAT: it wants the ADDRESS
/// of these libc globals so it can read/write the FILE* slot. On Darwin read
/// the real global's address; on other hosts return a static, writable slot
/// initialised to `stdout`/`stderr`-like handles so console prints never
/// dereference null.
static mut FALLBACK_STDOUTP: *mut c_void = std::ptr::null_mut();
static mut FALLBACK_SWBUF: *mut c_void = std::ptr::null_mut();
fn resolve_stdio_global(name: &str) -> Option<u64> {
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    unsafe {
        return match name {
            "__stdoutp" => Some(&DARWIN_STDOUTP as *const _ as u64),
            "__swbuf" => Some(&DARWIN_SWBUF as *const _ as u64),
            _ => None,
        };
    }
    #[cfg(not(any(target_os = "macos", target_os = "ios")))]
    unsafe {
        return match name {
            "__stdoutp" => Some(&FALLBACK_STDOUTP as *const _ as u64),
            "__swbuf" => Some(&FALLBACK_SWBUF as *const _ as u64),
            _ => None,
        };
    }
}

// Darwin's dyld does not take a null handle as "default scope" the way glibc
// does: RTLD_DEFAULT is (void *)-2. A null handle made every non-special
// libc import fall through to bridge_libc_noop, which returns 0 without
// filling anything — pread read the rootfs as zeros, stat reported size 0,
// and clock_gettime left the kernel clock frozen.
#[cfg(any(target_os = "macos", target_os = "ios"))]
const DLSYM_DEFAULT: *mut c_void = -2isize as *mut c_void;
#[cfg(not(any(target_os = "macos", target_os = "ios")))]
const DLSYM_DEFAULT: *mut c_void = std::ptr::null_mut();

fn resolve_special(name: &str) -> Option<u64> {
    if matches!(name, "kqueue" | "kevent" | "pthread_get_stackaddr_np" | "pthread_get_stacksize_np") {
        return resolve_darwin_libc(name);
    }
    macro_rules! s {
        ($lit:literal, $f:expr) => { if name == $lit { return Some($f as usize as u64) } };
    }
    s!("darwin_uml_enter_guest", darwin_uml_enter_guest);
    s!("darwin_uml_abort", darwin_uml_abort);
    s!("darwin_uml_exit", darwin_uml_exit);
    s!("darwin_uml_guest_shutdown", darwin_uml_guest_shutdown);
    s!("darwin_uml_stop_fd", darwin_uml_stop_fd);
    s!("darwin_uml_stop_requested", darwin_uml_stop_requested);
    s!("darwin_uml_open", darwin_uml_open);
    s!("darwin_uml_close", darwin_uml_close);
    s!("darwin_uml_fcntl", darwin_uml_fcntl);
    s!("darwin_uml_ioctl", darwin_uml_ioctl);
    s!("darwin_uml_vm_map", darwin_uml_vm_map);
    s!("darwin_uml_vm_map_generation", darwin_uml_vm_map_generation);
    s!("darwin_uml_vm_protect", darwin_uml_vm_protect);
    s!("darwin_uml_vm_unmap", darwin_uml_vm_unmap);
    s!("darwin_uml_vm_unmap_generation", darwin_uml_vm_unmap_generation);
    s!("darwin_uml_vm_drop", darwin_uml_vm_drop);
    s!("darwin_uml_vm_activate", darwin_uml_vm_activate);
    s!("darwin_uml_vm_batch_begin", darwin_uml_vm_batch_begin);
    s!("darwin_uml_vm_batch_end", darwin_uml_vm_batch_end);
    s!("darwin_uml_vm_walker_lock", darwin_uml_vm_walker_lock);
    s!("darwin_uml_vm_walker_unlock", darwin_uml_vm_walker_unlock);
    s!("darwin_uml_vm_destroy", darwin_uml_vm_destroy);
    s!("darwin_uml_vm_flush_generation", darwin_uml_vm_flush_generation);
    s!("darwin_uml_vm_invalidate_code", darwin_uml_vm_invalidate_code);
    s!("darwin_uml_vm_invalidate_code_frame", darwin_uml_vm_invalidate_code_frame);
    s!("darwin_uml_vm_invalidate_code_frames", darwin_uml_vm_invalidate_code_frames);
    s!("darwin_uml_vm_sync_from_backing", darwin_uml_vm_sync_from_backing);
    s!("darwin_uml_vm_sync_from_buffer", darwin_uml_vm_sync_from_buffer);
    s!("darwin_uml_vm_discard_if_stale", darwin_uml_vm_discard_if_stale);
    s!("darwin_uml_vm_retry_fault", darwin_uml_vm_retry_fault);
    s!("darwin_uml_physmem_release", darwin_uml_physmem_release);
    s!("darwin_uml_physmem_commit", darwin_uml_physmem_commit);
    s!("darwin_uml_guest_hwcap", darwin_uml_guest_hwcap);
    s!("darwin_uml_guest_hwcap2", darwin_uml_guest_hwcap2);
    s!("darwin_uml_guest_compat_hwcap", darwin_uml_guest_compat_hwcap);
    s!("darwin_uml_guest_compat_hwcap2", darwin_uml_guest_compat_hwcap2);
    s!("darwin_uml_guest_top_byte_ignore", darwin_uml_guest_top_byte_ignore);
    s!("darwin_uml_guest_sme_vector_length", darwin_uml_guest_sme_vector_length);
    s!("darwin_uml_guest_cpu_model_name", darwin_uml_guest_cpu_model_name);
    s!("darwin_uml_static_guest_interrupt_sequence", darwin_uml_static_guest_interrupt_sequence);
    s!("darwin_uml_net_open", darwin_uml_net_open);
    s!("darwin_uml_net_irq_fd", darwin_uml_net_irq_fd);
    s!("darwin_uml_net_read", darwin_uml_net_read);
    s!("darwin_uml_net_write", darwin_uml_net_write);
    s!("_write", graft_kernel_host_write);
    s!("_read", graft_kernel_host_read);
    s!("_open", graft_kernel_host_open);
    s!("_close", graft_kernel_host_close);
    s!("_mmap", graft_kernel_host_mmap);
    s!("mmap", graft_kernel_host_mmap);
    s!("mprotect", mprotect);
    s!("_mprotect", mprotect);
    s!("munmap", munmap);
    s!("_munmap", munmap);
    s!("sbrk", graft_kernel_sbrk);
    s!("__error", graft_kernel_error_slot);
    s!("__memset_chk", graft_kernel_memset_chk);
    s!("malloc", malloc);
    s!("free", free);
    s!("abort", abort);
    s!("getpid", getpid);
    s!("sched_yield", sched_yield);
    s!("getentropy", getentropy);
    s!("sysconf", sysconf);
    s!("uname", uname);
    s!("getcwd", getcwd);
    s!("chdir", chdir);
    s!("access", access);
    s!("unlink", unlink);
    s!("lseek", lseek);
    s!("ftruncate", ftruncate);
    s!("fsync", fsync);
    s!("isatty", isatty);
    s!("tcgetattr", tcgetattr);
    s!("tcsetattr", tcsetattr);
    s!("cfmakeraw", cfmakeraw);
    s!("grantpt", grantpt);
    s!("unlockpt", unlockpt);
    s!("pipe", pipe);
    s!("socket", socket);
    s!("_socket", socket);
    s!("socketpair", socketpair);
    s!("_socketpair", socketpair);
    s!("shutdown", shutdown);
    s!("bind", bind);
    s!("_bind", bind);
    s!("connect", connect);
    s!("_connect", connect);
    s!("accept", accept);
    s!("_accept", accept);
    s!("recvfrom", recvfrom);
    s!("_recvfrom", recvfrom);
    s!("sendto", sendto);
    s!("_sendto", sendto);
    s!("recvmsg", recvmsg);
    s!("_recvmsg", recvmsg);
    s!("sendmsg", sendmsg);
    s!("_sendmsg", sendmsg);
    s!("poll", poll);
    s!("_poll", poll);
    s!("sigaction", sigaction);
    s!("signal", signal);
    s!("setitimer", setitimer);
    s!("pause", pause);
    s!("_pause", pause);
    s!("kill", kill);
    s!("_kill", kill);
    s!("strlen", strlen);
    s!("strnlen", strnlen);
    s!("strcmp", strcmp);
    s!("strncmp", strncmp);
    s!("strchr", strchr);
    s!("strtol", strtol);
    s!("strtoul", strtoul);
    s!("strlcpy", strlcpy);
    s!("memcpy", memcpy);
    s!("memmove", memmove);
    s!("memset", memset);
    s!("memcmp", memcmp);
    s!("memchr", memchr);
    s!("fcntl", fcntl);
    s!("ioctl", ioctl);
    s!("pthread_create", pthread_create);
    s!("pthread_join", pthread_join);
    s!("_pthread_join", pthread_join);
    s!("pthread_self", pthread_self);
    s!("pthread_equal", pthread_equal);
    s!("pthread_cancel", pthread_cancel);
    s!("_pthread_cancel", pthread_cancel);
    s!("pthread_kill", pthread_kill);
    s!("pthread_setname_np", pthread_setname_np);
    s!("pthread_key_create", pthread_key_create);
    s!("pthread_getspecific", pthread_getspecific);
    s!("pthread_setspecific", pthread_setspecific);
    s!("pthread_mutex_lock", pthread_mutex_lock);
    s!("pthread_mutex_unlock", pthread_mutex_unlock);
    s!("pthread_cond_signal", pthread_cond_signal);
    s!("pthread_cond_broadcast", pthread_cond_broadcast);
    s!("pthread_cond_wait", pthread_cond_wait);
    s!("_pthread_cond_wait", pthread_cond_wait);
    s!("pthread_cond_timedwait", pthread_cond_timedwait);
    s!("_pthread_cond_timedwait", pthread_cond_timedwait);
    s!("pthread_once", pthread_once);
    s!("pthread_sigmask", pthread_sigmask);
    s!("_pthread_sigmask", pthread_sigmask);
    None
}

/// Last-resort noop for standard libc imports the host cannot dlsym. Always
/// NON-NULL so a RELATIVE/GLOB_DAT relocation never writes a null function
/// pointer (which would crash the kernel on its first call). On a real iPhone
/// these resolve to the genuine libSystem symbols in the first dlsym step;
/// the noop only matters for CI test hosts whose libSystem differs (e.g.
/// 64-bit macOS exports `stat$INODE64`, not `stat`).
extern "C" fn bridge_libc_noop() -> i64 { 0 }

/// Standard libc symbols we will happily stub if dlsym fails. Anything else
/// that fails to resolve stays unresolved (and is reported by the test).
fn is_stubable_libc(name: &str) -> bool {
    let n = name.strip_prefix('_').unwrap_or(name);
    matches!(n,
        "pread" | "pwrite" | "fstat" | "stat" | "dup" | "fsync" |
        "fflush" | "sigaltstack" | "clock_gettime" | "open" | "close" |
        "read" | "write" | "lseek" | "fseek" | "ftell" | "fdopen" |
        "fileno" | "ferror" | "clearerr" | "fprintf" | "snprintf" |
        "abort" | "exit" | "sysconf" | "getpid" | "memset" | "memcpy")
}

fn resolve(name: &str) -> Option<u64> {
    if let Some(v) = resolve_special(name) { return Some(v) }
    if let Some(v) = resolve_stdio_global(name) { return Some(v) }
    let c = CString::new(name).ok()?;
    let p = unsafe { dlsym(DLSYM_DEFAULT, c.as_ptr()) };
    if !p.is_null() { return Some(p as usize as u64) }
    if let Some(rest) = name.strip_prefix('_') {
        if let Ok(c2) = CString::new(rest) {
            let p2 = unsafe { dlsym(DLSYM_DEFAULT, c2.as_ptr()) };
            if !p2.is_null() { return Some(p2 as usize as u64) }
        }
    }
    // Non-null noop for known libc symbols so relocation never lands on null.
    if is_stubable_libc(name) {
        return Some(bridge_libc_noop as usize as u64);
    }
    None
}

fn rd_u16(b: &[u8], o: usize) -> u16 { u16::from_le_bytes([b[o], b[o + 1]]) }
fn rd_u32(b: &[u8], o: usize) -> u32 { u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]) }
fn rd_u64(b: &[u8], o: usize) -> u64 {
    let mut a = [0u8; 8]; a.copy_from_slice(&b[o..o + 8]); u64::from_le_bytes(a)
}

#[derive(Clone, Copy)]
struct Segment { start: u64, len: usize, prot: c_int }

/// Standard PIE loading. The kernel is ET_DYN linked at 0xc00000000 (48 GB).
/// The OLD code used MAP_FIXED at that link address — fine on x86_64 Linux
/// (128 TB user space) but on iPhone arm64 the userland never reaches 48 GB,
/// so mmap() failed deterministically ("mmap failed at 0xc00000000").
///
/// Correct approach: map the whole linked VA span as ONE anonymous region at
/// an address the OS chooses, then copy each PT_LOAD at its relative offset.
/// The load bias (actual_base - link_base) is returned so the entry point and
/// every absolute relocation can be slid. Relative segment layout is kept,
/// which is required because cross-segment references use absolute linked VAs.
fn map_kernel(bytes: &[u8]) -> Result<(u64, Vec<Segment>, u64), String> {
    if bytes.len() < 64 { return Err("ELF too short".into()) }
    if &bytes[..4] != b"\x7fELF" { return Err("not ELF".into()) }
    let phoff = rd_u64(bytes, 32) as usize;
    let phentsize = rd_u16(bytes, 54) as usize;
    let phnum = rd_u16(bytes, 56) as usize;
    let entry = rd_u64(bytes, 24);
    // Host page size: A11/Apple Silicon = 16 KB, x86 Linux = 4 KB.
    let page = { let v = unsafe { getpagesize() }; if v > 0 { v as usize } else { 4096 } };

    // First pass: page-aligned bounds covering all PT_LOAD segments.
    let mut lo = usize::MAX;
    let mut hi = 0usize;
    for i in 0..phnum {
        let p = phoff + i * phentsize;
        if p + 56 > bytes.len() { return Err("phdr out of range".into()) }
        if rd_u32(bytes, p) != 1 { continue }
        let vaddr = rd_u64(bytes, p + 16) as usize;
        let memsz = rd_u64(bytes, p + 40) as usize;
        let start = (vaddr / page) * page;
        let end = ((vaddr + memsz + page - 1) / page) * page;
        lo = lo.min(start);
        hi = hi.max(end);
    }
    if lo == usize::MAX || hi <= lo { return Err("no PT_LOAD segments".into()) }
    let total = hi - lo;

    // Map the kernel at its LINKED virtual address (bias == 0) whenever possible.
    // UML's __pa()/__va(), swapper_pg_dir, fixmap and syscall stubs all assume a
    // fixed link address (0xc00000000 = 48 GB). Sliding the image with a PIE
    // load bias silently corrupts __pa() (it becomes real_pa + bias), which is
    // why memblock placed empty_zero_page at guest-RAM end-1page and paging_init
    // faulted. Mapping at the linked VA keeps every one of those assumptions
    // correct. AArch64 iOS user space reaches well past 48 GB, so this address
    // is legal; the historical "mmap failed at 0xc00000000" was a bad
    // flag/alignment combination, not an address-space limit.
    let mut base_ptr = unsafe {
        mmap(lo as *mut c_void, total, PROT_READ | PROT_WRITE,
             MAP_PRIVATE | MAP_ANON_APPLE | MAP_FIXED, -1, 0)
    };
    let mut bias = 0u64;
    if base_ptr as usize == usize::MAX {
        // Fallback: let the OS choose. This keeps loading working, but UML's
        // fixed-address assumptions will be wrong — reported in the log.
        eprintln!("[map_kernel] fixed link VA mmap failed; falling back to PIE bias");
        base_ptr = unsafe {
            mmap(std::ptr::null_mut(), total, PROT_READ | PROT_WRITE,
                 MAP_PRIVATE | MAP_ANON_APPLE, -1, 0)
        };
        if base_ptr as usize == usize::MAX {
            return Err(format!("mmap(NULL, {} bytes) failed", total));
        }
        bias = (base_ptr as usize).wrapping_sub(lo) as u64;
    }
    eprintln!("[map_kernel] base={:#x} lo={:#x} total={:#x} bias={:#x} entry={:#x}",
              base_ptr as usize, lo, total, bias, entry);

    // Second pass: copy each segment to base + (linked_page - lo).
    let mut segments = Vec::new();
    for i in 0..phnum {
        let p = phoff + i * phentsize;
        if rd_u32(bytes, p) != 1 { continue }
        let flags = rd_u32(bytes, p + 4);
        let off = rd_u64(bytes, p + 8) as usize;
        let vaddr = rd_u64(bytes, p + 16) as usize;
        let filesz = rd_u64(bytes, p + 32) as usize;
        let memsz = rd_u64(bytes, p + 40) as usize;
        let seg_page = (vaddr / page) * page;
        let end = ((vaddr + memsz + page - 1) / page) * page;
        let len = end - seg_page;
        let dest = (base_ptr as usize) + (seg_page - lo);
        unsafe {
            std::ptr::write_bytes(dest as *mut u8, 0, len); // zero BSS tail
            if filesz > 0 && off + filesz <= bytes.len() {
                std::ptr::copy_nonoverlapping(
                    bytes.as_ptr().add(off),
                    (dest as *mut u8).add(vaddr - seg_page),
                    filesz,
                );
            }
        }
        let mut prot = 0;
        if flags & 4 != 0 { prot |= PROT_READ }
        if flags & 2 != 0 { prot |= PROT_WRITE }
        if flags & 1 != 0 { prot |= PROT_EXEC }
        segments.push(Segment { start: dest as u64, len, prot });
    }
    let entry_runtime = (entry as usize).wrapping_add(bias as usize) as u64;
    Ok((entry_runtime, segments, bias))
}

/// File offset of the lowest PT_LOAD's linked virtual address. For this PIE
/// kernel every segment satisfies `vaddr - offset == LINK_BASE`, so the DT_*
/// entries (which hold linked virtual addresses) map back into the file by
/// subtracting it.
fn link_base(bytes: &[u8]) -> u64 {
    let phoff = rd_u64(bytes, 32) as usize;
    let phentsize = rd_u16(bytes, 54) as usize;
    let phnum = rd_u16(bytes, 56) as usize;
    let mut base = u64::MAX;
    for i in 0..phnum {
        let p = phoff + i * phentsize;
        if p + 56 > bytes.len() { break; }
        if rd_u32(bytes, p) != 1 { continue } // PT_LOAD
        let off = rd_u64(bytes, p + 8);
        let va = rd_u64(bytes, p + 16);
        base = base.min(va.wrapping_sub(off));
    }
    if base == u64::MAX { 0 } else { base }
}

fn relocate(bytes: &[u8], bias: u64) -> Result<(), String> {
    let phoff = rd_u64(bytes, 32) as usize;
    let phentsize = rd_u16(bytes, 54) as usize;
    let phnum = rd_u16(bytes, 56) as usize;
    let base = link_base(bytes);
    let mut dyn_off = 0usize;
    let mut dyn_size = 0usize;
    for i in 0..phnum {
        let p = phoff + i * phentsize;
        if p + 56 > bytes.len() { break; }
        if rd_u32(bytes, p) == 2 {
            // p_offset is a FILE offset, already correct.
            dyn_off = rd_u64(bytes, p + 8) as usize;
            dyn_size = rd_u64(bytes, p + 32) as usize;
        }
    }
    if dyn_size == 0 { return Ok(()) }
    if dyn_off + dyn_size > bytes.len() { return Err("dynamic segment out of range".into()) }

    // DT_* address tags hold LINKED VIRTUAL addresses for a PIE image; convert
    // them to file offsets. Size/count tags are plain values.
    let mut rela = 0usize; let mut relasz = 0usize; let mut syment = 24usize;
    let mut jmprel = 0usize; let mut pltrelsz = 0usize;
    let mut strtab = 0usize; let mut symtab = 0usize;
    let mut i = 0;
    while i + 16 <= dyn_off + dyn_size {
        let tag = rd_u64(bytes, dyn_off + i);
        let val = rd_u64(bytes, dyn_off + i + 8);
        i += 16;
        match tag {
            0 => break,
            7 => rela = val.wrapping_sub(base) as usize,        // DT_RELA
            8 => relasz = val as usize,                          // DT_RELASZ
            23 => jmprel = val.wrapping_sub(base) as usize,      // DT_JMPREL
            2 => pltrelsz = val as usize,                        // DT_PLTRELSZ
            5 => strtab = val.wrapping_sub(base) as usize,       // DT_STRTAB
            6 => symtab = val.wrapping_sub(base) as usize,       // DT_SYMTAB
            11 => syment = val as usize,                         // DT_SYMENT
            _ => {}
        }
    }
    if rela + relasz > bytes.len() { return Err("rela table out of range".into()) }
    if jmprel + pltrelsz > bytes.len() { return Err("jmprel table out of range".into()) }
    if strtab >= bytes.len() { return Err("strtab out of range".into()) }

    let strbase = bytes.as_ptr();
    let name_at = |n: usize| unsafe {
        let idx = strtab + n;
        if idx >= bytes.len() { return String::new() }
        let p = strbase.add(idx);
        CStr::from_ptr(p as *const c_char).to_string_lossy().into_owned()
    };
    // Apply one RELA table. `table_off` is a FILE offset; r_offset inside each
    // entry is a LINKED VIRTUAL address. The image is loaded at `bias`, so the
    // real write address is r_offset + bias, and RELATIVE values (which hold
    // linked VAs) must also be slid by bias.
    let apply = |table_off: usize, table_sz: usize| -> Result<(), String> {
        let mut r = 0;
        while r + 24 <= table_sz {
            let r_offset = rd_u64(bytes, table_off + r) as usize;
            let target = r_offset.wrapping_add(bias as usize);
            let info = rd_u64(bytes, table_off + r + 8);
            let addend = rd_u64(bytes, table_off + r + 16);
            let typ = (info & 0xffffffff) as u32;
            let sym = (info >> 32) as usize;
            let value: u64 = match typ {
                // R_AARCH64_RELATIVE: S + A where S = load bias and A is a
                // linked VA (function/data address inside the kernel image).
                1027 => addend.wrapping_add(bias),
                1024 | 1025 | 1026 => { // JUMP_SLOT / GLOB_DAT / ABS64
                    let s = symtab + sym * syment;
                    if s + 4 > bytes.len() { addend }
                    else {
                        let n = rd_u32(bytes, s) as usize;
                        if n == 0 { addend }
                        else {
                            // Imported symbols resolve to host bridge/libc
                            // addresses (absolute) — do NOT slide those.
                            resolve(&name_at(n)).unwrap_or(0).wrapping_add(addend)
                        }
                    }
                }
                _ => addend,
            };
            unsafe { std::ptr::write_unaligned(target as *mut u64, value) };
            r += 24;
        }
        Ok(())
    };
    apply(rela, relasz)?;          // .rela.dyn (RELATIVE + a few GLOB_DAT)
    apply(jmprel, pltrelsz)?;      // .rela.plt (all JUMP_SLOT imports)
    Ok(())
}

fn seal(segments: &[Segment]) {
    // Adjacent PT_LOAD segments frequently SHARE a page after page-alignment
    // (e.g. a RW .bss ending at 0x...87f4 and the next R-only segment starting
    // at 0x...87f4 both round into the page [0x...8000, 0x...c000)). Applying
    // mprotect() segment-by-segment lets a later read-only segment strip the
    // write permission off a page that still holds live .bss data — the kernel
    // then faults (SIGBUS) writing its own globals in maple_tree_init().
    // Correct ELF loading takes the UNION of all segments' permissions on
    // every shared page, so build a page->prot union map and apply it once.
    let page = { let v = unsafe { getpagesize() }; if v > 0 { v as usize } else { 4096 } };
    use std::collections::BTreeMap;
    let mut perms: BTreeMap<usize, c_int> = BTreeMap::new();
    for s in segments {
        if s.prot == 0 { continue }
        let ps = (s.start as usize / page) * page;
        let pe = ((s.start as usize + s.len + page - 1) / page) * page;
        let mut p = ps;
        while p < pe {
            let e = perms.entry(p).or_insert(0);
            *e |= s.prot;
            p += page;
        }
    }
    for (addr, prot) in perms {
        if prot != 0 {
            unsafe { mprotect(addr as *mut c_void, page, prot) };
        }
    }
}

/// Read the image superblock magic to pick the right rootfstype. EROFS stores
/// its 32-bit magic (0xE0F5E1E2, little endian) at byte offset 1024; EXT2/3/4
/// store 0xEF53 at offset 1080 (1024 + 0x38). Unknown/unreadable defaults to
/// erofs, which is the project's standard GSI format.
fn detect_root_fstype(path: &str) -> &'static str {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(_) => return "erofs",
    };
    let mut head = [0u8; 1082];
    if f.read_exact(&mut head).is_err() {
        return "erofs";
    }
    let erofs_magic = u32::from_le_bytes([head[1024], head[1025], head[1026], head[1027]]);
    if erofs_magic == 0xE0F5E1E2 {
        return "erofs";
    }
    let ext_magic = u16::from_le_bytes([head[1080], head[1081]]);
    if ext_magic == 0xEF53 {
        return "ext4";
    }
    "erofs"
}

extern "C" fn kernel_thread(_arg: *mut c_void) -> *mut c_void {
    type MainFn = extern "C" fn(c_int, *mut *mut c_char, *mut *mut c_char) -> c_int;
    let entry = KERNEL_ENTRY.load(Ordering::SeqCst);
    if entry == 0 { return std::ptr::null_mut() }
    let f: MainFn = unsafe { std::mem::transmute(entry as *const ()) };
    let args = [
        "vmlinux\0", "mem=2G\0", "ncpus=1\0", "ro\0",
        "init=/init\0", "console=stderr\0", "stderr=1\0", "loglevel=8\0", "debug\0",
        // jitterentropy's boot calibration needs real nanosecond timing deltas
        // and never returns while the guest timer is stalled, which stops the
        // boot mid-initcall. Skip that one initcall; the CRNG still mixes
        // interrupts and the boot seed. nbd_init dies in its own error path
        // (disk_release -> blk_mq_exit_queue -> call_srcu faults with no mm)
        // and Android never uses NBD, so skip it too.
        "initcall_blacklist=jent_mod_init,nbd_init\0",
    ];
    let root = KERNEL_ROOT.lock().ok().and_then(|r| r.clone());
    let mut cstrings: Vec<CString> = Vec::new();
    for a in args { cstrings.push(CString::new(&a[..a.len()-1]).unwrap()) }
    if let Some(root) = root {
        // UML attaches a host file as a block device with `ubd0=<path>`; the
        // guest then mounts that device. This is the only channel that lets
        // the real kernel read the Android EROFS image. Anything that is not
        // an existing file (the historical `erofs://...` placeholder) is
        // still forwarded verbatim so old callers keep their exact cmdline.
        if std::path::Path::new(&root).is_file() {
            if let Ok(r) = CString::new(format!("ubd0={}", root)) { cstrings.push(r) }
            cstrings.push(CString::new("root=/dev/ubda").unwrap());
            // Detect the filesystem from the image's superblock so an imported
            // GSI mounts regardless of whether it is EROFS or EXT4. EROFS magic
            // (0xE0F5E1E2) sits at byte 1024; EXT2/3/4 magic (0xEF53) at 1080.
            // Default to erofs when the header cannot be read (e.g. a URL).
            let fstype = detect_root_fstype(&root);
            if let Ok(r) = CString::new(format!("rootfstype={}", fstype)) { cstrings.push(r) }
        } else if let Ok(r) = CString::new(format!("root={}", root)) {
            cstrings.push(r);
        }
    }
    let mut argv: Vec<*mut c_char> = cstrings.iter().map(|s| s.as_ptr() as *mut c_char).collect();
    argv.push(std::ptr::null_mut());
    let envp: [*mut c_char; 1] = [std::ptr::null_mut()];
    let ret = f(cstrings.len() as c_int, argv.as_mut_ptr(), envp.as_ptr() as *mut *mut c_char);
    KERNEL_EXIT.store(ret, Ordering::SeqCst);
    std::ptr::null_mut()
}

#[derive(Debug, Default)]
pub struct KernelBootReport {
    pub ok: bool,
    pub exit_code: i32,
    pub shutdown: i32,
    pub steps: u64,
    pub guest_entries: u64,
    pub boot_completed: bool,
    pub log: String,
    pub reason: String,
}

impl KernelBootReport {
    pub fn to_json(&self) -> String {
        format!(
            "{{\"ok\":{},\"exit_code\":{},\"shutdown\":{},\"steps\":{},\"guest_entries\":{},\"boot_completed\":{},\"log\":\"{}\",\"reason\":\"{}\"}}",
            self.ok, self.exit_code, self.shutdown, self.steps, self.guest_entries,
            self.boot_completed,
            crate::ffi::json_escape(&self.log),
            crate::ffi::json_escape(&self.reason),
        )
    }
}

pub fn boot_kernel(kernel_image: &[u8], rootfs_path: &str) -> KernelBootReport {
    let mut report = KernelBootReport::default();
    KERNEL_LOG.lock().map(|mut l| l.clear()).ok();
    KERNEL_EXIT.store(-1, Ordering::SeqCst);
    KERNEL_SHUTDOWN.store(0, Ordering::SeqCst);
    KERNEL_STOP.store(false, Ordering::SeqCst);
    KERNEL_STEPS.store(0, Ordering::SeqCst);
    KERNEL_ENTRIES.store(0, Ordering::SeqCst);
    KERNEL_START_MS.store(now_ms(), Ordering::SeqCst);
    {
        let mut state = KERNEL_STATE.lock().unwrap();
        *state = Some(KernelState { vm: Vm::new() });
    }
    let (entry, segments, bias) = match map_kernel(kernel_image) {
        Ok(v) => v,
        Err(e) => { report.reason = format!("内核 ELF 映射失败：{}", e); return report }
    };
    if let Err(e) = relocate(kernel_image, bias) {
        report.reason = format!("内核重定位失败：{}", e);
        return report;
    }
    seal(&segments);
    KERNEL_ENTRY.store(entry, Ordering::SeqCst);
    if let Ok(mut r) = KERNEL_ROOT.lock() { *r = Some(rootfs_path.to_string()) }

    let mut thread: *mut c_void = std::ptr::null_mut();
    let rc = unsafe { pthread_create(&mut thread, std::ptr::null(), kernel_thread, std::ptr::null_mut()) };
    if rc != 0 {
        report.reason = format!("内核线程创建失败：{}", rc);
        return report;
    }
    unsafe { pthread_join(thread, std::ptr::null_mut()) };
    KERNEL_STOP.store(true, Ordering::SeqCst);

    let log = KERNEL_LOG.lock().map(|l| String::from_utf8_lossy(&l).into_owned()).unwrap_or_default();
    let lower = log.to_ascii_lowercase();
    report.boot_completed = lower.contains("sys.boot_completed=1") || lower.contains("boot completed");
    report.exit_code = KERNEL_EXIT.load(Ordering::SeqCst);
    report.shutdown = KERNEL_SHUTDOWN.load(Ordering::SeqCst);
    report.steps = KERNEL_STEPS.load(Ordering::SeqCst);
    report.guest_entries = KERNEL_ENTRIES.load(Ordering::SeqCst);
    report.log = log.chars().rev().take(4000).collect::<Vec<_>>().into_iter().rev().collect();
    report.ok = report.boot_completed && report.guest_entries > 0;
    report.reason = if report.ok {
        "Android 用户态已报告 boot_completed".into()
    } else {
        format!("内核已启动，guest 执行 {} 次 / {} 步；未观察到 boot_completed（exit={} shutdown={}）",
                report.guest_entries, report.steps, report.exit_code, report.shutdown)
    };
    report
}

/// 实时进度快照：供诊断 watchdog 在内核 `main()` 仍在运行（进 idle 不返回）
/// 时读取当前 guest 步数、guest 进入次数与内核日志增量。只读，不改变运行状态。
pub fn kernel_progress_snapshot() -> (u64, u64, Vec<u8>) {
    let steps = KERNEL_STEPS.load(Ordering::SeqCst);
    let entries = KERNEL_ENTRIES.load(Ordering::SeqCst);
    let log = KERNEL_LOG.lock().map(|l| l.clone()).unwrap_or_default();
    (steps, entries, log)
}

#[no_mangle]
pub extern "C" fn graft_kernel_boot(kernel_path: *const c_char, rootfs_path: *const c_char) -> *mut c_char {
    let fail = |s: &str| CString::new(KernelBootReport { reason: s.into(), ..Default::default() }.to_json()).unwrap().into_raw();
    if kernel_path.is_null() || rootfs_path.is_null() { return fail("路径为空") }
    let kp = unsafe { CStr::from_ptr(kernel_path) }.to_string_lossy();
    let rp = unsafe { CStr::from_ptr(rootfs_path) }.to_string_lossy();
    let bytes = match std::fs::read(kp.as_ref()) { Ok(b) => b, Err(e) => return fail(&format!("读取内核失败：{}", e)) };
    let report = boot_kernel(&bytes, &rp);
    CString::new(report.to_json()).unwrap_or_else(|_| CString::new("{}").unwrap()).into_raw()
}

#[cfg(test)]
mod tests {
    use super::*;

    // GOT_RESCUE is a process-global map; these two tests both operate on the
    // same page range and would otherwise race under parallel `cargo test`,
    // poisoning each other's assertions (and the mutex on panic). Serialize
    // them and clear the global before each.
    static RELRO_TEST_LOCK: Mutex<()> = Mutex::new(());

    // The rescue path must carry the linker-written bytes (notably a non-zero
    // GOT slot) across an unmap: snapshot -> unmap -> re-map restores them.
    #[test]
    fn relro_got_rescue_survives_unmap_remap() {
        use crate::mem::Memory;
        let _g = RELRO_TEST_LOCK.lock().unwrap();
        GOT_RESCUE.lock().unwrap().clear();
        let page_base = 0x7fff0000_0000u64;
        let slot_off = 0x8c8usize;
        let mut live = vec![0u8; GUEST_PAGE as usize];
        live[slot_off..slot_off + 8].copy_from_slice(&0x1234_5678_9abc_def0u64.to_le_bytes());
        live[0..4].copy_from_slice(&[0x00, 0xe0, 0xff, 0x6f]);

        // Simulate darwin_uml_vm_unmap's snapshot step into the rescue map.
        GOT_RESCUE.lock().unwrap().insert(page_base, live.clone());

        let mut mem = Memory::new();
        mem.map_zeroed(page_base, GUEST_PAGE, Prot::RWX).unwrap();
        mem.write(page_base, &vec![0u8; GUEST_PAGE as usize]).unwrap();
        mem.unmap(page_base, GUEST_PAGE).unwrap();
        assert!(mem.prot_at(page_base).is_none(), "unmap must clear the shadow page");

        // Re-map (RELRO) restores from the rescue buffer.
        let restored = GOT_RESCUE.lock().unwrap().remove(&page_base).unwrap();
        mem.map_with_prot(page_base, restored.clone(), Prot::RWX).unwrap();
        assert_eq!(
            mem.read_u64(page_base + slot_off as u64).unwrap(),
            0x1234_5678_9abc_def0u64,
            "linker-written GOT slot must survive the RELRO unmap/remap"
        );
        // Rescue is one-shot: a second re-map sees no stale entry.
        assert!(GOT_RESCUE.lock().unwrap().get(&page_base).is_none());
    }

    // The real bug: UML unmaps at HOST_PAGE (16384) granularity but mprotect
    // re-maps each GUEST_PAGE (4096) separately. An exact-address rescue key
    // misses pages 2..4 of the host page, so every RELR relocation on those
    // pages reverts to a link-time VA (e.g. 0x1ad558 -> 0x1b2668) and init
    // dies with SIGSEGV. Per-guest-page keys must let a 4096-byte re-map of
    // the 3rd page recover its own relocated slot.
    #[test]
    fn relro_got_rescue_recovers_guest_page_inside_host_page() {
        let _g = RELRO_TEST_LOCK.lock().unwrap();
        GOT_RESCUE.lock().unwrap().clear();
        let host_base = 0x7fff0000_0000u64;
        let host_len = 16384u64; // 4 guest pages
        let target_page = host_base + 2 * GUEST_PAGE; // 3rd guest page
        let slot_off = 0x558usize; // like .got 0x1ad558
        let relocated = 0x7fff1234_5678u64; // base + link-time VA

        let mut shadow = vec![0u8; host_len as usize];
        let p = (target_page - host_base) as usize;
        shadow[p + slot_off..p + slot_off + 8].copy_from_slice(&relocated.to_le_bytes());

        // Snapshot per guest page (as darwin_uml_vm_unmap now does).
        {
            let mut r = GOT_RESCUE.lock().unwrap();
            let mut page = host_base;
            while page < host_base + host_len {
                let off = (page - host_base) as usize;
                let bytes = shadow[off..off + GUEST_PAGE as usize].to_vec();
                if bytes.iter().any(|&b| b != 0) {
                    r.insert(page, bytes);
                }
                page += GUEST_PAGE;
            }
        }
        assert_eq!(GOT_RESCUE.lock().unwrap().len(), 1, "only the 3rd page has data");

        // Re-map just the 3rd guest page (as darwin_uml_vm_map does).
        let mut buf = vec![0u8; GUEST_PAGE as usize]; // pristine file bytes
        {
            let mut r = GOT_RESCUE.lock().unwrap();
            if let Some(bytes) = r.remove(&target_page) {
                buf.copy_from_slice(&bytes[..GUEST_PAGE as usize]);
            }
        }
        assert_eq!(
            u64::from_le_bytes(buf[slot_off..slot_off + 8].try_into().unwrap()),
            relocated,
            "RELR-relocated GOT slot on a non-first guest page must survive RELRO"
        );
        assert!(GOT_RESCUE.lock().unwrap().is_empty());
    }

    /// With `GRAFT_VMLINUX` pointing at the real self-built kernel, verify the
    /// two prerequisites for boot: every PT_LOAD segment maps at its linked
    /// address and every dynamic relocation resolves to a non-null target.
    /// Skipped when no kernel image is supplied (CI without the artifact).
    #[test]
    fn real_vmlinux_maps_and_relocates() {
        let path = match std::env::var("GRAFT_VMLINUX") {
            Ok(p) => p,
            Err(_) => {
                eprintln!("skip: set GRAFT_VMLINUX to the compiled vmlinux");
                return;
            }
        };
        let bytes = std::fs::read(&path).expect("read vmlinux");
        assert_eq!(&bytes[..4], b"\x7fELF", "not an ELF");

        let (entry, segments, bias) = map_kernel(&bytes).expect("map kernel segments");
        assert_ne!(entry, 0, "null kernel entry");
        assert!(!segments.is_empty(), "no PT_LOAD segments");
        // Entry must be inside one of the mapped segments (slid by bias).
        assert!(segments.iter().any(|s| entry >= s.start && entry < s.start + s.len as u64),
                "slid entry {:#x} not inside any segment", entry);

        // Count how many GLOB_DAT/JUMP_SLOT/ABS64 imports resolve to non-null.
        let phoff = rd_u64(&bytes, 32) as usize;
        let phentsize = rd_u16(&bytes, 54) as usize;
        let phnum = rd_u16(&bytes, 56) as usize;
        let (mut dyn_off, mut dyn_size) = (0usize, 0usize);
        for i in 0..phnum {
            let p = phoff + i * phentsize;
            if rd_u32(&bytes, p) == 2 {
                dyn_off = rd_u64(&bytes, p + 8) as usize;
                dyn_size = rd_u64(&bytes, p + 32) as usize;
            }
        }
        assert!(dyn_size > 0, "kernel has no dynamic section");

        relocate(&bytes, bias).expect("apply relocations");
        seal(&segments);

        // Count named-import (GLOB_DAT/JUMP_SLOT/ABS64) relocations resolved
        // to a non-null slot. r_offset is a linked VA; the image is mmap'd at
        // its link base, so the slot lives at exactly that VA.
        let base = link_base(&bytes);
        let (mut rela, mut relasz) = (0usize, 0usize);
        let (mut jmprel, mut pltrelsz) = (0usize, 0usize);
        let mut i = 0;
        while i + 16 <= dyn_off + dyn_size {
            let tag = rd_u64(&bytes, dyn_off + i);
            let val = rd_u64(&bytes, dyn_off + i + 8);
            i += 16;
            match tag {
                0 => break,
                7 => rela = val.wrapping_sub(base) as usize,
                8 => relasz = val as usize,
                23 => jmprel = val.wrapping_sub(base) as usize,
                2 => pltrelsz = val as usize,
                _ => {}
            }
        }
        // 重读 symtab/strtab 以便诊断未解析符号
        let (mut strtab, mut symtab, mut syment) = (0usize, 0usize, 24usize);
        let mut j = 0;
        while j + 16 <= dyn_off + dyn_size {
            let tag = rd_u64(&bytes, dyn_off + j);
            let val = rd_u64(&bytes, dyn_off + j + 8);
            j += 16;
            match tag {
                0 => break,
                5 => strtab = val.wrapping_sub(base) as usize,
                6 => symtab = val.wrapping_sub(base) as usize,
                11 => syment = val as usize,
                _ => {}
            }
        }
        let name_of = |sym_idx: usize| -> String {
            let s = symtab + sym_idx * syment;
            if s + 4 > bytes.len() { return String::new() }
            let n = rd_u32(&bytes, s) as usize;
            if strtab + n >= bytes.len() { return String::new() }
            unsafe { CStr::from_ptr(bytes.as_ptr().add(strtab + n) as *const c_char) }
                .to_string_lossy().into_owned()
        };
        let mut imports = 0usize;
        let mut unresolved = 0usize;
        for (tbl, sz) in [(rela, relasz), (jmprel, pltrelsz)] {
            let mut r = 0;
            while r + 24 <= sz {
                let target = rd_u64(&bytes, tbl + r) as usize;
                let info = rd_u64(&bytes, tbl + r + 8);
                let typ = (info & 0xffffffff) as u32;
                if matches!(typ, 1024 | 1025 | 1026) {
                    imports += 1;
                    let link_target = target;
                    let target = link_target.wrapping_add(bias as usize);
                    let landed = unsafe { std::ptr::read_unaligned(target as *const u64) };
                    if landed == 0 {
                        unresolved += 1;
                        eprintln!("UNRESOLVED import: {}", name_of((info >> 32) as usize));
                    }
                }
                r += 24;
            }
        }
        eprintln!(
            "kernel entry={:#x} segments={} dynamic imports={} unresolved={}",
            entry,
            segments.len(),
            imports,
            unresolved
        );
        assert_eq!(unresolved, 0, "some kernel imports resolved to null");
    }

    #[test]
    fn elf_header_fields_are_parsed() {
        let path = match std::env::var("GRAFT_VMLINUX") {
            Ok(p) => p,
            Err(_) => return,
        };
        let bytes = std::fs::read(path).expect("read vmlinux");
        assert_eq!(rd_u16(&bytes, 18), 183, "EM_AARCH64");
        assert_eq!(rd_u64(&bytes, 24), 0xc001fa034, "linked entry point");
    }

    /// Regression for the /init SIGSEGV: an exec'd ELF code page is written
    /// through copy_to_user() into an address that had no materialised shadow
    /// page. Before the fix the mirror write returned Unmapped and the
    /// interpreter faulted on its first fetch. The page must be materialised
    /// on demand and be executable after an mprotect-style widening.
    #[test]
    fn sync_buffer_materialises_exec_code_page() {
        use crate::mem::{Memory, Prot};
        let mut mem = Memory::new();
        let addr = 0x0000_7fff_abf8_3000u64; // representative guest user VA
        let code: Vec<u8> = (0..GUEST_PAGE as usize).map(|i| (i & 0xff) as u8).collect();
        // Before: nothing mapped, a plain write fails.
        assert!(mem.write(addr, &code[..4]).is_err());
        // The bridge path: ensure pages, then write the whole ELF page.
        ensure_pages_for_write(&mut mem, addr, code.len() as u64);
        mem.write(addr, &code).expect("write after ensure_pages_for_write");
        assert_eq!(mem.read(addr, code.len()).unwrap(), code);
        // A code page is made executable later (mprotect/exec replay).
        mem.protect(addr, GUEST_PAGE, Prot::RX).unwrap();
        assert_eq!(mem.fetch_u32(addr).unwrap(), u32::from_le_bytes([0, 1, 2, 3]));
    }

    /// Data faults must carry the real access direction. Classic /init and
    /// Bionic prologues: STP x29,x30,[sp,#-16]! is a store; LDP x29,x30,[sp],#16
    /// is a load; STR x0,[x1] store; LDR x0,[x1] load. Misreporting a store as
    /// a read made Linux demand-page read-only and killed init with SIGSEGV.
    #[test]
    fn data_fault_store_direction_is_decoded() {
        // stp x29, x30, [sp, #-16]!  (0xa9bd7bfd from the real /init trace)
        assert!(insn_is_store(0xa9bd7bfd));
        // str x0, [x1]  = 0xf8000020
        assert!(insn_is_store(0xf8000020));
        // ldp x29, x30, [sp], #16 = 0xa8c17bfd
        assert!(!insn_is_store(0xa8c17bfd));
        // ldr x0, [x1]  = 0xf8400020
        assert!(!insn_is_store(0xf8400020));
        // adrp x16 (0xd0000050 from the trace) is not a memory store
        assert!(!insn_is_store(0xd0000050));
    }

    /// Build a synthetic linker64 guest image in memory and verify the
    /// version-independent IRELATIVE resolver recovers the impl address purely
    /// from ELF metadata (no slot->impl table). This is the exact path JMP0
    /// rescue takes on-device.
    #[test]
    fn irelative_impl_recovered_from_guest_elf() {
        use crate::interp::Vm;
        let base = 0x7000_0000_0000u64;
        let mut vm = Vm::new();

        // --- page 0: ELF64 ET_DYN AArch64 header + one program header ---
        let mut p0 = vec![0u8; GUEST_PAGE as usize];
        p0[0..4].copy_from_slice(&[0x7f, b'E', b'L', b'F']);
        p0[4] = 2; p0[5] = 1; p0[6] = 1;                 // class64, LSB, version
        p0[16..18].copy_from_slice(&3u16.to_le_bytes()); // ET_DYN
        p0[18..20].copy_from_slice(&183u16.to_le_bytes()); // EM_AARCH64
        p0[0x20..0x28].copy_from_slice(&0x40u64.to_le_bytes()); // e_phoff
        p0[0x36..0x38].copy_from_slice(&56u16.to_le_bytes());   // e_phentsize
        p0[0x38..0x3a].copy_from_slice(&1u16.to_le_bytes());    // e_phnum
        // PT_DYNAMIC program header @0x40: p_type=2, p_vaddr=0x2000, p_filesz=64
        p0[0x40..0x44].copy_from_slice(&2u32.to_le_bytes());
        p0[0x50..0x58].copy_from_slice(&0x2000u64.to_le_bytes());
        p0[0x60..0x68].copy_from_slice(&64u64.to_le_bytes());
        vm.mem.map_with_prot(base, p0, Prot::RX).unwrap();

        // --- page 1: PT_DYNAMIC entries ---
        let mut p1 = vec![0u8; GUEST_PAGE as usize];
        let d = |idx: usize, tag: i64, val: u64, buf: &mut [u8]| {
            let o = idx * 16;
            buf[o..o+8].copy_from_slice(&(tag as u64).to_le_bytes());
            buf[o+8..o+16].copy_from_slice(&val.to_le_bytes());
        };
        d(0, DT_RELA, 0x3000, &mut p1);
        d(1, DT_RELASZ, 24, &mut p1);
        d(2, DT_RELAENT, 24, &mut p1);
        d(3, DT_NULL, 0, &mut p1);
        vm.mem.map_with_prot(base + 0x2000, p1, Prot::RW).unwrap();

        // --- page 2: RELA entry: r_offset=0x8c8, type=IRELATIVE, addend=0x4000 ---
        let mut p2 = vec![0u8; GUEST_PAGE as usize];
        p2[0..8].copy_from_slice(&0x8c8u64.to_le_bytes());
        p2[8..16].copy_from_slice(&(R_AARCH64_IRELATIVE as u64).to_le_bytes());
        p2[16..24].copy_from_slice(&0x4000u64.to_le_bytes());
        vm.mem.map_with_prot(base + 0x3000, p2, Prot::RW).unwrap();

        // --- page 3: resolver code @base+0x4000: `adr x0, #imm; ret` ---
        // Use a real encoding from bootstrap memset resolver: 0x1006b160.
        let resolver_pc = base + 0x4000;
        let adr_word = 0x1006b160u32;
        let expected = adr_x0_target(adr_word, resolver_pc).expect("adr x0 decodes");
        let mut p3 = vec![0u8; GUEST_PAGE as usize];
        p3[0..4].copy_from_slice(&adr_word.to_le_bytes());
        p3[4..8].copy_from_slice(&0xd65f03c0u32.to_le_bytes()); // ret
        vm.mem.map_with_prot(resolver_pc, p3, Prot::RX).unwrap();

        // slot lives inside page 0 (already mapped, pristine zero) — the
        // exact jump-to-zero condition.
        let slot_va = base + 0x8c8;
        assert_eq!(vm.mem.read_u64(slot_va).unwrap(), 0);

        let got = irelative_impl_from_guest(&vm, slot_va).expect("resolver recovered");
        assert_eq!(got, expected, "impl must be resolver + adr displacement");
        // The displacement must be non-zero and point into the mapped image.
        assert!(got != resolver_pc);
    }

    #[test]
    fn adr_x0_decoding_matches_real_resolver() {
        // Real bootstrap memset resolver: c8654: 1006b160 adr x0, 0xd5c80
        let w = 0x1006b160u32;
        let pc = 0xc8654u64;
        assert_eq!(adr_x0_target(w, pc), Some(0xd5c80));
        // ADRP (bit31 set) must be rejected.
        assert_eq!(adr_x0_target(0x90000000 | (w & 0x7fffffff), pc), None);
        // ADR with Rd != x0 must be rejected.
        assert_eq!(adr_x0_target(w | 1, pc), None);
    }

    /// A link-time VA left in pc (e.g. 0x197a00) must be recovered by locating
    /// the owning ELF base from LR (a live VA in the same image) and adding it
    /// back. This mirrors the live case: base=0x7fffb5ce9000, lr=...d4c58c
    /// (offset 0x5c58c), bad pc=0x197a00 -> fixed=0x7fffb5e80a00.
    #[test]
    fn linkva_escape_recovered_from_lr() {
        use crate::interp::Vm;
        let base = 0x7000_0000_1000u64;
        let mut vm = Vm::new();

        // ELF64 ET_DYN AArch64 header at `base`.
        let mut p0 = vec![0u8; GUEST_PAGE as usize];
        p0[0..4].copy_from_slice(&[0x7f, b'E', b'L', b'F']);
        p0[4] = 2; p0[5] = 1; p0[6] = 1;
        p0[16..18].copy_from_slice(&3u16.to_le_bytes());  // ET_DYN
        p0[18..20].copy_from_slice(&183u16.to_le_bytes()); // EM_AARCH64
        vm.mem.map_with_prot(base, p0, Prot::RX).unwrap();

        // LR is a live VA in the same image, a few pages above the header.
        let lr = base + 0x5c58c;
        let bad_pc = 0x197a00u64; // link-time VA, no load base

        let found = find_guest_elf_base(&vm, lr).expect("base from lr");
        assert_eq!(found, base, "must scan down from LR to the ELF header");

        let fixed = found.wrapping_add(bad_pc);
        assert_eq!(fixed, base + bad_pc);
        assert!(fixed > bad_pc && is_guest_user_addr(fixed),
                "redirected VA must be a plausible user address");

        // A bogus LR in unmapped low memory must not yield a base.
        assert!(find_guest_elf_base(&vm, 0x197a00).is_none());
    }

    #[test]
    fn guest_user_addr_covers_5555_aslr_and_excludes_physmem() {
        // Real /init load base and stack from klog28, plus 0x7fff... mappings.
        assert!(is_guest_user_addr(0x5555_68da_8000));
        assert!(is_guest_user_addr(0x7fff_b526_c000));
        assert!(is_guest_user_addr(0x7000_0000_1000));
        // Native UML kernel image and guest physmem window (UML_PHYSMEM_BASE).
        assert!(!is_guest_user_addr(0xc000_0000));
        assert!(!is_guest_user_addr(0xc01c_0000));
        assert!(!is_guest_user_addr(0xcc08_0000));
        assert!(!is_guest_user_addr(0xffff_8000_0000_0000));
    }
}
