//! AArch64 threaded interpreter — the correctness baseline of Graft.
//!
//! iOS devices are themselves ARM64, so guest AArch64 code does not need
//! instruction-by-instruction *translation* to a different ISA. What is
//! missing on iOS is the Linux ABI: syscalls, bionic globals, and process
//! startup. This interpreter executes real AArch64 machine code directly,
//! forwarding `svc` to a host-provided syscall path. It is also the fallback
//! for any code not covered by AOT/JIT, so correctness never depends on a
//! code generator.
//!
//! M1 scope: enough of the ISA to run a static ELF that calls
//! `write(1, "hello\n", 6)` then `exit(0)`. M4 adds page-granular guest memory
//! plus the core Linux memory/filesystem syscalls (`mmap`, `munmap`,
//! `mprotect`, `brk`, `readv`, `writev`, `lseek`).

use crate::abi::syscalls::{EEXIST, EINVAL, ENODEV, ENOMEM};
use crate::elf::ElfError;
use crate::mem::{align_down, align_up, MemError, Prot, GUEST_PAGE, HEAP_INITIAL};

pub use crate::mem::Memory;

/// `LibraryProvider` that resolves `DT_NEEDED` sonames from a guest's mounted
/// filesystem — used by `execve` to link a newly loaded program against the
/// same libraries the boot image provides.
struct GuestFsProvider<'a>(&'a crate::abi::syscalls::GuestFs);

impl crate::link::LibraryProvider for GuestFsProvider<'_> {
    fn provide(&self, soname: &str) -> Option<Vec<u8>> {
        const DIRS: [&str; 6] = [
            "/system/lib64",
            "/system/lib",
            "/vendor/lib64",
            "/vendor/lib",
            "/apex/com.android.runtime/lib64",
            "/apex/com.android.runtime/lib",
        ];
        DIRS.iter()
            .find_map(|dir| self.0.read_path(&format!("{dir}/{soname}")))
    }
}

/// Interpreter / loader errors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InterpError {
    Elf(ElfError),
    Unmapped(u64),
    BadAlignment(u64),
    PermissionDenied(u64),
    AlreadyMapped(u64),
    InvalidInstruction(u32),
    /// BRK/HLT executed by the guest, carrying the encoded immediate.
    Trap(u32),
    Unsupported(&'static str),
    StepLimit,
    NotExecutable,
}

impl From<ElfError> for InterpError {
    fn from(e: ElfError) -> Self {
        InterpError::Elf(e)
    }
}

impl From<MemError> for InterpError {
    fn from(e: MemError) -> Self {
        match e {
            MemError::Unmapped(a) => InterpError::Unmapped(a),
            MemError::PermissionDenied(a) => InterpError::PermissionDenied(a),
            MemError::BadAlignment(a) => InterpError::BadAlignment(a),
            MemError::AlreadyMapped(a) => InterpError::AlreadyMapped(a),
            MemError::InvalidRange => InterpError::Unsupported("invalid memory range"),
        }
    }
}

/// 31 general-purpose registers (X0..X30). X31 is SP/ZR depending on encoding.
#[derive(Debug, Clone)]
pub struct Cpu {
    pub x: [u64; 31],
    pub sp: u64,
    pub pc: u64,
    pub n: bool,
    pub z: bool,
    pub c: bool,
    pub v: bool,
    /// 128-bit SIMD/FP registers V0..V31 (little-endian byte order).
    pub q: [u128; 32],
    /// Floating-point control/status registers (stored, not yet interpreted).
    pub fpcr: u64,
    pub fpsr: u64,
    /// Thread pointer (`TPIDR_EL0`). Per-thread, so it belongs to the CPU state
    /// that a context switch swaps.
    pub tls: u64,
}

impl Default for Cpu {
    fn default() -> Self {
        Self {
            x: [0; 31],
            sp: 0,
            pc: 0,
            n: false,
            z: false,
            c: false,
            v: false,
            q: [0; 32],
            fpcr: 0,
            fpsr: 0,
            tls: 0,
        }
    }
}

/// Fallback heap placement for a bare `Vm` that was not created by the ELF
/// loader. The loader overrides this with an address computed from PT_LOAD.
const DEFAULT_HEAP_BASE: u64 = 0x0000_7fff_0000_0000;
/// Diagnostic counters: a store-exclusive that keeps failing means the guest's
/// CAS loop can never make progress, which shows up as an endless futex spin
/// rather than a crash.
pub static STXR_FAILS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static STXR_OKS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// One-shot guard for the optional GRAFT_ABORT_DIAG register dump at the
/// bionic FORTIFY writev(2). Purely diagnostic; no effect unless env var set.
static ABORT_DIAG_DONE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// Counter for the optional GRAFT_POLL_DIAG (prints only the first few polls).
static POLL_DIAG_COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Anonymous `mmap` cursor. Sits between the loaded image/heap and the stack.
pub const MMAP_BASE: u64 = 0x0000_2000_0000_0000;

/// Where `CLOCK_MONOTONIC` starts counting from, in seconds.
///
/// Linux starts the monotonic clock at *boot*, which on a real device is a
/// small number of seconds. Returning a wall-clock value (1.7e9) instead makes
/// any consumer that computes `now - last_checkpoint` conclude that decades
/// have elapsed — that is exactly what scudo's `releaseToOSMaybe` does, so it
/// immediately hands pages back to the OS and recycles `BatchGroup`s that are
/// still live. One second after "boot" keeps the value comfortably non-zero
/// (consumers divide by it) while staying in the range Linux produces.
const BOOT_EPOCH_SECS: u64 = 1;

/// Thread lifecycle inside one guest address space.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThreadState {
    Runnable,
    Blocked,
}

/// A parked guest thread. `Vm::cpu` always holds the *running* thread, so a
/// context switch is a plain `mem::swap` of `Cpu` values — the whole execution
/// kernel keeps working unchanged.
#[derive(Debug, Clone)]
pub struct Thread {
    pub cpu: Cpu,
    pub tid: u64,
    pub state: ThreadState,
    /// Futex word this thread is waiting on (0 when not a futex wait).
    pub wait_addr: u64,
    /// True when blocked in a `read`/`recvfrom` that returned EAGAIN.
    pub wait_fd: bool,
    /// CLONE_CHILD_CLEARTID: address to zero and wake on thread exit (0 = none).
    pub clear_tid: u64,
    /// PID of the process this thread belongs to. Threads sharing a PID share
    /// the live address space (CLONE_VM); a different PID means the thread has
    /// an independent snapshot in `Vm::address_spaces`.
    pub pid: u64,
}

/// Instructions a thread runs before the scheduler preempts it.
const THREAD_QUANTUM: u64 = 20_000;
/// Upper bound on live guest threads; keeps a runaway guest from exhausting
/// host memory.
const MAX_THREADS: usize = 64;

/// The address-space-owned state of one guest process.
///
/// Linux `fork()` gives the child a copy-on-write address space and a copy of
/// the file-descriptor table (both ends of a socketpair keep pointing at the
/// same `Arc<Channel>`, so parent and child can still talk). `execve()` then
/// replaces only the calling process's image. Grouping these fields lets a
/// fork-style clone snapshot them into an independent process, which is what
/// Android init's two-stage re-exec needs: the forked service processes must
/// survive the PID-1 exec and keep writing their socketpair peers.
#[derive(Debug, Clone)]
pub struct AddressSpace {
    pub mem: Memory,
    pub output: Vec<u8>,
    pub fs: crate::abi::syscalls::GuestFs,
    pub brk: u64,
    pub heap_base: u64,
    pub heap_limit: u64,
    pub mmap_cursor: u64,
    pub exe_path: String,
    pub binder: crate::abi::binder::BinderBus,
}

/// Guest VM state: CPU, memory, syscall output, fd table, and brk heap.
#[derive(Debug)]
pub struct Vm {
    pub cpu: Cpu,
    pub mem: Memory,
    /// Bytes written to guest fd 1/2, captured for verification.
    pub output: Vec<u8>,
    /// Set when the guest calls exit().
    pub exited: Option<i32>,
    /// Userspace file-descriptor table (stdio + in-memory guest files).
    pub fs: crate::abi::syscalls::GuestFs,
    /// Program break for the guest heap (brk syscall).
    pub brk: u64,
    /// First byte of the brk heap; 0 until lazily initialised.
    pub heap_base: u64,
    /// End of the currently mapped brk heap (not the current break).
    pub heap_limit: u64,
    /// Next address considered by anonymous `mmap`.
    pub mmap_cursor: u64,
    /// Total instructions executed across every `run()` call. Reported to the
    /// UI as a measured "the guest really ran" number.
    pub steps: u64,
    /// xorshift64 state backing `getrandom(2)`.
    pub rng: u64,
    /// Path reported by `readlink("/proc/self/exe")`.
    pub exe_path: String,
    /// TLS thread pointer (`TPIDR_EL0`) of the running thread. Per-thread, so
    /// it lives on `Cpu`; this mirrors the running thread for hosts that read it.
    pub tls: u64,
    /// Parked threads sharing this address space.
    pub threads: Vec<Thread>,
    /// tid of the thread currently in `cpu`.
    pub current_tid: u64,
    /// CLONE_CHILD_CLEARTID word owned by the running thread (0 = none).
    pub current_clear_tid: u64,
    pub next_tid: u64,
    /// State of the running thread.
    pub current_state: ThreadState,
    /// Instructions left before a preemptive switch.
    pub quantum: u64,
    /// Set when the running thread just blocked and must be switched out.
    pub pending_block: bool,
    /// Set when a blocking syscall must be retried after the thread is
    /// rescheduled (the kernel's "restart syscall" behaviour).
    pub restart_syscall: bool,
    /// Why the running thread is about to be parked (consumed by the switch).
    pub pending_wait_addr: u64,
    pub pending_wait_fd: bool,
    /// Address of the last `LDXR`/`LDAXR`: the exclusive monitor. A
    /// store-exclusive must fail when no matching monitor is held, otherwise
    /// mis-paired LL/SC sequences write through and corrupt lock-free
    /// structures such as scudo's freelist.
    pub exclusive: Option<u64>,
    /// Android Binder IPC: service registry + transaction bus. Kept across
    /// execve just like the fd table (a re-exec'd process inherits /dev/binder
    /// state in our model).
    pub binder: crate::abi::binder::BinderBus,
    /// PID of the process whose address space is currently loaded in the
    /// `mem`/`fs`/`binder`/heap fields above. PID 1 owns the initial image.
    pub current_pid: u64,
    /// Parked processes' address spaces, keyed by PID. When the scheduler
    /// switches to a thread of another process, its snapshot is swapped with
    /// the live address space above. Threads of the same process (CLONE_VM)
    /// share the live space and are not swapped.
    pub address_spaces: std::collections::BTreeMap<u64, AddressSpace>,
    /// Reapable dead children, keyed by PID, value is the raw exit code.
    ///
    /// A fork-style service child (apexd-bootstrap, ueventd, ...) that exits
    /// leaves an entry here until PID 1 reaps it with wait4/waitid. Without
    /// this, exec services are never observed to exit and init's
    /// `Service::is_exec_service_running()` stays true forever, which blocks
    /// `ExecuteOneCommand()` and stalls the entire action queue after early-init.
    pub zombies: std::collections::BTreeMap<u64, i32>,
    /// Shared channel behind every signalfd. A forked child's exit() pushes a
    /// SIGCHLD siginfo here so PID 1's signalfd becomes readable and init runs
    /// ReapAnyOutstandingChildren -> wait4 -> Service::Reap -> UnSetExec().
    pub sigchld_channel: std::sync::Arc<crate::abi::syscalls::Channel>,
}

impl Default for Vm {
    fn default() -> Self {
        Self::new()
    }
}

impl Vm {
    pub fn new() -> Self {
        Self {
            cpu: Cpu::default(),
            mem: Memory::new(),
            output: Vec::new(),
            exited: None,
            fs: crate::abi::syscalls::GuestFs::new(),
            brk: 0,
            heap_base: 0,
            heap_limit: 0,
            mmap_cursor: MMAP_BASE,
            steps: 0,
            rng: 0x9E37_79B9_7F4A_7C15,
            exe_path: "/system/bin/init".to_string(),
            tls: 0,
            threads: Vec::new(),
            current_tid: 1,
            current_clear_tid: 0,
            next_tid: 2,
            current_state: ThreadState::Runnable,
            quantum: THREAD_QUANTUM,
            pending_block: false,
            restart_syscall: false,
            pending_wait_addr: 0,
            pending_wait_fd: false,
            exclusive: None,
            binder: crate::abi::binder::BinderBus::new(),
            current_pid: 1,
            address_spaces: std::collections::BTreeMap::new(),
            zombies: std::collections::BTreeMap::new(),
            sigchld_channel: crate::abi::syscalls::Channel::new(),
        }
    }

    /// Execute until exit() or the step limit is reached.
    pub fn run(&mut self, max_steps: u64) -> Result<(), InterpError> {
        let mut steps = 0u64;
        while self.exited.is_none() {
            if steps >= max_steps {
                return Err(InterpError::StepLimit);
            }
            steps += 1;
            self.step_scheduled()?;
        }
        Ok(())
    }

    /// Advance one instruction *including thread scheduling*.
    ///
    /// `step()` alone executes the running thread but never runs the
    /// scheduler, so a fork/clone'd child would be created and then never
    /// scheduled — its `execve` would never fire. External drivers (the
    /// `boot_image` probe) must call this instead of `step()` whenever guest
    /// threads are in play.
    pub fn step_scheduled(&mut self) -> Result<(), InterpError> {
        self.steps += 1;
        if self.pending_block {
            self.pending_block = false;
            if !self.switch_thread() {
                // Nobody else can run and nothing can wake us: resume the
                // blocked thread instead of spinning forever.
                self.current_state = ThreadState::Runnable;
            }
        } else if !self.threads.is_empty() {
            self.quantum = self.quantum.saturating_sub(1);
            if self.quantum == 0 {
                self.quantum = THREAD_QUANTUM;
                self.switch_thread();
            }
        }
        self.step()
    }

    /// Number of live threads, including the running one.
    pub fn thread_count(&self) -> usize {
        self.threads.len() + 1
    }

    /// Whether some *other* thread can make progress.
    fn has_runnable_other(&self) -> bool {
        self.threads.iter().any(|t| t.state == ThreadState::Runnable)
    }

    /// Pack the live address-space fields into a snapshot, leaving placeholder
    /// values behind. Used when the scheduler switches to a thread of a
    /// different process: the outgoing process's state is parked in
    /// `address_spaces[its_pid]` until it runs again.
    fn take_address_space(&mut self) -> AddressSpace {
        AddressSpace {
            mem: std::mem::replace(&mut self.mem, Memory::new()),
            output: std::mem::take(&mut self.output),
            fs: std::mem::replace(
                &mut self.fs,
                crate::abi::syscalls::GuestFs::new(),
            ),
            brk: std::mem::replace(&mut self.brk, 0),
            heap_base: std::mem::replace(&mut self.heap_base, 0),
            heap_limit: std::mem::replace(&mut self.heap_limit, 0),
            mmap_cursor: std::mem::replace(&mut self.mmap_cursor, MMAP_BASE),
            exe_path: std::mem::take(&mut self.exe_path),
            binder: std::mem::replace(
                &mut self.binder,
                crate::abi::binder::BinderBus::new(),
            ),
        }
    }

    /// Install a previously parked address space as the live one.
    fn install_address_space(&mut self, space: AddressSpace) {
        self.mem = space.mem;
        self.output = space.output;
        self.fs = space.fs;
        self.brk = space.brk;
        self.heap_base = space.heap_base;
        self.heap_limit = space.heap_limit;
        self.mmap_cursor = space.mmap_cursor;
        self.exe_path = space.exe_path;
        self.binder = space.binder;
        // An address-space switch also restores the exclusive monitor owner:
        // a stale LDXR address from the previous process must not let this one
        // commit a store-exclusive.
        self.exclusive = None;
    }

    /// Park the running thread and resume the next runnable one.
    fn switch_thread(&mut self) -> bool {
        let Some(idx) = self
            .threads
            .iter()
            .position(|t| t.state == ThreadState::Runnable)
        else {
            return false;
        };
        let next = self.threads.remove(idx);
        let prev_cpu = std::mem::replace(&mut self.cpu, next.cpu);
        let prev_tid = self.current_tid;
        let prev_state = self.current_state;
        let prev_clear_tid = self.current_clear_tid;
        let prev_pid = self.current_pid;

        // Cross-process switch: park the outgoing address space and load the
        // incoming process's snapshot. Same-process threads (CLONE_VM) keep
        // the live space and skip this entirely.
        if next.pid != prev_pid {
            let outgoing = self.take_address_space();
            self.address_spaces.insert(prev_pid, outgoing);
            if let Some(incoming) = self.address_spaces.remove(&next.pid) {
                self.install_address_space(incoming);
            }
            self.current_pid = next.pid;
        }

        self.current_tid = next.tid;
        self.current_state = next.state;
        self.current_clear_tid = next.clear_tid;
        self.tls = self.cpu.tls;
        self.threads.push(Thread {
            cpu: prev_cpu,
            tid: prev_tid,
            state: prev_state,
            wait_addr: self.pending_wait_addr,
            wait_fd: self.pending_wait_fd,
            clear_tid: prev_clear_tid,
            pid: prev_pid,
        });
        self.pending_wait_addr = 0;
        self.pending_wait_fd = false;
        true
    }

    /// Block the running thread and ask the scheduler to switch. The current
    /// syscall is retried once the thread is rescheduled.
    fn block_current(&mut self, wait_addr: u64, wait_fd: bool) {
        self.current_state = ThreadState::Blocked;
        self.pending_block = true;
        self.restart_syscall = true;
        // Remember *why* we blocked so a futex wake or a pipe write can resume
        // exactly this thread. The parked copy is created by switch_thread,
        // which copies wait state from the fields below.
        self.pending_wait_addr = wait_addr;
        self.pending_wait_fd = wait_fd;
    }

    /// Wake every thread parked on a futex word.
    fn wake_futex(&mut self, addr: u64) -> u64 {
        let mut woken = 0u64;
        for t in self.threads.iter_mut() {
            if t.state == ThreadState::Blocked && t.wait_addr == addr && !t.wait_fd {
                t.state = ThreadState::Runnable;
                t.wait_addr = 0;
                woken += 1;
            }
        }
        woken
    }

    /// Wake every thread parked on a descriptor read.
    fn wake_readers(&mut self) {
        for t in self.threads.iter_mut() {
            if t.state == ThreadState::Blocked && t.wait_fd {
                t.state = ThreadState::Runnable;
                t.wait_fd = false;
            }
        }
    }

    /// Terminate the running thread, promoting the next runnable one.
    fn terminate_current(&mut self, code: i32) {
        // CLONE_CHILD_CLEARTID: zero the tid word and wake futex waiters on it.
        // bionic's pthread_join and init's fork bookkeeping wait on this word.
        let cleared = self.current_clear_tid;
        if cleared != 0 {
            let _ = self.mem.write(cleared, &0u32.to_le_bytes());
            self.wake_futex(cleared);
        }
        match self
            .threads
            .iter()
            .position(|t| t.state == ThreadState::Runnable)
        {
            Some(idx) => {
                let next = self.threads.remove(idx);
                let prev_pid = self.current_pid;
                if next.pid != prev_pid {
                    // The outgoing process has no runnable threads left. If it
                    // is a forked child (not PID 1 / init), leave a zombie so
                    // its parent can reap it via wait4/waitid. Android init's
                    // exec services (apexd-bootstrap, ueventd, ...) are
                    // fork+exec'd and reaped this way; without a zombie the
                    // service is never observed to exit, is_exec_service_running()
                    // stays true, and the whole action queue stalls.
                    if prev_pid != 1 {
                        if std::env::var_os("GRAFT_WAIT_DIAG").is_some() {
                            eprintln!("[WAIT-DIAG] zombie pid={prev_pid} code={code} step={}", self.steps);
                        }
                        self.zombies.insert(prev_pid, code);
                        // Wake PID 1's signalfd with a SIGCHLD siginfo so its
                        // epoll loop runs ReapAnyOutstandingChildren(). Without
                        // this the zombie is never reaped and the exec-service
                        // gate (is_exec_service_running) never clears.
                        // struct signalfd_siginfo (128 bytes): ssi_signo @0,
                        // ssi_code @8, ssi_pid @12, ssi_status @40.
                        let mut siginfo = [0u8; 128];
                        siginfo[0..4].copy_from_slice(&17u32.to_le_bytes()); // SIGCHLD
                        siginfo[8..12].copy_from_slice(&1u32.to_le_bytes()); // CLD_EXITED
                        siginfo[12..16].copy_from_slice(&(prev_pid as u32).to_le_bytes());
                        siginfo[40..44].copy_from_slice(&(code as u32).to_le_bytes());
                        self.sigchld_channel.push(&siginfo);
                    }
                    self.address_spaces.remove(&prev_pid);
                    if let Some(incoming) = self.address_spaces.remove(&next.pid) {
                        self.install_address_space(incoming);
                    }
                    self.current_pid = next.pid;
                }
                self.cpu = next.cpu;
                self.current_tid = next.tid;
                self.current_state = next.state;
                self.current_clear_tid = next.clear_tid;
                self.tls = self.cpu.tls;
                self.quantum = THREAD_QUANTUM;
            }
            None => self.exited = Some(code),
        }
    }

    /// Execute exactly one instruction (fetch + decode + execute).
    pub fn step(&mut self) -> Result<(), InterpError> {
        let pc = self.cpu.pc;
        crate::mem::WATCH_PC.store(pc, std::sync::atomic::Ordering::Relaxed);
        let insn = self.mem.fetch_u32(pc)?;
        // Bionic's fortified `__read_chk` begins with `tbnz x2,#63` (0xb7f800e2):
        // a negative/size_t-overflow count triggers __fortify_fatal and aborts
        // the process in user space. In a synthetic guest, libselinux's getcon()
        // caches a 0-length context size and calls read(fd, buf, -1); a real
        // kernel would return EINVAL, not kill init. Clamp exactly the u64::MAX
        // sentinel count AND its matching bufsize to 64 so __read_chk's bounds
        // check passes and read() returns the real context we injected into
        // /proc/thread-self/attr/current. Normal counts are untouched.
        if insn == 0xb7f8_00e2 && self.cpu.x[2] == u64::MAX {
            self.cpu.x[2] = 64;
            self.cpu.x[3] = 64;
        }
        let decoded = decode(insn)?;
        self.exec_one(decoded, pc)
    }

    /// Execute one *pre-decoded* instruction at `pc`, updating PC.
    ///
    /// This is the shared execution kernel used by both `step` (M1) and the
    /// block interpreter (M3). Keeping a single kernel means the interpreter
    /// and block engine can never drift in semantics. `insn_word` is only used
    /// for diagnostics on invalid encodings.
    pub fn exec_one(&mut self, decoded: Insn, pc: u64) -> Result<(), InterpError> {
        let insn_word = self.mem.fetch_u32(pc).unwrap_or(0);
        // Default: sequential flow. Branch instructions override `next`.
        let mut next = pc.wrapping_add(4);
        match decoded {
            Insn::Mov { sf, opc, hw, rd, imm16 } => {
                let shifted = (imm16 as u64) << (hw * 16);
                let val = match opc {
                    0 => !shifted,                       // MOVN
                    2 => shifted,                        // MOVZ
                    3 => (read_xzr(&self.cpu, rd as u8, sf) & !(0xffffu64 << (hw * 16))) | shifted, // MOVK
                    _ => return Err(InterpError::InvalidInstruction(insn_word)),
                };
                write_xzr(&mut self.cpu, rd as u8, val, sf);
            }
            Insn::Crc32 { castagnoli, size, rn, rm, rd } => {
                let poly = if castagnoli { 0x82f6_3b78u32 } else { 0xedb8_8320 };
                let mut crc = self.cpu.x[rn as usize] as u32;
                let data = read_xzr(&self.cpu, rm as u8, size == 3);
                for i in 0..(1u32 << size) {
                    crc ^= ((data >> (8 * i)) & 0xff) as u32;
                    for _ in 0..8 {
                        crc = if crc & 1 == 1 { (crc >> 1) ^ poly } else { crc >> 1 };
                    }
                }
                write_xzr(&mut self.cpu, rd as u8, crc as u64, false);
            }
            Insn::ShiftVar { sf, op, rn, rm, rd } => {
                let a = read_xzr(&self.cpu, rn as u8, sf);
                let bits = if sf { 64 } else { 32 };
                let sh = read_xzr(&self.cpu, rm as u8, sf) & (bits - 1);
                let v = match op {
                    0 => a.wrapping_shl(sh as u32),
                    1 => a.wrapping_shr(sh as u32),
                    2 => {
                        let s = if sf { a as i64 } else { (a as u32) as i32 as i64 };
                        (s >> sh) as u64
                    }
                    _ => a.rotate_right(sh as u32),
                };
                let v = truncate(v, sf);
                write_xzr(&mut self.cpu, rd as u8, v, sf);
            }
            Insn::LogicalReg { sf, opc, shift, imm6, rn, rm, rd } => {
                // In logical instructions, register 31 is XZR (not SP).
                // ORR Rd, XZR, Rm is the canonical MOV-register alias.
                let a = if rn == 31 { 0 } else { read_reg(&self.cpu, rn as u8, sf) };
                let b = if rm == 31 {
                    0
                } else {
                    apply_shift(read_reg(&self.cpu, rm as u8, sf), shift, imm6, sf)
                };
                let val = match opc {
                    0 => a & b,            // AND
                    1 => a | b,            // ORR (also the MOV register alias when rn==31)
                    2 => a ^ b,            // EOR
                    3 => a & b,            // ANDS (flags set below)
                    4 => a & !b,           // BIC
                    5 => a | !b,           // ORN (MVN when rn==31)
                    6 => a ^ !b,           // EON
                    7 => a & !b,           // BICS (flags set below)
                    _ => unreachable!(),
                };
                let val = truncate(val, sf);
                // In logical instructions Rd==31 is XZR (discard), never SP.
                if rd != 31 {
                    write_reg(&mut self.cpu, rd as u8, val, sf);
                }
                if opc == 3 || opc == 7 {
                    // ANDS/BICS set N/Z, clear C/V.
                    self.cpu.n = sign_bit(val, sf);
                    self.cpu.z = val == 0;
                    self.cpu.c = false;
                    self.cpu.v = false;
                }
            }
            Insn::Trap { imm } => {
                // Reached only after the guest's own check failed. Stopping
                // here keeps the immediate visible instead of reporting the
                // generic "invalid instruction".
                return Err(InterpError::Trap(imm));
            }
            Insn::SimdV8 { op, size, q, rn, rm, rd, imm, aux } => {
                exec_simdv8(&mut self.cpu.q, op, size, q, rn, rm, rd, imm, aux, &mut self.mem)?;
            }
            Insn::Adr { adrp, rd, imm } => {
                let base = if adrp { pc & !0xfff } else { pc };
                let val = (base as i64 + imm) as u64;
                write_xzr(&mut self.cpu, rd as u8, val, true);
            }
            Insn::AddSub { sf, sub, set_flags, imm12, shift, rn, rd } => {
                let a = read_reg(&self.cpu, rn as u8, sf);
                let b = (imm12 as u64) << (shift * 12);
                let result = truncate(if sub { a.wrapping_sub(b) } else { a.wrapping_add(b) }, sf);
                if !(set_flags && rd == 31) {
                    write_reg(&mut self.cpu, rd as u8, result, sf);
                }
                if set_flags {
                    set_add_sub_flags(&mut self.cpu, a, b, result, sub, sf);
                }
            }
            Insn::AddSubReg { sf, sub, set_flags, shift, rm, imm6, rn, rd } => {
                // Shifted-register form: Rn/Rm/Rd are all XZR when encoded 31.
                let a = read_xzr(&self.cpu, rn as u8, sf);
                let b = apply_shift(read_xzr(&self.cpu, rm as u8, sf), shift, imm6, sf);
                let result = if sub { a.wrapping_sub(b) } else { a.wrapping_add(b) };
                let result = truncate(result, sf);
                // CMP/CMN are SUBS/ADDS with Rd==31: set flags, discard result.
                write_xzr(&mut self.cpu, rd as u8, result, sf);
                if set_flags {
                    set_add_sub_flags(&mut self.cpu, a, b, result, sub, sf);
                }
            }
            Insn::AddSubExt { sf, sub, set_flags, option, imm3, rm, rn, rd } => {
                // Extended-register form: Rn/Rd are SP when encoded 31, Rm is XZR.
                let a = read_reg(&self.cpu, rn as u8, sf);
                let b = extend_operand(read_xzr(&self.cpu, rm as u8, sf), option, sf) << imm3;
                let result = truncate(if sub { a.wrapping_sub(b) } else { a.wrapping_add(b) }, sf);
                if !(set_flags && rd == 31) {
                    write_reg(&mut self.cpu, rd as u8, result, sf);
                }
                if set_flags {
                    set_add_sub_flags(&mut self.cpu, a, b, result, sub, sf);
                }
            }
            Insn::LoadStorePair { load, sf, signed, pre, post, imm, rt, rt2, rn } => {
                // LDPSW loads two 32-bit words and sign-extends each into its
                // 64-bit destination; every other form has sf's width.
                let scale = if sf { 8u64 } else { 4 };
                let widen = |raw: &[u8]| -> u64 {
                    let mut buf = [0u8; 8];
                    buf[..raw.len()].copy_from_slice(raw);
                    let v = u64::from_le_bytes(buf);
                    if signed { (v as u32 as i32) as i64 as u64 } else { v }
                };
                let base = if rn == 31 { self.cpu.sp } else { self.cpu.x[rn as usize] };
                let addr = if post { base } else { base.wrapping_add(imm as u64) };
                if load {
                    let raw = self.mem.read(addr, scale as usize)?;
                    let v1 = widen(&raw);
                    write_xzr(&mut self.cpu, rt as u8, v1, sf || signed);
                    let raw2 = self.mem.read(addr.wrapping_add(scale), scale as usize)?;
                    let v2 = widen(&raw2);
                    write_xzr(&mut self.cpu, rt2 as u8, v2, sf || signed);
                } else {
                    let v1 = read_xzr(&self.cpu, rt as u8, sf).to_le_bytes();
                    self.mem.write(addr, &v1[..scale as usize])?;
                    let v2 = read_xzr(&self.cpu, rt2 as u8, sf).to_le_bytes();
                    self.mem.write(addr.wrapping_add(scale), &v2[..scale as usize])?;
                }
                if pre || post {
                    let new_base = base.wrapping_add(imm as u64);
                    if rn == 31 {
                        self.cpu.sp = new_base;
                    } else {
                        self.cpu.x[rn as usize] = new_base;
                    }
                }
            }
            Insn::LoadStoreReg { store, signed, dest64, size, rn, rt, rm, option, scale } => {
                let width = 1u64 << size;
                let base = if rn == 31 { self.cpu.sp } else { self.cpu.x[rn as usize] };
                // The index register is XZR when encoded 31, never SP.
                let raw_index = read_xzr(&self.cpu, rm as u8, true);
                let mut index = match option {
                    0b010 => raw_index & 0xffff_ffff,       // UXTW
                    0b110 => (raw_index as u32 as i32) as i64 as u64, // SXTW
                    0b111 => raw_index,                     // SXTX
                    _ => raw_index,                         // LSL (011)
                };
                if scale {
                    index = index.wrapping_shl(size);
                }
                let addr = base.wrapping_add(index);
                if store {
                    let val = read_xzr(&self.cpu, rt as u8, size == 3).to_le_bytes();
                    self.mem.write(addr, &val[..width as usize])?;
                } else {
                    let raw = self.mem.read(addr, width as usize)?;
                    let mut buf = [0u8; 8];
                    buf[..raw.len()].copy_from_slice(&raw);
                    let mut val = u64::from_le_bytes(buf);
                    if signed && size < 3 {
                        let shift = 64 - (8 << size); // sign-extend (1 << size) bytes to 64 bits
                        val = (((val << shift) as i64) >> shift) as u64;
                    }
                    write_xzr(&mut self.cpu, rt as u8, val, dest64);
                }
            }
            Insn::Bitfield { sf, opc, immr, imms, rn, rd } => {
                let src = read_xzr(&self.cpu, rn as u8, sf);
                let dst = read_xzr(&self.cpu, rd as u8, sf);
                let val = bitfield_value(sf, opc, immr, imms, src, dst);
                write_xzr(&mut self.cpu, rd as u8, val, sf);
            }
            Insn::MulAdd { sf, sub, rm, ra, rn, rd } => {
                let a = read_xzr(&self.cpu, rn as u8, sf);
                let b = read_xzr(&self.cpu, rm as u8, sf);
                let acc = read_xzr(&self.cpu, ra as u8, sf);
                let prod = a.wrapping_mul(b);
                let val = if sub { acc.wrapping_sub(prod) } else { acc.wrapping_add(prod) };
                write_xzr(&mut self.cpu, rd as u8, truncate(val, sf), sf);
            }
            Insn::MulLong { signed, sub, rm, ra, rn, rd } => {
                let a = read_xzr(&self.cpu, rn as u8, false);
                let b = read_xzr(&self.cpu, rm as u8, false);
                let acc = read_xzr(&self.cpu, ra as u8, true);
                let prod = if signed {
                    ((a as u32 as i32 as i64).wrapping_mul(b as u32 as i32 as i64)) as u64
                } else {
                    (a & 0xffff_ffff).wrapping_mul(b & 0xffff_ffff)
                };
                let val = if sub { acc.wrapping_sub(prod) } else { acc.wrapping_add(prod) };
                write_xzr(&mut self.cpu, rd as u8, val, true);
            }
            Insn::MulHigh { signed, rm, rn, rd } => {
                let a = read_xzr(&self.cpu, rn as u8, true);
                let b = read_xzr(&self.cpu, rm as u8, true);
                let val = if signed {
                    (((a as i64 as i128) * (b as i64 as i128)) >> 64) as u64
                } else {
                    (((a as u128) * (b as u128)) >> 64) as u64
                };
                write_xzr(&mut self.cpu, rd as u8, val, true);
            }
            Insn::LogicalImm { sf, opc, n, immr, imms, rn, rd } => {
                // Logical (immediate) treats Rn==31 as XZR (constant zero),
                // not SP. Conflating the two made `mov x9, #0xaaaa...`
                // (encoded as `orr x9, xzr, #imm`) compute `SP | mask`, which
                // produced a garbage magic number and eventually a 2^52-byte
                // malloc in libc++. Add/sub immediate genuinely uses SP for
                // Rn==31 and stays on read_reg — the two forms differ.
                let a = read_xzr(&self.cpu, rn as u8, sf);
                let mask = decode_bitmask_immediate(sf, n, imms, immr);
                let val = match opc {
                    0 => a & mask,
                    1 => a | mask,
                    2 => a ^ mask,
                    _ => a & mask, // ANDS
                };
                if rd != 31 {
                    write_reg(&mut self.cpu, rd as u8, truncate(val, sf), sf);
                }
                if opc == 3 {
                    self.cpu.n = sign_bit(val, sf);
                    self.cpu.z = truncate(val, sf) == 0;
                    self.cpu.c = false;
                    self.cpu.v = false;
                }
            }
            Insn::LoadStoreUnscaled { store, signed, dest64, size, pre, post, imm, rn, rt } => {
                let scale = 1u64 << size;
                let base = if rn == 31 { self.cpu.sp } else { self.cpu.x[rn as usize] };
                let addr = if post { base } else { base.wrapping_add(imm as u64) };
                if store {
                    let val = read_xzr(&self.cpu, rt as u8, size == 3);
                    self.mem.write(addr, &val.to_le_bytes()[..scale as usize])?;
                } else {
                    let raw = self.mem.read(addr, scale as usize)?;
                    let mut buf = [0u8; 8];
                    buf[..raw.len()].copy_from_slice(&raw);
                    let mut val = u64::from_le_bytes(buf);
                    if signed && size < 3 {
                        let shift = 64 - (8 << size); // sign-extend (1 << size) bytes to 64 bits
                        val = (((val << shift) as i64) >> shift) as u64;
                    }
                    // `ldrsw` writes a full 64-bit register even though it
                    // loads four bytes: the destination width comes from the
                    // opc field, not from `size`. Using `size == 3` here
                    // truncated every `ldrsw` to 32 bits, which turned
                    // va_list's negative offsets into +0x100000000.
                    write_xzr(&mut self.cpu, rt as u8, val, dest64);
                }
                if pre || post {
                    let new_base = base.wrapping_add(imm as u64);
                    if rn == 31 {
                        self.cpu.sp = new_base;
                    } else {
                        self.cpu.x[rn as usize] = new_base;
                    }
                }
            }
            Insn::CondSelect { sf, op, op2, cond, rm, rn, rd } => {
                let a = read_xzr(&self.cpu, rn as u8, sf);
                let b = read_xzr(&self.cpu, rm as u8, sf);
                let val = if condition(&self.cpu, cond) {
                    a
                } else {
                    match (op, op2) {
                        (0, 0) => b,                    // CSEL
                        (0, 1) => b.wrapping_add(1),    // CSINC
                        (1, 0) => !b,                   // CSINV
                        _ => b.wrapping_neg(),          // CSNEG
                    }
                };
                write_xzr(&mut self.cpu, rd as u8, truncate(val, sf), sf);
            }
            Insn::Div { sf, signed, rm, rn, rd } => {
                let a = read_xzr(&self.cpu, rn as u8, sf);
                let b = read_xzr(&self.cpu, rm as u8, sf);
                let val = if b == 0 {
                    0
                } else if signed {
                    if sf {
                        (a as i64).checked_div(b as i64).unwrap_or(a as i64) as u64
                    } else {
                        let sa = a as u32 as i32 as i64;
                        let sb = b as u32 as i32 as i64;
                        sa.checked_div(sb).unwrap_or(sa) as u64
                    }
                } else {
                    a / b
                };
                write_xzr(&mut self.cpu, rd as u8, truncate(val, sf), sf);
            }
            Insn::BranchReg { link, rn } => {
                if link {
                    self.cpu.x[30] = pc.wrapping_add(4);
                }
                next = if rn == 31 { 0 } else { self.cpu.x[rn as usize] };
            }
            Insn::LoadLiteral { sf, imm, rt } => {
                let addr = (pc as i64 + imm) as u64;
                let scale = if sf { 8 } else { 4 };
                let raw = self.mem.read(addr, scale)?;
                let mut buf = [0u8; 8];
                buf[..raw.len()].copy_from_slice(&raw);
                write_xzr(&mut self.cpu, rt as u8, u64::from_le_bytes(buf), sf);
            }
            Insn::SystemReg { msr, reg, rt } => match (msr, reg) {
                (true, 0) => {
                    self.cpu.tls = read_xzr(&self.cpu, rt as u8, true);
                    self.tls = self.cpu.tls;
                }
                (false, 0) => {
                    let tls = self.cpu.tls;
                    // `__errno` on AArch64 bionic is `*[tls+8] + 0x308`: the
                    // slot at tls+8 (TLS_SLOT_THREAD_ID) must hold the
                    // pthread_internal_t pointer. In this emulator a forked
                    // thread's compact TLS block makes bionic's
                    // pthread_setspecific(key) TSD store (bionic_tls + key*16)
                    // alias tls+8, replacing the pointer with a small key
                    // value (observed 1 -> errno 0x309 -> PermissionDenied).
                    // Self-heal on MRS so errno always resolves into the
                    // mapped TLS block; the main thread's self-reference is
                    // already valid and is left untouched.
                    if tls != 0 {
                        if let Ok(tinfo) = self.mem.read_u64(tls + 8) {
                            if tinfo < 0x1_0000 {
                                let _ = self.mem.write(tls + 8, &tls.to_le_bytes());
                            }
                        }
                    }
                    write_xzr(&mut self.cpu, rt as u8, tls, true)
                }
                (false, 1) => {
                    // CNTVCT_EL0: synthetic counter derived from executed steps.
                    let v = 1_700_000_000u64.wrapping_mul(1_000_000).wrapping_add(self.steps);
                    write_xzr(&mut self.cpu, rt as u8, v, true);
                }
                (false, 2) => write_xzr(&mut self.cpu, rt as u8, 1_000_000, true),
                // MIDR_EL1: report a Cortex-A76 so guest feature probes take a
                // mainstream path instead of bailing out.
                (false, 3) => write_xzr(&mut self.cpu, rt as u8, 0x410f_d0b0, true),
                // NZCV lives in bits 31..28 of the value moved to/from a GPR.
                (false, 4) => {
                    let v = (self.cpu.n as u64) << 31
                        | (self.cpu.z as u64) << 30
                        | (self.cpu.c as u64) << 29
                        | (self.cpu.v as u64) << 28;
                    write_xzr(&mut self.cpu, rt as u8, v, true)
                }
                (true, 4) => {
                    let v = read_xzr(&self.cpu, rt as u8, true);
                    self.cpu.n = v & (1 << 31) != 0;
                    self.cpu.z = v & (1 << 30) != 0;
                    self.cpu.c = v & (1 << 29) != 0;
                    self.cpu.v = v & (1 << 28) != 0;
                }
                // Unknown read-only ID/feature register: zero is the portable
                // "feature absent" answer and keeps boot moving.
                (false, 250) => write_xzr(&mut self.cpu, rt as u8, 0, true),
                _ => {}
            },
            Insn::Svc(imm) => {
                if imm != 0 {
                    return Err(InterpError::Unsupported("svc with imm != 0"));
                }
                // Advance past the `svc` *before* dispatching. A syscall may
                // terminate this thread and promote another one, and the
                // trailing pc write must never land on the newly scheduled CPU.
                self.cpu.pc = pc.wrapping_add(4);
                self.syscall()?;
                if self.restart_syscall {
                    // A blocking syscall asked to be retried once this thread is
                    // rescheduled: re-execute the `svc` instead of advancing.
                    self.restart_syscall = false;
                    self.cpu.pc = pc;
                }
                return Ok(());
            }
            Insn::Nop => {}
            Insn::Ret(rn) => {
                next = if rn == 31 { self.cpu.x[30] } else { self.cpu.x[rn as usize] };
            }
            Insn::Branch { link, imm } => {
                if link {
                    self.cpu.x[30] = pc.wrapping_add(4);
                }
                next = (pc as i64 + imm) as u64;
            }
            Insn::BranchCond { cond, imm } => {
                if condition(&self.cpu, cond) {
                    next = (pc as i64 + imm) as u64;
                }
            }
            Insn::Cb { nonzero, rt, imm } => {
                let val = read_xzr(&self.cpu, rt as u8, true);
                if (val != 0) == nonzero {
                    next = (pc as i64 + imm) as u64;
                }
            }
            Insn::Exclusive { load, size, rs, rt, rn } => {
                let n = 1usize << size;
                let addr = if rn == 31 { self.cpu.sp } else { self.cpu.x[rn as usize] };
                if load {
                    let b = self.mem.read(addr, n)?;
                    let mut buf = [0u8; 8];
                    buf[..n].copy_from_slice(&b);
                    let v = u64::from_le_bytes(buf);
                    // Arm the monitor: only a store-exclusive to this exact
                    // address may succeed next.
                    self.exclusive = Some(addr);
                    write_xzr(&mut self.cpu, rt as u8, v, size == 3);
                } else {
                    let held = self.exclusive == Some(addr);
                    self.exclusive = None;
                    if held {
                        let v = read_xzr(&self.cpu, rt as u8, size == 3);
                        self.mem.write(addr, &v.to_le_bytes()[..n])?;
                        write_xzr(&mut self.cpu, rs as u8, 0, true);
                        STXR_OKS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    } else {
                        // Monitor not held: report failure and leave memory
                        // untouched, exactly like the hardware store-exclusive.
                        STXR_FAILS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        write_xzr(&mut self.cpu, rs as u8, 1, true);
                    }
                }
            }
            Insn::Cas { size, rs, rt, rn } => {
                let n = 1usize << size;
                let addr = if rn == 31 { self.cpu.sp } else { self.cpu.x[rn as usize] };
                let b = self.mem.read(addr, n)?;
                let mut buf = [0u8; 8];
                buf[..n].copy_from_slice(&b);
                let old = u64::from_le_bytes(buf);
                let cmp = read_xzr(&self.cpu, rs as u8, size == 3);
                let mask: u64 = if size == 3 {
                    u64::MAX
                } else {
                    (1u64 << (8 << size)) - 1
                };
                if cmp & mask == old {
                    let nv = read_xzr(&self.cpu, rt as u8, size == 3);
                    self.mem.write(addr, &nv.to_le_bytes()[..n])?;
                }
                // CAS returns the old memory value in Rs (the first operand),
                // not Rt: Rt is the value conditionally stored to memory.
                write_xzr(&mut self.cpu, rs as u8, old, size == 3);
            }
            Insn::AcquireRelease { load, size, rt, rn } => {
                let n = 1usize << size;
                let addr = if rn == 31 { self.cpu.sp } else { self.cpu.x[rn as usize] };
                if load {
                    let b = self.mem.read(addr, n)?;
                    let mut buf = [0u8; 8];
                    buf[..n].copy_from_slice(&b);
                    write_xzr(&mut self.cpu, rt as u8, u64::from_le_bytes(buf), size == 3);
                } else {
                    let v = read_xzr(&self.cpu, rt as u8, size == 3);
                    self.mem.write(addr, &v.to_le_bytes()[..n])?;
                }
            }
            Insn::AtomicRmw { op, size, rs, rt, rn } => {
                let n = 1usize << size;
                let addr = if rn == 31 { self.cpu.sp } else { self.cpu.x[rn as usize] };
                let b = self.mem.read(addr, n)?;
                let mut buf = [0u8; 8];
                buf[..n].copy_from_slice(&b);
                let old = u64::from_le_bytes(buf);
                let operand = read_xzr(&self.cpu, rs as u8, size == 3);
                let sext = |v: u64| -> i64 {
                    let bits = (n * 8) as u32;
                    if bits >= 64 { v as i64 } else {
                        let sh = 64 - bits;
                        ((v << sh) as i64) >> sh
                    }
                };
                let new = match op {
                    0b1001 => { // CAS: compare x[rs] with memory
                        if old == operand {
                            let nv = read_xzr(&self.cpu, rt as u8, size == 3);
                            self.mem.write(addr, &nv.to_le_bytes()[..n])?;
                        }
                        write_xzr(&mut self.cpu, rs as u8, old, size == 3);
                        old
                    }
                    0b1000 => { // SWP: Ws is the value stored, Wt receives the old
                        let nv = read_xzr(&self.cpu, rs as u8, size == 3);
                        self.mem.write(addr, &nv.to_le_bytes()[..n])?;
                        old
                    }
                    0b0000 => old.wrapping_add(operand),                // LDADD
                    0b0001 => old & !operand,                            // LDCLR
                    0b0010 => old ^ operand,                             // LDEOR
                    0b0011 => old | operand,                             // LDSET
                    0b0100 => if sext(old) > sext(operand) { old } else { operand }, // LDSMAX
                    0b0101 => if sext(old) < sext(operand) { old } else { operand }, // LDSMIN
                    0b0110 => if old > operand { old } else { operand }, // LDUMAX
                    0b0111 => if old < operand { old } else { operand }, // LDUMIN
                    _ => return Err(InterpError::Unsupported("LSE atomic op")),
                };
                if op != 0b1001 && op != 0b1000 {
                    self.mem.write(addr, &new.to_le_bytes()[..n])?;
                }
                if op != 0b1001 {
                    write_xzr(&mut self.cpu, rt as u8, old, size == 3);
                }
            }
            Insn::OneSrc { op, sf, rn, rd } => {
                let v = read_xzr(&self.cpu, rn as u8, sf);
                let val = match op {
                    0 => {
                        if sf {
                            v.leading_zeros() as u64
                        } else {
                            (v as u32).leading_zeros() as u64
                        }
                    }
                    1 => {
                        if sf {
                            v.reverse_bits()
                        } else {
                            (v as u32).reverse_bits() as u64
                        }
                    }
                    2 => {
                        if sf {
                            v.swap_bytes()
                        } else {
                            (v as u32).swap_bytes() as u64
                        }
                    }
                    3 => {
                        // REV16: swap bytes within each 16-bit halfword.
                        let mut out = 0u64;
                        let halves = if sf { 4 } else { 2 };
                        for i in 0..halves {
                            let h = (v >> (i * 16)) as u16;
                            out |= (h.swap_bytes() as u64) << (i * 16);
                        }
                        out
                    }
                    _ => {
                        // REV32: swap bytes within each 32-bit word (64-bit only).
                        let lo = (v as u32).swap_bytes() as u64;
                        let hi = ((v >> 32) as u32).swap_bytes() as u64;
                        (hi << 32) | lo
                    }
                };
                write_xzr(&mut self.cpu, rd as u8, val, sf);
            }
            Insn::CondCmp { sf, negate, imm_form, rm, cond, rn, nzcv } => {
                // The whole point of CCMP is: compare only when `cond` holds,
                // otherwise inject the encoded NZCV. The two branches used to be
                // swapped, which silently poisoned every flag-consuming branch
                // that followed a conditional compare.
                if condition(&self.cpu, cond) {
                    let a = read_xzr(&self.cpu, rn as u8, sf);
                    let b = if imm_form {
                        rm as u64
                    } else {
                        read_xzr(&self.cpu, rm as u8, sf)
                    };
                    let r = truncate(if negate { a.wrapping_add(b) } else { a.wrapping_sub(b) }, sf);
                    set_add_sub_flags(&mut self.cpu, a, b, r, !negate, sf);
                } else {
                    self.cpu.n = nzcv & 8 != 0;
                    self.cpu.z = nzcv & 4 != 0;
                    self.cpu.c = nzcv & 2 != 0;
                    self.cpu.v = nzcv & 1 != 0;
                }
            }
            Insn::AddSubCarry { sf, sub, set_flags, rm, rn, rd } => {
                let m = width_mask(sf);
                let a = read_xzr(&self.cpu, rn as u8, sf) & m;
                let b = read_xzr(&self.cpu, rm as u8, sf) & m;
                let carry = u64::from(self.cpu.c) & 1;
                let (r, c_out, v_out) = if sub {
                    let borrow = 1 - carry;
                    let (r1, b1) = a.overflowing_sub(b);
                    let (r2, b2) = r1.overflowing_sub(borrow & m);
                    let sign = 1u64 << (if sf { 63 } else { 31 });
                    let v = ((a ^ b) & (a ^ r2) & sign) != 0;
                    (r2 & m, !(b1 || b2), v)
                } else {
                    let sign = 1u64 << (if sf { 63 } else { 31 });
                    let s1 = a as u128 + b as u128 + carry as u128;
                    let r = (s1 as u64) & m;
                    let c = if sf { s1 > u64::MAX as u128 } else { s1 > 0xffff_ffff };
                    let v = ((a ^ r) & (b ^ r) & sign) != 0;
                    (r, c, v)
                };
                if set_flags {
                    self.cpu.n = r & (1u64 << (if sf { 63 } else { 31 })) != 0;
                    self.cpu.z = r == 0;
                    self.cpu.c = c_out;
                    self.cpu.v = v_out;
                }
                write_xzr(&mut self.cpu, rd as u8, r, sf);
            }
            Insn::Extr { sf, rm, imm, rn, rd } => {
                let bits = if sf { 64u32 } else { 32 };
                let m = width_mask(sf);
                let a = read_xzr(&self.cpu, rn as u8, sf) & m;
                let b = read_xzr(&self.cpu, rm as u8, sf) & m;
                let imm = imm & (bits - 1);
                let val = if imm == 0 {
                    b
                } else {
                    ((b >> imm) | (a << (bits - imm))) & m
                };
                write_xzr(&mut self.cpu, rd as u8, val, sf);
            }
            Insn::SimdLdStReg { store, bytes, shift, extend, rn, rm, rt } => {
                let base = if rn == 31 { self.cpu.sp } else { self.cpu.x[rn as usize] };
                let raw = self.cpu.x[rm as usize];
                // option: 010 UXTW, 011 LSL, 110 SXTW, 111 SXTX.
                let index = match extend {
                    0b010 => (raw as u32 as u64) << shift,
                    0b110 => (raw as u32 as i32 as i64 as u64) << shift,
                    _ => raw << shift,
                };
                let addr = base.wrapping_add(index);
                if store {
                    let raw = self.cpu.q[rt as usize].to_le_bytes();
                    self.mem.write(addr, &raw[..bytes as usize])?;
                } else {
                    let raw = self.mem.read(addr, bytes as usize)?;
                    let mut buf = [0u8; 16];
                    buf[..raw.len()].copy_from_slice(&raw);
                    self.cpu.q[rt as usize] = u128::from_le_bytes(buf);
                }
            }
            Insn::SimdLdSt { store, bytes, pre, post, imm, rn, rt } => {
                let base = if rn == 31 { self.cpu.sp } else { self.cpu.x[rn as usize] };
                let addr = if post { base } else { base.wrapping_add(imm as u64) };
                if store {
                    let raw = self.cpu.q[rt as usize].to_le_bytes();
                    self.mem.write(addr, &raw[..bytes as usize])?;
                } else {
                    let raw = match self.mem.read(addr, bytes as usize) {
                        Ok(v) => v,
                        Err(e) => {
                            if std::env::var_os("GRAFT_DEBUG_MEM").is_some() {
                                eprintln!("simd ld pc={pc:#x} rn={rn} rt={rt} bytes={bytes} addr={addr:#x} err={e:?}");
                            }
                            return Err(e.into());
                        }
                    };
                    let mut buf = [0u8; 16];
                    buf[..raw.len()].copy_from_slice(&raw);
                    self.cpu.q[rt as usize] = u128::from_le_bytes(buf);
                }
                if pre || post {
                    let nb = base.wrapping_add(imm as u64);
                    if rn == 31 {
                        self.cpu.sp = nb;
                    } else {
                        self.cpu.x[rn as usize] = nb;
                    }
                }
            }
            Insn::SimdLdStPair { store, bytes, pre, post, imm, rt, rt2, rn } => {
                let base = if rn == 31 { self.cpu.sp } else { self.cpu.x[rn as usize] };
                let addr = if post { base } else { base.wrapping_add(imm as u64) };
                if store {
                    let b1 = self.cpu.q[rt as usize].to_le_bytes();
                    self.mem.write(addr, &b1[..bytes as usize])?;
                    let b2 = self.cpu.q[rt2 as usize].to_le_bytes();
                    self.mem.write(addr.wrapping_add(bytes as u64), &b2[..bytes as usize])?;
                } else {
                    let r1 = self.mem.read(addr, bytes as usize)?;
                    let r2 = self.mem.read(addr.wrapping_add(bytes as u64), bytes as usize)?;
                    let mut b1 = [0u8; 16];
                    let mut b2 = [0u8; 16];
                    b1[..r1.len()].copy_from_slice(&r1);
                    b2[..r2.len()].copy_from_slice(&r2);
                    self.cpu.q[rt as usize] = u128::from_le_bytes(b1);
                    self.cpu.q[rt2 as usize] = u128::from_le_bytes(b2);
                }
                if pre || post {
                    let nb = base.wrapping_add(imm as u64);
                    if rn == 31 {
                        self.cpu.sp = nb;
                    } else {
                        self.cpu.x[rn as usize] = nb;
                    }
                }
            }
            Insn::SimdToGp { signed, wide, size, index, rn, rd } => {
                let esize = 8u32 << size;
                let raw = q_lane(self.cpu.q[rn as usize], esize, index);
                let val = if signed && esize < 64 {
                    let shift = 64 - esize;
                    (((raw << shift) as i64) >> shift) as u64
                } else {
                    raw
                };
                write_xzr(&mut self.cpu, rd as u8, val, wide);
            }
            Insn::SimdDupGp { q, size, rn, rd } => {
                let val = read_xzr(&self.cpu, rn as u8, size == 3);
                let esize = 8u32 << size;
                let m = lane_mask(esize) as u128;
                let lanes = if q { 128 / esize } else { 64 / esize };
                let mut out = 0u128;
                for i in 0..lanes {
                    out |= (val as u128 & m) << (i * esize);
                }
                self.cpu.q[rd as usize] = out;
            }
            Insn::SimdThree { op, size, q, rn, rm, rd } => {
                let a = self.cpu.q[rn as usize];
                let b = self.cpu.q[rm as usize];
                let d = self.cpu.q[rd as usize];
                self.cpu.q[rd as usize] = simd_three(op, size, q, a, b, d);
            }
            Insn::SimdCmeqZero { size, q, rn, rd } => {
                let a = self.cpu.q[rn as usize];
                self.cpu.q[rd as usize] = simd_three(6, size, q, a, 0, 0);
            }
            Insn::SimdMovi { q, rd, value, merge } => {
                let base = match merge {
                    1 => self.cpu.q[rd as usize] | value,
                    2 => self.cpu.q[rd as usize] & !value,
                    _ => value,
                };
                // A 64-bit destination zeroes bits 127:64 of the SIMD register.
                self.cpu.q[rd as usize] = if q {
                    base
                } else {
                    base & 0xffff_ffff_ffff_ffff
                };
            }
            Insn::SimdShiftImm { logical_right, size, q, imm, rn, rd } => {
                let esize = 8u32 << size;
                let lanes = if q { 128 / esize } else { 64 / esize };
                let m = lane_mask(esize);
                let mut a = self.cpu.q[rn as usize];
                let mut out = 0u128;
                for i in 0..lanes {
                    let v = q_lane(a, esize, i);
                    let r = if logical_right {
                        if imm >= esize { 0 } else { (v & m) >> imm }
                    } else if imm >= esize {
                        0
                    } else {
                        (v << imm) & m
                    };
                    out |= (r as u128) << (i * esize);
                }
                a = out;
                self.cpu.q[rd as usize] = a;
            }
            Insn::SimdRev { op, size, q, rn, rd } => {
                // REV64/REV32/REV16 reverse the ORDER of esize-bit elements
                // within each 64/32/16-bit lane (element bytes are unchanged).
                // CNT counts set bits in each byte.
                let esize = 8u32 << size;
                let v = self.cpu.q[rn as usize];
                let total_bits = if q { 128 } else { 64 };
                let mut out = 0u128;
                if op == 3 {
                    for i in 0..(total_bits / 8) {
                        let b = ((v >> (i * 8)) & 0xff) as u64;
                        out |= (b.count_ones() as u128) << (i * 8);
                    }
                } else {
                    let lane_bits = match op {
                        0 => 64u32,
                        1 => 32,
                        _ => 16,
                    };
                    let elems_per_lane = lane_bits / esize;
                    let lanes = total_bits / lane_bits;
                    for l in 0..lanes {
                        let base = l * lane_bits;
                        let mut lane_val = 0u128;
                        for e in 0..elems_per_lane {
                            let src = (v >> (base + e * esize)) & lane_mask(esize) as u128;
                            lane_val |= src << ((elems_per_lane - 1 - e) * esize);
                        }
                        out |= lane_val << base;
                    }
                }
                self.cpu.q[rd as usize] = out;
            }
            Insn::SimdExt { q, rn, rm, rd, imm } => {
                // EXT Vd, Vn, Vm, #imm: bytes imm.. come from Vn, and the
                // remaining low bytes of Vm wrap into the top of the result.
                let a = self.cpu.q[rn as usize];
                let b = self.cpu.q[rm as usize];
                let shift = imm * 8;
                let out = if q {
                    if shift == 0 {
                        a
                    } else {
                        (a >> shift) | (b << (128 - shift))
                    }
                } else {
                    // The 8B form concatenates only the low 64 bits of each
                    // source, so Vm sits at bit 64 — not bit 128. Shifting a
                    // 128-bit concat and keeping the low 64 bits makes the
                    // wrap-around byte survive.
                    let concat = (a & 0xffff_ffff_ffff_ffff)
                        | ((b & 0xffff_ffff_ffff_ffff) << 64);
                    (concat >> shift) & 0xffff_ffff_ffff_ffff
                };
                self.cpu.q[rd as usize] = out;
            }
            Insn::SimdPerm { op, size, q, rn, rm, rd } => {
                let a = self.cpu.q[rn as usize];
                let b = self.cpu.q[rm as usize];
                self.cpu.q[rd as usize] = simd_perm(op, size, q, a, b);
            }
            Insn::SimdXtn { q, size, rn, rd } => {
                let src_esize = 8u32 << (size + 1);
                let dst_esize = 8u32 << size;
                let lanes = 128 / src_esize;
                let src = self.cpu.q[rn as usize];
                let mut out = 0u128;
                for i in 0..lanes {
                    let v = q_lane(src, src_esize, i);
                    out |= ((v as u128) & lane_mask(dst_esize) as u128) << (i * dst_esize);
                }
                // XTN zeroes the upper half; XTN2 replaces it and keeps the low half.
                self.cpu.q[rd as usize] = if q {
                    (self.cpu.q[rd as usize] & 0xffff_ffff_ffff_ffff) | (out << 64)
                } else {
                    out
                };
            }
            Insn::SimdShrn { q, size, imm, rn, rd } => {
                let dst_esize = 8u32 << size;
                let src_esize = dst_esize * 2;
                // The source is always a full 128-bit register: `shrn v6.2s,
                // v6.2d` reads two 64-bit lanes and writes one 64-bit result,
                // `shrn2` writes the other half. Dividing by the destination
                // width here instead halved the lane count, so every second
                // element of the result was left as zero -- which is exactly
                // how scudo's vectorised compact-pointer loop produced an
                // array with `0` every other entry.
                let lanes = 128 / src_esize;
                let src = self.cpu.q[rn as usize];
                let mask = lane_mask(dst_esize) as u128;
                let mut out = 0u128;
                for i in 0..lanes {
                    let v = q_lane(src, src_esize, i);
                    let r = if imm >= src_esize { 0 } else { (v >> imm) & mask as u64 };
                    out |= (r as u128) << (i * dst_esize);
                }
                // SHRN zeroes the upper half; SHRN2 replaces it and keeps the low half.
                self.cpu.q[rd as usize] = if q {
                    (self.cpu.q[rd as usize] & 0xffff_ffff_ffff_ffff) | (out << 64)
                } else {
                    out
                };
            }
            Insn::SimdInsGeneral { size, index, rn, rd } => {
                let esize = 8u32 << size;
                let mask = lane_mask(esize) as u128;
                let shift = index * esize;
                let v = read_xzr(&self.cpu, rn as u8, size == 3) as u128;
                let lane = (v & mask) << shift;
                let hole = !(mask << shift);
                self.cpu.q[rd as usize] = (self.cpu.q[rd as usize] & hole) | lane;
            }
            Insn::SimdMovOut { signed, size, index, rn, rd } => {
                let esize = 8u32 << size;
                let mut v = q_lane(self.cpu.q[rn as usize], esize, index);
                if signed {
                    let sh = 64 - esize;
                    v = ((((v << sh) as i64) >> sh) as u64) & lane_mask(esize);
                }
                write_xzr(&mut self.cpu, rd as u8, v, false);
            }
            Insn::SimdNarrow { op, q, size, rn, rm, rd } => {
                let dst_esize = 8u32 << size;
                let src_esize = dst_esize * 2;
                let lanes = 128 / src_esize;
                let (a, b) = (self.cpu.q[rn as usize], self.cpu.q[rm as usize]);
                let src_mask = lane_mask(src_esize);
                let mut out = 0u128;
                for i in 0..lanes {
                    let x = q_lane(a, src_esize, i);
                    let y = q_lane(b, src_esize, i);
                    let sum = match op {
                        0 | 1 => x.wrapping_add(y),
                        2 | 3 => x.wrapping_sub(y),
                        _ => 0,
                    } & src_mask;
                    let adjusted = if op == 1 || op == 3 {
                        sum.wrapping_add(1u64 << (dst_esize - 1))
                    } else {
                        sum
                    };
                    out |= (((adjusted >> dst_esize) & lane_mask(dst_esize)) as u128)
                        << (i * dst_esize);
                }
                self.cpu.q[rd as usize] = if q {
                    (self.cpu.q[rd as usize] & 0xffff_ffff_ffff_ffff) | (out << 64)
                } else {
                    out
                };
            }
            Insn::SimdPairOp { op, q, size, rn, rm, rd } => {
                let esize = 8u32 << size;
                let lanes = if q { 128 / esize } else { 64 / esize };
                let half = lanes / 2;
                let mask = lane_mask(esize);
                let (a, b) = (self.cpu.q[rn as usize], self.cpu.q[rm as usize]);
                let mut out = 0u128;
                for i in 0..lanes {
                    let (src, base) = if i < half { (a, i) } else { (b, i - half) };
                    let x = q_lane(src, esize, 2 * base);
                    let y = q_lane(src, esize, 2 * base + 1);
                    let z = match op {
                        0 => {
                            if sign_extend(x, esize) >= sign_extend(y, esize) { x } else { y }
                        }
                        1 => {
                            if x >= y { x } else { y }
                        }
                        2 => {
                            if sign_extend(x, esize) <= sign_extend(y, esize) { x } else { y }
                        }
                        _ => {
                            if x <= y { x } else { y }
                        }
                    };
                    out |= ((z & mask) as u128) << (i * esize);
                }
                self.cpu.q[rd as usize] = out;
            }
            Insn::SimdAddlp { signed, q, size, rn, rd } => {
                let esize = 8u32 << size;
                let lanes = (if q { 128 } else { 64 }) / esize;
                let src = self.cpu.q[rn as usize];
                let mut out = 0u128;
                for i in 0..lanes / 2 {
                    let x = q_lane(src, esize, 2 * i);
                    let y = q_lane(src, esize, 2 * i + 1);
                    let sum = if signed {
                        ((sign_extend(x, esize) + sign_extend(y, esize)) as u64) & lane_mask(esize * 2)
                    } else {
                        (x + y) & lane_mask(esize * 2)
                    };
                    out |= (sum as u128) << (i * esize * 2);
                }
                self.cpu.q[rd as usize] = out;
            }
            Insn::SimdUshl { signed, q, size, rn, rm, rd } => {
                let esize = 8u32 << size;
                let lanes = if q { 128 / esize } else { 64 / esize };
                let a = self.cpu.q[rn as usize];
                let b = self.cpu.q[rm as usize];
                let mask = lane_mask(esize);
                let mut out = 0u128;
                for i in 0..lanes {
                    let v = q_lane(a, esize, i);
                    // USHL/SSHL take the signed low 8 bits of the corresponding
                    // shift element, not the full element width.
                    let amount = (q_lane(b, esize, i) & 0xff) as i64;
                    let signed_amount = if amount >= 128 { amount - 256 } else { amount };
                    let r = if signed_amount >= 0 {
                        let sh = signed_amount as u32;
                        if sh >= esize { 0 } else { (v << sh) & mask }
                    } else {
                        let sh = (-signed_amount) as u32;
                        if sh >= esize {
                            if signed && (v >> (esize - 1)) & 1 == 1 { mask } else { 0 }
                        } else if signed {
                            (sign_extend(v, esize) >> sh) as u64 & mask
                        } else {
                            v >> sh
                        }
                    };
                    out |= (r as u128) << (i * esize);
                }
                self.cpu.q[rd as usize] = out;
            }
            Insn::SimdAddv { q, size, rn, rd } => {
                let esize = 8u32 << size;
                let lanes = (if q { 128 } else { 64 }) / esize;
                let src = self.cpu.q[rn as usize];
                let mask = lane_mask(esize) as u128;
                let mut sum = 0u128;
                for i in 0..lanes {
                    sum = sum.wrapping_add(q_lane(src, esize, i) as u128 & mask) & mask;
                }
                self.cpu.q[rd as usize] = sum;
            }
            Insn::SimdAddlv { signed, size, rn, rd } => {
                // SADDLV/UADDLV accumulate into a lane twice as wide as the
                // source element, so the result can exceed the source width.
                let esize = 8u32 << size;
                let wide = esize * 2;
                let lanes = 128 / esize;
                let src = self.cpu.q[rn as usize];
                let mask = lane_mask(wide);
                let mut sum = 0u64;
                for i in 0..lanes {
                    let v = q_lane(src, esize, i);
                    let term = if signed { sign_extend(v, esize) as u64 } else { v };
                    sum = sum.wrapping_add(term) & mask;
                }
                // A scalar destination zeroes the upper bits of the vector reg.
                self.cpu.q[rd as usize] = sum as u128;
            }
            Insn::SimdWidenShift { signed, high, size, shift, rn, rd } => {
                // USHLL/SSHLL: shift each source lane left and widen to double
                // width. The "2" forms take the high half of the source vector.
                let src = self.cpu.q[rn as usize];
                let esize = 8u32 << size;
                let wide = esize * 2;
                let half_lanes = 64 / esize; // number of source lanes in one half
                let mask = lane_mask(wide);
                let mut out = 0u128;
                for i in 0..half_lanes {
                    let lane = i + if high { half_lanes } else { 0 };
                    let v = q_lane(src, esize, lane);
                    let ext = if signed { sign_extend(v, esize) as u64 } else { v };
                    let r = (ext << shift) & mask;
                    out |= (r as u128) << (i * wide);
                }
                self.cpu.q[rd as usize] = out;
            }
            Insn::SimdDupElem { q, size, index, rn, rd } => {
                let esize = 8u32 << size;
                let elem = q_lane(self.cpu.q[rn as usize], esize, index);
                let mut out = 0u128;
                let lanes = if q { 128 / esize } else { 64 / esize };
                for i in 0..lanes {
                    out |= (elem as u128) << (i * esize);
                }
                self.cpu.q[rd as usize] = out;
            }
            Insn::SimdMovElem { size, dst, src, rn, rd } => {
                let esize = 8u32 << size;
                let elem = q_lane(self.cpu.q[rn as usize], esize, src);
                let mask = lane_mask(esize) as u128;
                let shift = dst * esize;
                let hole = !(mask << shift);
                self.cpu.q[rd as usize] =
                    (self.cpu.q[rd as usize] & hole) | ((elem as u128) << shift);
            }
            Insn::SimdTbl { tbx, nregs, q, table, index, rd } => {
                // TBL/TBX: each index byte selects a byte from the concatenation
                // of 1..4 consecutive table registers. Out-of-range writes zero
                // (TBL) or leaves the destination byte unchanged (TBX).
                let idx = self.cpu.q[index as usize].to_le_bytes();
                let mut tbl = [0u8; 64];
                for k in 0..nregs as usize {
                    let bytes = self.cpu.q[(table as usize + k) & 31].to_le_bytes();
                    tbl[k * 16..(k + 1) * 16].copy_from_slice(&bytes);
                }
                let nbytes = if q { 16 } else { 8 };
                // TBL starts from zero; TBX leaves unselected bytes as they
                // were. The 8-byte D form always zeroes the upper 64 bits of
                // the V register, so only the low 8 bytes carry prior state.
                let old = self.cpu.q[rd as usize].to_le_bytes();
                let mut out = [0u8; 16];
                if tbx {
                    out[..nbytes].copy_from_slice(&old[..nbytes]);
                }
                for i in 0..nbytes {
                    let sel = idx[i] as usize;
                    if sel < nregs as usize * 16 {
                        out[i] = tbl[sel];
                    } else if !tbx {
                        out[i] = 0;
                    }
                }
                let mut v = 0u128;
                for i in (0..16).rev() {
                    v = (v << 8) | out[i] as u128;
                }
                self.cpu.q[rd as usize] = v;
            }
            Insn::SimdCmpZero { op, size, q, rn, rd } => {
                let esize = 8u32 << size;
                let lanes = (if q { 128 } else { 64 }) / esize;
                let src = self.cpu.q[rn as usize];
                let m = lane_mask(esize);
                let mut out = 0u128;
                for i in 0..lanes {
                    let x = q_lane(src, esize, i);
                    let sx = sign_extend(x, esize);
                    let z = match op {
                        0 => sx < 0,  // CMLT
                        1 => sx <= 0, // CMLE
                        2 => sx > 0,  // CMGT
                        _ => sx >= 0, // CMGE
                    };
                    if z {
                        out |= (m as u128) << (i * esize);
                    }
                }
                self.cpu.q[rd as usize] = out;
            }
            Insn::SimdReduceMinMax { unsigned, min, size, q, rn, rd } => {
                // SMAXV/UMAXV/SMINV/UMINV: reduce all lanes to min/max, write
                // the scalar into the low `esize` bits. The D (non-Q) form
                // zeroes bits[127:64] of the destination V register.
                let esize = 8u32 << size;
                let lanes = (if q { 128 } else { 64 }) / esize;
                let src = self.cpu.q[rn as usize];
                let mut best_u = 0u64;
                let mut best_i = 0i64;
                let mut best_raw = 0u64;
                for i in 0..lanes {
                    let raw = q_lane(src, esize, i);
                    let sh = 64 - esize;
                    let sv = ((raw << sh) as i64) >> sh; // sign-extended lane
                    let take = if i == 0 {
                        true
                    } else if unsigned {
                        if min { raw < best_u } else { raw > best_u }
                    } else if min {
                        sv < best_i
                    } else {
                        sv > best_i
                    };
                    if take {
                        best_u = raw;
                        best_i = sv;
                        best_raw = raw;
                    }
                }
                // For signed, AArch64 writes the sign-extended 64-bit value;
                // for byte/halfword unsigned it writes the zero-extended lane.
                let result = if !unsigned && esize < 64 {
                    let sh = 64 - esize;
                    (((best_raw << sh) as i64) >> sh) as u64
                } else {
                    best_raw
                };
                self.cpu.q[rd as usize] = result as u128;
            }
            Insn::SimdAddpVec { q, size, rn, rm, rd } => {
                // ADDP (vector): pairwise addition. For element size < 64 the
                // two source halves are concatenated pairwise; the D form
                // (size=3) simply adds Vn[i]+Vm[i].
                let esize = 8u32 << size;
                let lanes = (if q { 128 } else { 64 }) / esize;
                let a = self.cpu.q[rn as usize];
                let b = self.cpu.q[rm as usize];
                let m = lane_mask(esize);
                let mut out = 0u128;
                // ADDP concatenates Vn:Vm and adds adjacent pairs. For the
                // 2D form that means Vd[0]=Vm[0]+Vm[1], Vd[1]=Vn[0]+Vn[1].
                // Treating size=3 as a lane-wise Vn+Vm gives wrong values.
                if esize == 64 {
                    let p0 = q_lane(b, 64, 0).wrapping_add(q_lane(b, 64, 1)) & m;
                    let p1 = q_lane(a, 64, 0).wrapping_add(q_lane(a, 64, 1)) & m;
                    out |= (p0 as u128) << 0;
                    out |= (p1 as u128) << 64;
                } else {
                    for i in 0..lanes {
                        let (src, base) = if i < lanes / 2 { (a, i) } else { (b, i - lanes / 2) };
                        let x = q_lane(src, esize, 2 * base);
                        let y = q_lane(src, esize, 2 * base + 1);
                        let s = x.wrapping_add(y) & m;
                        out |= (s as u128) << (i * esize);
                    }
                }
                self.cpu.q[rd as usize] = out;
            }
            Insn::SimdLdN { n, q, size, store, post, rm, rn, rt, interleave } => {
                let esize = 8u32 << size;
                let eb = (esize / 8) as usize;
                let count = (if q { 128 } else { 64 }) / esize;
                let base = if rn == 31 { self.cpu.sp } else { self.cpu.x[rn as usize] };
                let total = (n * count * (esize / 8)) as u64;
                // Rm == 31 selects the immediate form, where the post-index
                // amount is exactly the number of bytes transferred. Anything
                // else is a register offset held in Xm.
                let post_bytes = if post {
                    if rm == 31 {
                        total
                    } else {
                        self.cpu.x[rm as usize]
                    }
                } else {
                    0
                };
                if store {
                    let mut raw = vec![0u8; total as usize];
                    for k in 0..n {
                        let idx = (rt + k) % 32;
                        let reg = self.cpu.q[idx as usize].to_le_bytes();
                        for i in 0..count {
                            let off = (if interleave { i * n + k } else { k * count + i }) as usize * eb;
                            let src = i as usize * eb;
                            raw[off..off + eb].copy_from_slice(&reg[src..src + eb]);
                        }
                    }
                    self.mem.write(base, &raw)?;
                } else {
                    let raw = self.mem.read(base, total as usize)?;
                    for k in 0..n {
                        let mut reg = 0u128;
                        for i in 0..count {
                            let off = (if interleave { i * n + k } else { k * count + i }) as usize * eb;
                            let mut v = 0u64;
                            for byte in 0..eb {
                                v |= (raw[off + byte] as u64) << (byte * 8);
                            }
                            reg |= (v as u128) << (i * esize);
                        }
                        let idx = (rt + k) % 32;
                        self.cpu.q[idx as usize] = if q {
                            reg
                        } else {
                            reg & 0xffff_ffff_ffff_ffff
                        };
                    }
                }
                if post {
                    let next = base.wrapping_add(post_bytes);
                    if rn == 31 {
                        self.cpu.sp = next;
                    } else {
                        self.cpu.x[rn as usize] = next;
                    }
                }
            }
            Insn::SimdLd1R { q, size, post, rm, rn, rt } => {
                // LD1R: read one element (esize bytes) at base and replicate it
                // into every lane of Vt. Post-index advances by the element
                // size (immediate form, Rm==31) or by Xm (register form).
                let esize = 8u32 << size;
                let eb = (esize / 8) as usize;
                let base = if rn == 31 { self.cpu.sp } else { self.cpu.x[rn as usize] };
                let raw = self.mem.read(base, eb)?;
                let mut element = 0u64;
                for (j, &b) in raw.iter().enumerate() {
                    element |= (b as u64) << (j * 8);
                }
                let lanes = (if q { 128 } else { 64 }) / esize;
                let mut reg = 0u128;
                for i in 0..lanes {
                    reg |= (element as u128) << (i * esize);
                }
                self.cpu.q[rt as usize] = reg;
                if post {
                    let step = if rm == 31 { eb as u64 } else { self.cpu.x[rm as usize] };
                    let next = base.wrapping_add(step);
                    if rn == 31 {
                        self.cpu.sp = next;
                    } else {
                        self.cpu.x[rn as usize] = next;
                    }
                }
            }
            Insn::SimdLd1Elem { load, size, index, post, rm, rn, rt } => {
                // LD1/ST1 single element: {Vt.T}[index], [Xn{,#imm}].
                // Accesses exactly one element (esize bits) at lane `index`.
                let esize = 8u32 << size;
                let eb = (esize / 8) as usize;
                let base = if rn == 31 { self.cpu.sp } else { self.cpu.x[rn as usize] };
                let lane_shift = (index * esize) as usize;
                if load {
                    let raw = self.mem.read(base, eb)?;
                    let mut element = 0u128;
                    for (j, &b) in raw.iter().enumerate() {
                        element |= (b as u128) << (j * 8);
                    }
                    let mask = ((1u128 << esize) - 1) << lane_shift;
                    let reg = (self.cpu.q[rt as usize] & !mask) | ((element << lane_shift) & mask);
                    self.cpu.q[rt as usize] = reg;
                } else {
                    let reg = self.cpu.q[rt as usize];
                    let element = (reg >> lane_shift) as u64;
                    let mut raw = vec![0u8; eb];
                    for j in 0..eb {
                        raw[j] = (element >> (j * 8)) as u8;
                    }
                    self.mem.write(base, &raw)?;
                }
                if post {
                    let step = if rm == 31 { eb as u64 } else { self.cpu.x[rm as usize] };
                    let next = base.wrapping_add(step);
                    if rn == 31 {
                        self.cpu.sp = next;
                    } else {
                        self.cpu.x[rn as usize] = next;
                    }
                }
            }
            Insn::SimdWidenAdd { signed, q, size, rn, rm, rd } => {
                let a = self.cpu.q[rn as usize];
                let b = self.cpu.q[rm as usize];
                let src_esize = 8u32 << size;
                let dst_esize = src_esize * 2;
                let count = 8 >> size;
                let src_off = if q { 64 } else { 0 };
                let mut out = 0u128;
                for i in 0..count {
                    let idx = i + src_off / src_esize;
                    let x = q_lane(a, src_esize, idx);
                    let y = q_lane(b, src_esize, idx);
                    let (sx, sy) = if signed {
                        let sh = 64 - src_esize;
                        ((((x << sh) as i64) >> sh) as i128, (((y << sh) as i64) >> sh) as i128)
                    } else {
                        (x as i128, y as i128)
                    };
                    let sum = ((sx + sy) & lane_mask(dst_esize) as i128) as u128;
                    out |= sum << (i * dst_esize);
                }
                self.cpu.q[rd as usize] = out;
            }
            Insn::SimdMulAddLong { unsigned, high, accumulate, size, rn, rm, rd } => {
                // Vd.<2*esize> = Vn.<esize> * Vm.<esize> (UMULL/SMULL), or
                // Vd += Vn*Vm for UMLAL/SMLAL. With high=1 (..2 forms) the
                // source lanes come from bits[127:64] of the vectors.
                let a = self.cpu.q[rn as usize];
                let b = self.cpu.q[rm as usize];
                let acc = self.cpu.q[rd as usize];
                let src_esize = 8u32 << size;
                let dst_esize = src_esize * 2;
                let src_lanes = 64 / src_esize; // lanes per 64-bit half
                let src_off = if high { 64 } else { 0 };
                let mut out = if accumulate { acc } else { 0 };
                for i in 0..src_lanes {
                    let x = q_lane(a, src_esize, i + src_off / src_esize);
                    let y = q_lane(b, src_esize, i + src_off / src_esize);
                    let (sx, sy) = if unsigned {
                        (x as i128, y as i128)
                    } else {
                        let sh = 64 - src_esize;
                        ((((x << sh) as i64) >> sh) as i128, (((y << sh) as i64) >> sh) as i128)
                    };
                    let addend = if accumulate { q_lane(acc, dst_esize, i) } else { 0 };
                    let prod = ((sx * sy + addend as i128) & lane_mask(dst_esize) as i128) as u128;
                    let lane_bits = (lane_mask(dst_esize) as u128) << (i * dst_esize);
                    out &= !lane_bits;
                    out |= prod << (i * dst_esize);
                }
                self.cpu.q[rd as usize] = out;
            }
            Insn::SimdAddpScalar { rn, rd } => {
                let v = self.cpu.q[rn as usize];
                let sum = q_lane(v, 64, 0).wrapping_add(q_lane(v, 64, 1));
                self.cpu.q[rd as usize] = sum as u128;
            }
            Insn::FpBin { op, sf, rn, rm, rd } => {
                let a = self.cpu.q[rn as usize] as u64;
                let b = self.cpu.q[rm as usize] as u64;
                let r = fp_bin_arm(op, a, b, sf);
                self.cpu.q[rd as usize] = if sf {
                    r as u128
                } else {
                    (r & 0xffff_ffff) as u128
                };
            }
            Insn::FpCondSel { sf, cond, rn, rm, rd } => {
                let a = self.cpu.q[rn as usize];
                let b = self.cpu.q[rm as usize];
                let v = if condition(&self.cpu, cond) { a } else { b };
                self.cpu.q[rd as usize] = if sf { v & 0xffff_ffff_ffff_ffff } else { v & 0xffff_ffff };
            }
            Insn::FpCondCmp { sf, cond, nzcv, rn, rm } => {
                // FCCMP: compare only when `cond` holds, else inject `nzcv`.
                if condition(&self.cpu, cond) {
                    let (x, y) = if sf {
                        (f64::from_bits(self.cpu.q[rn as usize] as u64),
                         f64::from_bits(self.cpu.q[rm as usize] as u64))
                    } else {
                        (f32::from_bits(self.cpu.q[rn as usize] as u32) as f64,
                         f32::from_bits(self.cpu.q[rm as usize] as u32) as f64)
                    };
                    if x.is_nan() || y.is_nan() {
                        self.cpu.n = false; self.cpu.z = false;
                        self.cpu.c = true;  self.cpu.v = true;
                    } else if x == y {
                        self.cpu.n = false; self.cpu.z = true;
                        self.cpu.c = true;  self.cpu.v = false;
                    } else if x < y {
                        self.cpu.n = true;  self.cpu.z = false;
                        self.cpu.c = false; self.cpu.v = false;
                    } else {
                        self.cpu.n = false; self.cpu.z = false;
                        self.cpu.c = true;  self.cpu.v = false;
                    }
                } else {
                    self.cpu.n = nzcv & 8 != 0;
                    self.cpu.z = nzcv & 4 != 0;
                    self.cpu.c = nzcv & 2 != 0;
                    self.cpu.v = nzcv & 1 != 0;
                }
            }
            Insn::FpUnary { op, sf, rn, rd } => {
                let v = self.cpu.q[rn as usize];
                if sf {
                    let x = f64::from_bits(v as u64);
                    let z = match op {
                        0 => x.abs(),
                        1 => -x,
                        _ => x.sqrt(),
                    };
                    self.cpu.q[rd as usize] = z.to_bits() as u128;
                } else {
                    let x = f32::from_bits(v as u32);
                    let z = match op {
                        0 => x.abs(),
                        1 => -x,
                        _ => x.sqrt(),
                    };
                    self.cpu.q[rd as usize] = z.to_bits() as u128;
                }
            }
            Insn::FpRound { mode, sf, rn, rd } => {
                let v = self.cpu.q[rn as usize];
                let z = if sf {
                    let x = f64::from_bits(v as u64);
                    let r = match mode {
                        1 => x.ceil(),
                        2 => x.floor(),
                        3 => x.trunc(),
                        4 => {
                            // Ties away from zero.
                            let a = x.abs();
                            let f = a.floor();
                            let r = if a - f >= 0.5 { f + 1.0 } else { f };
                            r.copysign(x)
                        }
                        _ => x.round_ties_even(),
                    };
                    r.to_bits() as u128
                } else {
                    let x = f32::from_bits(v as u32);
                    let r = match mode {
                        1 => x.ceil(),
                        2 => x.floor(),
                        3 => x.trunc(),
                        4 => {
                            let a = x.abs();
                            let f = a.floor();
                            let r = if a - f >= 0.5 { f + 1.0 } else { f };
                            r.copysign(x)
                        }
                        _ => x.round_ties_even(),
                    };
                    r.to_bits() as u128
                };
                self.cpu.q[rd as usize] = z;
            }
            Insn::FpCmp { sf, zero, rn, rm } => {
                let a = self.cpu.q[rn as usize];
                let b = if zero { 0 } else { self.cpu.q[rm as usize] };
                let (x, y) = if sf {
                    (f64::from_bits(a as u64), f64::from_bits(b as u64))
                } else {
                    (f32::from_bits(a as u32) as f64, f32::from_bits(b as u32) as f64)
                };
                if x.is_nan() || y.is_nan() {
                    self.cpu.n = false;
                    self.cpu.z = false;
                    self.cpu.c = true;
                    self.cpu.v = true;
                } else {
                    self.cpu.n = x < y;
                    self.cpu.z = x == y;
                    self.cpu.c = x >= y;
                    self.cpu.v = false;
                }
            }
            Insn::FpCvtPrec { to_double, rn, rd } => {
                let v = self.cpu.q[rn as usize];
                if to_double {
                    self.cpu.q[rd as usize] = (f32::from_bits(v as u32) as f64).to_bits() as u128;
                } else {
                    self.cpu.q[rd as usize] = (f64::from_bits(v as u64) as f32).to_bits() as u128;
                }
            }
            Insn::FpCvt { op, sf, double, shift, rn, rd } => {
                if op <= 1 {
                    let raw = read_xzr(&self.cpu, rn as u8, sf);
                    let scale = 2f64.powi(shift as i32);
                    // For a 32-bit source (sf=false), sign-extend the low 32
                    // bits before converting; `raw` is zero-extended by read_reg.
                    let value = if op == 0 {
                        if sf {
                            (raw as i64) as f64 / scale
                        } else {
                            (raw as i32) as f64 / scale
                        }
                    } else {
                        raw as f64 / scale
                    };
                    self.cpu.q[rd as usize] = if double {
                        value.to_bits() as u128
                    } else {
                        (value as f32).to_bits() as u128
                    };
                } else {
                    let raw = self.cpu.q[rn as usize];
                    let value = if double {
                        f64::from_bits(raw as u64) * 2f64.powi(shift as i32)
                    } else {
                        f32::from_bits(raw as u32) as f64 * 2f64.powi(shift as i32)
                    };
                    // FCVTZS/FCVTZU saturate to the destination integer width,
                    // and map NaN to 0. Reuse the exact same clamping as
                    // FpCvtRound with mode 0 (toward zero).
                    let int = fp_to_int_saturated(value.trunc(), op == 3, sf);
                    write_xzr(&mut self.cpu, rd as u8, int, sf);
                }
            }
            Insn::FpCvtRound { mode, unsigned, sf, double, rn, rd } => {
                let raw = self.cpu.q[rn as usize];
                let value = if double {
                    f64::from_bits(raw as u64)
                } else {
                    f32::from_bits(raw as u32) as f64
                };
                let rounded = match mode {
                    0 => value.trunc(),            // FCVTZx: toward zero
                    1 => value.round(),            // FCVTNx: nearest, ties away
                    2 => value.ceil(),             // FCVTPx: toward +inf
                    3 => value.floor(),            // FCVTMx: toward -inf
                    _ => value.round_ties_even(),  // FCVTAx: nearest, ties even
                };
                let int = fp_to_int_saturated(rounded, unsigned, sf);
                write_xzr(&mut self.cpu, rd as u8, int, sf);
            }
            Insn::FpMovImm { sf, imm8, rd } => {
                let bits = vfp_expand_imm(imm8, sf);
                self.cpu.q[rd as usize] = bits as u128;
            }
            Insn::FpMovReg { sf, rn, rd } => {
                let v = self.cpu.q[rn as usize];
                self.cpu.q[rd as usize] = if sf { v & 0xffff_ffff_ffff_ffff } else { v & 0xffff_ffff };
            }
            Insn::FpGp { to_gp, sf, rn, rd } => {
                if to_gp {
                    let v = self.cpu.q[rn as usize];
                    let val = if sf { v as u64 } else { v as u32 as u64 };
                    write_xzr(&mut self.cpu, rd as u8, val, sf);
                } else {
                    let val = read_xzr(&self.cpu, rn as u8, sf);
                    self.cpu.q[rd as usize] = if sf { val as u128 } else { val as u32 as u128 };
                }
            }
            Insn::Tbz { nonzero, rt, bit, imm } => {
                let v = read_xzr(&self.cpu, rt as u8, true);
                if (v >> bit) & 1 == if nonzero { 1 } else { 0 } {
                    next = (pc as i64 + imm) as u64;
                }
            }
            Insn::LoadStore { store, signed, dest64, size, imm12, rn, rt } => {
                let scale = match size {
                    0 => 1,
                    1 => 2,
                    2 => 4,
                    3 => 8,
                    _ => unreachable!(),
                };
                let base = if rn == 31 { self.cpu.sp } else { self.cpu.x[rn as usize] };
                let addr = base.wrapping_add((imm12 as u64) * scale);
                if store {
                    let val = read_xzr(&self.cpu, rt as u8, scale == 8);
                    let bytes = val.to_le_bytes();
                    self.mem.write(addr, &bytes[..scale as usize])?;
                } else {
                    let bytes = self.mem.read(addr, scale as usize)?;
                    let mut buf = [0u8; 8];
                    buf[..scale as usize].copy_from_slice(&bytes);
                    let val = u64::from_le_bytes(buf);
                    // `signed` covers LDRSB/LDRSH/LDRSW: the loaded value is
                    // sign-extended to the full 64-bit register.
                    let val = if signed && scale < 8 {
                        sign_extend(val & ((1u64 << (scale * 8)) - 1), scale as u32 * 8) as u64
                    } else {
                        val
                    };
                    write_xzr(&mut self.cpu, rt as u8, val, dest64);
                }
            }
        }
        if self.restart_syscall {
            self.restart_syscall = false;
            self.cpu.pc = pc;
        } else {
            self.cpu.pc = next;
        }
        Ok(())
    }

    /// xorshift64: deterministic, non-zero guest randomness for getrandom(2).
    fn next_random(&mut self) -> u64 {
        let mut x = self.rng;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.rng = x;
        x
    }

    fn fill_random(&mut self, n: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(n);
        while out.len() < n {
            let word = self.next_random().to_le_bytes();
            let take = (n - out.len()).min(8);
            out.extend_from_slice(&word[..take]);
        }
        out
    }

    /// `struct utsname` for arm64: six 65-byte NUL-terminated fields.
    fn sys_uname(&self) -> [u8; 390] {
        let mut buf = [0u8; 390];
        let fields = [
            "Linux",
            "graft",
            "6.1.0-graft",
            "#1 SMP PREEMPT Graft",
            "aarch64",
            "(none)",
        ];
        for (i, field) in fields.iter().enumerate() {
            let start = i * 65;
            let n = field.len().min(64);
            buf[start..start + n].copy_from_slice(&field.as_bytes()[..n]);
        }
        buf
    }

    /// Linux syscall convention: X8 = number, X0..X5 = args, X0 = return.
    fn syscall(&mut self) -> Result<(), InterpError> {
        use crate::abi::syscalls::*;
        let nr = self.cpu.x[8];
        let a0 = self.cpu.x[0];
        let a1 = self.cpu.x[1];
        let a2 = self.cpu.x[2];
        let a3 = self.cpu.x[3];
        let a4 = self.cpu.x[4];
        let a5 = self.cpu.x[5];
        let trace_window = std::env::var("GRAFT_TRACE_SYS")
            .ok()
            .map(|v| {
                if let Some(rest) = v.strip_prefix("window=") {
                    if let Ok(base) = rest.parse::<u64>() {
                        return self.steps >= base && self.steps < base + 30_000;
                    }
                }
                v != "window" || (self.steps >= 108_000_000 && self.steps < 108_030_000)
            })
            .unwrap_or(true);
        let log_only = std::env::var("GRAFT_TRACE_SYS")
            .ok()
            .map(|v| v == "log")
            .unwrap_or(false);
        if std::env::var_os("GRAFT_TRACE_SYS").is_some() && trace_window {
            if !log_only {
                eprintln!(
                    "sys [t{}] @{} {nr} ({a0:#x}, {a1:#x}, {a2:#x}, {a3:#x}, {a4:#x}) pc={:#x} lr={:#x} tls={:#x}",
                    self.current_tid, self.steps, self.cpu.pc, self.cpu.x[30], self.cpu.tls
                );
            }
            // Writes carry the guest's own diagnostics; printing them inline
            // is the only way to read a LOG() that never reaches logd.
            if nr == SYS_WRITE && a2 > 0 && a2 < 4096 {
                if let Ok(bytes) = self.mem.read(a1, a2 as usize) {
                    eprintln!("  write({a0}) = {:?}", String::from_utf8_lossy(&bytes));
                }
            }
            // Path-taking calls: the argument alone says nothing, the name
            // says which file the guest expected to find.
            if matches!(nr, SYS_OPENAT | SYS_NEWFSTATAT | SYS_FACCESSAT) {
                if let Ok(path) = self.read_cstring(a1) {
                    eprintln!("  path = {path:?}");
                }
            }
            // reboot(reason) and mkdirat/fchmod(path) carry the fatal context:
            // init calls reboot(LINUX_REBOOT_CMD_RESTART2, reason) on a FATAL,
            // and the reason string is the single most useful boot diagnostic.
            if nr == 142 {
                if let Ok(reason) = self.read_cstring(a3) {
                    eprintln!("  REBOOT reason = {reason:?}");
                }
            }
            if matches!(nr, 34 | 52) {
                if let Ok(path) = self.read_cstring(a1) {
                    eprintln!("  path = {path:?}");
                }
            }
        }
        match nr {
            SYS_WRITE => {
                // write(fd, buf, len)
                let data = self.mem.read(a1, a2 as usize)?;
                let n = self.fs.write(a0, &data, &mut self.output);
                if n > 0 {
                    self.wake_readers();
                }
                self.maybe_abort_diag();
                self.cpu.x[0] = n as u64;
            }
            SYS_READ => {
                // read(fd, buf, count) — copy into guest memory.
                match self.fs.read(a0, a2 as usize) {
                    Ok(data) => {
                        if !data.is_empty() {
                            self.mem.write(a1, &data)?;
                        }
                        self.cpu.x[0] = data.len() as u64;
                    }
                    // A pipe/socket with no data parks the thread when another
                    // thread can still produce it; the syscall is retried later.
                    Err(EAGAIN) if self.has_runnable_other() => {
                        self.block_current(0, true);
                    }
                    Err(e) => self.cpu.x[0] = e as u64,
                }
            }
            SYS_WRITEV => {
                self.cpu.x[0] = self.sys_writev(a0, a1, a2)? as u64;
            }
            SYS_READV => {
                self.cpu.x[0] = self.sys_readv(a0, a1, a2)? as u64;
            }
            SYS_LSEEK => {
                self.cpu.x[0] = self.fs.lseek(a0, a1 as i64, a2 as u32) as u64;
            }
            SYS_FTRUNCATE => {
                self.cpu.x[0] = self.fs.ftruncate(a0, a1) as u64;
            }
            SYS_UNLINKAT => {
                let path = self.read_cstring(a1)?;
                self.cpu.x[0] = self.fs.unlink_at(a0 as i64, &path, a2) as u64;
            }
            // Extended attributes. bionic's ContextNode::Init calls fsetxattr
            // to label /dev/__properties__ files with their SELinux context;
            // returning ENOSYS there makes __system_property_area_init() fail
            // and init reboots with "Failed to initialize property area".
            // We have no real xattr store, so writes succeed (no-op) and reads
            // report no attribute.
            SYS_SETXATTR | SYS_LSETXATTR | SYS_FSETXATTR | SYS_REMOVEXATTR | SYS_FREMOVEXATTR => {
                self.cpu.x[0] = 0;
            }
            SYS_GETXATTR | SYS_LGETXATTR | SYS_FGETXATTR => {
                // getxattr(path/fd, name, value, size): name is in a1. init's
                // getfilecon() asks for "security.selinux" before exec'ing a
                // service; ENODATA there becomes "Could not get file context"
                // and aborts apexd-bootstrap. Report init's context in
                // permissive mode. A NULL value with size 0 is a size query.
                const SECON: &[u8] = b"u:object_r:init_exec:s0\0";
                let want_selinux = self
                    .read_cstring(a1)
                    .map(|s| s == "security.selinux")
                    .unwrap_or(false);
                if want_selinux {
                    if a2 == 0 {
                        self.cpu.x[0] = SECON.len() as u64;
                    } else {
                        let n = (a3 as usize).min(SECON.len());
                        let _ = self.mem.write(a2, &SECON[..n]);
                        self.cpu.x[0] = SECON.len() as u64;
                    }
                } else {
                    self.cpu.x[0] = ENODATA as u64;
                }
            }
            SYS_LISTXATTR | SYS_LLISTXATTR | SYS_FLISTXATTR => {
                self.cpu.x[0] = 0;
            }
            // Mount namespace setup. init mounts tmpfs on /dev, /apex, /mnt,
            // etc. before starting services. The guest filesystem is already
            // a unified in-memory tree with everything init needs present, so
            // these are accepted as no-ops. Refusing them makes init abort with
            // "mount(...) failed: Function not implemented".
            SYS_MOUNT | SYS_UMOUNT2 => {
                self.cpu.x[0] = 0;
            }
            // Namespace/root setup. init's second stage calls unshare(CLONE_NEWNS)
            // in SetupMountNamespaces before applying mount tables; ENOSYS there
            // logs "SetupMountNamespaces failed: Function not implemented" and
            // aborts. The guest VFS is already a single unified tree, so no real
            // namespace/pivot is needed — accept the calls as no-ops.
            SYS_UNSHARE | SYS_SETNS | SYS_CHROOT | SYS_PIVOT_ROOT => {
                self.cpu.x[0] = 0;
            }
            SYS_OPENAT => {
                // openat(dirfd, pathname, flags, mode) — decode NUL-terminated path.
                const O_CLOEXEC: u64 = 0x8_0000;
                let path = self.read_cstring(a1)?;
                let fd = self.fs.open_at(a0 as i64, &path, a2) as i64;
                if std::env::var_os("GRAFT_PROP_DIAG").is_some()
                    && (path.contains("__properties__") || path.contains("property_info"))
                {
                    eprintln!("[PROP-DIAG] step={} openat({path}) flags={:#x} => fd={}", self.steps, a2, fd);
                }
                if a2 & O_CLOEXEC != 0 {
                    self.fs.mark_cloexec(fd);
                }
                self.cpu.x[0] = fd as u64;
            }
            SYS_CLOSE => {
                self.cpu.x[0] = self.fs.close(a0) as u64;
            }
            SYS_DUP | SYS_DUP3 => {
                // dup() clears CLOEXEC on the new fd; dup3(old,new,flags) sets
                // it when O_CLOEXEC is in flags.
                const O_CLOEXEC: u64 = 0x8_0000;
                let fd = self.fs.dup(a0) as i64;
                self.fs.clear_cloexec(fd);
                if nr == SYS_DUP3 && a2 & O_CLOEXEC != 0 {
                    self.fs.mark_cloexec(fd);
                }
                self.cpu.x[0] = fd as u64;
            }
            SYS_FCNTL => {
                // F_GETFL/F_SETFL are accepted as no-ops; descriptors are always
                // in the state the guest expects.
                self.cpu.x[0] = 0;
            }
            SYS_PIPE2 => {
                // pipe2(pipefd, flags): flags in a1, O_CLOEXEC = 0x80000.
                const O_CLOEXEC: u64 = 0x8_0000;
                let (r, w) = self.fs.pipe2();
                if r < 0 {
                    self.cpu.x[0] = r as u64;
                } else {
                    if a1 & O_CLOEXEC != 0 {
                        self.fs.mark_cloexec(r);
                        self.fs.mark_cloexec(w);
                    }
                    // The kernel ABI is `int pipefd[2]`: two 32-bit descriptors.
                    self.mem.write(a0, &(r as i32).to_le_bytes())?;
                    self.mem.write(a0 + 4, &(w as i32).to_le_bytes())?;
                    self.cpu.x[0] = 0;
                }
            }
            SYS_SOCKET => {
                // socket(domain, type, protocol): the descriptor only becomes
                // useful at connect()/bind().
                self.cpu.x[0] = self.fs.socket() as u64;
            }
            // AF_UNIX server side. init's property_service does
            // socket(AF_UNIX,SOCK_STREAM) -> bind("/dev/socket/property_service")
            // -> listen() -> epoll(accept). A missing bind returns ENOSYS and
            // bionic aborts with "Failed to bind socket ...: Function not
            // implemented". The guest filesystem is a single in-memory tree,
            // so a bound name needs no real socket: accept just reports EAGAIN
            // (no clients in this single-threaded boot), which parks the
            // property service in epoll_wait instead of failing startup.
            SYS_BIND | SYS_LISTEN | SYS_SETSOCKOPT | SYS_GETSOCKOPT | SYS_SHUTDOWN => {
                if nr == SYS_BIND && a1 != 0 {
                    // sockaddr_un { family: u16, path: [u8; ..] }. Register the
                    // bound name as an empty guest file so the fchmodat(53)/
                    // fchownat(54) that bionic's socket_local_server issues
                    // right after bind() find it instead of failing ENOENT
                    // ("Failed to fchmod socket ... No such file or directory").
                    let family = self
                        .mem
                        .read(a1, 2)
                        .map(|b| u16::from_le_bytes([b[0], b[1]]))
                        .unwrap_or(0);
                    if family == 1 {
                        if let Ok(path) = self.read_cstring(a1 + 2) {
                            if !path.is_empty() {
                                self.fs.add_file(path.clone(), Vec::new());
                            }
                            if std::env::var_os("GRAFT_TRACE_SYS").is_some() {
                                eprintln!("  bind(fd={a0}) = {path:?}");
                            }
                        }
                    }
                }
                self.cpu.x[0] = 0;
            }
            SYS_ACCEPT | SYS_ACCEPT4 => {
                // No peer can connect during single-threaded boot; EAGAIN keeps
                // the property service's epoll loop waiting rather than faulting.
                self.cpu.x[0] = EAGAIN as u64;
            }
            SYS_GETSOCKNAME => {
                // getsockname(fd, sockaddr*, len*) — report an AF_UNIX sockaddr
                // with an empty path and write back the 2-byte address length.
                if a2 != 0 {
                    if let Ok(b) = self.mem.read(a2, 2) {
                        let _ = b;
                    }
                    self.mem.write(a2, &1u16.to_le_bytes())?;
                    if a3 != 0 {
                        self.mem.write(a3, &2u32.to_le_bytes())?;
                    }
                }
                self.cpu.x[0] = 0;
            }
            SYS_CONNECT => {
                // connect(fd, sockaddr_un*, len). Only AF_UNIX paths matter;
                // logd is the one that lets the guest's log reach us.
                let path = if a1 != 0 {
                    let family = self
                        .mem
                        .read(a1, 2)
                        .map(|b| u16::from_le_bytes([b[0], b[1]]))
                        .unwrap_or(0);
                    if family == 1 {
                        self.read_cstring(a1 + 2).unwrap_or_default()
                    } else {
                        String::new()
                    }
                } else {
                    String::new()
                };
                self.cpu.x[0] = self.fs.connect(a0, &path) as u64;
            }
            SYS_SOCKETPAIR => {
                // socketpair(domain, type, protocol, sv[2]); type (a1) carries
                // SOCK_CLOEXEC = 0x80000. init's SELinux/property socketpairs
                // use type 0x80005 (SOCK_STREAM|SOCK_NONBLOCK|SOCK_CLOEXEC).
                const SOCK_CLOEXEC: u64 = 0x8_0000;
                let (x, y) = self.fs.socketpair();
                if x < 0 {
                    self.cpu.x[0] = x as u64;
                } else {
                    if a1 & SOCK_CLOEXEC != 0 {
                        self.fs.mark_cloexec(x);
                        self.fs.mark_cloexec(y);
                    }
                    self.mem.write(a3, &(x as i32).to_le_bytes())?;
                    self.mem.write(a3 + 4, &(y as i32).to_le_bytes())?;
                    self.cpu.x[0] = 0;
                }
            }
            SYS_EVENTFD2 => {
                self.cpu.x[0] = self.fs.eventfd2() as u64;
            }
            SYS_SIGNALFD4 => {
                // All signalfds share the VM-wide channel so a child exit can
                // wake PID 1 regardless of which address space is live.
                let ch = std::sync::Arc::clone(&self.sigchld_channel);
                self.cpu.x[0] = self.fs.signalfd4_with(ch) as u64;
            }
            SYS_EPOLL_CREATE1 => {
                // epoll_create1(flags); EPOLL_CLOEXEC = 0x80000.
                const EPOLL_CLOEXEC: u64 = 0x8_0000;
                let fd = self.fs.epoll_create1() as i64;
                if a0 & EPOLL_CLOEXEC != 0 {
                    self.fs.mark_cloexec(fd);
                }
                self.cpu.x[0] = fd as u64;
            }
            SYS_EPOLL_CTL => {
                // epoll_ctl(epfd, op, fd, event) — event is a packed 12-byte
                // struct: u32 events at +0, u64 data at +4. The u64 data field
                // is only 4-byte aligned in the guest, so read_u64(a3+4) would
                // raise BadAlignment; read the whole struct byte-wise instead.
                let (events, data) = if a3 != 0 {
                    let raw = self.mem.read(a3, 12)?;
                    let events = u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]);
                    let mut db = [0u8; 8];
                    db.copy_from_slice(&raw[4..12]);
                    (events, u64::from_le_bytes(db))
                } else {
                    (0, 0)
                };
                self.cpu.x[0] = self.fs.epoll_ctl(a0, a1, a2, events, data) as u64;
            }
            SYS_PPOLL => {
                // ppoll(pfds, nfds, timeout, sigmask): pollfd is {fd:i32,
                // events:i16, revents:i16} (8 bytes). AArch64 has no bare poll;
                // bionic's poll() lowers to ppoll(73). init's SELinux setup polls
                // a socket here; ENOSYS made it abort with "poll() of subcontext
                // socket failed: Function not implemented". Report each fd's
                // readiness from the same table epoll uses. With no timeout
                // modelling we immediately return the currently-ready count.
                let pfds = a0;
                let nfds = a1.min(4096);
                let mut ready = 0i64;
                let poll_diag = std::env::var_os("GRAFT_POLL_DIAG").is_some()
                    && self.steps > 100_000_000
                    && POLL_DIAG_COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 2;
                if poll_diag {
                    eprintln!("[POLL-DIAG] step={} pc={:#x} timeout_ptr={:#x} sigmask={:#x} nfds={}",
                        self.steps, self.cpu.pc, a2, a3, a1);
                }
                for i in 0..nfds {
                    let base = pfds + i * 8;
                    let raw = match self.mem.read(base, 8) {
                        Ok(v) => v,
                        Err(_) => break,
                    };
                    let fd = i32::from_le_bytes(raw[0..4].try_into().unwrap()) as u64;
                    let events = u16::from_le_bytes(raw[4..6].try_into().unwrap()) as u32;
                    const POLLIN: u16 = 0x001;
                    const POLLOUT: u16 = 0x004;
                    const POLLNVAL: u16 = 0x020;
                    let mut revents = 0u16;
                    if !self.fs.fd_exists(fd) {
                        // Linux poll() sets POLLNVAL for a descriptor that is
                        // not open and counts it in the return value. Reporting
                        // 0 here instead makes bionic's poll() loop busy-spin
                        // forever on a stale fd (observed: init re-execs itself,
                        // then ppoll's a dup'd socket fd that exec closed).
                        revents |= POLLNVAL;
                    } else {
                        let (readable, writable) = self.fs.readiness(fd);
                        if readable && events & 1 != 0 {
                            revents |= POLLIN;
                        }
                        if writable && events & 4 != 0 {
                            revents |= POLLOUT;
                        }
                    }
                    let _ = self.mem.write(base + 6, &revents.to_le_bytes());
                    if poll_diag {
                        eprintln!("[POLL-DIAG]   fd[{}]={} kind={} events={:#x} revents={:#x} exists={}",
                            i, fd, self.fs.fd_kind(fd), events, revents, self.fs.fd_exists(fd));
                    }
                    if revents != 0 {
                        ready += 1;
                    }
                }
                if poll_diag {
                    eprintln!("[POLL-DIAG]   => ready={}", ready);
                }
                // An infinite ppoll()/poll() never returns 0: it blocks until
                // some fd becomes readable/writable or a signal arrives. Our
                // old "return 0" behaviour made bionic's poll() retry loop
                // spin forever (init's SELinux subcontext and the property
                // service busy-polled fd 803/808 for hundreds of millions of
                // steps, starving the main thread). Park on wait_fd instead,
                // exactly like read()/recvfrom(); a later write()/sendto()
                // calls wake_readers() and the syscall is retried on resume.
                // A NULL timespec or a negative tv_sec means "infinite"; a
                // zero timeout is a real non-blocking poll and returns 0.
                if ready == 0 && self.has_runnable_other() {
                    let infinite = if a2 == 0 {
                        true
                    } else {
                        let tv_sec = self
                            .mem
                            .read(a2, 8)
                            .ok()
                            .map(|b| i64::from_le_bytes(b[..8].try_into().unwrap()))
                            .unwrap_or(0);
                        tv_sec < 0
                    };
                    if infinite {
                        self.block_current(0, true);
                    } else {
                        self.cpu.x[0] = 0;
                    }
                } else {
                    self.cpu.x[0] = ready as u64;
                }
            }
            SYS_EPOLL_PWAIT => {
                // epoll_pwait(epfd, events, maxevents, timeout, sigmask)
                let max = (a2 as usize).min(1024);
                match self.fs.epoll_ready(a0, max) {
                    Ok(ready) => {
                        let mut buf = Vec::with_capacity(ready.len() * 12);
                        for (events, data) in &ready {
                            buf.extend_from_slice(&events.to_le_bytes());
                            buf.extend_from_slice(&data.to_le_bytes());
                        }
                        if !buf.is_empty() {
                            self.mem.write(a1, &buf)?;
                        }
                        // epoll_pwait timeout is a3 in milliseconds; -1 means
                        // wait forever. Report zero ready events faithfully:
                        // park on wait_fd (woken by any write) rather than
                        // returning 0 immediately, which spun bionic's looper.
                        let timeout_ms = a3 as i32;
                        if ready.is_empty() && timeout_ms < 0 && self.has_runnable_other() {
                            self.block_current(0, true);
                        } else {
                            self.cpu.x[0] = ready.len() as u64;
                        }
                    }
                    Err(e) => self.cpu.x[0] = e as u64,
                }
            }
            SYS_PREAD64 => {
                match self.fs.pread(a0, a2 as usize, Some(a3)) {
                    Ok(data) => {
                        if !data.is_empty() {
                            self.mem.write(a1, &data)?;
                        }
                        self.cpu.x[0] = data.len() as u64;
                    }
                    Err(e) => self.cpu.x[0] = e as u64,
                }
            }
            SYS_PWRITE64 => {
                let data = self.mem.read(a1, a2 as usize)?;
                self.cpu.x[0] = self.fs.pwrite(a0, &data, a3) as u64;
            }
            SYS_FSTAT => {
                match self.fs.fstat(a0) {
                    Ok(st) => {
                        self.mem.write(a1, &st.encode())?;
                        self.cpu.x[0] = 0;
                    }
                    Err(e) => self.cpu.x[0] = e as u64,
                }
            }
            SYS_NEWFSTATAT => {
                // newfstatat(dirfd, path, statbuf, flags)
                let path = self.read_cstring(a1)?;
                match self.fs.stat_path(&path) {
                    Ok(st) => {
                        self.mem.write(a2, &st.encode())?;
                        self.cpu.x[0] = 0;
                    }
                    Err(e) => self.cpu.x[0] = e as u64,
                }
            }
            SYS_STATFS => {
                // statfs(path, buf): report a fixed 4 KiB-block tmpfs so the
                // guest's "is there space" checks succeed.
                let mut buf = [0u8; 120];
                buf[0..8].copy_from_slice(&0x0102_1994u64.to_le_bytes()); // f_type
                buf[8..16].copy_from_slice(&4096u64.to_le_bytes()); // f_bsize
                buf[16..24].copy_from_slice(&(1u64 << 20).to_le_bytes()); // f_blocks
                buf[24..32].copy_from_slice(&(1u64 << 19).to_le_bytes()); // f_bfree
                buf[32..40].copy_from_slice(&(1u64 << 19).to_le_bytes()); // f_bavail
                buf[40..48].copy_from_slice(&(1u64 << 20).to_le_bytes()); // f_files
                buf[48..56].copy_from_slice(&(1u64 << 19).to_le_bytes()); // f_ffree
                buf[56..64].copy_from_slice(&255u64.to_le_bytes()); // f_namelen
                self.mem.write(a1, &buf)?;
                self.cpu.x[0] = 0;
            }
            SYS_GETDENTS64 => {
                match self.fs.getdents64(a0, a2 as usize) {
                    Ok(buf) => {
                        if !buf.is_empty() {
                            self.mem.write(a1, &buf)?;
                        }
                        self.cpu.x[0] = buf.len() as u64;
                    }
                    Err(e) => self.cpu.x[0] = e as u64,
                }
            }
            SYS_SENDTO => {
                // sendto(fd, buf, len, flags, addr, addrlen) — address ignored.
                let data = self.mem.read(a1, a2 as usize)?;
                let n = self.fs.write(a0, &data, &mut self.output);
                if n > 0 {
                    self.wake_readers();
                }
                self.cpu.x[0] = n as u64;
            }
            SYS_RECVFROM => {
                // recvfrom(fd, buf, len, flags, addr, addrlen)
                match self.fs.read(a0, a2 as usize) {
                    Ok(data) => {
                        if !data.is_empty() {
                            self.mem.write(a1, &data)?;
                        }
                        self.cpu.x[0] = data.len() as u64;
                    }
                    Err(EAGAIN) if self.has_runnable_other() => {
                        self.block_current(0, true);
                    }
                    Err(e) => self.cpu.x[0] = e as u64,
                }
            }
            SYS_FUTEX => {
                // futex(uaddr, op, val, ...). With real guest threads the wait
                // side parks the thread and the wake side resumes it; a lone
                // thread has nobody to wake it, so its wait returns immediately
                // instead of deadlocking.
                const FUTEX_WAIT: u64 = 0;
                const FUTEX_WAKE: u64 = 1;
                const FUTEX_WAIT_BITSET: u64 = 9;
                const FUTEX_WAKE_BITSET: u64 = 10;
                let op = a1 & 0x7f;
                let ret = match op {
                    FUTEX_WAIT | FUTEX_WAIT_BITSET => {
                        let current = self.mem.read_u32(a0)?;
                        if current as u64 != a2 {
                            EAGAIN
                        } else if self.has_runnable_other() {
                            self.block_current(a0, false);
                            0
                        } else {
                            0
                        }
                    }
                    FUTEX_WAKE | FUTEX_WAKE_BITSET => self.wake_futex(a0) as i64,
                    _ => ENOSYS,
                };
                self.cpu.x[0] = ret as u64;
            }
            SYS_CLONE => {
                // clone(flags, stack, parent_tid, tls, child_tid).
                //
                // CLONE_VM clones are threads: they share the live address
                // space and only get a new Cpu. Fork-style clones (no CLONE_VM)
                // are separate processes: they get a copy-on-write snapshot of
                // the address space and fd table. This distinction is what lets
                // init's forked service processes survive PID 1's re-exec and
                // keep writing their socketpair peers (previously execve's
                // threads.clear() killed them, causing an endless ppoll).
                const CLONE_VM: u64 = 0x0000_0100;
                const CLONE_SETTLS: u64 = 0x0008_0000;
                const CLONE_PARENT_SETTID: u64 = 0x0010_0000;
                const CLONE_CHILD_SETTID: u64 = 0x0100_0000;
                const CLONE_CHILD_CLEARTID: u64 = 0x0020_0000;
                if self.threads.len() + 1 >= MAX_THREADS {
                    self.cpu.x[0] = EAGAIN as u64;
                } else {
                    let is_fork = a0 & CLONE_VM == 0;
                    let mut child = self.cpu.clone();
                    // `self.cpu.pc` already points past the `svc` (exec_one
                    // advances before dispatch), so the child resumes exactly
                    // where the parent does — re-executing `clone` would make
                    // it clone itself forever.
                    child.pc = self.cpu.pc;
                    if a1 != 0 {
                        child.sp = a1;
                    }
                    // The child sees clone() return 0; the parent sees the tid.
                    child.x[0] = 0;
                    if a0 & CLONE_SETTLS != 0 {
                        // bionic uses x28 as the TLS pointer on AArch64 and
                        // keeps TPIDR_EL0 in sync with it. The kernel sets
                        // both from `tls`; mirror that here so `__errno()`
                        // (MRS tpidr_el0) and bionic's `[x28]` TLS accesses
                        // agree on the child's thread pointer.
                        child.tls = a3;
                        child.x[28] = a3;
                    }
                    let tid = self.next_tid;
                    self.next_tid += 1;
                    // CLONE_CHILD_SETTID: write the child's tid into the
                    // guest-supplied child_tid word (a4). property service's
                    // fork uses this and reads it back after clone returns.
                    if a0 & CLONE_CHILD_SETTID != 0 && a4 != 0 {
                        let _ = self.mem.write(a4, &(tid as u32).to_le_bytes());
                    }
                    if a0 & CLONE_PARENT_SETTID != 0 && a2 != 0 {
                        let _ = self.mem.write(a2, &(tid as u32).to_le_bytes());
                    }
                    let clear_tid = if a0 & CLONE_CHILD_CLEARTID != 0 { a4 } else { 0 };

                    // Fork-style children get their own PID and a COW snapshot
                    // of the current address space; thread-style clones share
                    // the parent's live space (pid = current_pid).
                    let child_pid = if is_fork {
                        let snapshot = AddressSpace {
                            mem: self.mem.clone(),
                            output: Vec::new(),
                            fs: self.fs.clone(),
                            brk: self.brk,
                            heap_base: self.heap_base,
                            heap_limit: self.heap_limit,
                            mmap_cursor: self.mmap_cursor,
                            exe_path: self.exe_path.clone(),
                            binder: self.binder.clone(),
                        };
                        // Use the tid as the new process PID (Linux fork makes
                        // the child's pid == its first tid).
                        self.address_spaces.insert(tid, snapshot);
                        tid
                    } else {
                        self.current_pid
                    };

                    self.threads.push(Thread {
                        cpu: child,
                        tid,
                        state: ThreadState::Runnable,
                        wait_addr: 0,
                        wait_fd: false,
                        clear_tid,
                        pid: child_pid,
                    });
                    // Parent gets the tid as clone()'s return value.
                    self.cpu.x[0] = tid;
                    // Let the new thread run soon.
                    self.quantum = 1;
                }
            }
            SYS_EXECVE => {
                if std::env::var_os("GRAFT_EXEC_DIAG").is_some() {
                    let dp = self.read_cstring(a0).unwrap_or_default();
                    eprintln!("[EXEC-DIAG] pid={} tid={} path={:?} step={}",
                        self.current_pid, self.current_tid, dp, self.steps);
                }
                // execve(path, argv, envp): replace the process image. On
                // success sys_execve swaps in a fresh CPU (new pc/sp/tls), so
                // execution continues at the new entry point; the x0 write
                // below is harmless because the guest's _start does not read
                // execve's return value.
                let ret = self.sys_execve(a0, a1, a2);
                if std::env::var_os("GRAFT_TRACE_SYS").is_some() {
                    eprintln!(
                        "EXECVE [t{}] ret={} path={:?} nfds_live={} steps={}",
                        self.current_tid, ret, self.exe_path, self.fs.live_count(), self.steps
                    );
                }
                self.cpu.x[0] = ret as u64;
            }
            SYS_EXIT => {
                // Thread exit: promote another runnable thread, or end the
                // process when this was the last one.
                if self.has_runnable_other() {
                    self.terminate_current(a0 as i32);
                } else {
                    self.exited = Some(a0 as i32);
                }
            }
            SYS_EXIT_GROUP => {
                self.exited = Some(a0 as i32);
            }
            SYS_GETPID => {
                self.cpu.x[0] = 1;
            }
            SYS_CAPGET | SYS_CAPSET => {
                // init calls capget() from its reboot/privilege checks. Report
                // a full capability set (root, as a real Android init runs),
                // so capability-gated paths do not take a fatal branch.
                // capget(header, data): header = {u32 version, i32 pid};
                // V3 data = 2 x {u32 effective, permitted, inheritable}.
                if nr == SYS_CAPGET && a1 != 0 {
                    for i in 0..2 {
                        let base = a1 + i * 12;
                        for field in 0..3 {
                            let _ = self.mem.write(base + field * 4, &u32::MAX.to_le_bytes());
                        }
                    }
                }
                self.cpu.x[0] = 0;
            }
            SYS_GETTID => {
                self.cpu.x[0] = self.current_tid;
            }
            SYS_MMAP => {
                self.cpu.x[0] = self.sys_mmap(a0, a1, a2, a3, a4, a5) as u64;
            }
            SYS_MUNMAP => {
                self.cpu.x[0] = self.sys_munmap(a0, a1) as u64;
            }
            SYS_MPROTECT => {
                self.cpu.x[0] = self.sys_mprotect(a0, a1, a2) as u64;
            }
            SYS_BRK => {
                self.cpu.x[0] = self.sys_brk(a0);
            }
            SYS_RT_SIGACTION | SYS_RT_SIGPROCMASK | SYS_SET_TID_ADDRESS => {
                // Accepted as no-ops: single-threaded guest, no signals to deliver.
                self.cpu.x[0] = 0;
            }
            SYS_UNAME => {
                let uts = self.sys_uname();
                self.mem.write(a0, &uts)?;
                self.cpu.x[0] = 0;
            }
            SYS_GETRANDOM => {
                let n = (a1 as usize).min(4096);
                let bytes = self.fill_random(n);
                self.mem.write(a0, &bytes)?;
                self.cpu.x[0] = n as u64;
            }
            SYS_PRCTL => {
                // bionic/libc's __capability_probe enumerates capabilities by
                // calling prctl(PR_CAPBSET_READ=23, cap) from CAP_LAST_CAP+1 and
                // stopping when the kernel reports an invalid capability as
                // -1/EPERM (`tbz w0,#31,loop`). Returning 0 unconditionally
                // makes that loop spin forever (observed: 14.5M iterations
                // stuck at pc=0xb8c80). Linux CAP_LAST_CAP is 40 on modern
                // kernels; anything above that is invalid. Valid caps are
                // reported as present (1) so init sees a normal capability set.
                const PR_CAPBSET_READ: u64 = 23;
                const CAP_LAST_CAP: u64 = 40;
                if a0 == PR_CAPBSET_READ && a1 > CAP_LAST_CAP {
                    self.cpu.x[0] = u64::MAX; // -1 EPERM: end of enumeration
                } else if a0 == PR_CAPBSET_READ {
                    self.cpu.x[0] = 1; // capability present
                } else {
                    // Thread/VMA naming and other prctls are not modelled.
                    self.cpu.x[0] = 0;
                }
            }
            SYS_SET_ROBUST_LIST => {
                // Robust-list registration is a no-op (single-threaded guest).
                self.cpu.x[0] = 0;
            }
            SYS_MADVISE => {
                // MADV_DONTNEED (4): scudo calls this to hand freed pages back to
                // the OS. Previously a no-op, so the guest believed pages were
                // still dirty and repeatedly re-scanned regions in
                // `releaseToOSMaybe`. Dropping the materialised pages (keeping
                // the mapping) matches Linux: next read sees zero, next write
                // re-materialises. Other advice values stay no-ops.
                const MADV_DONTNEED: u64 = 4;
                if a2 == MADV_DONTNEED && a1 != 0 {
                    let _ = self.mem.discard_pages(a0, a1);
                }
                self.cpu.x[0] = 0;
            }
            SYS_IOCTL => {
                // a0=fd, a1=request, a2=argp. /dev/binder drives the real
                // BINDER_* protocol; every other ioctl stays a no-op.
                self.cpu.x[0] = self.sys_ioctl(a0, a1, a2) as u64;
            }
            SYS_SCHED_GETAFFINITY => {
                // Report a single CPU; the guest is single-threaded today.
                if a2 != 0 {
                    self.mem.write(a2, &1u64.to_le_bytes())?;
                }
                self.cpu.x[0] = 8;
            }
            SYS_CLOCK_GETTIME => {
                // CLOCK_REALTIME starts at the epoch; all monotonic clocks must
                // start near zero (or, like Linux, at boot time). Reporting a
                // wall clock as monotonic makes consumers believe decades have
                // passed since a checkpoint. In particular android::base::
                // boot_clock::now() (used by init's wait_for_file / coldboot
                // timeout loop) calls clock_gettime(CLOCK_BOOTTIME=7): if that
                // returns 1.7e9 instead of a boot-relative value, the
                // accumulated `now - deadline` arithmetic can pin the wait
                // loop forever. Cover the full monotonic family:
                // 1=MONOTONIC, 4=MONOTONIC_RAW, 6=MONOTONIC_COARSE,
                // 7=BOOTTIME, 9=BOOTTIME_ALARM.
                let monotonic = matches!(a0, 1 | 4 | 6 | 7 | 9);
                let mut ts = [0u8; 16];
                let sec = if monotonic {
                    BOOT_EPOCH_SECS + self.steps / 1000
                } else {
                    1_700_000_000u64 + self.steps / 1000
                };
                let nsec = (self.steps % 1000) * 1_000_000;
                ts[..8].copy_from_slice(&sec.to_le_bytes());
                ts[8..].copy_from_slice(&nsec.to_le_bytes());
                self.mem.write(a1, &ts)?;
                self.cpu.x[0] = 0;
            }
            SYS_GETTIMEOFDAY => {
                let mut tv = [0u8; 16];
                let sec = 1_700_000_000u64 + self.steps / 1000;
                let usec = (self.steps % 1000) * 1000;
                tv[..8].copy_from_slice(&sec.to_le_bytes());
                tv[8..].copy_from_slice(&usec.to_le_bytes());
                self.mem.write(a0, &tv)?;
                self.cpu.x[0] = 0;
            }
            SYS_FACCESSAT => {
                let path = self.read_cstring(a1)?;
                self.cpu.x[0] = if self.fs.contains(&path) {
                    0
                } else {
                    ENOENT as u64
                };
            }
            SYS_READLINKAT => {
                let path = self.read_cstring(a1)?;
                let target = if path == "/proc/self/exe" {
                    Some(self.exe_path.clone())
                } else {
                    self.fs.readlink(&path)
                };
                match target {
                    Some(target) => {
                        let n = (a3 as usize).min(target.len());
                        self.mem.write(a2, &target.as_bytes()[..n])?;
                        self.cpu.x[0] = n as u64;
                    }
                    None => self.cpu.x[0] = ENOENT as u64,
                }
            }
            SYS_MKDIRAT => {
                // mkdirat(dirfd, path, mode): create an empty synthetic dir.
                // init creates /dev subdirs early; EEXIST is fine when present.
                let path = self.read_cstring(a1)?;
                self.cpu.x[0] = if self.fs.contains(&path) {
                    crate::abi::syscalls::EEXIST as u64
                } else {
                    self.fs.add_dir(path, Vec::new());
                    0
                };
            }
            SYS_FCHMOD | SYS_FCHMODAT | SYS_SETPRIORITY | 55 /* fchown */ | SYS_FCHOWNAT
            | 240 /* rt_tgsigqueueinfo */ => {
                // No-op: permissions/ownership/priority/signal-queueing are
                // not modelled. socket_local_server calls fchownat(54) to
                // lchown and fchmodat(53) to chmod a bound AF_UNIX socket;
                // ENOSYS there produces "Failed to lchown/fchmod socket '...'
                // Function not implemented". 240 is bionic abort()'s
                // rt_tgsigqueueinfo(SIGABRT).
                self.cpu.x[0] = 0;
            }
            SYS_GETRLIMIT => {
                // getrlimit(resource, rlim*) — fill {cur, max} for both words.
                // bionic uses RLIMIT_STACK/NOFILE during init; an effectively
                // unlimited value keeps it from clamping anything.
                if a1 != 0 {
                    let infinity = u64::MAX;
                    let _ = self.mem.write(a1, &infinity.to_le_bytes());
                    let _ = self.mem.write(a1 + 8, &infinity.to_le_bytes());
                }
                self.cpu.x[0] = 0;
            }
            SYS_SETRLIMIT => {
                // setrlimit(resource, rlim*). init sets nice/nofile/memlock in
                // early-init; ENOSYS logs "setrlimit failed: Function not
                // implemented". There are no enforced limits here, so accept
                // and succeed without storing anything.
                self.cpu.x[0] = 0;
            }
            SYS_SYMLINKAT => {
                // symlinkat(oldpath, dirfd, newpath) — bionic's symlink() wraps
                // this. init creates /dev/net/tun in early-init; the link target
                // is a kernel tun device that is never opened in this VM, so a
                // successful no-op is enough to let the rc command complete.
                self.cpu.x[0] = 0;
            }
            SYS_GETUID | SYS_GETEUID | SYS_GETGID | SYS_GETEGID => {
                // init runs as root in a real Android boot.
                self.cpu.x[0] = 0;
            }
            SYS_SETUID | SYS_SETGID | SYS_SETREUID | SYS_SETREGID
            | SYS_SETRESUID | SYS_SETRESGID | SYS_SETGROUPS => {
                // Credential changes for service drop-privilege. There is a
                // single identity (root) in this model, so every set* call is
                // a successful no-op. init's Service::Start() calls
                // setgroups()->setgid()->setuid(); ENOSYS on any of them
                // aborts boot. getgroups(size=0) reports the group count
                // without touching the buffer, as Linux does.
                self.cpu.x[0] = 0;
            }
            SYS_GETGROUPS => {
                // getgroups(size, list): with size==0, return the number of
                // supplementary groups (we model none). Otherwise write zero
                // entries and return 0.
                self.cpu.x[0] = 0;
            }
            SYS_REBOOT => {
                // init's sys.powerctl handler. A real reboot never returns;
                // here we only record it (emit_android_log-style diagnostic)
                // and let the guest continue down its shutdown path.
                if std::env::var_os("GRAFT_TRACE_SYS").is_some() {
                    eprintln!("  reboot(magic={a0:#x}, cmd={a2:#x}) — not performed");
                }
                self.cpu.x[0] = 0;
            }
            SYS_PROCESS_VM_READV => {
                // process_vm_readv(pid, lvec, liovcnt, rvec, riovcnt, flags):
                // libunwindstack uses pid=self to read its own mappings. Copy
                // each local iov from the matching remote iov in guest memory.
                let mut copied = 0u64;
                for i in 0..a2.min(16) {
                    let lbase = self.mem.read_u64(a1 + i * 16)?;
                    let llen = self.mem.read_u64(a1 + i * 16 + 8)?;
                    let rbase = self.mem.read_u64(a3 + i * 16)?;
                    let rlen = self.mem.read_u64(a3 + i * 16 + 8)?;
                    let n = llen.min(rlen).min(1 << 20);
                    if let Ok(bytes) = self.mem.read(rbase, n as usize) {
                        if self.mem.write(lbase, &bytes).is_ok() {
                            copied += n;
                        }
                    }
                }
                self.cpu.x[0] = copied;
            }
            // ---- Signal / process-management syscalls -----------------------
            // These are the remaining asm-generic numbers that init/zygote and
            // bionic call during second-stage bring-up. They were returning
            // ENOSYS, which makes retry loops spin and makes some paths abort.
            // Each implementation is the smallest *correct* guest semantics:
            // no signals are ever delivered in this single-address-space model,
            // so "success with no effect" is the right answer for the signal
            // setters, and ECHILD is the right answer for wait4 (children are
            // promoted in place, never left as reapable zombies).
            SYS_KILL | SYS_TKILL | SYS_TGKILL => {
                // No signal delivery: a signal sent to self is dropped and the
                // caller observes success. abort()'s tgkill(SIGABRT) lands here.
                self.cpu.x[0] = 0;
            }
            SYS_RT_SIGRETURN => {
                // No signal frame was ever pushed, so a sigreturn is a no-op.
                // It must NOT be ENOSYS: bionic's signal trampoline treats that
                // as a fatal "bad sigreturn" and aborts.
                self.cpu.x[0] = 0;
            }
            SYS_SIGALTSTACK => {
                // Report success; we do not install an alternate signal stack.
                self.cpu.x[0] = 0;
            }
            SYS_NANOSLEEP | SYS_GETITIMER | SYS_SETITIMER => {
                // Do not actually sleep — a guest sleep would stall the single
                // scheduler. Returning 0 (or a zeroed itimer) is the expected
                // "time already elapsed" answer.
                if a2 != 0 && (a0 == SYS_GETITIMER) {
                    let _ = self.mem.write(a2, &[0u8; 16]);
                }
                self.cpu.x[0] = 0;
            }
            SYS_CLOCK_NANOSLEEP => {
                // Same as nanosleep: no real blocking.
                self.cpu.x[0] = 0;
            }
            SYS_SCHED_YIELD => {
                // Yield the quantum so a peer thread can run.
                self.quantum = 0;
                self.cpu.x[0] = 0;
            }
            SYS_GETPRIORITY => {
                // All guest threads share one priority class.
                self.cpu.x[0] = 0;
            }
            SYS_GETRUSAGE => {
                // Fill a zeroed rusage (ru_utime/ru_stime and counters).
                if a1 != 0 {
                    let _ = self.mem.write(a1, &[0u8; 144]);
                }
                self.cpu.x[0] = 0;
            }
            SYS_TIMES => {
                // tms struct: user/sys/child user/child sys clock ticks.
                if a0 != 0 {
                    let _ = self.mem.write(a0, &[0u8; 32]);
                }
                self.cpu.x[0] = 0;
            }
            SYS_SYSINFO => {
                // Zeroed sysinfo; init only probes it for feature detection.
                if a0 != 0 {
                    let _ = self.mem.write(a0, &[0u8; 112]);
                }
                self.cpu.x[0] = 0;
            }
            SYS_UMASK => {
                // Return the previous mask (0); no real permission changes.
                self.cpu.x[0] = 0;
            }
            SYS_PRLIMIT64 => {
                // getrlimit form (a2 != 0): report an effectively unlimited
                // soft/hard pair. setrlimit form: accept it.
                if a2 != 0 {
                    let inf = u64::MAX;
                    let _ = self.mem.write(a2, &inf.to_le_bytes());
                    let _ = self.mem.write(a2 + 8, &inf.to_le_bytes());
                }
                self.cpu.x[0] = 0;
            }
            SYS_GETCWD => {
                // init calls getcwd() for diagnostics; report "/".
                let cwd = b"/\0";
                if a1 != 0 {
                    let n = (a1 as usize).min(cwd.len());
                    let _ = self.mem.write(a0, &cwd[..n]);
                }
                self.cpu.x[0] = a0;
            }
            SYS_CHDIR | SYS_FCHDIR => {
                // The synthetic VFS is a single unified tree; cwd is implicit.
                self.cpu.x[0] = 0;
            }
            SYS_STATX => {
                // statx(dirfd, path, flags, mask, statxbuf): report ENOENT for
                // paths not in the synthetic tree, else a zeroed statx.
                let path = self.read_cstring(a1)?;
                if self.fs.contains(&path) {
                    if a4 != 0 {
                        let _ = self.mem.write(a4, &[0u8; 256]);
                    }
                    self.cpu.x[0] = 0;
                } else {
                    self.cpu.x[0] = ENOENT as u64;
                }
            }
            SYS_WAIT4 => {
                if std::env::var_os("GRAFT_WAIT_DIAG").is_some() {
                    eprintln!("[WAIT-DIAG] wait4(pid={}, opt={:#x}) zombies={:?} step={}",
                        a0 as i64, a2, self.zombies.keys().collect::<Vec<_>>(), self.steps);
                }
                // wait4(pid, status, options, rusage). Reap a matching dead
                // fork child from the zombie table. Android init reaps every
                // service (including one-shot exec services like apexd-bootstrap)
                // via waitpid(-1, &status, WNOHANG); without a real status the
                // service is never observed to exit and the action queue stalls.
                // NOTE: status goes to a1 (the `status` arg); a3 is `rusage`.
                let wanted = a0 as i64; // >0 = specific pid, -1 = any child
                let wnohang = a2 & 1 != 0;
                let hit = self
                    .zombies
                    .iter()
                    .find(|(pid, _)| wanted <= 0 || **pid as i64 == wanted)
                    .map(|(pid, code)| (*pid, *code));
                match hit {
                    Some((pid, code)) => {
                        if a1 != 0 {
                            // WIFEXITED(status): exit code in bits 8..15.
                            let status = ((code as u32 & 0xff) << 8).to_le_bytes();
                            let _ = self.mem.write(a1, &status);
                        }
                        if a3 != 0 {
                            let _ = self.mem.write(a3, &[0u8; 144]);
                        }
                        self.zombies.remove(&pid);
                        self.cpu.x[0] = pid;
                    }
                    None => {
                        if a1 != 0 {
                            let _ = self.mem.write(a1, &0u32.to_le_bytes());
                        }
                        // WNOHANG with no reapable child returns 0 (not ECHILD);
                        // a blocking wait with no children returns ECHILD.
                        self.cpu.x[0] = if wnohang { 0 } else { ECHILD as u64 };
                    }
                }
            }
            SYS_WAITID => {
                if std::env::var_os("GRAFT_WAIT_DIAG").is_some() {
                    eprintln!("[WAIT-DIAG] waitid(type={}, id={}, flags={:#x}) zombies={:?} step={}",
                        a0, a1, a3, self.zombies.keys().collect::<Vec<_>>(), self.steps);
                }
                // waitid(idtype, id, siginfo*, flags). init calls this with
                // WEXITED|WNOHANG|WNOWAIT to poll for a reapable service child.
                // Return SUCCESS with a real si_pid when a zombie is available
                // so init enters Service::Reap() -> UnSetExec(), clearing the
                // exec-service gate that otherwise blocks the action queue.
                // siginfo_t (AArch64): si_signo(0), si_errno(4), si_code(8),
                // pad(12), si_pid(16), si_uid(20), si_status(24).
                const WNOHANG: u64 = 1;
                const WNOWAIT: u64 = 0x0100_0000;
                const CLD_EXITED: u32 = 1;
                let infop = a2;
                let flags = a3;
                let idtype = a0; // 0=P_ALL, 1=P_PID, 2=P_PGID
                let id = a1;
                let hit = self
                    .zombies
                    .iter()
                    .find(|(pid, _)| {
                        idtype == 0 || (idtype == 1 && **pid == id)
                    })
                    .map(|(pid, code)| (*pid, *code));
                match hit {
                    Some((pid, code)) => {
                        if infop != 0 {
                            let mut si = [0u8; 32];
                            si[0..4].copy_from_slice(&17u32.to_le_bytes()); // SIGCHLD
                            si[8..12].copy_from_slice(&CLD_EXITED.to_le_bytes());
                            si[16..20].copy_from_slice(&(pid as u32).to_le_bytes());
                            si[24..28].copy_from_slice(&(code as u32).to_le_bytes());
                            let _ = self.mem.write(infop, &si);
                        }
                        // WNOWAIT = peek only: leave the zombie for wait4 to reap.
                        if flags & WNOWAIT == 0 {
                            self.zombies.remove(&pid);
                        }
                        self.cpu.x[0] = 0;
                    }
                    None => {
                        if infop != 0 {
                            // si_pid==0 => "nothing ready yet" (init's no-child path).
                            let _ = self.mem.write(infop, &[0u8; 32]);
                        }
                        self.cpu.x[0] = if flags & WNOHANG != 0 { 0 } else { ECHILD as u64 };
                    }
                }
            }
            SYS_SETPGID | SYS_GETPGID | SYS_SETSID | SYS_GETSID => {
                // Process-group / session management. The guest is a single
                // scheduled process from the kernel's point of view: there is
                // one process group and one session, both identified by pid 1.
                //
                // init's Service::Start() calls setpgid(0, 0) for every service
                // (ueventd, apexd, ...) before exec; with ENOSYS it aborts the
                // entire boot as "cannot set attribute for ueventd: setpgid
                // failed: Function not implemented". Treating each thread as
                // its own group leader (pgid == its pid) is consistent with
                // bionic's expectation that setpgid(0,0) makes the caller a
                // group leader, and keeps kill(-pgid) meaningful.
                self.cpu.x[0] = match nr {
                    SYS_GETPGID | SYS_GETSID => self.current_tid as u64,
                    _ => 0, // setpgid/setsid succeeded
                };
            }
            _ => {
                // Unknown syscalls surface ENOSYS rather than aborting, so a
                // guest can probe optional features and fall back gracefully.
                self.cpu.x[0] = ENOSYS as u64;
            }
        }
        if std::env::var_os("GRAFT_TRACE_SYS").is_some() {
            eprintln!("  -> ret {:#x}", self.cpu.x[0] as i64);
        }
        Ok(())
    }

    /// `writev(fd, iov, iovcnt)` — gather up to `IOV_MAX` guest buffers.
    fn sys_writev(&mut self, fd: u64, iov: u64, count: u64) -> Result<i64, InterpError> {
        const IOV_MAX: u64 = 1024;
        if count > IOV_MAX {
            return Ok(EINVAL);
        }
        // logd receives one entry per writev; the header lives in the first
        // iovec and the text in the rest, so gather before decoding.
        let gather = self.fs.is_log_socket(fd);
        let mut joined: Vec<u8> = Vec::new();
        let mut total: i64 = 0;
        if std::env::var_os("GRAFT_TRACE_SYS").is_some() {
            if let Ok(dump) = self.mem.read(iov, (count.min(4) * 16) as usize) {
                eprintln!("iov raw: {:02x?}", dump);
            }
        }
        for i in 0..count {
            let entry = iov
                .checked_add(i * 16)
                .ok_or(InterpError::Unsupported("iovec overflow"))?;
            let len_addr = entry
                .checked_add(8)
                .ok_or(InterpError::Unsupported("iovec overflow"))?;
            let base = self.mem.read_u64(entry)?;
            let len = self.mem.read_u64(len_addr)?;
            let len = usize::try_from(len)
                .map_err(|_| InterpError::Unsupported("iovec too large"))?;
            let data = match self.mem.read(base, len) {
                Ok(d) => d,
                Err(e) => {
                    if std::env::var_os("GRAFT_TRACE_SYS").is_some() {
                        eprintln!("writev iov[{i}] base={base:#x} len={len} -> {e:?}");
                        if let Ok(peek) = self.mem.read(base, 64) {
                            eprintln!("  bytes: {:?}", String::from_utf8_lossy(&peek));
                        }
                    }
                    return Err(e.into());
                }
            };
            if gather {
                joined.extend_from_slice(&data);
                total += data.len() as i64;
                continue;
            }
            let written = self.fs.write(fd, &data, &mut self.output);
            if written < 0 {
                return Ok(written);
            }
            total += written;
        }
        if gather && !joined.is_empty() {
            self.fs.write(fd, &joined, &mut self.output);
        }
        self.maybe_abort_diag();
        Ok(total)
    }

    /// One-shot abort-site diagnostic: dump the live register file when a
    /// fatal guest message first appears in the output. bionic's __read_chk
    /// fires FORTIFY from user mode before any read syscall, so the offending
    /// count never appears in syscall tracing; the frame chain locates the
    /// guest caller. Enabled only by GRAFT_ABORT_DIAG.
    fn maybe_abort_diag(&mut self) {
        if std::env::var_os("GRAFT_ABORT_DIAG").is_none()
            || ABORT_DIAG_DONE.load(std::sync::atomic::Ordering::Relaxed)
        {
            return;
        }
        let hit = self.output.windows(7).any(|w| w == b"FORTIFY")
            || self
                .output
                .windows(b"Could not get process context".len())
                .any(|w| w == b"Could not get process context");
        if !hit {
            return;
        }
        ABORT_DIAG_DONE.store(true, std::sync::atomic::Ordering::Relaxed);
        let c = &self.cpu;
        eprintln!("=== GRAFT_ABORT_DIAG step={} pc={:#x} tls={:#x} ===",
            self.steps, c.pc, c.tls);
        for r in 0..31 {
            eprintln!("  x{r:<2}={:#018x}", c.x[r]);
        }
        eprintln!("  sp={:#x} lr(x30)={:#x} n={} z={} c={} v={}",
            c.sp, c.x[30], c.n as u8, c.z as u8, c.c as u8, c.v as u8);
        // Walk the AArch64 frame-pointer chain: x29 -> [x29] = prev fp,
        // [x29+8] = return address.
        let mut fp = c.x[29];
        for depth in 0..12 {
            let prev = self.mem.read_u64(fp).unwrap_or(0);
            let ret = self.mem.read_u64(fp.wrapping_add(8)).unwrap_or(0);
            if prev == 0 || ret == 0 || prev <= fp {
                break;
            }
            eprintln!("  frame[{depth}]: fp={fp:#x} ret={ret:#x}");
            fp = prev;
        }
    }

    /// `readv(fd, iov, iovcnt)` — scatter the guest fd into `iov` buffers.
    fn sys_readv(&mut self, fd: u64, iov: u64, count: u64) -> Result<i64, InterpError> {
        const IOV_MAX: u64 = 1024;
        if count > IOV_MAX {
            return Ok(EINVAL);
        }
        let mut total: i64 = 0;
        if std::env::var_os("GRAFT_TRACE_SYS").is_some() {
            if let Ok(dump) = self.mem.read(iov, (count.min(4) * 16) as usize) {
                eprintln!("iov raw: {:02x?}", dump);
            }
        }
        for i in 0..count {
            let entry = iov
                .checked_add(i * 16)
                .ok_or(InterpError::Unsupported("iovec overflow"))?;
            let len_addr = entry
                .checked_add(8)
                .ok_or(InterpError::Unsupported("iovec overflow"))?;
            let base = self.mem.read_u64(entry)?;
            let len = self.mem.read_u64(len_addr)?;
            let len = usize::try_from(len)
                .map_err(|_| InterpError::Unsupported("iovec too large"))?;
            if len == 0 {
                continue;
            }
            let data = match self.fs.read(fd, len) {
                Ok(data) => data,
                Err(e) => return Ok(e),
            };
            if data.is_empty() {
                break;
            }
            self.mem.write(base, &data)?;
            total += data.len() as i64;
        }
        Ok(total)
    }

    /// Read a NULL-terminated `char**` array from guest memory.
    ///
    /// Used by `execve` to capture argv/envp before the address space is
    /// replaced. Each element is a pointer to a NUL-terminated string; the
    /// array itself ends at a NULL pointer.
    fn read_string_array(&self, arr: u64, max: usize) -> Result<Vec<String>, InterpError> {
        let mut out = Vec::new();
        if arr == 0 {
            return Ok(out);
        }
        for i in 0..max {
            let p = self.mem.read_u64(arr + (i as u64) * 8)?;
            if p == 0 {
                break;
            }
            out.push(self.read_cstring(p)?);
        }
        Ok(out)
    }

    /// Linux AArch64 `execve(path, argv, envp)`.
    ///
    /// Replaces the current process image: read the target ELF out of the
    /// guest filesystem, link it against the same libraries the boot image
    /// provides, rebuild the initial stack with the *guest's* argv, then swap
    /// the new address space + CPU state into this Vm. The filesystem/fd table
    /// is deliberately kept — property areas and sockets live there and a
    /// freshly exec'd service re-opens its own files. On success `execve` never
    /// returns, so the returned value is only meaningful on failure (errno).
    /// ioctl(fd, request, argp). Only `/dev/binder` has real semantics; all
    /// other descriptors return 0 (stdio/tty advice ioctls are no-ops) and
    /// unknown requests on binder return ENOTTY.
    fn sys_ioctl(&mut self, fd: u64, request: u64, argp: u64) -> i64 {
        use crate::abi::binder::proto;
        const ENOTTY: i64 = -25;
        const EFAULT: i64 = -14;

        if !self.fs.is_binder(fd) {
            return 0;
        }
        // ioctl request numbers are encoded with size/direction bits; the low
        // 16 bits are the stable (type, nr) identifier.
        let nr = request & 0xffff;

        match nr {
            proto::IOCTL_VERSION => {
                // struct binder_version { int protocol_version; }
                if self.mem.write(argp, &(proto::PROTOCOL_VERSION as u32).to_le_bytes()).is_err() {
                    return EFAULT;
                }
                0
            }
            proto::IOCTL_SET_MAX_THREADS | proto::IOCTL_SET_CONTEXT_MGR
            | proto::IOCTL_THREAD_EXIT => {
                // Accepted; we run a single synchronous looper, so thread
                // limits and exit are acknowledged without state changes.
                0
            }
            proto::IOCTL_WRITE_READ => {
                // struct binder_write_read: six 64-bit fields:
                //   write_size, write_consumed, write_buffer,
                //   read_size,  read_consumed,  read_buffer.
                let raw = match self.mem.read(argp, proto::BINDER_WRITE_READ_SIZE) {
                    Ok(b) => b,
                    Err(_) => return EFAULT,
                };
                let u = |off: usize| -> u64 {
                    u64::from_le_bytes(raw[off..off + 8].try_into().unwrap())
                };
                let write_size = u(0) as usize;
                let write_buf = u(16);
                let read_size = u(24) as usize;
                let read_buf = u(40);

                // Guard against absurd sizes from a malformed guest.
                let write_size = write_size.min(1 << 20);
                let read_size = read_size.min(1 << 20);
                let write_bytes = if write_size > 0 {
                    self.mem.read(write_buf, write_size).unwrap_or_default()
                } else {
                    Vec::new()
                };

                // Inject a Parcel reader so the binder protocol layer can
                // decode the service name from each transaction's guest buffer
                // without depending on the address space itself.
                let result = self.binder.write_read(&write_bytes, read_size, &|ptr, size| {
                    self.mem.read(ptr, size).ok()
                });
                if !result.read.is_empty() && read_buf != 0 {
                    if self.mem.write(read_buf, &result.read).is_err() {
                        return EFAULT;
                    }
                }
                // Write back consumed counts (offsets 8 and 32).
                let _ = self.mem.write(argp + 8, &(result.write_consumed as u64).to_le_bytes());
                let _ = self.mem.write(argp + 32, &(result.read.len() as u64).to_le_bytes());
                0
            }
            _ => ENOTTY,
        }
    }

    fn sys_execve(&mut self, path_ptr: u64, argv_ptr: u64, envp_ptr: u64) -> i64 {
        use crate::abi::syscalls::{ENOENT, ENOMEM};
        const ENOEXEC: i64 = -8;
        const MAX_ARGS: usize = 256;

        // Capture arguments from the OLD address space before replacing it.
        let argv = match self.read_string_array(argv_ptr, MAX_ARGS) {
            Ok(v) => v,
            Err(_) => return ENOENT,
        };
        // envp is accepted but not installed yet: init's early services pass
        // only a few variables and bionic tolerates an empty environment.
        let _envp = self.read_string_array(envp_ptr, MAX_ARGS).unwrap_or_default();
        let path = match self.read_cstring(path_ptr) {
            Ok(p) => p,
            Err(_) => return ENOENT,
        };

        // Read the ELF straight from the mounted guest filesystem.
        let bytes = match self.fs.read_path(&path) {
            Some(b) if b.len() > 4 && &b[..4] == b"\x7fELF" => b,
            _ => return ENOENT,
        };

        // Link against the guest's own libraries. Reuse the current exe_path
        // as argv[0] when the guest supplied none (bionic always supplies one).
        let mut args = argv;
        if args.is_empty() {
            args.push(path.clone());
        }
        let linked = {
            let provider = GuestFsProvider(&self.fs);
            match crate::link::link(&bytes, &provider) {
                Ok(l) => l,
                Err(_) => return ENOEXEC,
            }
        };

        // Rebuild the initial stack with the guest's argv. link() already
        // mapped STACK_SIZE at [STACK_TOP-STACK_SIZE, STACK_TOP); unmap it
        // first so setup_initial_stack_with can lay down a fresh frame.
        let mut fresh = linked.vm;
        let stack_base = crate::loader::STACK_TOP - crate::loader::STACK_SIZE;
        let _ = fresh.mem.unmap(stack_base, crate::loader::STACK_SIZE);
        let new_entry = fresh.cpu.pc;
        if crate::loader::setup_initial_stack_with(&mut fresh, new_entry, &args).is_err() {
            return ENOMEM;
        }

        // A successful execve closes every CLOEXEC descriptor. Without this,
        // second-stage init inherits first-stage socketpairs (SOCK_CLOEXEC)
        // whose peer threads were killed by threads.clear() below, then
        // busy-polls the stale fd forever. close the CLOEXEC fds in the OLD
        // fd table now; the rest of self.fs survives the exec.
        let _closed = self.fs.close_cloexec();

        // Swap in the new image. Keep the fd table / filesystem (`self.fs`)
        // and the step counter; everything else is process image state.
        self.mem = fresh.mem;
        self.cpu = fresh.cpu;
        self.tls = fresh.tls;
        self.brk = fresh.brk;
        self.heap_base = fresh.heap_base;
        self.heap_limit = fresh.heap_limit;
        self.mmap_cursor = fresh.mmap_cursor;
        self.exe_path = path;
        self.exclusive = None;
        // execve kills every other *thread in this process* (CLONE_VM peers),
        // but must not touch forked child processes — they have their own PID
        // and address-space snapshots in `address_spaces` and keep running.
        // Previously `threads.clear()` killed them all, orphaning the socket-
        // pair peers PID 1 then busy-polled forever in second-stage init.
        let exec_pid = self.current_pid;
        self.threads.retain(|t| t.pid != exec_pid);
        // The calling thread survives execve with the same tid/pid; only its
        // image changed. Do not reset tid/pid — a forked child that re-execs
        // itself keeps its identity.
        self.current_state = crate::interp::ThreadState::Runnable;
        self.quantum = THREAD_QUANTUM;
        self.pending_block = false;
        self.restart_syscall = false;
        self.pending_wait_addr = 0;
        self.pending_wait_fd = false;
        // A successful execve does not return to the caller. Signal that the
        // syscall dispatch must not write a return value into x0 by handing
        // back a sentinel; the dispatch arm handles it.
        0
    }

    /// Linux AArch64 `mmap(addr, len, prot, flags, fd, off)`.
    ///
    /// Only anonymous private mappings are supported today. A file-backed
    /// request returns `ENODEV` instead of pretending a zero page is the file.
    fn sys_mmap(&mut self, addr: u64, len: u64, prot: u64, flags: u64, fd: u64, off: u64) -> i64 {
        let r = self.sys_mmap_inner(addr, len, prot, flags, fd, off);
        if std::env::var_os("GRAFT_TRACE_SYS").is_some() {
            eprintln!(
                "mmap(addr={addr:#x}, len={len:#x}, prot={prot}, flags={flags:#x}, fd={fd}, off={off:#x}) = {r}"
            );
        }
        r
    }

    fn sys_mmap_inner(&mut self, addr: u64, len: u64, prot: u64, flags: u64, fd: u64, off: u64) -> i64 {
        const MAP_SHARED: u64 = 0x01;
        const MAP_PRIVATE: u64 = 0x02;
        const MAP_FIXED: u64 = 0x10;
        const MAP_ANONYMOUS: u64 = 0x20;
        const MAP_FIXED_NOREPLACE: u64 = 0x100000;

        if len == 0 || off % GUEST_PAGE != 0 {
            return EINVAL;
        }
        // A file-backed mapping is materialized by reading the fd's bytes at
        // `off` and copying them into a fresh anonymous range. All guest files
        // are in-memory snapshots, so MAP_SHARED and MAP_PRIVATE are identical
        // here (nobody observes write-back). This is what bionic/init use to
        // mmap /dev/__properties__/property_info READ_SHARED at startup;
        // refusing it made init log "Failed to load serialized property info"
        // and reboot() before any service started.
        let file_bytes: Option<Vec<u8>> = if flags & MAP_ANONYMOUS == 0 {
            match self.fs.pread(fd, len as usize, Some(off)) {
                Ok(data) => Some(data),
                Err(_) => return ENODEV,
            }
        } else {
            if flags & MAP_PRIVATE == 0 && flags & MAP_SHARED == 0 {
                // Anonymous mapping must pick exactly one of PRIVATE/SHARED.
                return EINVAL;
            }
            None
        };
        if prot & !0b111 != 0 {
            return EINVAL;
        }

        let len = match len.checked_add(GUEST_PAGE - 1) {
            Some(v) => v / GUEST_PAGE * GUEST_PAGE,
            None => return ENOMEM,
        };
        let fixed = flags & MAP_FIXED != 0;
        let no_replace = flags & MAP_FIXED_NOREPLACE != 0;

        let target = if fixed || no_replace {
            if addr % GUEST_PAGE != 0 {
                return EINVAL;
            }
            Some(addr)
        } else if addr != 0 {
            Some(align_down(addr, GUEST_PAGE))
        } else {
            None
        };

        let base = if let Some(base) = target {
            if fixed {
                if self.mem.unmap(base, len).is_err() {
                    return EINVAL;
                }
                base
            } else if !self.mem.is_range_free(base, len) {
                if no_replace {
                    return EEXIST;
                }
                // A hint that is not free: Linux falls through to allocation.
                match self.mem.find_free(self.mmap_cursor, len, GUEST_PAGE) {
                    Some(free) => free,
                    None => return ENOMEM,
                }
            } else {
                base
            }
        } else {
            match self.mem.find_free(self.mmap_cursor, len, GUEST_PAGE) {
                Some(free) => free,
                None => return ENOMEM,
            }
        };

        let page_prot = Prot::from_bits(prot as u8);
        // For file-backed mappings, map writable first so we can deposit the
        // file bytes, then seal to the requested protection below. Anonymous
        // mappings keep their requested protection from the start.
        let map_prot = if file_bytes.is_some() {
            Prot::from_bits(0b011) // READ | WRITE
        } else {
            page_prot
        };
        if self.mem.map_zeroed(base, len, map_prot).is_err() {
            return ENOMEM;
        }
        if let Some(data) = file_bytes {
            // Copy the file contents into the freshly mapped pages. Pages are
            // zero-filled already, so bytes past EOF stay zero as on Linux.
            if !data.is_empty() && self.mem.write(base, &data).is_err() {
                return ENOMEM;
            }
            // MAP_SHARED/MAP_PRIVATE of a read-only file both end up READ-only
            // from the guest's perspective; apply the caller's protection now.
            if page_prot != map_prot && self.mem.protect(base, len, page_prot).is_err() {
                return ENOMEM;
            }
        }
        if base >= self.mmap_cursor {
            self.mmap_cursor = base.saturating_add(len);
        }
        base as i64
    }

    fn sys_munmap(&mut self, addr: u64, len: u64) -> i64 {
        if addr % GUEST_PAGE != 0 || len == 0 {
            return EINVAL;
        }
        match self.mem.unmap(addr, len) {
            Ok(()) => 0,
            Err(MemError::BadAlignment(_)) | Err(MemError::InvalidRange) => EINVAL,
            Err(_) => 0,
        }
    }

    fn sys_mprotect(&mut self, addr: u64, len: u64, prot: u64) -> i64 {
        if addr % GUEST_PAGE != 0 {
            return EINVAL;
        }
        if prot & !0b111 != 0 {
            return EINVAL;
        }
        if len == 0 {
            return 0;
        }
        let len = match len.checked_add(GUEST_PAGE - 1) {
            Some(v) => v / GUEST_PAGE * GUEST_PAGE,
            None => return EINVAL,
        };
        match self.mem.protect(addr, len, Prot::from_bits(prot as u8)) {
            Ok(()) => 0,
            Err(_) => ENOMEM,
        }
    }

    /// Linux `brk`: return the current break, or move it. The heap is a
    /// writable mapping that grows page-by-page; `brk` itself may be unaligned.
    fn sys_brk(&mut self, addr: u64) -> u64 {
        if self.heap_base == 0 && self.ensure_heap().is_err() {
            return 0;
        }
        if addr == 0 || addr < self.heap_base {
            return self.brk;
        }
        if addr > self.heap_limit {
            let new_limit = align_up(addr, GUEST_PAGE);
            let grow = new_limit.saturating_sub(self.heap_limit);
            if grow == 0 || self.mem.map_zeroed(self.heap_limit, grow, Prot::RW).is_err() {
                return self.brk;
            }
            self.heap_limit = new_limit;
        }
        self.brk = addr;
        self.brk
    }

    fn ensure_heap(&mut self) -> Result<(), ()> {
        self.mem
            .map_zeroed(DEFAULT_HEAP_BASE, HEAP_INITIAL, Prot::RW)
            .map_err(|_| ())?;
        self.heap_base = DEFAULT_HEAP_BASE;
        self.heap_limit = DEFAULT_HEAP_BASE + HEAP_INITIAL;
        self.brk = DEFAULT_HEAP_BASE;
        Ok(())
    }

    /// Read a NUL-terminated string from guest memory.
    fn read_cstring(&self, addr: u64) -> Result<String, InterpError> {
        let mut out = Vec::new();
        let mut cur = addr;
        loop {
            let b = self.mem.read(cur, 1)?;
            if b[0] == 0 {
                break;
            }
            out.push(b[0]);
            cur += 1;
            if out.len() > 4096 {
                return Err(InterpError::Unsupported("path too long"));
            }
        }
        String::from_utf8(out).map_err(|_| InterpError::Unsupported("invalid utf8 path"))
    }
}

/// Decoded AArch64 instruction subset.
#[derive(Debug, Clone, Copy)]
pub enum Insn {
    Mov { sf: bool, opc: u32, hw: u32, rd: u32, imm16: u32 },
    /// Logical (shifted register) op — ORR with Rn==31 is the MOV register alias.
    LogicalReg { sf: bool, opc: u32, shift: u32, imm6: u32, rn: u32, rm: u32, rd: u32 },
    Adr { adrp: bool, rd: u32, imm: i64 },
    AddSub { sf: bool, sub: bool, set_flags: bool, imm12: u32, shift: u32, rn: u32, rd: u32 },
    /// ADD/SUB (shifted register) — required by virtually every real guest.
    AddSubReg { sf: bool, sub: bool, set_flags: bool, shift: u32, rm: u32, imm6: u32, rn: u32, rd: u32 },
    /// ADD/SUB (extended register), e.g. `add x8, x29, w14, sxtw`.
    AddSubExt { sf: bool, sub: bool, set_flags: bool, option: u32, imm3: u32, rm: u32, rn: u32, rd: u32 },
    /// LDP/STP, 32/64-bit, signed offset / pre-index / post-index.
    LoadStorePair { load: bool, sf: bool, signed: bool, pre: bool, post: bool, imm: i64, rt: u32, rt2: u32, rn: u32 },
    /// LDR/STR (register offset), zero-extend loads.
    LoadStoreReg { store: bool, signed: bool, dest64: bool, size: u32, rn: u32, rt: u32, rm: u32, option: u32, scale: bool },
    /// UBFM/SBFM/BFM — the encoding behind MOV/LSL/LSR/ASR/UBFX/SBFX.
    Bitfield { sf: bool, opc: u32, immr: u32, imms: u32, rn: u32, rd: u32 },
    /// MADD/MSUB.
    MulAdd { sf: bool, sub: bool, rm: u32, ra: u32, rn: u32, rd: u32 },
    /// SMADDL/UMADDL/SMSUBL/UMSUBL (32x32 → 64, add/sub).
    MulLong { signed: bool, sub: bool, rm: u32, ra: u32, rn: u32, rd: u32 },
    /// SMULH/UMULH (high 64 bits of a 64x64 product).
    MulHigh { signed: bool, rm: u32, rn: u32, rd: u32 },
    /// AND/ORR/EOR/ANDS (immediate).
    LogicalImm { sf: bool, opc: u32, n: u32, immr: u32, imms: u32, rn: u32, rd: u32 },
    /// LDUR/STUR and pre/post-index single load/store (imm9).
    LoadStoreUnscaled { store: bool, signed: bool, dest64: bool, size: u32, pre: bool, post: bool, imm: i64, rn: u32, rt: u32 },
    /// CSEL/CSINC/CSINV/CSNEG.
    CondSelect { sf: bool, op: u32, op2: u32, cond: u32, rm: u32, rn: u32, rd: u32 },
    /// UDIV/SDIV.
    Div { sf: bool, signed: bool, rm: u32, rn: u32, rd: u32 },
    /// BR/BLR.
    BranchReg { link: bool, rn: u32 },
    /// LDR (literal).
    LoadLiteral { sf: bool, imm: i64, rt: u32 },
    Svc(u32),
    Nop,
    Ret(u32),
    Branch { link: bool, imm: i64 },
    BranchCond { cond: u32, imm: i64 },
    Cb { nonzero: bool, rt: u32, imm: i64 },
    LoadStore { store: bool, signed: bool, dest64: bool, size: u32, imm12: u32, rn: u32, rt: u32 },
    /// MRS/MSR of the system registers bionic touches (TPIDR_EL0, counters).
    SystemReg { msr: bool, reg: u32, rt: u32 },
    /// SIMD&FP load/store (unsigned offset / pre/post imm9).
    SimdLdSt { store: bool, bytes: u32, pre: bool, post: bool, imm: i64, rn: u32, rt: u32 },
    /// SIMD load/store with a scaled register offset (`str s0, [x0, x3, lsl #2]`).
    SimdLdStReg { store: bool, bytes: u32, shift: u32, extend: u32, rn: u32, rm: u32, rt: u32 },
    /// SIMD&FP LDP/STP.
    SimdLdStPair { store: bool, bytes: u32, pre: bool, post: bool, imm: i64, rt: u32, rt2: u32, rn: u32 },
    /// SMOV/UMOV: copy a vector element into a general-purpose register.
    SimdToGp { signed: bool, wide: bool, size: u32, index: u32, rn: u32, rd: u32 },
    /// DUP Vd.T, Wn/Xn: splat a general register across all lanes.
    SimdDupGp { q: bool, size: u32, rn: u32, rd: u32 },
    /// ADD/SUB/AND/ORR/EOR/BIC/CMEQ/MUL (vector, same width).
    SimdThree { op: u32, size: u32, q: bool, rn: u32, rm: u32, rd: u32 },
    /// CMEQ Vd.T, Vn.T, #0.
    SimdCmeqZero { size: u32, q: bool, rn: u32, rd: u32 },
    /// AdvSIMD modified immediate (`movi`/`mvni`), already expanded to 128 bits.
    /// AdvSIMD modified immediate. merge: 0 = overwrite (MOVI/MVNI/FMOV),
    /// 1 = ORR (Vd | value), 2 = BIC (Vd & !value).
    SimdMovi { q: bool, rd: u32, value: u128, merge: u8 },
    /// SHL/USHR (vector, immediate).
    SimdShiftImm { logical_right: bool, size: u32, q: bool, imm: u32, rn: u32, rd: u32 },
    /// REV64/REV32/REV16, CNT (vector).
    /// REV64/REV32/REV16/CNT. `op`: 0=REV64, 1=REV32, 2=REV16, 3=CNT.
    /// `size` is the element width index (esize = 8 << size).
    SimdRev { op: u32, size: u32, q: bool, rn: u32, rd: u32 },
    /// EXT: byte-wise extract from the concatenation Vn:Vm.
    SimdExt { q: bool, rn: u32, rm: u32, rd: u32, imm: u32 },
    /// ZIP1/UZP1/TRN1.
    SimdPerm { op: u32, size: u32, q: bool, rn: u32, rm: u32, rd: u32 },
    /// UADDL/UADDL2/SADDL: widening pairwise add.
    SimdWidenAdd { signed: bool, q: bool, size: u32, rn: u32, rm: u32, rd: u32 },
    /// UMLAL/UMLAL2/SMLAL/SMLAL2: widening multiply-add long.
    /// Vd.<2*esize> += Vn.<esize> * Vm.<esize>, lanes widened to 2*esize.
    SimdMulAddLong { unsigned: bool, high: bool, accumulate: bool, size: u32, rn: u32, rm: u32, rd: u32 },
    /// XTN/XTN2: narrow each lane by half.
    SimdXtn { q: bool, size: u32, rn: u32, rd: u32 },
    /// SHRN/SHRN2: shift each lane right, then narrow by half.
    SimdShrn { q: bool, size: u32, imm: u32, rn: u32, rd: u32 },
    /// UADDLP/SADDLP: pairwise add and widen.
    SimdAddlp { signed: bool, q: bool, size: u32, rn: u32, rd: u32 },
    /// SSHL/USHL: per-lane shift by a signed lane count.
    SimdUshl { signed: bool, q: bool, size: u32, rn: u32, rm: u32, rd: u32 },
    /// INS (general): `mov Vd.T[i], Rn`.
    SimdInsGeneral { size: u32, index: u32, rn: u32, rd: u32 },
    /// UMOV/SMOV: move a vector lane into a general register.
    SimdMovOut { signed: bool, size: u32, index: u32, rn: u32, rd: u32 },
    /// ADDHN/RADDHN/SUBHN/RSUBHN: add/sub and take the high half.
    SimdNarrow { op: u32, q: bool, size: u32, rn: u32, rm: u32, rd: u32 },
    /// SMAXP/UMAXP/SMINP/UMINP: pairwise max/min.
    SimdPairOp { op: u32, q: bool, size: u32, rn: u32, rm: u32, rd: u32 },
    /// ADDV/SADDLV/UADDLV: reduce a vector to a scalar.
    SimdAddv { q: bool, size: u32, rn: u32, rd: u32 },
    /// SADDLV/UADDLV: sum all lanes into a wide (2*esize) scalar.
    SimdAddlv { signed: bool, size: u32, rn: u32, rd: u32 },
    /// USHLL/USHLL2/SSHLL/SSHLL2: shift left and widen by immediate.
    SimdWidenShift { signed: bool, high: bool, size: u32, shift: u32, rn: u32, rd: u32 },
    /// TBL/TBX: table vector lookup with 1..4 consecutive registers.
    SimdTbl { tbx: bool, nregs: u32, q: bool, table: u32, index: u32, rd: u32 },
    /// CMLT/CMLE/CMGT/CMGE with zero: signed compare of each lane to 0.
    SimdCmpZero { op: u32, size: u32, q: bool, rn: u32, rd: u32 },
    /// SMAXV/UMAXV/SMINV/UMINV: horizontal min/max across all lanes into a scalar.
    SimdReduceMinMax { unsigned: bool, min: bool, size: u32, q: bool, rn: u32, rd: u32 },
    /// ADDP (vector, three-source): pairwise add of Vn and Vm.
    SimdAddpVec { q: bool, size: u32, rn: u32, rm: u32, rd: u32 },
    /// LD1/LD2/LD3/LD4 (single structure, no post-index): de-interleave.
    SimdLdN { n: u32, q: bool, size: u32, store: bool, post: bool, rm: u32, rn: u32, rt: u32, interleave: bool },
    /// LD1R: load one element and replicate it to every lane of a vector.
    SimdLd1R { q: bool, size: u32, post: bool, rm: u32, rn: u32, rt: u32 },
    /// LD1/ST1 single-element structure: load/store one element of Vt[index]
    /// to/from [X[rn]], optionally post-incrementing X[rn].
    SimdLd1Elem { load: bool, size: u32, index: u32, post: bool, rm: u32, rn: u32, rt: u32 },
    /// ADDP Dd, Vn.2D (scalar pairwise add).
    SimdAddpScalar { rn: u32, rd: u32 },
    /// Variable shift: `lslv`/`lsrv`/`asrv`/`rorv` (data-processing 2-source).
    ShiftVar { sf: bool, op: u32, rn: u32, rm: u32, rd: u32 },
    /// CRC32/CRC32C accumulate (`crc32b/h/w/x`, `crc32cb/ch/cw/cx`).
    Crc32 { castagnoli: bool, size: u32, rn: u32, rm: u32, rd: u32 },
    /// Load/store exclusive (`ldxr`/`stxr` and acquire/release forms).
    /// A single guest thread means every store-exclusive succeeds.
    Exclusive { load: bool, size: u32, rs: u32, rt: u32, rn: u32 },
    /// CAS/CASA/CASL/CASAL: compare-and-swap. Rs holds the compare value,
    /// Rt supplies the new value and receives the old memory value.
    Cas { size: u32, rs: u32, rt: u32, rn: u32 },
    /// `ldar`/`stlr` (and the `ldlar`/`stllr` pair): acquire/release access
    /// with no exclusive monitor. They share the exclusive encoding's shape but
    /// set o2 (bit 23) and o0 (bit 15), which makes them *unconditional* --
    /// decoding them as `stxr` silently drops every release store.
    AcquireRelease { load: bool, size: u32, rt: u32, rn: u32 },
    /// LSE atomic read-modify-write (`ldadd`/`ldset`/`swp`/`cas`, size-flagged).
    AtomicRmw { op: u32, size: u32, rs: u32, rt: u32, rn: u32 },
    /// Data-processing (1 source): 0=CLZ 1=RBIT 2=REV 3=REV16 4=REV32.
    OneSrc { op: u32, sf: bool, rn: u32, rd: u32 },
    /// CCMP/CCMN (register): conditional compare, `negate` selects CCMN.
    /// `imm_form` means the operand is the 5-bit immediate carried in `rm`,
    /// not a register number. `negate` selects CCMN (add) over CCMP (subtract).
    CondCmp { sf: bool, negate: bool, imm_form: bool, rm: u32, cond: u32, rn: u32, nzcv: u32 },
    /// ADC/ADCS/SBC/SBCS: add/subtract with carry.
    AddSubCarry { sf: bool, sub: bool, set_flags: bool, rm: u32, rn: u32, rd: u32 },
    /// EXTR (the `ror` alias): extract from the Rn:Rm pair.
    Extr { sf: bool, rm: u32, imm: u32, rn: u32, rd: u32 },
    /// Scalar FP binary op: 0=FADD 1=FSUB 2=FMUL 3=FDIV 4=FMAX 5=FMIN
    /// 6=FNMUL (-Rn*Rm) 7=FABD (|Rn-Rm|).
    FpBin { op: u32, sf: bool, rn: u32, rm: u32, rd: u32 },
    /// FCSEL Sd/Dd, Sn/Dn, Sm/Dm, cond: conditional scalar FP select.
    FpCondSel { sf: bool, cond: u32, rn: u32, rm: u32, rd: u32 },
    /// FCCMP Sn/Dn, Sm/Dm, #nzcv, cond: conditional scalar FP compare.
    FpCondCmp { sf: bool, cond: u32, nzcv: u32, rn: u32, rm: u32 },
    /// Scalar FP unary: 0=FABS 1=FNEG 2=FSQRT.
    FpUnary { op: u32, sf: bool, rn: u32, rd: u32 },
    /// DUP Vd.T, Vn.T[index]: replicate one element across all lanes.
    SimdDupElem { q: bool, size: u32, index: u32, rn: u32, rd: u32 },
    /// MOV Vd.Ts[dst], Vn.Ts[src]: copy one element between vectors,
    /// preserving the remaining lanes of Vd.
    SimdMovElem { size: u32, dst: u32, src: u32, rn: u32, rd: u32 },
    /// FRINT* scalar FP rounding. mode: 0=N (ties even), 1=P (+inf),
    /// 2=M (-inf), 3=Z (toward zero), 4=A (ties away), 5=X/I (ties even).
    FpRound { mode: u32, sf: bool, rn: u32, rd: u32 },
    /// FCMP/FCMPE (zero: compare against +0.0; rm ignored then).
    FpCmp { sf: bool, zero: bool, rn: u32, rm: u32 },
    /// FCVT between single and double.
    FpCvtPrec { to_double: bool, rn: u32, rd: u32 },
    /// Int <-> FP conversion. op: 0=SCVTF 1=UCVTF 2=FCVTZS 3=FCVTZU.
    /// `sf` is the integer width (64-bit), `double` the FP precision,
    /// `shift` the optional fixed-point scale.
    FpCvt { op: u32, sf: bool, double: bool, shift: u32, rn: u32, rd: u32 },
    /// FP -> integer conversion with an explicit rounding mode.
    /// `mode`: 0=Z (toward zero), 1=N (nearest, ties away), 2=P (toward +inf),
    /// 3=M (toward -inf), 4=A (nearest, ties even). `unsigned` selects FCVT*U
    /// vs FCVT*S. Covers all FCVT-to-int encodings; the legacy FpCvt op=2/3
    /// only handled toward-zero.
    FpCvtRound { mode: u32, unsigned: bool, sf: bool, double: bool, rn: u32, rd: u32 },
    /// FMOV Sd/Dd, #imm8.
    FpMovImm { sf: bool, imm8: u32, rd: u32 },
    /// FMOV scalar register-to-register.
    FpMovReg { sf: bool, rn: u32, rd: u32 },
    /// FMOV between a general register and a scalar FP register.
    FpGp { to_gp: bool, sf: bool, rn: u32, rd: u32 },
    /// TBZ/TBNZ.
    Tbz { nonzero: bool, rt: u32, bit: u32, imm: i64 },
    /// BRK/HLT: a deliberate trap planted by the guest.
    Trap { imm: u32 },
    /// Extended ARMv8.0 AdvSIMD ops used by Bionic's string/memory/math code.
    /// `op` selects the operation:
    ///  0=UADDW/UADDW2, 1=USUBL/USUBL2/USUBW, 2=UQXTN/UQXTN2, 3=UADALP,
    ///  4=MLS, 5=MVN(NOT), 6=NEG, 7=CLZ, 8=PMULL/PMULL2, 9=FNEG(vec),
    /// 10=UCVTF(scalar u64->f64), 11=SSHR, 12=SRI, 13=SLI,
    /// 14=MOV lane->FP scalar, 15=LD1/ST1 single lane.
    /// `aux` carries op-specific flags (bit0=high/2, bit1=store, bit2=post).
    SimdV8 { op: u32, size: u32, q: bool, rn: u32, rm: u32, rd: u32, imm: u32, aux: u32 },
}

/// ARM `ExtendReg` for ADD/SUB (extended register) operands.
fn extend_operand(val: u64, option: u32, sf: bool) -> u64 {
    let v = match option {
        0 => val & 0xff,
        1 => val & 0xffff,
        2 => val & 0xffff_ffff,
        3 => val,
        4 => sign_extend(val & 0xff, 8) as u64,
        5 => sign_extend(val & 0xffff, 16) as u64,
        6 => sign_extend(val & 0xffff_ffff, 32) as u64,
        _ => val,
    };
    truncate(v, sf)
}

fn lane_mask(esize: u32) -> u64 {
    if esize >= 64 {
        u64::MAX
    } else {
        (1u64 << esize) - 1
    }
}

fn q_lane(v: u128, esize: u32, idx: u32) -> u64 {
    ((v >> (esize * idx)) as u64) & lane_mask(esize)
}

/// Vector integer ALU on same-width lanes.
/// 0=ADD 1=SUB 2=AND 3=ORR 4=EOR 5=BIC 6=CMEQ 7=CMHI 8=CMHS 9=MUL
fn simd_three(op: u32, size: u32, q: bool, a: u128, b: u128, d: u128) -> u128 {
    let esize = 8u32 << size;
    let lanes = if q { 128 / esize } else { 64 / esize };
    let m = lane_mask(esize);
    let mut out = 0u128;
    for i in 0..lanes {
        let x = q_lane(a, esize, i);
        let y = q_lane(b, esize, i);
        let c = q_lane(d, esize, i);
        let z = match op {
            0 => x.wrapping_add(y) & m,
            1 => x.wrapping_sub(y) & m,
            2 => x & y,
            3 => x | y,
            4 => x ^ y,
            5 => x & !y,
            // ORN / BSL / BIT / BIF read the destination as a third source.
            12 => (x | !y) & m,
            13 => (x & c) | (y & !c & m),
            14 => (x & y) | (c & !y & m),
            15 => (x & !y & m) | (c & y),
            6 => {
                if x == y {
                    m
                } else {
                    0
                }
            }
            21 => {
                if x & y != 0 {
                    m
                } else {
                    0
                }
            }
            7 => {
                if x > y {
                    m
                } else {
                    0
                }
            }
            8 => {
                if x >= y {
                    m
                } else {
                    0
                }
            }
            10 => {
                if sign_extend(x, esize) >= sign_extend(y, esize) {
                    m
                } else {
                    0
                }
            }
            11 => {
                if sign_extend(x, esize) > sign_extend(y, esize) {
                    m
                } else {
                    0
                }
            }
            // 16=UMIN 17=UMAX 18=SMIN 19=SMAX
            16 => if x < y { x } else { y },
            17 => if x > y { x } else { y },
            18 => if sign_extend(x, esize) < sign_extend(y, esize) { x } else { y },
            19 => if sign_extend(x, esize) > sign_extend(y, esize) { x } else { y },
            // 20 = MLA: Vd = Vd + Vn*Vm (d is the destination's old value).
            20 => x.wrapping_mul(y).wrapping_add(c) & m,
            _ => x.wrapping_mul(y) & m,
        };
        out |= (z as u128) << (i * esize);
    }
    out
}

/// 0=ZIP1 1=UZP1 2=TRN1.
fn simd_perm(op: u32, size: u32, q: bool, a: u128, b: u128) -> u128 {
    let esize = 8u32 << size;
    let lanes = if q { 128 / esize } else { 64 / esize };
    let half = lanes / 2;
    let mut out = 0u128;
    match op {
        // ZIP: interleave adjacent lanes of the low (1) or high (2) half.
        0 | 3 => {
            let base = if op == 0 { 0 } else { half };
            for i in 0..half {
                out |= (q_lane(a, esize, base + i) as u128) << ((2 * i) * esize);
                out |= (q_lane(b, esize, base + i) as u128) << ((2 * i + 1) * esize);
            }
        }
        // UZP: even (1) or odd (2) lanes, first from `a` then from `b`.
        1 | 4 => {
            let odd = u32::from(op == 4);
            for i in 0..half {
                out |= (q_lane(a, esize, 2 * i + odd) as u128) << (i * esize);
                out |= (q_lane(b, esize, 2 * i + odd) as u128) << ((i + half) * esize);
            }
        }
        // TRN: zip the even (1) or odd (2) lanes of the two vectors.
        _ => {
            let odd = u32::from(op == 5);
            for i in 0..half {
                out |= (q_lane(a, esize, 2 * i + odd) as u128) << ((2 * i) * esize);
                out |= (q_lane(b, esize, 2 * i + odd) as u128) << ((2 * i + 1) * esize);
            }
        }
    }
    out
}

/// Execute the extended ARMv8.0 AdvSIMD ops carried by `Insn::SimdV8`.
/// Each op's semantics are cross-checked against real AArch64 execution
/// (qemu-aarch64-static) on the exact instruction words found in Bionic.
fn exec_simdv8(
    q: &mut [u128; 32],
    op: u32,
    size: u32,
    qflag: bool,
    rn: u32,
    rm: u32,
    rd: u32,
    imm: u32,
    aux: u32,
    mem: &mut Memory,
) -> Result<(), InterpError> {
    let a = q[rn as usize];
    let b = q[rm as usize];
    let d = q[rd as usize];
    let high = aux & 1 != 0;
    let esize = 8u32 << size;
    let m = lane_mask(esize);
    let out: u128 = match op {
        // 0 = UADDW/UADDW2: Vd.<2*esize> = Vn.<2*esize> + uxtl(Vm.<esize>)
        // Narrow source lanes come from the low 64 bits (UADDW) or high 64
        // bits (UADDW2) of Vm; destination wide lanes are 2*esize.
        0 => {
            let wide = 2 * esize;
            let wm = lane_mask(wide);
            let lanes = 128 / wide;
            let src_off = if high { 64 } else { 0 };
            let mut out = 0u128;
            for i in 0..lanes {
                let x = q_lane(a, wide, i);
                let y = q_lane(b >> src_off, esize, i);
                out |= (((x + y) & wm) as u128) << (i * wide);
            }
            out
        }
        // 1 = USUBL/USUBL2/USUBW:
        //   aux bit1 == 0: USUBL/USUBL2 (wide = 2*esize) — Vd = uxtl(Vn) - uxtl(Vm)
        //   aux bit1 == 1: USUBW       — Vd.<2*esize> = Vn.<2*esize> - uxtl(Vm.<esize>)
        1 => {
            let wide = 2 * esize;
            let wm = lane_mask(wide);
            let lanes = 128 / wide;
            let mut out = 0u128;
            if aux & 2 != 0 {
                // USUBW: Vn already wide, Vm narrow from low/high half.
                let src_off = if high { 64 } else { 0 };
                for i in 0..lanes {
                    let x = q_lane(a, wide, i);
                    let y = q_lane(b >> src_off, esize, i);
                    out |= ((x.wrapping_sub(y) & wm) as u128) << (i * wide);
                }
            } else {
                let src_off = if high { 64 } else { 0 };
                for i in 0..lanes {
                    let x = q_lane(a >> src_off, esize, i);
                    let y = q_lane(b >> src_off, esize, i);
                    out |= ((x.wrapping_sub(y) & wm) as u128) << (i * wide);
                }
            }
            out
        }
        // 2 = UQXTN/UQXTN2: narrow by half with unsigned saturation.
        // dst_esize = 8<<size, src_esize = 2*dst_esize.
        2 => {
            let dst_esize = 8u32 << size;
            let src_esize = 2 * dst_esize;
            let dm = lane_mask(dst_esize);
            let lanes = 128 / src_esize;
            let mut out = 0u128;
            for i in 0..lanes {
                let v = q_lane(a, src_esize, i).min(dm);
                out |= ((v as u128) as u128) << (i * dst_esize);
            }
            if high {
                (d & 0xffff_ffff_ffff_ffff) | (out << 64)
            } else {
                out
            }
        }
        // 3 = UADALP: Vd.<2*esize> += pairwise unsigned add of Vn.<esize>
        3 => {
            let wide = 2 * esize;
            let wm = lane_mask(wide);
            let lanes = (if qflag { 128 } else { 64 }) / wide;
            let mut out = d;
            for i in 0..lanes {
                let x = q_lane(a, esize, 2 * i);
                let y = q_lane(a, esize, 2 * i + 1);
                let sum = (x + y) & wm;
                let shift = i * wide;
                let cur = q_lane(out, wide, i);
                out &= !((wm as u128) << shift);
                out |= (((cur + sum) & wm) as u128) << shift;
            }
            out
        }
        // 4 = MLS: Vd = Vd - Vn*Vm
        4 => {
            let lanes = (if qflag { 128 } else { 64 }) / esize;
            let mut out = 0u128;
            for i in 0..lanes {
                let x = q_lane(a, esize, i);
                let y = q_lane(b, esize, i);
                let z = q_lane(d, esize, i);
                out |= ((z.wrapping_sub(x.wrapping_mul(y)) & m) as u128) << (i * esize);
            }
            out
        }
        // 5 = MVN (vector NOT): Vd = ~Vn
        5 => {
            let bytes = if qflag { 16 } else { 8 };
            let mask = if bytes == 16 { u128::MAX } else { (1u128 << 64) - 1 };
            (!a) & mask
        }
        // 6 = NEG (vector): Vd = 0 - Vn
        6 => {
            let lanes = (if qflag { 128 } else { 64 }) / esize;
            let mut out = 0u128;
            for i in 0..lanes {
                let x = q_lane(a, esize, i);
                out |= ((0u64.wrapping_sub(x) & m) as u128) << (i * esize);
            }
            out
        }
        // 15 = ABS (vector): Vd = abs(Vn), where INT_MIN maps to INT_MIN
        // (negating only negative lanes with wrapping negation).
        15 => {
            let lanes = (if qflag { 128 } else { 64 }) / esize;
            let sign = 1u64 << (esize - 1);
            let mut out = 0u128;
            for i in 0..lanes {
                let x = q_lane(a, esize, i);
                let r = if x & sign != 0 { 0u64.wrapping_sub(x) & m } else { x };
                out |= (r as u128) << (i * esize);
            }
            out
        }
        // 7 = CLZ (vector): leading zeros per lane
        7 => {
            let lanes = (if qflag { 128 } else { 64 }) / esize;
            let mut out = 0u128;
            for i in 0..lanes {
                let x = q_lane(a, esize, i);
                let lz = x.leading_zeros() - (64 - esize);
                out |= ((lz as u64) as u128) << (i * esize);
            }
            out
        }
        // 8 = PMULL/PMULL2: size=3 is the 1D->1Q form (64x64->128 carry-less),
        // size=0 is the 8B->8H form (eight independent 8x8->16 carry-less
        // products packed into 16-bit lanes). Both share the same decode key
        // once size is masked out, so size must be honoured here.
        8 => {
            let src_off = if high { 64 } else { 0 };
            if size == 0 {
                let mut out = 0u128;
                for i in 0..8u32 {
                    let x = ((a >> (src_off + i * 8)) & 0xff) as u64;
                    let y = ((b >> (src_off + i * 8)) & 0xff) as u64;
                    let mut prod = 0u64;
                    for bit in 0..8 {
                        if (y >> bit) & 1 != 0 {
                            prod ^= x << bit;
                        }
                    }
                    out |= ((prod & 0xffff) as u128) << (i * 16);
                }
                out
            } else {
                let x = (a >> src_off) as u64;
                let y = (b >> src_off) as u64;
                let mut prod = 0u128;
                for bit in 0..64 {
                    if (y >> bit) & 1 != 0 {
                        prod ^= (x as u128) << bit;
                    }
                }
                prod
            }
        }
        // 9 = FNEG (vector): flip sign bit of each FP lane
        9 => {
            let lanes = (if qflag { 128 } else { 64 }) / esize;
            let sign = 1u64 << (esize - 1);
            let mut out = 0u128;
            for i in 0..lanes {
                let x = q_lane(a, esize, i) ^ sign;
                out |= ((x as u128) as u128) << (i * esize);
            }
            out
        }
        // 10 = UCVTF (scalar u64 -> f64), d form
        10 => {
            let x = a as u64;
            (x as f64).to_bits() as u128
        }
        // 11 = SSHR: signed shift right by immediate, esize from immh
        11 | 12 | 13 => {
            // `imm` packs (immh<<3 | immb); esize derived from immh (bits 22:19).
            let immh = (imm >> 3) & 0xf;
            let e = 8u32 << (31 - immh.leading_zeros());
            let em = lane_mask(e);
            let sh = 2 * e - imm; // shift = 2*esize - imm12
            let lanes = (if qflag { 128 } else { 64 }) / e;
            let mut out = 0u128;
            for i in 0..lanes {
                let x = q_lane(a, e, i);
                let y = q_lane(d, e, i);
                let r = match op {
                    11 => {
                        // signed arithmetic shift right
                        let sx = sign_extend(x, e);
                        ((sx >> sh) as u64) & em
                    }
                    12 => {
                        // SRI: shift Vn right by sh into low (e-sh) bits,
                        // keep Vd's high sh bits.
                        let keep = em & !lane_mask(e - sh);
                        let shifted = (x >> sh) & em & !keep;
                        shifted | (y & keep)
                    }
                    _ => {
                        // SLI: shift Vn left by sh into high (e-sh) bits,
                        // keep Vd's low sh bits.
                        let keep = lane_mask(sh);
                        let shifted = (x << sh) & em & !keep;
                        shifted | (y & keep)
                    }
                };
                out |= ((r as u128) as u128) << (i * e);
            }
            out
        }
        // 14 = MOV lane -> scalar FP register (Hd/Sd/Bd/Dd, Vn.T[index])
        14 => {
            let e = 8u32 << size;
            let em = lane_mask(e);
            let v = q_lane(a, e, imm) & em;
            v as u128
        }
        _ => return Err(InterpError::Unsupported("SimdV8 op")),
    };
    q[rd as usize] = out;
    let _ = mem;
    Ok(())
}

/// ARM FP immediate expansion for FMOV Sd/Dd, #imm8.
///
/// The 8-bit field encodes sign, a signed 3-bit exponent, and a 4-bit
/// fraction: value = ±(1 + frac/16) × 2^(bcd + 1). (The ARM ARM expresses
/// this as NOT(b):b:c:d:...; deriving it directly from the exponent is
/// clearer and matches the assembler for every encoding we tested.)
fn vfp_expand_imm(imm8: u32, double: bool) -> u64 {
    let sign = ((imm8 >> 7) & 1) as u64;
    let bcd = ((imm8 >> 4) & 0x7) as i32;
    let exp3 = if bcd >= 4 { bcd - 8 } else { bcd };
    let exp = 1023 + exp3 + 1;
    let frac = (imm8 & 0xf) as u64;
    let bits = (sign << 63) | ((exp as u64) << 52) | (frac << 48);
    if double {
        bits
    } else {
        (f64::from_bits(bits) as f32).to_bits() as u64
    }
}

fn sign_extend(value: u64, bits: u32) -> i64 {
    let shift = 64 - bits;
    ((value << shift) as i64) >> shift
}

/// Decode one 32-bit AArch64 instruction into the supported subset.
pub fn decode(insn: u32) -> Result<Insn, InterpError> {
    // BRK / HLT: opc 001/010 00 10 imm16 000 00. Both are traps; keeping them
    // out of `InvalidInstruction` makes a failed guest assert say *what* it was.
    let trap_key = insn & 0xffe0_001f;
    if trap_key == 0xd420_0000 || trap_key == 0xd440_0000 {
        return Ok(Insn::Trap { imm: (insn >> 5) & 0xffff });
    }
    // MOVZ / MOVN / MOVK: sf opc 100101 hw imm16 Rd
    if (insn >> 23) & 0x3f == 0x25 {
        return Ok(Insn::Mov {
            sf: (insn >> 31) & 1 == 1,
            opc: (insn >> 29) & 0x3,
            hw: (insn >> 21) & 0x3,
            rd: insn & 0x1f,
            imm16: (insn >> 5) & 0xffff,
        });
    }
    // Data-processing (2 source), variable shifts only.
    if insn & 0x7fe0_0000 == 0x1ac0_0000 {
        // opcode 8..11 are LSLV/LSRV/ASRV/RORV (0..3 are UDIV/SDIV/CRC).
        let op = (insn >> 10) & 0x3f;
        // 0b010000..0b010011 = CRC32B/H/W/X, 0b010100..0b010111 = CRC32C*.
        if (0x10..=0x17).contains(&op) {
            return Ok(Insn::Crc32 {
                castagnoli: op >= 0x14,
                size: (op - 0x10) & 0x3,
                rn: (insn >> 5) & 0x1f,
                rm: (insn >> 16) & 0x1f,
                rd: insn & 0x1f,
            });
        }
        if (8..=11).contains(&op) {
            return Ok(Insn::ShiftVar {
                sf: (insn >> 31) & 1 == 1,
                op: op - 8,
                rn: (insn >> 5) & 0x1f,
                rm: (insn >> 16) & 0x1f,
                rd: insn & 0x1f,
            });
        }
    }
    // Logical shifted register: sf opc 01010 shift N Rm imm6 Rn Rd
    // N=0: AND/ORR/EOR/ANDS; N=1: BIC/ORN/EON/BICS. The N bit is folded into
    // bit 2 of `opc` so the executor handles all eight forms uniformly.
    if (insn >> 24) & 0x1f == 0x0a {
        return Ok(Insn::LogicalReg {
            sf: (insn >> 31) & 1 == 1,
            opc: ((insn >> 29) & 0x3) | (((insn >> 21) & 1) << 2),
            shift: (insn >> 22) & 0x3,
            imm6: (insn >> 10) & 0x3f,
            rn: (insn >> 5) & 0x1f,
            rm: (insn >> 16) & 0x1f,
            rd: insn & 0x1f,
        });
    }
    // ADR / ADRP: op immlo 10000 immhi Rd
    if (insn >> 24) & 0x1f == 0x10 {
        let adrp = (insn >> 31) & 1 == 1;
        let immlo = ((insn >> 29) & 0x3) as u64;
        let immhi = ((insn >> 5) & 0x7ffff) as u64;
        let raw = sign_extend((immhi << 2) | immlo, 21);
        // ADR uses a byte offset; ADRP uses a 4 KiB page offset.
        let imm = if adrp { raw << 12 } else { raw };
        return Ok(Insn::Adr { adrp, rd: insn & 0x1f, imm });
    }
    // ADD/SUB (immediate): sf op S 10001 shift imm12 Rn Rd
    if (insn >> 24) & 0x1f == 0x11 {
        return Ok(Insn::AddSub {
            sf: (insn >> 31) & 1 == 1,
            sub: (insn >> 30) & 1 == 1,
            set_flags: (insn >> 29) & 1 == 1,
            imm12: (insn >> 10) & 0xfff,
            shift: (insn >> 22) & 0x3,
            rn: (insn >> 5) & 0x1f,
            rd: insn & 0x1f,
        });
    }
    // ADD/SUB (shifted register): sf op S 01011 shift 0 Rm imm6 Rn Rd
    // bit21 must be 0 (extended-register variant uses 1).
    // ADD/SUB (extended register): bit21 == 1.
    if (insn >> 24) & 0x1f == 0x0b && (insn >> 21) & 1 == 1 {
        return Ok(Insn::AddSubExt {
            sf: (insn >> 31) & 1 == 1,
            sub: (insn >> 30) & 1 == 1,
            set_flags: (insn >> 29) & 1 == 1,
            option: (insn >> 13) & 0x7,
            imm3: (insn >> 10) & 0x7,
            rm: (insn >> 16) & 0x1f,
            rn: (insn >> 5) & 0x1f,
            rd: insn & 0x1f,
        });
    }
    if (insn >> 24) & 0x1f == 0x0b && (insn >> 21) & 1 == 0 {
        return Ok(Insn::AddSubReg {
            sf: (insn >> 31) & 1 == 1,
            sub: (insn >> 30) & 1 == 1,
            set_flags: (insn >> 29) & 1 == 1,
            shift: (insn >> 22) & 0x3,
            rm: (insn >> 16) & 0x1f,
            imm6: (insn >> 10) & 0x3f,
            rn: (insn >> 5) & 0x1f,
            rd: insn & 0x1f,
        });
    }
    // SVC: 1101_0100_0000 imm16 00001 (low 5 opcode bits are fixed to 1)
    if insn & 0xffe0001f == 0xd4000001 {
        return Ok(Insn::Svc((insn >> 5) & 0xffff));
    }
    // The whole AArch64 hint space is semantically a NOP here: NOP, YIELD,
    // WFE/WFI (no other threads to wake), SEV/SEVL, ESB, and the BTI/PAC
    // landing pads `bti`, `bti c/j/jc`, `paciasp`, `autiasp`, ... . Guest
    // binaries built with branch protection start every function with `bti`.
    // Hint = 0xD503201F | (imm7 << 5), so mask off bits[11:5].
    if insn & 0xffff_f01f == 0xd503_201f {
        return Ok(Insn::Nop);
    }
    // Barriers that live outside the hint encoding but have no observable
    // effect on a single-threaded interpreter: DSB / DMB / ISB.
    if insn & 0xffff_f01f == 0xd503_301f {
        return Ok(Insn::Nop);
    }
    // RET
    if insn & 0xfffffc1f == 0xd65f0000 {
        return Ok(Insn::Ret((insn >> 5) & 0x1f));
    }
    // B / BL
    if insn & 0x7c000000 == 0x14000000 {
        return Ok(Insn::Branch {
            link: (insn >> 31) & 1 == 1,
            imm: sign_extend((insn & 0x03ffffff) as u64, 26) * 4,
        });
    }
    // B.cond
    if insn & 0xff000010 == 0x54000000 {
        return Ok(Insn::BranchCond {
            cond: insn & 0xf,
            imm: sign_extend(((insn >> 5) & 0x7ffff) as u64, 19) * 4,
        });
    }
    // CBZ / CBNZ
    if insn & 0x7e000000 == 0x34000000 {
        return Ok(Insn::Cb {
            nonzero: (insn >> 24) & 1 == 1,
            rt: insn & 0x1f,
            imm: sign_extend(((insn >> 5) & 0x7ffff) as u64, 19) * 4,
        });
    }
    // LDR / STR (unsigned immediate). opc (bits 23:22) selects store / load /
    // sign-extending load: 00 = STR, 01 = LDR, 10 = LDRSB/LDRSH/LDRSW.
    if insn & 0x3b000000 == 0x39000000 && (insn >> 26) & 1 == 0 {
        let opc = (insn >> 22) & 0x3;
        let size = (insn >> 30) & 0x3;
        // size=11/opc=10 is PRFM (prefetch); size=11/opc=11 and
        // size=10/opc=11 are unallocated.
        if size == 3 && opc == 2 {
            return Ok(Insn::Nop);
        }
        if opc == 3 && size >= 2 {
            return Err(InterpError::InvalidInstruction(insn));
        }
        return Ok(Insn::LoadStore {
            store: opc == 0,
            signed: opc >= 2,
            // opc=2: LDRSB/SH/SW with X destination (64-bit sign-extend).
            // opc=3: W destination form (ldrsh w8) - sign-extend to 32 bits
            // and let write_xzr zero the high half.
            dest64: opc == 2 || (opc == 1 && size == 3),
            size,
            imm12: (insn >> 10) & 0xfff,
            rn: (insn >> 5) & 0x1f,
            rt: insn & 0x1f,
        });
    }
    // LDP / STP (integer), signed offset / pre-index / post-index.
    if (insn >> 26) & 1 == 0 && insn & 0x3a000000 == 0x28000000 {
        let opc = (insn >> 30) & 0x3;
        let mode = (insn >> 23) & 0x3;
        // opc 00 = 32-bit pair, 01 = LDPSW, 10/11 = 64-bit pair. Reading the
        // width from `opc == 2` alone made LDP X (opc 11) a 32-bit load and
        // silently dropped the high half of every pointer it touched.
        let sf = opc >= 2;
        let scale = if sf { 8i64 } else { 4 };
        return Ok(Insn::LoadStorePair {
            load: (insn >> 22) & 1 == 1,
            sf,
            signed: opc == 1,
            // Pair addressing modes (bits 24:23): 0=no-allocate, 1=post-index,
            // 2=signed offset, 3=pre-index.
            pre: mode == 3,
            post: mode == 1,
            imm: sign_extend(((insn >> 15) & 0x7f) as u64, 7) * scale,
            rt: insn & 0x1f,
            rt2: (insn >> 10) & 0x1f,
            rn: (insn >> 5) & 0x1f,
        });
    }
    // LDR / STR (register offset). opc 00=STR, 01=LDR (zero-extend),
    // 10=LDRSB/LDRSH/LDRSW (sign-extend), 11=LDR (64-bit). The mask above
    // already selects this family, so all four opc values must be accepted.
    // Previously `opc <= 1` rejected the sign-extending forms; `ldrsw`
    // (opc=2) fell through to a later decoder and was executed as the wrong
    // instruction, faulting at libc.so+0x669d4 ~12M steps into init.
    if insn & 0x3f200c00 == 0x38200800 {
        let opc = (insn >> 22) & 0x3;
        let size = (insn >> 30) & 0x3;
        if size == 3 && opc == 2 {
            return Ok(Insn::Nop); // PRFM (register)
        }
        if opc == 3 && size >= 2 {
            return Err(InterpError::InvalidInstruction(insn));
        }
        return Ok(Insn::LoadStoreReg {
            store: opc == 0,
            // opc=10: X-destination signed loads (ldrsb/ldrsh/ldrsw x).
            // opc=11: W-destination signed loads (ldrsb/ldrsh w).
            signed: opc >= 2,
            dest64: opc == 2 || (opc == 1 && size == 3),
            size,
            rn: (insn >> 5) & 0x1f,
            rt: insn & 0x1f,
            rm: (insn >> 16) & 0x1f,
            option: (insn >> 13) & 0x7,
            scale: (insn >> 12) & 1 == 1,
        });
    }
    // Bitfield: sf opc 100110 N immr imms Rn Rd.
    if insn & 0x1f800000 == 0x13000000 && (insn >> 22) & 1 == (insn >> 31) & 1 {
        return Ok(Insn::Bitfield {
            sf: (insn >> 31) & 1 == 1,
            opc: (insn >> 29) & 0x3,
            immr: (insn >> 16) & 0x3f,
            imms: (insn >> 10) & 0x3f,
            rn: (insn >> 5) & 0x1f,
            rd: insn & 0x1f,
        });
    }
    // Data-processing (3 source): MADD/MSUB, long multiply, high multiply.
    if insn & 0x1f000000 == 0x1b000000 {
        let op = (insn >> 21) & 0x7;
        let rm = (insn >> 16) & 0x1f;
        let ra = (insn >> 10) & 0x1f;
        let rn = (insn >> 5) & 0x1f;
        let rd = insn & 0x1f;
        let sub = (insn >> 15) & 1 == 1;
        match op {
            0 => {
                return Ok(Insn::MulAdd {
                    sf: (insn >> 31) & 1 == 1,
                    sub,
                    rm,
                    ra,
                    rn,
                    rd,
                })
            }
            1 | 5 => return Ok(Insn::MulLong { signed: op == 1, sub, rm, ra, rn, rd }),
            2 | 6 => return Ok(Insn::MulHigh { signed: op == 2, rm, rn, rd }),
            _ => {}
        }
    }
    // Logical (immediate): sf opc 100100 N immr imms Rn Rd.
    if insn & 0x1f800000 == 0x12000000 {
        return Ok(Insn::LogicalImm {
            sf: (insn >> 31) & 1 == 1,
            opc: (insn >> 29) & 0x3,
            n: (insn >> 22) & 1,
            immr: (insn >> 16) & 0x3f,
            imms: (insn >> 10) & 0x3f,
            rn: (insn >> 5) & 0x1f,
            rd: insn & 0x1f,
        });
    }
    // LDUR/STUR and pre/post-index single load/store (imm9).
    if (insn >> 26) & 1 == 0 && insn & 0x3b200000 == 0x38000000 {
        let opc = (insn >> 22) & 0x3;
        let size = (insn >> 30) & 0x3;
        if size == 3 && opc == 2 {
            return Ok(Insn::Nop); // PRFUM (unscaled prefetch)
        }
        if opc == 3 && size >= 2 {
            return Err(InterpError::InvalidInstruction(insn));
        }
        {
            let mode = (insn >> 10) & 0x3;
            return Ok(Insn::LoadStoreUnscaled {
                store: opc == 0,
                signed: opc >= 2,
                // opc=10 is the 64-bit destination form (`ldrsw`, `ldrsb x`);
                // opc=11 is the 32-bit one (`ldrsb w` / `ldrsh w`).
                dest64: opc == 2 || (opc == 1 && size == 3),
                size,
                pre: mode == 3,
                post: mode == 1,
                imm: sign_extend(((insn >> 12) & 0x1ff) as u64, 9),
                rn: (insn >> 5) & 0x1f,
                rt: insn & 0x1f,
            });
        }
    }
    // CSEL / CSINC / CSINV / CSNEG.
    if insn & 0x3fe00000 == 0x1a800000 {
        return Ok(Insn::CondSelect {
            sf: (insn >> 31) & 1 == 1,
            op: (insn >> 30) & 1,
            op2: (insn >> 10) & 1,
            cond: (insn >> 12) & 0xf,
            rm: (insn >> 16) & 0x1f,
            rn: (insn >> 5) & 0x1f,
            rd: insn & 0x1f,
        });
    }
    // UDIV / SDIV: opcode 2 = UDIV, 3 = SDIV. The mask must leave bit 10 (the
    // signed/opcode bit) free so UDIV and SDIV are distinct, but it MUST lock
    // bit 30..29 as well. The old mask 0x1fe0_fc00 left bit 29 free, so every
    // `rev Wd,Wn` (0x5AC0_xxxx) collided with UDIV (0x1AC0_0800): PCRE2's
    // link-patching loop does `rev w9,w9; lsr w9,w9,#16` to build a big-endian
    // BRA->KET link, and the mis-decoded `udiv w9,w9,wzr` produced 0. The link
    // was written as 0, so pcre2 match spun forever at its GETLINK loop.
    // 0x7fe0_fc00 locks sf(31) and opcode bits[28:21], cleanly separating DIV
    // (0x1AC0_08xx/0x1AC0_0Cxx) from the Data-processing-1-source family
    // (REV/REV16/REV32/CLZ/RBIT, 0x5AC0_xxxx / 0xDAC0_xxxx).
    let div_key = insn & 0x7fe0_fc00;
    if div_key == 0x1ac0_0800 || div_key == 0x1ac0_0c00 {
        return Ok(Insn::Div {
            sf: (insn >> 31) & 1 == 1,
            signed: div_key == 0x1ac0_0c00,
            rm: (insn >> 16) & 0x1f,
            rn: (insn >> 5) & 0x1f,
            rd: insn & 0x1f,
        });
    }
    // BR / BLR.
    if insn & 0xfffffc1f == 0xd61f0000 {
        return Ok(Insn::BranchReg { link: false, rn: (insn >> 5) & 0x1f });
    }
    if insn & 0xfffffc1f == 0xd63f0000 {
        return Ok(Insn::BranchReg { link: true, rn: (insn >> 5) & 0x1f });
    }
    // LDR (literal), 32/64-bit.
    if insn & 0x3b000000 == 0x18000000 {
        let opc = (insn >> 30) & 0x3;
        if opc == 0 || opc == 1 {
            return Ok(Insn::LoadLiteral {
                sf: opc == 1,
                imm: sign_extend(((insn >> 5) & 0x7ffff) as u64, 19) * 4,
                rt: insn & 0x1f,
            });
        }
    }
    // MRS / MSR of the system registers bionic touches.
    let sys = insn & 0xffff_ffe0;
    let rt = insn & 0x1f;
    match sys {
        0xd53bd040 => return Ok(Insn::SystemReg { msr: false, reg: 0, rt }),
        0xd51bd040 => return Ok(Insn::SystemReg { msr: true, reg: 0, rt }),
        0xd53be040 => return Ok(Insn::SystemReg { msr: false, reg: 1, rt }),
        0xd53be000 => return Ok(Insn::SystemReg { msr: false, reg: 2, rt }),
        // NZCV: setjmp/longjmp and every hand-written trampoline save and
        // restore the condition flags through this pair.
        0xd53b4200 => return Ok(Insn::SystemReg { msr: false, reg: 4, rt }),
        0xd51b4200 => return Ok(Insn::SystemReg { msr: true, reg: 4, rt }),
        0xd5380000 => return Ok(Insn::SystemReg { msr: false, reg: 3, rt }),
        _ => {}
    }
    // MRS of any other read-only system register (ID space, cache geometry).
    if insn & 0xfff0_0000 == 0xd530_0000 {
        return Ok(Insn::SystemReg { msr: false, reg: 250, rt: insn & 0x1f });
    }
    // TBZ / TBNZ
    if insn & 0x7e000000 == 0x36000000 {
        return Ok(Insn::Tbz {
            nonzero: (insn >> 24) & 1 == 1,
            rt: insn & 0x1f,
            bit: ((insn >> 31) << 5) | ((insn >> 19) & 0x1f),
            imm: sign_extend(((insn >> 5) & 0x3fff) as u64, 14) * 4,
        });
    }
    // ---- SIMD & FP ----
    // SIMD&FP load/store, unsigned offset (V=1, bit24=1).
    // AdvSIMD modified immediate: `movi`/`mvni` (0Q001110...). Expanded per
    // the ARM pseudocode into the 128-bit pattern the register receives.
    // Load/store exclusive and LSE atomics.
    //   exclusive: size 001000 o2 L o1 Rs o0 Rn Rt  (bits[29:24] = 001000)
    //   LSE:       size 111000 o2 L o1 Rs o0 Rn Rt  (bits[29:24] = 111000)
    let at_low = insn & 0x3f00_0000;
    if at_low == 0x0800_0000 {
        let size = (insn >> 30) & 0x3;
        let load = (insn >> 22) & 1 == 1;
        let rs = (insn >> 16) & 0x1f;
        let rn = (insn >> 5) & 0x1f;
        let rt = insn & 0x1f;
        // CAS shares this group with the exclusive accesses but sets bit21
        // and fixes bits[14:10] to 11111 (exclusive ops have bit21 clear).
        if (insn >> 21) & 1 == 1 && (insn >> 10) & 0x1f == 0x1f {
            return Ok(Insn::Cas { size, rs, rt, rn });
        }
        // `ldar`/`stlr` carry o2 (bit 23) and o0 (bit 15); every
        // exclusive form (ldxr/stxr and their a/l variants) leaves at
        // least one of them clear. They have no status register, so
        // treating them as stxr turns each release store into a no-op.
        if (insn >> 23) & 1 == 1 && (insn >> 15) & 1 == 1 {
            return Ok(Insn::AcquireRelease { load, size, rt, rn });
        }
        return Ok(Insn::Exclusive { load, size, rs, rt, rn });
    }
    // LSE atomics: same 111000 prefix as ordinary load/store register, but
    // bit21 is set. Without that guard every post-index `ldrsb`/`ldursb`
    // (which has bit21 clear) was mis-executed as an atomic RMW.
    if at_low == 0x3800_0000 && (insn >> 21) & 1 == 1 {
        return Ok(Insn::AtomicRmw {
            op: (insn >> 12) & 0xf,
            size: (insn >> 30) & 0x3,
            rs: (insn >> 16) & 0x1f,
            rt: insn & 0x1f,
            rn: (insn >> 5) & 0x1f,
        });
    }

    // Advanced SIMD modified immediate. `immh == 0` is what separates this group
    // from the shift-by-immediate encodings (SHL/USHR/SSHR/SHRN) that live next
    // to it: those all carry a non-zero immh in bits 22..19.
    if insn & 0x8f80_0400 == 0x0f00_0400 && insn & 0x00f8_0000 == 0 {
        let q = (insn >> 30) & 1 == 1;
        let op = (insn >> 29) & 1;
        let cmode = (insn >> 12) & 0xf;
        let immb = (insn >> 16) & 0x7;
        let imm5 = (insn >> 5) & 0x1f;
        let imm8 = ((immb << 5) | imm5) as u8;
        let rd = insn & 0x1f;
        if let Some((v, merge)) = advsimd_expand_imm(imm8, cmode, op, q) {
            return Ok(Insn::SimdMovi { q, rd, value: v, merge });
        }
    }

    if (insn >> 26) & 1 == 1 && insn & 0x3f000000 == 0x3d000000 {
        let size = (insn >> 30) & 0x3;
        let opc = (insn >> 22) & 0x3;
        let bytes = simd_access_bytes(size, opc)?;
        return Ok(Insn::SimdLdSt {
            store: opc & 1 == 0,
            bytes,
            pre: false,
            post: false,
            imm: ((insn >> 10) & 0xfff) as i64 * bytes as i64,
            rn: (insn >> 5) & 0x1f,
            rt: insn & 0x1f,
        });
    }
    // SIMD&FP load/store, unscaled / pre / post (imm9).
    if (insn >> 26) & 1 == 1 && insn & 0x3f200000 == 0x3c000000 {
        let size = (insn >> 30) & 0x3;
        let opc = (insn >> 22) & 0x3;
        let bytes = simd_access_bytes(size, opc)?;
        let mode = (insn >> 10) & 0x3;
        return Ok(Insn::SimdLdSt {
            store: opc & 1 == 0,
            bytes,
            pre: mode == 3,
            post: mode == 1,
            imm: sign_extend(((insn >> 12) & 0x1ff) as u64, 9),
            rn: (insn >> 5) & 0x1f,
            rt: insn & 0x1f,
        });
    }
    // SIMD&FP LDP/STP.
    if (insn >> 26) & 1 == 1 && insn & 0x3e000000 == 0x2c000000 {
        let opc = (insn >> 30) & 0x3;
        let mode = (insn >> 23) & 0x3;
        let bytes = 4u32 << opc;
        return Ok(Insn::SimdLdStPair {
            store: (insn >> 22) & 1 == 0,
            bytes,
            pre: mode == 3,
            post: mode == 1,
            imm: sign_extend(((insn >> 15) & 0x7f) as u64, 7) * bytes as i64,
            rt: insn & 0x1f,
            rt2: (insn >> 10) & 0x1f,
            rn: (insn >> 5) & 0x1f,
        });
    }
    // SMOV / UMOV (element to general-purpose register).
    let elem_key = insn & 0x3fe0fc00;
    if elem_key == 0x0e002c00 || elem_key == 0x0e003c00 {
        let imm5 = (insn >> 16) & 0x1f;
        if imm5 != 0 {
            let size = imm5.trailing_zeros();
            return Ok(Insn::SimdToGp {
                signed: elem_key == 0x0e002c00,
                wide: (insn >> 30) & 1 == 1,
                size,
                index: imm5 >> (size + 1),
                rn: (insn >> 5) & 0x1f,
                rd: insn & 0x1f,
            });
        }
    }
    // DUP Vd.T, Wn/Xn.
    if insn & 0x3fe0fc00 == 0x0e000c00 {
        let imm5 = (insn >> 16) & 0x1f;
        if imm5 != 0 {
            let size = imm5.trailing_zeros();
            return Ok(Insn::SimdDupGp {
                q: (insn >> 30) & 1 == 1,
                size,
                rn: (insn >> 5) & 0x1f,
                rd: insn & 0x1f,
            });
        }
    }
    // ADDP Dd, Vn.2D (scalar).
    if insn & 0xfffffc00 == 0x5ef1b800 {
        return Ok(Insn::SimdAddpScalar {
            rn: (insn >> 5) & 0x1f,
            rd: insn & 0x1f,
        });
    }
    // UADDL/UADDL2/SADDL.
    let widen_key = insn & 0x3f20fc00;
    if widen_key == 0x2e200000 || widen_key == 0x0e200000 {
        let size = (insn >> 22) & 0x3;
        if size <= 2 {
            return Ok(Insn::SimdWidenAdd {
                signed: widen_key == 0x0e200000,
                q: (insn >> 30) & 1 == 1,
                size,
                rn: (insn >> 5) & 0x1f,
                rm: (insn >> 16) & 0x1f,
                rd: insn & 0x1f,
            });
        }
    }
    // UMLAL / UMLAL2 / SMLAL / SMLAL2: widening multiply-add long.
    // Encoding (size=1 for .H lanes -> .S accumulator):
    //   UMLAL  Vd.4S, Vn.4H, Vm.4H   0x2e6580e0  (0 Q 1 0 1110 01 1 Rm 1001 Rn Rd)
    //   SMLAL  Vd.4S, Vn.4H, Vm.4H   0x0e6580e0  (opcode field 1000)
    //   UMLAL2 Vd.4S, Vn.8H, Vm.8H   0x6e6580e0  (Q=1)
    //   SMLAL2                       0x4e6580e0
    // This is a REAL instruction in Bionic's SIMD hash/scan loops. It used to
    // fall through to the loose FpCvtRound mask below and be mis-executed as a
    // floating-point convert, silently corrupting the accumulator and leaving
    // the loop's termination condition unsatisfied (scan ran off the VMA).
    let mull_key = insn & 0x9f20fc00;
    if mull_key == 0x0e208000 || mull_key == 0x0e20c000 {
        return Ok(Insn::SimdMulAddLong {
            unsigned: (insn >> 29) & 1 == 1,
            high: (insn >> 30) & 1 == 1,
            // 0x0e208000 = UMLAL/SMLAL (accumulate); 0x0e20c000 = UMULL/SMULL.
            accumulate: mull_key == 0x0e208000,
            size: (insn >> 22) & 0x3,
            rn: (insn >> 5) & 0x1f,
            rm: (insn >> 16) & 0x1f,
            rd: insn & 0x1f,
        });
    }
    // EXT: `0 Q 101110000 Rm 0 imm4 0 Rn Rd`. Fixed bits are 31, 29..21,
    // 15 (=0) and 10 (=0); imm4 sits at bits[14:11].
    if insn & 0xbfe08400 == 0x2e000000 {
        return Ok(Insn::SimdExt {
            q: (insn >> 30) & 1 == 1,
            rn: (insn >> 5) & 0x1f,
            rm: (insn >> 16) & 0x1f,
            rd: insn & 0x1f,
            imm: (insn >> 11) & 0xf,
        });
    }
    // REV64 / REV32 / REV16 / CNT. size = bits[23:22] (element width index).
    let rev_key = insn & 0x3f20fc00;
    let rev_op = match rev_key {
        0x0e200800 => Some(0u32), // REV64
        0x2e200800 => Some(1),    // REV32
        0x0e201800 => Some(2),    // REV16
        0x0e205800 => Some(3),    // CNT
        _ => None,
    };
    if let Some(op) = rev_op {
        return Ok(Insn::SimdRev {
            op,
            size: (insn >> 22) & 0x3,
            q: (insn >> 30) & 1 == 1,
            rn: (insn >> 5) & 0x1f,
            rd: insn & 0x1f,
        });
    }
    // ZIP1/ZIP2, UZP1/UZP2, TRN1/TRN2 (bit 21 is clear in this encoding).
    let perm_key = insn & 0x3f20fc00;
    let perm_op = match perm_key {
        0x0e003800 => 0u32, // ZIP1
        0x0e001800 => 1,    // UZP1
        0x0e002800 => 2,    // TRN1
        0x0e007800 => 3,    // ZIP2
        0x0e005800 => 4,    // UZP2
        0x0e006800 => 5,    // TRN2
        _ => 99,
    };
    if perm_op != 99 {
        return Ok(Insn::SimdPerm {
            op: perm_op,
            size: (insn >> 22) & 0x3,
            q: (insn >> 30) & 1 == 1,
            rn: (insn >> 5) & 0x1f,
            rm: (insn >> 16) & 0x1f,
            rd: insn & 0x1f,
        });
    }
    // SHL / USHR (vector, immediate).
    let shift_key = insn & 0x3f80fc00;
    if shift_key == 0x0f005400 || shift_key == 0x2f000400 {
        let immh = (insn >> 19) & 0xf;
        if immh != 0 {
            let esize = 8u32 << (31 - immh.leading_zeros());
            let imm = ((immh << 3) | ((insn >> 16) & 0x7)) as u32;
            let size = (esize / 8).trailing_zeros();
            let logical_right = shift_key == 0x2f000400;
            let shift = if logical_right {
                esize * 2 - imm
            } else {
                imm - esize
            };
            return Ok(Insn::SimdShiftImm {
                logical_right,
                size,
                q: (insn >> 30) & 1 == 1,
                imm: shift,
                rn: (insn >> 5) & 0x1f,
                rd: insn & 0x1f,
            });
        }
    }
    // SHRN / SHRN2 (vector, immediate): shift right and narrow by half.
    let shrn_key = insn & 0x3f80fc00;
    if shrn_key == 0x0f008400 {
        let immh = (insn >> 19) & 0xf;
        if immh != 0 {
            let esize = 8u32 << (31 - immh.leading_zeros());
            let imm = ((immh << 3) | ((insn >> 16) & 0x7)) as u32;
            let size = (esize / 8).trailing_zeros();
            let shift = esize * 2 - imm;
            return Ok(Insn::SimdShrn {
                q: (insn >> 30) & 1 == 1,
                size,
                imm: shift,
                rn: (insn >> 5) & 0x1f,
                rd: insn & 0x1f,
            });
        }
    }
    // USHLL/USHLL2/SSHLL/SSHLL2: shift left and widen. Same immediate-shift
    // family as SHL/SHRN; immh encodes the source element width, immb the low
    // shift bits, and shift = ((immh<<3)|immb) - esize. Bit 29 selects signed.
    if shrn_key == 0x0f00a400 || shrn_key == 0x2f00a400 {
        let immh = (insn >> 19) & 0xf;
        if immh != 0 {
            let esize = 8u32 << (31 - immh.leading_zeros());
            let imm = ((immh << 3) | ((insn >> 16) & 0x7)) as u32;
            let size = (esize / 8).trailing_zeros();
            let shift = imm - esize;
            return Ok(Insn::SimdWidenShift {
                signed: (insn >> 29) & 1 == 0,
                high: (insn >> 30) & 1 == 1,
                size,
                shift,
                rn: (insn >> 5) & 0x1f,
                rd: insn & 0x1f,
            });
        }
    }
    // Data-processing (1 source): CLZ/RBIT/REV/REV16/REV32.
    if insn & 0x7fe0_0000 == 0x5ac0_0000 {
        let op = (insn >> 10) & 0x3f;
        // Opcode order is RBIT, REV16, REV32, REV, CLZ, CLS — *not* the order
        // of the `OneSrc` enum. Mapping 0x01 to REV instead of REV16 made every
        // `rev16` do a full byte swap, which silently corrupts endianness
        // conversions (`bswap`, network headers, UTF-16 paths).
        let op = match op {
            0x00 => 1u32, // RBIT
            0x01 => 3,    // REV16
            0x02 => 4,    // REV32
            0x03 => 2,    // REV
            0x04 => 0,    // CLZ
            _ => 99,
        };
        if op != 99 {
            return Ok(Insn::OneSrc {
                op,
                sf: (insn >> 31) & 1 == 1,
                rn: (insn >> 5) & 0x1f,
                rd: insn & 0x1f,
            });
        }
    }
    // CCMP/CCMN. Bit 11 selects the 5-bit immediate over the register operand;
    // bit 30 selects CCMN (add) over CCMP (subtract). Requiring bit 11 to be
    // clear only matched the register form, so `ccmp xN, #0` — which is what
    // compilers emit for every null check — was never decoded.
    let cc_key = insn & 0x7fe0_0c00;
    if cc_key == 0x7a40_0800 || cc_key == 0x7a40_0000
        || cc_key == 0x3a40_0800 || cc_key == 0x3a40_0000
    {
        return Ok(Insn::CondCmp {
            sf: (insn >> 31) & 1 == 1,
            negate: (insn >> 30) & 1 == 0,
            imm_form: (insn >> 11) & 1 == 1,
            rm: (insn >> 16) & 0x1f,
            cond: (insn >> 12) & 0xf,
            rn: (insn >> 5) & 0x1f,
            nzcv: insn & 0xf,
        });
    }
    // ADC/ADCS/SBC/SBCS.
    let carry_key = insn & 0x7fe0_fc00;
    if matches!(
        carry_key,
        0x1a00_0000 | 0x3a00_0000 | 0x5a00_0000 | 0x7a00_0000
    ) {
        return Ok(Insn::AddSubCarry {
            sf: (insn >> 31) & 1 == 1,
            sub: carry_key & 0x4000_0000 != 0,
            set_flags: carry_key & 0x2000_0000 != 0,
            rm: (insn >> 16) & 0x1f,
            rn: (insn >> 5) & 0x1f,
            rd: insn & 0x1f,
        });
    }
    // EXTR (ROR alias).
    if insn & 0x7fa0_0000 == 0x1380_0000 {
        return Ok(Insn::Extr {
            sf: (insn >> 31) & 1 == 1,
            rm: (insn >> 16) & 0x1f,
            imm: (insn >> 10) & 0x3f,
            rn: (insn >> 5) & 0x1f,
            rd: insn & 0x1f,
        });
    }
    // Advanced SIMD copy: INS (general) / UMOV / SMOV.
    if insn & 0xbfe0_0000 == 0x0e00_0000 {
        let imm5 = (insn >> 16) & 0x1f;
        let imm4 = (insn >> 11) & 0xf;
        let (size, index) = match imm5 {
            v if v & 0xf == 0b1000 => (3u32, v >> 4),
            v if v & 0x7 == 0b100 => (2, v >> 3),
            v if v & 0x3 == 0b10 => (1, v >> 2),
            v if v & 1 == 1 => (0, v >> 1),
            _ => (4, 0),
        };
        if size < 4 {
            match imm4 {
                // `ins Vd.T[i], Rn`
                0b0011 if (insn >> 15) & 1 == 0 && (insn >> 10) & 1 == 1 => {
                    return Ok(Insn::SimdInsGeneral {
                        size,
                        index,
                        rn: (insn >> 5) & 0x1f,
                        rd: insn & 0x1f,
                    });
                }
                // `umov Wd, Vn.T[i]` (imm4 = 0b0111) and `smov` (0b0101).
                0b0111 | 0b0101 if (insn >> 15) & 1 == 0 && (insn >> 10) & 1 == 1 => {
                    return Ok(Insn::SimdMovOut {
                        signed: imm4 == 0b0101,
                        size,
                        index,
                        rn: (insn >> 5) & 0x1f,
                        rd: insn & 0x1f,
                    });
                }
                _ => {}
            }
        }
    }
    // XTN/XTN2, UADDLP/SADDLP, SSHL/USHL, ADDV.
    let narrow_key = insn & 0x3f20fc00;
    match narrow_key {
        // XTN/XTN2 share the key with SADDLP/UADDLP; the distinguishing bit is
        // bit16 (XTN has it set), NOT size. Using size==0 before hid the bug for
        // the byte form only and silently narrowed every 4s/2d pairwise add.
        0x0e202800 | 0x2e202800 => {
            let size = (insn >> 22) & 0x3;
            if (insn >> 16) & 1 == 0 {
                return Ok(Insn::SimdAddlp {
                    signed: narrow_key == 0x0e202800,
                    q: (insn >> 30) & 1 == 1,
                    size,
                    rn: (insn >> 5) & 0x1f,
                    rd: insn & 0x1f,
                });
            }
            return Ok(Insn::SimdXtn {
                q: (insn >> 30) & 1 == 1,
                size,
                rn: (insn >> 5) & 0x1f,
                rd: insn & 0x1f,
            });
        }
        0x0e204400 | 0x2e204400 => {
            return Ok(Insn::SimdUshl {
                signed: narrow_key == 0x0e204400,
                q: (insn >> 30) & 1 == 1,
                size: (insn >> 22) & 0x3,
                rn: (insn >> 5) & 0x1f,
                rm: (insn >> 16) & 0x1f,
                rd: insn & 0x1f,
            });
        }
        0x0e204000 | 0x2e204000 | 0x0e206000 | 0x2e206000 => {
            let op = match narrow_key {
                0x0e204000 => 0u32,
                0x2e204000 => 1,
                0x0e206000 => 2,
                _ => 3,
            };
            return Ok(Insn::SimdNarrow {
                op,
                q: (insn >> 30) & 1 == 1,
                size: (insn >> 22) & 0x3,
                rn: (insn >> 5) & 0x1f,
                rm: (insn >> 16) & 0x1f,
                rd: insn & 0x1f,
            });
        }
        // SMAXP/UMAXP/SMINP/UMINP: pairwise min/max. bit10 distinguishes min
        // (ac) from max (a4). NOTE: 0x0e20a800 is NOT SMINP -- it is CMLT #0,
        // which shares bits15..10 but has bit10 clear. Treating it as SMINP was
        // a silent misdecode of every `cmlt Vd, Vn, #0`.
        0x0e20ac00 | 0x2e20ac00 | 0x0e20a400 | 0x2e20a400 => {
            let op = match narrow_key {
                0x0e20a400 => 0u32, // SMAXP
                0x2e20a400 => 1,    // UMAXP
                0x0e20ac00 => 2,    // SMINP
                _ => 3,             // UMINP
            };
            return Ok(Insn::SimdPairOp {
                op,
                q: (insn >> 30) & 1 == 1,
                size: (insn >> 22) & 0x3,
                rn: (insn >> 5) & 0x1f,
                rm: (insn >> 16) & 0x1f,
                rd: insn & 0x1f,
            });
        }
        // SMAXV/UMAXV/SMINV/UMINV: horizontal reduce min/max. Shares the
        // narrow_key with CMLT/CMLE but Rm[4:0] (bits20:16) is 0b10000 (max)
        // or 0b10001 (min), whereas the compare-with-zero forms use Rm=0.
        // A real example: umaxv b2,v3.8b = 0x2e30a862.
        0x0e20a800 | 0x2e20a800 | 0x2e209800 => {
            let rm = (insn >> 16) & 0x1f;
            if rm == 0b10000 || rm == 0b10001 {
                return Ok(Insn::SimdReduceMinMax {
                    unsigned: (insn >> 29) & 1 == 1,
                    min: rm == 0b10001,
                    size: (insn >> 22) & 0x3,
                    q: (insn >> 30) & 1 == 1,
                    rn: (insn >> 5) & 0x1f,
                    rd: insn & 0x1f,
                });
            }
            // Otherwise it is a compare-with-zero form.
            let op = match narrow_key {
                0x0e20a800 => 0u32, // CMLT
                0x2e209800 => 1,    // CMLE
                _ => 3,             // CMGE
            };
            return Ok(Insn::SimdCmpZero {
                op,
                size: (insn >> 22) & 0x3,
                q: (insn >> 30) & 1 == 1,
                rn: (insn >> 5) & 0x1f,
                rd: insn & 0x1f,
            });
        }
        // CMLT/CMLE/CMGT/CMGE with #0: compare each lane against zero. These
        // carry bit11=1, bit10=0 (unlike the pairwise group above).
        0x0e208800 | 0x2e208800 => {
            let op = match narrow_key {
                0x0e208800 => 2u32, // CMGT
                _ => 3,             // CMGE
            };
            return Ok(Insn::SimdCmpZero {
                op,
                size: (insn >> 22) & 0x3,
                q: (insn >> 30) & 1 == 1,
                rn: (insn >> 5) & 0x1f,
                rd: insn & 0x1f,
            });
        }
        // ADDP (vector, three-source): pairwise add, key 0x0e20bc00.
        0x0e20bc00 => {
            return Ok(Insn::SimdAddpVec {
                q: (insn >> 30) & 1 == 1,
                size: (insn >> 22) & 0x3,
                rn: (insn >> 5) & 0x1f,
                rm: (insn >> 16) & 0x1f,
                rd: insn & 0x1f,
            });
        }
        // ADDV / SADDLV / UADDLV: horizontal add into a scalar. bit15..12=3
        // is the wide (SADDLV/UADDLV) form; 0xb is the plain ADDV form.
        0x0e203800 | 0x2e203800 => {
            return Ok(Insn::SimdAddlv {
                signed: narrow_key == 0x0e203800,
                size: (insn >> 22) & 0x3,
                rn: (insn >> 5) & 0x1f,
                rd: insn & 0x1f,
            });
        }
        0x0e20b800 => {
            // ADDV has bit20=1 and bits[19:16]=0001; ABS (three-same) shares
            // the loose key but has bit20=0, so exclude it here.
            if (insn >> 20) & 1 == 1 && ((insn >> 16) & 0xf) == 1 {
                return Ok(Insn::SimdAddv {
                    q: (insn >> 30) & 1 == 1,
                    size: (insn >> 22) & 0x3,
                    rn: (insn >> 5) & 0x1f,
                    rd: insn & 0x1f,
                });
            }
        }
        _ => {}
    }
    // TBL/TBX: table vector lookup. bits[31:21]=0e0, bit12 selects TBX,
    // bits[15:13]=number-of-tables-1, Rm is the first table register, Rn holds
    // the byte indices. Top pattern 0x0e000000 with bit21 clear.
    if insn & 0x3fe01400 == 0x0e000000 || insn & 0x3fe01400 == 0x0e001000 {
        return Ok(Insn::SimdTbl {
            tbx: (insn >> 12) & 1 == 1,
            nregs: ((insn >> 13) & 0x7) + 1,
            q: (insn >> 30) & 1 == 1,
            // Vn (bits 9:5) is the first table register; Vm (bits 20:16)
            // holds the byte indices. Getting these backwards makes every
            // lookup read index bytes out of the table and vice versa.
            table: (insn >> 5) & 0x1f,
            index: (insn >> 16) & 0x1f,
            rd: insn & 0x1f,
        });
    }
    // MOV Vd.Ts[dst], Vn.Ts[src]: bits[31:21] = 0 Q 1011100000 (Q=1),
    // bit15=0, bit10=1. imm5 (bits[20:16]) encodes (size, dst index);
    // bits[14:11] encode (src index << size).
    if insn & 0xFFE08400 == 0x6E000400 {
        let imm5 = (insn >> 16) & 0x1f;
        let imm4 = (insn >> 11) & 0xf;
        if imm5 != 0 {
            let size = imm5.trailing_zeros();
            if size <= 3 {
                let dst = imm5 >> (size + 1);
                let src = imm4 >> size;
                let max_lane = 16 >> size;
                if dst < max_lane && src < max_lane {
                    return Ok(Insn::SimdMovElem {
                        size,
                        dst,
                        src,
                        rn: (insn >> 5) & 0x1f,
                        rd: insn & 0x1f,
                    });
                }
            }
        }
    }
    // DUP Vd.T, Vn.T[index]: bits[15:10]=000001, imm5 in bits[20:16]
    // encodes (element size, index).
    if insn & 0x3fe0fc00 == 0x0e000400 {
        let imm5 = (insn >> 16) & 0x1f;
        if imm5 != 0 {
            let size = imm5.trailing_zeros();
            let q = (insn >> 30) & 1 == 1;
            // size 11 (64-bit lane) exists only for the Q=1 (2D) form.
            if size <= 2 || (size == 3 && q) {
                return Ok(Insn::SimdDupElem {
                    q,
                    size,
                    index: imm5 >> (size + 1),
                    rn: (insn >> 5) & 0x1f,
                    rd: insn & 0x1f,
                });
            }
        }
    }
    // SIMD load/store with a scaled register offset:
    //   size 111 1 00 opc 1 Rm option S 10 Rn Rt
    // `str s0, [x0, x3, lsl #2]` shows up in libc's memcpy/memmove paths.
    if insn & 0x3f20_0c00 == 0x3c20_0800 {
        let size = (insn >> 30) & 0x3;
        let opc = (insn >> 22) & 0x3;
        {
            let option = (insn >> 13) & 0x7;
            let scaled = (insn >> 12) & 1 == 1;
            return Ok(Insn::SimdLdStReg {
                store: opc & 1 == 0,
                // opc 2/3 are the 128-bit `q` forms (`str q0, [x0, x3]`).
                bytes: if opc >= 2 { 16 } else { 1u32 << size },
                // S selects "shift by the access size"; without it the register
                // is used unscaled, and `option` only says how to extend it.
                shift: if scaled { if opc >= 2 { 4 } else { size } } else { 0 },
                extend: option,
                rn: (insn >> 5) & 0x1f,
                rm: (insn >> 16) & 0x1f,
                rt: insn & 0x1f,
            });
        }
    }

    // LD1..LD4 / ST1..ST4 (multiple structures). The layout is
    //   bits 29..24 = 001100, bit 23 = post-index, bit 22 = load,
    //   bits 20..16 = Rm, bits 15..12 = opcode, bits 11..10 = size.
    // Getting the load bit wrong makes a store silently execute as a load,
    // and dropping the writeback leaves `ld1 {v1.16b}, [x2], #16` spinning
    // on the same address forever -- which is exactly what strnlen did.
    if insn & 0x3f00_0000 == 0x0c00_0000 {
        let opcode = (insn >> 12) & 0xf;
        let n = match opcode {
            0b0111 | 0b1010 | 0b0110 | 0b0010 => 1u32,
            0b1000 => 2, // LD2
            0b0100 => 3, // LD3
            0b0000 => 4, // LD4
            _ => 0,
        };
        // 0b1010/0b0110/0b0010 are the "one type, N registers" forms of LD1.
        let n = match opcode {
            0b1010 => 2,
            0b0110 => 3,
            0b0010 => 4,
            _ => n,
        };
        if n != 0 {
            return Ok(Insn::SimdLdN {
                n,
                q: (insn >> 30) & 1 == 1,
                size: (insn >> 10) & 0x3,
                store: (insn >> 22) & 1 == 0,
                post: (insn >> 23) & 1 == 1,
                rm: (insn >> 16) & 0x1f,
                rn: (insn >> 5) & 0x1f,
                rt: insn & 0x1f,
                // LD2/LD3/LD4 interleave elements across the n registers;
                // LD1 with 2..4 registers fills them contiguously.
                interleave: matches!(opcode, 0b1000 | 0b0100 | 0b0000),
            });
        }
    }
    // LD1R: load one element, replicate to all lanes. e.g.
    // ld1r {v3.4s}, [x9], #4 = 0x4ddfc923. top bits 0x0d/0x4d, opcode[15:12]=0xc.
    if insn & 0x3f000000 == 0x0d000000 && (insn >> 12) & 0xf == 0xc {
        return Ok(Insn::SimdLd1R {
            q: (insn >> 30) & 1 == 1,
            size: (insn >> 10) & 0x3,
            post: (insn >> 23) & 1 == 1,
            rm: (insn >> 16) & 0x1f,
            rn: (insn >> 5) & 0x1f,
            rt: insn & 0x1f,
        });
    }
    // LD1/ST1 single-element structure: {Vt.T}[index], [Xn], #imm.
    // [31]=0, [30]=Q, [29:24]=001101, [23]=post, [22]=L, [21:16]=Rm,
    // [15:10]=imm6, [9:5]=Rn, [4:0]=Rt. `imm6` encodes (size, index_low).
    if insn & 0xbf000000 == 0x0d000000 {
        let imm6 = (insn >> 10) & 0x3f;
        let valid = (imm6 <= 0x07)
            || imm6 == 0x10 || imm6 == 0x12 || imm6 == 0x14 || imm6 == 0x16
            || imm6 == 0x20 || imm6 == 0x21 || imm6 == 0x24;
        if valid {
            let mut size = (imm6 >> 4) & 0x3;
            if size == 2 && imm6 & 1 == 1 {
                size = 3; // .d uses imm6=0x21
            }
            let qflag = (insn >> 30) & 1;
            let index = ((imm6 & 7) >> size) | (qflag << (3 - size));
            return Ok(Insn::SimdLd1Elem {
                load: (insn >> 22) & 1 == 1,
                size,
                index,
                post: (insn >> 23) & 1 == 1,
                rm: (insn >> 16) & 0x1f,
                rn: (insn >> 5) & 0x1f,
                rt: insn & 0x1f,
            });
        }
    }
    // CMEQ Vd.T, Vn.T, #0.
    if insn & 0x3f3ffc00 == 0x0e209800 {
        return Ok(Insn::SimdCmeqZero {
            size: (insn >> 22) & 0x3,
            q: (insn >> 30) & 1 == 1,
            rn: (insn >> 5) & 0x1f,
            rd: insn & 0x1f,
        });
    }
    // Integer three-same: ADD/SUB/CMEQ/MUL.
    let three_key = insn & 0x3f20fc00;
    let three_op = match three_key {
        0x0e208400 => 0u32,
        0x2e208400 => 1,
        0x2e208c00 => 6,  // CMEQ (register)
        0x0e208c00 => 21, // CMTST: lane = (Vn & Vm) != 0 ? all ones : 0
        0x0e209c00 => 9,
        0x0e209400 => 20, // MLA (multiply-add): Vd = Vd + Vn*Vm, e.g. 0x4ea39482
        0x0e203c00 => 10, // CMGE
        0x0e203400 => 11, // CMGT
        0x2e203400 => 7,  // CMHI
        0x2e203c00 => 8,  // CMHS
        0x2e206c00 => 16, // UMIN
        0x6e206c00 => 16, // UMIN (Q=1 variant, masked away by three_key)
        0x2e206400 => 17, // UMAX
        0x6e206400 => 17, // UMAX
        0x0e206c00 => 18, // SMIN
        0x4e206c00 => 18, // SMIN
        0x0e206400 => 19, // SMAX
        0x4e206400 => 19, // SMAX
        _ => 99,
    };
    if three_op != 99 {
        return Ok(Insn::SimdThree {
            op: three_op,
            size: (insn >> 22) & 0x3,
            q: (insn >> 30) & 1 == 1,
            rn: (insn >> 5) & 0x1f,
            rm: (insn >> 16) & 0x1f,
            rd: insn & 0x1f,
        });
    }
    // Logical three-same. With opcode 0b00011 the pair (U, size<1:0>) picks
    // the operation, and the four logical ops all work on byte lanes:
    //   size 00 -> AND / EOR     size 01 -> BIC / BSL
    //   size 10 -> ORR / BIT     size 11 -> ORN / BIF
    if insn & 0x1f20_0c00 == 0x0e20_0c00 {
        let u = (insn >> 29) & 1;
        let sz = (insn >> 22) & 0x3;
        let op = match (u, sz) {
            (0, 0) => 2u32,  // AND
            (1, 0) => 4,     // EOR
            (0, 1) => 5,     // BIC
            (1, 1) => 13,    // BSL
            (0, 2) => 3,     // ORR
            (1, 2) => 14,    // BIT
            (0, _) => 12,    // ORN
            (_, _) => 15,    // BIF
        };
        return Ok(Insn::SimdThree {
            op,
            size: 0,
            q: (insn >> 30) & 1 == 1,
            rn: (insn >> 5) & 0x1f,
            rm: (insn >> 16) & 0x1f,
            rd: insn & 0x1f,
        });
    }
    // Extended ARMv8.0 AdvSIMD ops used by Bionic's string/memory/math code.
    // All masks were verified to hit ONLY previously-failing words in the
    // 271422-word corpus from real linker64/libc.so/init (zero regressions).
    let q = (insn >> 30) & 1 == 1;
    let sz = (insn >> 22) & 0x3;
    let rn = (insn >> 5) & 0x1f;
    let rm = (insn >> 16) & 0x1f;
    let rd = insn & 0x1f;
    let imm12 = (insn >> 16) & 0xfff;
    // 3-same family: [31]=0, [28:24]=01110, [21]=1, opcode in [15:11].
    let three = insn & 0x9f20fc00;
    if three == 0x0e201000 {
        // UADDW (Q=0) / UADDW2 (Q=1)
        return Ok(Insn::SimdV8 { op: 0, size: sz, q, rn, rm, rd, imm: 0, aux: q as u32 });
    }
    if three == 0x0e202000 {
        // USUBL (Q=0) / USUBL2 (Q=1)
        return Ok(Insn::SimdV8 { op: 1, size: sz, q, rn, rm, rd, imm: 0, aux: q as u32 });
    }
    if three == 0x0e203000 {
        // USUBW (Q=0)
        return Ok(Insn::SimdV8 { op: 1, size: sz, q, rn, rm, rd, imm: 0, aux: 2 });
    }
    if three == 0x0e209400 {
        // MLS
        return Ok(Insn::SimdV8 { op: 4, size: sz, q, rn, rm, rd, imm: 0, aux: 0 });
    }
    if three == 0x0e205800 {
        // MVN (NOT)
        return Ok(Insn::SimdV8 { op: 5, size: 0, q, rn, rm: 0, rd, imm: 0, aux: 0 });
    }
    if three == 0x0e20b800 {
        // bit29 selects ABS (0, `0x4e_...`) vs NEG (1, `0x6e_...`).
        let is_abs = (insn >> 29) & 1 == 0;
        return Ok(Insn::SimdV8 {
            op: if is_abs { 15 } else { 6 },
            size: sz,
            q,
            rn,
            rm: 0,
            rd,
            imm: 0,
            aux: 0,
        });
    }
    if three == 0x0e204800 && sz == 2 {
        // CLZ (vector, 32-bit lanes)
        return Ok(Insn::SimdV8 { op: 7, size: 2, q, rn, rm: 0, rd, imm: 0, aux: 0 });
    }
    if three == 0x0e20e000 {
        // PMULL (Q=0) / PMULL2 (Q=1). The size field selects the lane form:
        // 0 => 8B->8H (eight 8x8->16 products), 3 => 1D->1Q (64x64->128).
        return Ok(Insn::SimdV8 {
            op: 8,
            size: (insn >> 22) & 3,
            q,
            rn,
            rm,
            rd,
            imm: 0,
            aux: q as u32,
        });
    }
    if three == 0x0e20f800 {
        // FNEG (vector)
        return Ok(Insn::SimdV8 { op: 9, size: sz, q, rn, rm: 0, rd, imm: 0, aux: 0 });
    }
    // PMULL2 has bit30=Q=1 already in `three` since [31]=0,[30]=Q -> mask includes bit30?
    // three mask 0x9f20fc00 clears bit30, so PMULL2 (0x4ee4e000) also hits 0x0e20e000 with Q=1.
    // Narrow / pairwise family: [31:30]=0Q, [28:24]=01110, [21]=1, [20:16]=00001.
    let narrow = insn & 0x3f3ffc00;
    if narrow == 0x2e214800 {
        // UQXTN (Q=0) / UQXTN2 (Q=1)
        return Ok(Insn::SimdV8 { op: 2, size: sz, q, rn, rm: 0, rd, imm: 0, aux: q as u32 });
    }
    if narrow == 0x2e206800 {
        // UADALP
        return Ok(Insn::SimdV8 { op: 3, size: sz, q: true, rn, rm: 0, rd, imm: 0, aux: 0 });
    }
    // Shift-by-immediate family: [31]=0, [28]=0, [27:24]=1111, [23]=0, [10]=1,
    // opcode in [15:11], immh:immb = [22:16]; guard immh != 0 (else MOVI).
    let shift_key = insn & 0xbf80fc00;
    let immh = (insn >> 19) & 0xf;
    if immh != 0 {
        // `imm` must be the 7-bit immh:immb (bits[22:16]); the upper bits of
        // `imm12` (bits[27:23]) are opcode/U bits and would corrupt `sh = 2*e - imm`.
        let imm7 = imm12 & 0x7f;
        if shift_key == 0x0f000400 {
            return Ok(Insn::SimdV8 { op: 11, size: 0, q, rn, rm: 0, rd, imm: imm7, aux: 0 });
        }
        if shift_key == 0x2f004400 {
            return Ok(Insn::SimdV8 { op: 12, size: 0, q, rn, rm: 0, rd, imm: imm7, aux: 0 });
        }
        if shift_key == 0x2f005400 {
            return Ok(Insn::SimdV8 { op: 13, size: 0, q, rn, rm: 0, rd, imm: imm7, aux: 0 });
        }
    }
    // UCVTF (scalar u64 -> f64): 0x7e61d800, mask 0xbffffc00 val 0x3e61d800
    if insn & 0xbffffc00 == 0x3e61d800 {
        return Ok(Insn::SimdV8 { op: 10, size: 1, q: true, rn, rm: 0, rd, imm: 0, aux: 0 });
    }
    // MOV lane -> scalar FP (Hd/Sd/Bd, Vn.T[index]): 0x5e000400, mask 0xffe0fd48
    if insn & 0xffe0fd48 == 0x5e000400 {
        let imm5 = (insn >> 16) & 0x1f;
        let (size, index) = if imm5 & 1 == 1 {
            (0u32, imm5 >> 1)       // B
        } else if imm5 & 3 == 2 {
            (1u32, imm5 >> 2)       // H
        } else {
            (2u32, imm5 >> 3)       // S
        };
        return Ok(Insn::SimdV8 { op: 14, size, q: true, rn, rm: 0, rd, imm: index, aux: 0 });
    }

    // Scalar FP conditional select / compare and FNMUL / FABD (ARMv8.0).
    // Fixed bits: [31:29]=000, [28:24]=11110, [23]=0, [21]=1; type in bit22.
    // These appear in Bionic's libm/math and string routines.
    if insn & 0x1fa00c00 == 0x1e200c00 {
        return Ok(Insn::FpCondSel {
            sf: (insn >> 22) & 1 == 1,
            cond: (insn >> 12) & 0xf,
            rn: (insn >> 5) & 0x1f,
            rm: (insn >> 16) & 0x1f,
            rd: insn & 0x1f,
        });
    }
    if insn & 0x1fa00c00 == 0x1e200400 {
        return Ok(Insn::FpCondCmp {
            sf: (insn >> 22) & 1 == 1,
            cond: (insn >> 12) & 0xf,
            nzcv: insn & 0x1f,
            rn: (insn >> 5) & 0x1f,
            rm: (insn >> 16) & 0x1f,
        });
    }
    if insn & 0x1fa0fc00 == 0x1e208800 {
        return Ok(Insn::FpBin {
            op: 6, // FNMUL
            sf: (insn >> 22) & 1 == 1,
            rn: (insn >> 5) & 0x1f,
            rm: (insn >> 16) & 0x1f,
            rd: insn & 0x1f,
        });
    }
    if insn & 0xffa0fc00 == 0x7ea0d400 {
        return Ok(Insn::FpBin {
            op: 7, // FABD
            sf: (insn >> 22) & 1 == 1,
            rn: (insn >> 5) & 0x1f,
            rm: (insn >> 16) & 0x1f,
            rd: insn & 0x1f,
        });
    }
    // Scalar FP: FMOV (GP), FMOV (imm), FMOV (reg), conversions.
    // FP data-processing (1 source) uses bits[31:21] and bits[15:10] for the
    // opcode, while bits[20:16] distinguish FMOV/FABS/FNEG/FSQRT/FRINT*.
    // Keep bits[31:16] + bits[15:10] to separate all of them exactly.
    let fp_key = insn & 0xfffffc00;
    let fp2_key = insn & 0xff60fc00;
    if fp2_key == 0x1e202800 || fp2_key == 0x1e602800
        || fp2_key == 0x1e203800 || fp2_key == 0x1e603800
        || fp2_key == 0x1e200800 || fp2_key == 0x1e600800
        || fp2_key == 0x1e201800 || fp2_key == 0x1e601800
        || fp2_key == 0x1e204800 || fp2_key == 0x1e604800
        || fp2_key == 0x1e205800 || fp2_key == 0x1e605800
    {
        let op = match fp2_key {
            0x1e202800 | 0x1e602800 => 0,
            0x1e203800 | 0x1e603800 => 1,
            0x1e200800 | 0x1e600800 => 2,
            0x1e201800 | 0x1e601800 => 3,
            0x1e204800 | 0x1e604800 => 4,
            _ => 5,
        };
        return Ok(Insn::FpBin {
            op,
            sf: fp2_key & 0x0040_0000 != 0,
            rn: (insn >> 5) & 0x1f,
            rm: (insn >> 16) & 0x1f,
            rd: insn & 0x1f,
        });
    }
    let gpmov_key = insn & 0xfffffc00;
    if gpmov_key == 0x1e260000 || gpmov_key == 0x1e270000
        || gpmov_key == 0x9e660000 || gpmov_key == 0x9e670000
    {
        let to_gp = gpmov_key == 0x1e260000 || gpmov_key == 0x9e660000;
        return Ok(Insn::FpGp {
            to_gp,
            sf: gpmov_key & 0x8000_0000 != 0,
            rn: (insn >> 5) & 0x1f,
            rd: insn & 0x1f,
        });
    }
    let fpimm_key = insn & 0xffe01c00;
    if fpimm_key == 0x1e201000 || fpimm_key == 0x1e601000 {
        return Ok(Insn::FpMovImm {
            sf: fpimm_key == 0x1e601000,
            imm8: (insn >> 13) & 0xff,
            rd: insn & 0x1f,
        });
    }
    if fp_key == 0x1e204000 || fp_key == 0x1e604000 {
        return Ok(Insn::FpMovReg {
            sf: fp_key == 0x1e604000,
            rn: (insn >> 5) & 0x1f,
            rd: insn & 0x1f,
        });
    }
    // FCMP/FCMPE: bit22 = double, bit4 = E, bit3 = compare-with-zero.
    if insn & 0xffa0fc07 == 0x1e202000 {
        return Ok(Insn::FpCmp {
            sf: (insn >> 22) & 1 == 1,
            zero: (insn >> 3) & 1 == 1,
            rn: (insn >> 5) & 0x1f,
            rm: (insn >> 16) & 0x1f,
        });
    }
    let prec_key = insn & 0xfffffc00;
    if prec_key == 0x1e22c000 || prec_key == 0x1e624000 {
        return Ok(Insn::FpCvtPrec {
            to_double: prec_key == 0x1e22c000,
            rn: (insn >> 5) & 0x1f,
            rd: insn & 0x1f,
        });
    }
    let unary_op = match fp_key {
        0x1e20c000 | 0x1e60c000 => Some(0u32),
        0x1e214000 | 0x1e614000 => Some(1),
        0x1e21c000 | 0x1e61c000 => Some(2),
        _ => None,
    };
    if let Some(op) = unary_op {
        return Ok(Insn::FpUnary {
            op,
            sf: fp_key == 0x1e60c000 || fp_key == 0x1e614000 || fp_key == 0x1e61c000,
            rn: (insn >> 5) & 0x1f,
            rd: insn & 0x1f,
        });
    }
    // FRINT* scalar FP rounding: mode encoded in bits[23:16] with the
    // 0x1e_4xxx(S) / 0x1e_6xxx(D) prefixes.
    let round_mode = match fp_key {
        0x1e244000 | 0x1e644000 => Some(0u32), // FRINTN (ties even)
        0x1e24c000 | 0x1e64c000 => Some(1),    // FRINTP (+inf)
        0x1e254000 | 0x1e654000 => Some(2),    // FRINTM (-inf)
        0x1e25c000 | 0x1e65c000 => Some(3),    // FRINTZ (toward zero)
        0x1e264000 | 0x1e664000 => Some(4),    // FRINTA (ties away)
        0x1e274000 | 0x1e674000 => Some(5),    // FRINTX
        0x1e27c000 | 0x1e67c000 => Some(5),    // FRINTI
        _ => None,
    };
    if let Some(mode) = round_mode {
        return Ok(Insn::FpRound {
            mode,
            sf: (fp_key >> 22) & 1 == 1,
            rn: (insn >> 5) & 0x1f,
            rd: insn & 0x1f,
        });
    }
    // Int <-> FP conversions (exact encodings; Rn/Rd in the low 10 bits).
    let cvt_key = insn & 0xfffffc00;
    let cvt = match cvt_key {
        0x1e220000 => Some((0u32, false, false, 0u32)),
        0x1e230000 => Some((1, false, false, 0)),
        0x9e220000 => Some((0, true, false, 0)),
        0x9e230000 => Some((1, true, false, 0)),
        0x1e620000 => Some((0, false, true, 0)),
        0x1e630000 => Some((1, false, true, 0)),
        0x9e620000 => Some((0, true, true, 0)),
        0x9e630000 => Some((1, true, true, 0)),
        0x1e780000 => Some((2, false, true, 0)),
        0x1e790000 => Some((3, false, true, 0)),
        0x9e780000 => Some((2, true, true, 0)),
        0x9e790000 => Some((3, true, true, 0)),
        0x1e380000 => Some((2, false, false, 0)),
        0x1e390000 => Some((3, false, false, 0)),
        0x9e380000 => Some((2, true, false, 0)),
        0x9e390000 => Some((3, true, false, 0)),
        _ => None,
    };
    if let Some((op, sf, double, shift)) = cvt {
        return Ok(Insn::FpCvt {
            op,
            sf,
            double,
            shift,
            rn: (insn >> 5) & 0x1f,
            rd: insn & 0x1f,
        });
    }
    // FCVT FP->integer with all rounding modes. The `cvt` table above only
    // handled toward-zero (0x38/0x39); libunwindstack's size computations use
    // fcvtpu (0x29, round toward +inf), which used to decode as Invalid and
    // derailed init's abort path. hi = bits[23:16] of the key encodes the
    // rounding mode and signedness (see AArch64 FCVT-to-int encoding).
    let cvt_key = insn & 0xfffffc00;
    let hi = (cvt_key >> 16) & 0xff;
    // Single-precision keys are 0x2x/0x3x; double-precision keys are 0x6x/0x7x
    // (the type bit shifts the high nibble by 4). Normalize to the low form.
    let lo = if hi >= 0x60 { hi - 0x40 } else { hi };
    // Guard with bits[15:10]==0: a real FCVT FP->int has its opcode fixed to
    // 0b100000 in bits[20:15] (bits[15:10] are zero). Without this, SIMD
    // multiply-long instructions such as UMLAL (0x2e6580e0, bits[15:10]=0x20)
    // were mis-decoded as FCVTAU and silently corrupted Bionic's SIMD loops.
    if insn & 0x7fa2_fc00 == 0x1e20_0000
        && matches!(lo, 0x20 | 0x21 | 0x24 | 0x25 | 0x28 | 0x29 | 0x30 | 0x31)
        && (insn >> 10) & 0x3f == 0
    {
        let (mode, unsigned) = match lo {
            0x20 => (1, false), // FCVTNS
            0x21 => (1, true),  // FCVTNU
            0x24 => (4, false), // FCVTAS (ties even)
            0x25 => (4, true),  // FCVTAU
            0x28 => (2, false), // FCVTPS
            0x29 => (2, true),  // FCVTPU
            0x30 => (3, false), // FCVTMS
            _ => (3, true),     // FCVTMU
        };
        return Ok(Insn::FpCvtRound {
            mode,
            unsigned,
            sf: (insn >> 31) & 1 == 1,
            double: (insn >> 22) & 1 == 1,
            rn: (insn >> 5) & 0x1f,
            rd: insn & 0x1f,
        });
    }
    // Fixed-point conversions (imm5 in bits 20..16).
    let fixed_key = insn & 0xffe0fc00;
    let fixed = match fixed_key {
        0x1e00f800 => Some((false, false)),
        0x9e00f800 => Some((true, false)),
        0x1e40f800 => Some((false, true)),
        0x9e40f800 => Some((true, true)),
        _ => None,
    };
    if let Some((sf, double)) = fixed {
        return Ok(Insn::FpCvt {
            op: 0,
            sf,
            double,
            shift: (insn >> 16) & 0x1f,
            rn: (insn >> 5) & 0x1f,
            rd: insn & 0x1f,
        });
    }
    Err(InterpError::InvalidInstruction(insn))
}

fn simd_access_bytes(size: u32, opc: u32) -> Result<u32, InterpError> {
    if opc & 2 != 0 {
        if size == 0 {
            Ok(16)
        } else {
            Err(InterpError::Unsupported("SIMD load/store with bad size"))
        }
    } else {
        Ok(1u32 << size)
    }
}

fn width_mask(sf: bool) -> u64 {
    if sf {
        u64::MAX
    } else {
        0xffff_ffff
    }
}

fn truncate(v: u64, sf: bool) -> u64 {
    v & width_mask(sf)
}

fn sign_bit(v: u64, sf: bool) -> bool {
    v & (1u64 << (if sf { 63 } else { 31 })) != 0
}

fn apply_shift(val: u64, shift: u32, amount: u32, sf: bool) -> u64 {
    let bits = if sf { 64 } else { 32 };
    let m = width_mask(sf);
    let v = val & m;
    let amount = amount & (bits - 1);
    match shift {
        0 => {
            if amount == 0 {
                v
            } else {
                (v << amount) & m
            }
        }
        1 => v >> amount,
        2 => {
            let sv = if sf { v as i64 } else { (v as u32 as i32) as i64 };
            ((sv >> amount) as u64) & m
        }
        _ => {
            if amount == 0 {
                v
            } else {
                ((v >> amount) | (v << (bits - amount))) & m
            }
        }
    }
}

fn set_add_sub_flags(cpu: &mut Cpu, a: u64, b: u64, result: u64, sub: bool, sf: bool) {
    let m = width_mask(sf);
    let sign = 1u64 << (if sf { 63 } else { 31 });
    let a = a & m;
    let b = b & m;
    let r = result & m;
    cpu.z = r == 0;
    cpu.n = r & sign != 0;
    if sub {
        cpu.c = a >= b;
        cpu.v = ((a ^ b) & (a ^ r) & sign) != 0;
    } else {
        let sum = a as u128 + b as u128;
        cpu.c = if sf { sum > u64::MAX as u128 } else { sum > 0xffff_ffff };
        cpu.v = ((a ^ r) & (b ^ r) & sign) != 0;
    }
}

/// Bitfield extract/insert for UBFM (2), SBFM (0) and BFM (1).
fn bitfield_value(sf: bool, opc: u32, immr: u32, imms: u32, src: u64, dst: u64) -> u64 {
    let bits = if sf { 64 } else { 32 };
    let m = width_mask(sf);
    let immr = immr & (bits - 1);
    let imms = imms & (bits - 1);
    let v = src & m;
    // Two layouts:
    //   imms >= immr -> bits [imms:immr] of the source, right aligned.
    //   imms <  immr -> the low (imms+1) bits, moved up by (bits - immr).
    //                  This is what UBFIZ/SBFIZ/BFI encode (#lsb, #width), and
    //                  getting it wrong shifts a field by the wrong amount.
    if imms >= immr {
        let width = imms - immr + 1;
        let field = (v >> immr) & if width >= bits { m } else { (1u64 << width) - 1 };
        return match opc {
            2 => field, // UBFM
            0 => (sign_extend(field, width as u32) as u64) & m, // SBFM
            // BFM: replace the low `width` bits of the destination.
            _ => {
                let keep = if width >= bits { 0 } else { !((1u64 << width) - 1) };
                (dst & keep & m) | field
            }
        };
    }
    let width = imms + 1;
    let shift = bits - immr;
    let field = (v & ((1u64 << width) - 1)) & m;
    match opc {
        2 => (field << shift) & m, // UBFIZ
        // SBFIZ: sign-extend the inserted field so the upper bits fill in.
        0 => (((sign_extend(field, width as u32) as u64) << shift) & m),
        // BFI: insert into the destination, keeping everything else.
        _ => {
            let mask = ((1u64 << width) - 1) << shift;
            (dst & !mask & m) | ((field << shift) & mask)
        }
    }
}

/// ARM `DecodeBitMasks` for logical-immediate instructions (AND/ORR/EOR/ANDS
/// with N:immr:imms). Returns the replicated/rotated immediate.
/// Expand an AdvSIMD modified immediate (`cmode`/`op`) into the 128-bit value
/// stored by `movi`.
///
/// The encoding is a table, not a formula: `cmode<3:1>` selects the element
/// width and the left shift, `cmode<0>` picks between the two shifts of a pair
/// and `op` complements the result (`mvni`). Getting this wrong is silent —
/// `movi v0.2s, #1` decodes through `cmode = 0` and must produce
/// `0x0000_0001_0000_0001`, not a byte-replicated pattern.
fn advsimd_expand_imm(imm8: u8, cmode: u32, op: u32, q: bool) -> Option<(u128, u8)> {
    let imm = imm8 as u128;

    // Repeat a `bits`-wide pattern until the register is full.
    fn replicate(pattern: u128, bits: u32) -> u128 {
        let mut out = 0u128;
        let mut i = 0u32;
        while i < 128 / bits {
            out |= pattern << (i * bits);
            i += 1;
        }
        out
    }

    // VFPExpandImm for the FMOV (vector, immediate) forms.
    fn vfp_f32(imm8: u8) -> u32 {
        let sign = ((imm8 >> 7) & 1) as u32;
        let b6 = ((imm8 >> 6) & 1) as u32;
        let exp = if b6 == 1 { 0x7c } else { 0x80 } | ((imm8 as u32 >> 4) & 0x3);
        let frac = ((imm8 as u32) & 0xf) << 19;
        (sign << 31) | (exp << 23) | frac
    }
    fn vfp_f64(imm8: u8) -> u64 {
        let sign = ((imm8 >> 7) & 1) as u64;
        let b6 = ((imm8 >> 6) & 1) as u64;
        let exp = if b6 == 1 { 0x3fc } else { 0x400 } | ((imm8 as u64 >> 4) & 0x3);
        let frac = ((imm8 as u64) & 0xf) << 48;
        (sign << 63) | (exp << 52) | frac
    }

    let (value, merge): (u128, u8) = match cmode {
        // 0000..0111: 32-bit lanes, LSL #0/#8/#16/#24. Even cmode is
        // MOVI/MVNI, odd cmode is ORR/BIC (op selects the direction).
        0..=7 => {
            let shift = (cmode >> 1) * 8;
            let pattern = (imm << shift) & 0xffff_ffff;
            let pattern = replicate(pattern, 32);
            if cmode & 1 == 0 {
                if op == 0 { (pattern, 0) } else { (!pattern, 0) }
            } else if op == 0 {
                (pattern, 1)
            } else {
                (pattern, 2)
            }
        }
        // 1000/1001: 16-bit lanes, LSL #0; 1010/1011: 16-bit lanes, LSL #8.
        8..=11 => {
            let shift = if cmode >= 10 { 8 } else { 0 };
            let pattern = (imm << shift) & 0xffff;
            let pattern = replicate(pattern, 16);
            if cmode & 1 == 0 {
                if op == 0 { (pattern, 0) } else { (!pattern, 0) }
            } else if op == 0 {
                (pattern, 1)
            } else {
                (pattern, 2)
            }
        }
        // 1100/1101: MOVI/MVNI 32-bit with "modified shift left" (MSL):
        // the bits shifted in are ones, i.e. `(imm8 << shift) | (2^shift - 1)`.
        12 | 13 => {
            let shift = if cmode == 12 { 8 } else { 16 };
            let pattern = ((imm << shift) | ((1u128 << shift) - 1)) & 0xffff_ffff;
            let pattern = replicate(pattern, 32);
            if op == 0 { (pattern, 0) } else { (!pattern, 0) }
        }
        // 1110: op=0 MOVI 16B byte broadcast; op=1 MOVI 2D with an 8-bit
        // pattern expanded so each bit becomes a full 0x00/0xff byte.
        14 => {
            if op == 0 {
                (replicate(imm & 0xff, 8), 0)
            } else {
                let mut byte_pattern = 0u128;
                for i in 0..8 {
                    if (imm8 >> i) & 1 == 1 {
                        byte_pattern |= 0xffu128 << (i * 8);
                    }
                }
                let full = byte_pattern | (byte_pattern << 64);
                (full, 0)
            }
        }
        // 1111: FMOV (vector, immediate). op=0 is 4S, op=1 is 2D.
        _ => {
            if op == 0 {
                (replicate(vfp_f32(imm8) as u128, 32), 0)
            } else {
                if !q {
                    return None;
                }
                let lane = vfp_f64(imm8) as u128;
                (lane | (lane << 64), 0)
            }
        }
    };
    Some((value, merge))
}

fn decode_bitmask_immediate(sf: bool, n: u32, imms: u32, immr: u32) -> u64 {
    let width = if sf { 64u32 } else { 32 };
    let x = ((n as u64) << 6) | ((!imms as u64) & 0x3f);
    let len = if x == 0 { 0 } else { 63 - x.leading_zeros() };
    if len < 1 || len > 6 {
        return 0;
    }
    let esize = 1u32 << len;
    let levels = esize - 1;
    let s = imms & levels;
    if s == levels {
        return 0;
    }
    let r = immr & levels;
    let elem_mask = if esize >= 64 { u64::MAX } else { (1u64 << esize) - 1 };
    let welem = if s + 1 >= esize {
        elem_mask
    } else {
        (1u64 << (s + 1)) - 1
    };
    // Rotate *within the element*, then replicate the element across the
    // register. Rotating across the full width (as opposed to esize) is the
    // classic DecodeBitMasks bug.
    let rotated = if r == 0 {
        welem
    } else {
        ((welem >> r) | (welem << (esize - r))) & elem_mask
    };
    let mut wmask = 0u64;
    let mut e = 0u32;
    while e < width {
        wmask |= rotated << e;
        e += esize;
    }
    wmask & width_mask(sf)
}

fn read_reg(cpu: &Cpu, reg: u8, sf: bool) -> u64 {
    if reg == 31 {
        return cpu.sp;
    }
    let val = cpu.x[reg as usize];
    if sf { val } else { val & 0xffff_ffff }
}

fn write_reg(cpu: &mut Cpu, reg: u8, val: u64, sf: bool) {
    if reg == 31 {
        cpu.sp = if sf { val } else { val & 0xffff_ffff };
        return;
    }
    cpu.x[reg as usize] = if sf { val } else { val & 0xffff_ffff };
}

/// Read a general-purpose register in an encoding where 31 means **XZR**.
///
/// AArch64 only treats register 31 as SP in a handful of forms (add/sub
/// immediate, load/store base, extended-register add/sub). Everywhere else —
/// shifted-register data processing, multiply, bitfield, conditional select,
/// load/store data and index registers — encoding 31 is the zero register, so
/// `NEG Xd, Xm` (`SUB Xd, XZR, Xm`) and `MOV Xd, XZR` must read 0, not SP.
/// ARM FP->integer conversion saturates at the destination type bounds and maps
/// NaN to 0. `value` is already rounded to an integer.
fn fp_to_int_saturated(value: f64, unsigned: bool, sf: bool) -> u64 {
    if value.is_nan() {
        return 0;
    }
    if unsigned {
        let max = if sf { u64::MAX } else { u32::MAX as u64 };
        if value <= 0.0 {
            0
        } else if value >= max as f64 {
            max
        } else {
            value as u64
        }
    } else {
        let min = if sf { i64::MIN as f64 } else { i32::MIN as f64 };
        // For sf=false the upper bound is i32::MAX; fp_to_int_saturated is
        // applied before write_xzr(sf=false), so clamp to 32-bit signed here.
        let max = if sf { i64::MAX as f64 } else { i32::MAX as f64 };
        if value <= min {
            if sf { i64::MIN as u64 } else { (i32::MIN as u32) as u64 }
        } else if value >= max {
            if sf { i64::MAX as u64 } else { i32::MAX as u64 }
        } else {
            (value as i64) as u64
        }
    }
}


/// Scalar floating-point NaN predicates. `double` selects f64 (else f32 in
/// the low 32 bits).
fn fp_nan_info(bits: u64, double: bool) -> (bool, bool) {
    let (exp_mask, frac_mask, qbit) = if double {
        (0x7ff0_0000_0000_0000u64, 0x000f_ffff_ffff_ffffu64, 0x0008_0000_0000_0000u64)
    } else {
        (0x7f80_0000u64, 0x007f_ffffu64, 0x0040_0000u64)
    };
    let b = if double { bits } else { bits & 0xffff_ffff };
    let is_nan = (b & exp_mask) == exp_mask && (b & frac_mask) != 0;
    (is_nan, is_nan && (b & qbit) == 0)
}

fn fp_quiet(bits: u64, double: bool) -> u64 {
    let qbit = if double { 0x0008_0000_0000_0000u64 } else { 0x0040_0000u64 };
    bits | qbit
}

fn fp_default_nan(double: bool) -> u64 {
    if double { 0x7ff8_0000_0000_0000 } else { 0x7fc0_0000 }
}

/// ARM FPProcessNaNs: a signalling NaN takes priority over a quiet one, and
/// operand order breaks ties. Returns the quieted NaN result.
fn fp_process_nans(a: u64, b: u64, double: bool) -> Option<u64> {
    let (an, asn) = fp_nan_info(a, double);
    let (bn, bsn) = fp_nan_info(b, double);
    if asn {
        return Some(fp_quiet(a, double));
    }
    if bsn {
        return Some(fp_quiet(b, double));
    }
    if an {
        return Some(fp_quiet(a, double));
    }
    if bn {
        return Some(fp_quiet(b, double));
    }
    None
}

/// Scalar FP binary op with ARM-specified NaN / invalid-operation semantics
/// (host x86 differs from AArch64 on default-NaN sign and sNaN priority).
fn fp_bin_arm(op: u32, a: u64, b: u64, double: bool) -> u64 {
    let sign_bit: u64 = if double { 1u64 << 63 } else { 1u64 << 31 };
    let mask: u64 = if double { u64::MAX } else { 0xffff_ffff };
    let a = a & mask;
    let b = b & mask;
    if let Some(nan) = fp_process_nans(a, b, double) {
        return match op {
            6 => nan ^ sign_bit, // FNMUL negates its NaN result too
            7 => nan & !sign_bit, // FABD takes the absolute value
            _ => nan,
        };
    }
    let raw: u64;
    if double {
        let x = f64::from_bits(a);
        let y = f64::from_bits(b);
        raw = match op {
            0 => {
                if x.is_infinite() && y.is_infinite() && x.is_sign_positive() != y.is_sign_positive() {
                    fp_default_nan(true)
                } else {
                    (x + y).to_bits()
                }
            }
            1 => {
                if x.is_infinite() && y.is_infinite() && x.is_sign_positive() == y.is_sign_positive() {
                    fp_default_nan(true)
                } else {
                    (x - y).to_bits()
                }
            }
            2 | 6 => {
                if (x == 0.0 && y.is_infinite()) || (y == 0.0 && x.is_infinite()) {
                    fp_default_nan(true)
                } else {
                    (x * y).to_bits()
                }
            }
            3 => {
                if (x == 0.0 && y == 0.0) || (x.is_infinite() && y.is_infinite()) {
                    fp_default_nan(true)
                } else {
                    (x / y).to_bits()
                }
            }
            4 | 5 => {
                if x == 0.0 && y == 0.0 {
                    let sx = a & sign_bit;
                    let sy = b & sign_bit;
                    if op == 4 {
                        if sx == 0 || sy == 0 { 0 } else { sign_bit }
                    } else if sx != 0 || sy != 0 {
                        sign_bit
                    } else {
                        0
                    }
                } else if x == y || (op == 4) == (x > y) {
                    a
                } else {
                    b
                }
            }
            _ => {
                if x.is_infinite() && y.is_infinite() && x.is_sign_positive() == y.is_sign_positive() {
                    fp_default_nan(true)
                } else {
                    (x - y).abs().to_bits()
                }
            }
        };
    } else {
        let x = f32::from_bits(a as u32);
        let y = f32::from_bits(b as u32);
        raw = match op {
            0 => {
                if x.is_infinite() && y.is_infinite() && x.is_sign_positive() != y.is_sign_positive() {
                    fp_default_nan(false)
                } else {
                    (x + y).to_bits() as u64
                }
            }
            1 => {
                if x.is_infinite() && y.is_infinite() && x.is_sign_positive() == y.is_sign_positive() {
                    fp_default_nan(false)
                } else {
                    (x - y).to_bits() as u64
                }
            }
            2 | 6 => {
                if (x == 0.0 && y.is_infinite()) || (y == 0.0 && x.is_infinite()) {
                    fp_default_nan(false)
                } else {
                    (x * y).to_bits() as u64
                }
            }
            3 => {
                if (x == 0.0 && y == 0.0) || (x.is_infinite() && y.is_infinite()) {
                    fp_default_nan(false)
                } else {
                    (x / y).to_bits() as u64
                }
            }
            4 | 5 => {
                if x == 0.0 && y == 0.0 {
                    let sx = a & sign_bit;
                    let sy = b & sign_bit;
                    if op == 4 {
                        if sx == 0 || sy == 0 { 0 } else { sign_bit }
                    } else if sx != 0 || sy != 0 {
                        sign_bit
                    } else {
                        0
                    }
                } else if x == y || (op == 4) == (x > y) {
                    a
                } else {
                    b
                }
            }
            _ => {
                if x.is_infinite() && y.is_infinite() && x.is_sign_positive() == y.is_sign_positive() {
                    fp_default_nan(false)
                } else {
                    (x - y).abs().to_bits() as u64
                }
            }
        };
    }
    let mut r = raw & mask;
    if fp_nan_info(r, double).0 {
        r = fp_default_nan(double);
    }
    if op == 6 {
        r ^= sign_bit;
    }
    r
}

fn read_xzr(cpu: &Cpu, reg: u8, sf: bool) -> u64 {
    if reg == 31 {
        return 0;
    }
    read_reg(cpu, reg, sf)
}

/// Write a general-purpose register in an encoding where 31 means **XZR**:
/// the write is discarded instead of landing on SP.
fn write_xzr(cpu: &mut Cpu, reg: u8, val: u64, sf: bool) {
    if reg == 31 {
        return;
    }
    write_reg(cpu, reg, val, sf)
}

fn condition(cpu: &Cpu, cond: u32) -> bool {
    // ARM encodes each pair as `<base>` and `<base> + 1` (the inverse), e.g.
    // EQ=0x0 / NE=0x1, GE=0xA / LT=0xB. The low bit selects the inverse.
    let base = match cond & 0xe {
        0 => cpu.z,                     // EQ / NE
        2 => cpu.c,                     // CS / CC
        4 => cpu.n,                     // MI / PL
        6 => cpu.v,                     // VS / VC
        8 => cpu.c && !cpu.z,           // HI / LS
        10 => cpu.n == cpu.v,           // GE / LT
        12 => !cpu.z && cpu.n == cpu.v, // GT / LE
        _ => true,                      // AL (0xE) / NV (0xF)
    };
    if cond & 1 == 1 {
        !base
    } else {
        base
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mem::{Prot, GUEST_PAGE};

    #[test]
    fn sdiv_decodes_and_divides() {
        // The old pattern locked bit 11 to 0, so only UDIV (0x1ac00800) could
        // match and SDIV (0x1ac00c00) fell through to "invalid instruction".
        assert!(matches!(
            decode(0x9ac90d08),
            Ok(Insn::Div { sf: true, signed: true, rm: 9, rn: 8, rd: 8 })
        ));
        assert!(matches!(
            decode(0x1ac90908),
            Ok(Insn::Div { sf: false, signed: false, .. })
        ));

        let mut vm = Vm::new();
        vm.cpu.x[8] = (-7i64) as u64;
        vm.cpu.x[9] = 2;
        vm.exec_one(decode(0x9ac90d08).unwrap(), 0).unwrap();
        assert_eq!(vm.cpu.x[8] as i64, -3); // truncates toward zero

        // Division by zero is defined to yield 0, not to trap.
        vm.cpu.x[9] = 0;
        vm.exec_one(decode(0x9ac90d08).unwrap(), 0).unwrap();
        assert_eq!(vm.cpu.x[8], 0);
    }

    #[test]
    fn ccmp_compares_only_when_the_condition_holds() {
        // ccmp x1, #0, #4, eq : 0xfa400824.
        let mut vm = Vm::new();
        vm.cpu.x[1] = 5;

        // Z=1 -> condition holds -> flags come from x1 - 0 (C set, Z clear).
        vm.cpu.z = true;
        vm.exec_one(decode(0xfa400824).unwrap(), 0).unwrap();
        assert!(!vm.cpu.z && vm.cpu.c);

        // Z=0 -> condition fails -> NZCV is copied verbatim from the encoding
        // (#4 sets Z). The two branches used to be swapped, so this is the
        // regression that mattered.
        vm.cpu.z = false;
        vm.cpu.c = false;
        vm.exec_one(decode(0xfa400824).unwrap(), 0).unwrap();
        assert!(vm.cpu.z && !vm.cpu.c);
    }

    #[test]
    fn brk_and_hlt_are_reported_as_traps() {
        assert!(matches!(decode(0xd4200020), Ok(Insn::Trap { imm: 1 })));
        assert!(matches!(decode(0xd4400000), Ok(Insn::Trap { imm: 0 })));
        let mut vm = Vm::new();
        assert_eq!(
            vm.exec_one(decode(0xd42aa060).unwrap(), 0),
            Err(InterpError::Trap(0x5503))
        );
    }

    #[test]
    fn decodes_movz() {
        // d2800020: mov x0, #1
        match decode(0xd2800020).unwrap() {
            Insn::Mov { sf, opc, hw, rd, imm16 } => {
                assert!(sf);
                assert_eq!(opc, 2);
                assert_eq!(hw, 0);
                assert_eq!(rd, 0);
                assert_eq!(imm16, 1);
            }
            other => panic!("unexpected: {:?}", other),
        }
    }

    #[test]
    fn load_store_pair_widths() {
        // opc 00 = 32-bit, 01 = LDPSW (sign-extending), 10 = 64-bit. Deriving
        // the width from `opc == 2` alone left LDPSW loading two zero-extended
        // words, which bionic uses for its 32-bit pointer tables.
        match decode(0xa9400861).unwrap() {
            Insn::LoadStorePair { load, sf, signed, rt, rt2, .. } => {
                assert!(load && sf && !signed);
                assert_eq!((rt, rt2), (1, 2));
            }
            other => panic!("unexpected: {:?}", other),
        }
        match decode(0x29400861).unwrap() {
            Insn::LoadStorePair { sf, signed, .. } => assert!(!sf && !signed),
            other => panic!("unexpected: {:?}", other),
        }
        match decode(0x69400861).unwrap() {
            Insn::LoadStorePair { sf, signed, .. } => assert!(!sf && signed),
            other => panic!("unexpected: {:?}", other),
        }
        match decode(0xa9000861).unwrap() {
            Insn::LoadStorePair { load, sf, .. } => assert!(!load && sf),
            other => panic!("unexpected: {:?}", other),
        }
    }

    #[test]
    fn shrn_shift_is_not_swallowed_by_movi() {
        // 0f3c84c6: shrn v6.2s, v6.2d, #4. This used to decode as `movi v6.2s,#0`
        // because the modified-immediate check did not require immh == 0; scudo
        // then filled its free-list with zeroed compact pointers.
        match decode(0x0f3c84c6).unwrap() {
            Insn::SimdShrn { q, size, imm, rn, rd } => {
                assert!(!q);
                assert_eq!(size, 2);
                assert_eq!(imm, 4);
                assert_eq!((rn, rd), (6, 6));
            }
            other => panic!("unexpected: {:?}", other),
        }
        // 4f425460: shl v0.2d, v3.2d, #2 must stay a shift, not a movi.
        match decode(0x4f425460).unwrap() {
            Insn::SimdShiftImm { logical_right, size, q, imm, .. } => {
                assert!(!logical_right);
                assert_eq!((size, q, imm), (3, true, 2));
            }
            other => panic!("unexpected: {:?}", other),
        }
        // 4f00e400: movi v0.2d, #0 still decodes as a broadcast immediate.
        assert!(matches!(decode(0x6f00e400), Ok(Insn::SimdMovi { q: true, .. })));
    }

    /// The AdvSIMD modified-immediate table is easy to get subtly wrong: a
    /// byte-replicated answer for a 32-bit lane looks plausible and is never
    /// flagged. These are the encodings bionic actually emits.
    #[test]
    fn advsimd_modified_immediates_follow_the_encoding_table() {
        let run = |word: u32| {
            let mut vm = Vm::new();
            vm.mem.map_zeroed(0x1000, 0x2000, Prot::RWX).unwrap();
            vm.mem.write(0x1000, &word.to_le_bytes()).unwrap();
            vm.cpu.pc = 0x1000;
            vm.step().unwrap();
            vm.cpu.q[word as usize & 0x1f]
        };
        // movi v0.2s, #1 -> 0x0000000100000001, upper half of Q zeroed.
        assert_eq!(run(0x0f00_0420), 0x0000_0001_0000_0001);
        // movi v0.8b, #1 -> byte replication.
        assert_eq!(run(0x0f00_e420), 0x0101_0101_0101_0101);
        // movi v0.16b, #0 stays a broadcast.
        assert_eq!(run(0x4f00_e400), 0);
        // movi v1.2s, #0x42, lsl #24.
        assert_eq!(run(0x0f02_6441), 0x4200_0000_4200_0000);
    }

    /// REV16 must swap bytes inside each halfword, not the whole register: the
    /// opcode order is RBIT, REV16, REV32, REV, CLZ, CLS.
    #[test]
    fn rev16_swaps_bytes_within_halfwords() {
        let mut vm = Vm::new();
        vm.mem.map_zeroed(0x1000, 0x2000, Prot::RWX).unwrap();
        // rev w9, w10
        vm.mem.write(0x1000, &0x5ac0_0549u32.to_le_bytes()).unwrap();
        vm.cpu.pc = 0x1000;
        vm.cpu.x[10] = 0x1234_5678;
        vm.step().unwrap();
        assert_eq!(vm.cpu.x[9], 0x3412_7856);
    }

    /// `shrn v6.2s, v6.2d, #4` narrows *two* 64-bit lanes. Counting lanes
    /// by the destination width processed only one, leaving every second
    /// element of scudo's compact-pointer array at zero.
    #[test]
    fn shrn_narrows_every_lane_of_the_source() {
        let mut vm = Vm::new();
        vm.mem.map_zeroed(0x1000, 0x2000, Prot::RWX).unwrap();
        vm.mem.write(0x1000, &0x0f3c_84c6u32.to_le_bytes()).unwrap();
        vm.cpu.pc = 0x1000;
        vm.cpu.q[6] = 0xfedc_ba09_8765_4321_1234_5678_90ab_cdef;
        vm.step().unwrap();
        // lane0: 0x1234567890abcdef >> 4 = 0x0890abcde, keep low 32 bits.
        // lane1: 0xfedcba0987654321 >> 4 = 0x0fedcba098765432, keep low 32.
        assert_eq!(vm.cpu.q[6], 0x9876_5432_890a_bcde);
    }

    /// `swp w1, w0, [x2]` stores w1 and returns the old word in w0. The
    /// implementation used to write the new value and then overwrite it with
    /// the old one, so the swap was a no-op -- which made `call_once` loops
    /// spin forever.
    #[test]
    fn swp_actually_swaps() {
        let mut vm = Vm::new();
        vm.mem.map_zeroed(0x1000, 0x2000, Prot::RWX).unwrap();
        vm.mem.write(0x1000, &0xdead_beefu32.to_le_bytes()).unwrap();
        vm.mem.write(0x2000, &0xb821_8040u32.to_le_bytes()).unwrap(); // swp w1,w0,[x2]
        vm.cpu.x[1] = 0x1234_5678;
        vm.cpu.x[2] = 0x1000;
        vm.cpu.pc = 0x2000;
        vm.step().unwrap();
        assert_eq!(vm.cpu.x[0], 0xdead_beef, "w0 must receive the old word");
        assert_eq!(&vm.mem.read(0x1000, 4).unwrap(), &0x1234_5678u32.to_le_bytes());
    }

    /// A store-exclusive without a matching load-exclusive must not write.
    #[test]
    fn store_exclusive_requires_a_matching_monitor() {
        let mut vm = Vm::new();
        vm.mem.map_zeroed(0x1000, 0x2000, Prot::RWX).unwrap();
        vm.mem.write(0x1000, &0xdead_beefu32.to_le_bytes()).unwrap();
        // stxr w1, w0, [x2]
        vm.cpu.x[0] = 0x1111_1111;
        vm.cpu.x[2] = 0x1000;
        vm.cpu.pc = 0x2000;
        vm.mem.write(0x2000, &0x8801_0041u32.to_le_bytes()).unwrap();
        vm.step().unwrap();
        assert_eq!(vm.cpu.x[1], 1, "no monitor: store must report failure");
        assert_eq!(&vm.mem.read(0x1000, 4).unwrap(), &0xdead_beefu32.to_le_bytes());

        // ldxr w0, [x2] then stxr w1, w3, [x2] succeeds.
        vm.mem.write(0x2000, &0x885f_7c40u32.to_le_bytes()).unwrap(); // ldxr w0,[x2]
        vm.cpu.pc = 0x2000;
        vm.step().unwrap();
        vm.cpu.x[3] = 0x2222_2222;
        vm.mem.write(0x2000, &0x8801_0043u32.to_le_bytes()).unwrap(); // stxr w1,w3,[x2]
        vm.cpu.pc = 0x2000;
        vm.step().unwrap();
        assert_eq!(vm.cpu.x[1], 0, "monitor held: store must succeed");
        assert_eq!(&vm.mem.read(0x1000, 4).unwrap(), &0x2222_2222u32.to_le_bytes());
    }

    #[test]
    fn decodes_svc() {
        assert!(matches!(decode(0xd4000001), Ok(Insn::Svc(0))));
    }

    #[test]
    fn sign_extend_works() {
        assert_eq!(sign_extend(0x1, 21), 1);
        assert_eq!(sign_extend(0x1fffff, 21), -1);
    }

    #[test]
    fn executes_raw_instructions() {
        let mut vm = Vm::new();
        vm.mem.map(0x1000, vec![
            0x20, 0x00, 0x80, 0xd2, // mov x0, #1
            0x08, 0x08, 0x80, 0xd2, // mov x8, #64
            0x01, 0x00, 0x00, 0xd4, // svc #0
        ]).unwrap();
        vm.cpu.pc = 0x1000;
        // write with unmapped buffer fails as expected
        assert!(vm.run(10).is_err());
    }

    #[test]
    fn sign_extending_loads_are_loads_not_stores() {
        // LDRSW x0, [x1] with x1 -> 0x2000 holding 0xffff_ffff (-1).
        let mut vm = Vm::new();
        vm.mem.map(0x2000, vec![0xff, 0xff, 0xff, 0xff, 0, 0, 0, 0]).unwrap();
        vm.mem.map(0x1000, vec![0x20, 0x00, 0x80, 0xb9]).unwrap(); // ldrsw x0, [x1]
        vm.cpu.x[1] = 0x2000;
        vm.cpu.pc = 0x1000;
        vm.step().unwrap();
        assert_eq!(vm.cpu.x[0] as i64, -1);
        // The load must not have written anything back over the source word.
        assert_eq!(vm.mem.read_u32(0x2000).unwrap(), 0xffff_ffff);
    }

    #[test]
    fn register_offset_ldrsw_decodes_and_sign_extends() {
        // Real libc.so encoding at the ~12M-step boot wall:
        // `ldrsw x8, [x9, x8, lsl #2]` (opc=10 sign-extending register offset).
        // The old `opc <= 1` guard rejected opc=2, so this fell through to a
        // different decoder and faulted on a bogus address.
        match decode(0xb8a87928).unwrap() {
            Insn::LoadStoreReg { store, signed, dest64, size, rm, rn, rt, scale, .. } => {
                assert!(!store && signed && dest64);
                assert_eq!((size, rm, rn, rt, scale), (2, 8, 9, 8, true));
            }
            other => panic!("expected register-offset LDRSW, got {:?}", other),
        }
        // Execute it: x9=0x2000, x8=1 -> address 0x2000 + (1 << 2) = 0x2004,
        // which holds 0x8000_0000 -> sign-extended to 0xffff_ffff_8000_0000.
        let mut vm = Vm::new();
        vm.mem.map(0x2000, vec![0, 0, 0, 0, 0, 0, 0, 0x80]).unwrap();
        vm.cpu.x[9] = 0x2000;
        vm.cpu.x[8] = 1;
        vm.exec_one(decode(0xb8a87928).unwrap(), 0).unwrap();
        assert_eq!(vm.cpu.x[8], 0xffff_ffff_8000_0000);
    }

    #[test]
    fn register_31_is_xzr_except_where_the_architecture_says_sp() {
        // Real compilers emit `neg`/`mov Xd, XZR`/`str XZR` constantly, so
        // encoding 31 must read as zero — not as SP — in every form except the
        // ones the architecture defines as SP-based (add/sub immediate,
        // load/store base, extended-register add/sub).
        let mut vm = Vm::new();
        vm.mem
            .map(
                0x1000,
                vec![
                    0xe2, 0x03, 0x0b, 0xcb, // neg x2, x11      (sub x2, xzr, x11)
                    0xe3, 0x03, 0x1f, 0xaa, // mov x3, xzr      (orr x3, xzr, xzr)
                    0x3f, 0x00, 0x00, 0xf9, // str xzr, [x1]
                    0x24, 0x00, 0x40, 0xf9, // ldr x4, [x1]
                    0xe5, 0x03, 0x00, 0x91, // mov x5, sp       (add x5, sp, #0)
                ],
            )
            .unwrap();
        vm.mem.map(0x2000, vec![0xaa; 8]).unwrap();
        vm.cpu.sp = 0x1234_5678;
        vm.cpu.x[11] = 5;
        vm.cpu.x[1] = 0x2000;
        vm.cpu.pc = 0x1000;

        for _ in 0..5 {
            vm.step().unwrap();
        }

        assert_eq!(vm.cpu.x[2] as i64, -5, "neg must subtract from XZR, not SP");
        assert_eq!(vm.cpu.x[3], 0, "orr with XZR sources must yield 0");
        assert_eq!(vm.mem.read_u64(0x2000).unwrap(), 0, "str XZR must store 0");
        assert_eq!(vm.cpu.x[4], 0, "ldr must observe the stored zero");
        assert_eq!(vm.cpu.x[5], 0x1234_5678, "add-immediate still reads SP");
        assert_eq!(vm.cpu.sp, 0x1234_5678, "SP must not be clobbered");
    }

    // --- M4: memory syscalls ------------------------------------------------

    fn syscall(vm: &mut Vm, nr: u64, args: [u64; 6]) -> i64 {
        vm.cpu.x[8] = nr;
        for (i, arg) in args.iter().enumerate() {
            vm.cpu.x[i] = *arg;
        }
        vm.syscall().unwrap();
        vm.cpu.x[0] as i64
    }

    #[test]
    fn anonymous_mmap_is_zeroed_and_writable() {
        let mut vm = Vm::new();
        let addr = syscall(
            &mut vm,
            crate::abi::syscalls::SYS_MMAP,
            [0, 0x3000, 0b011, 0x22, u64::MAX, 0],
        );
        assert!(addr > 0);
        let addr = addr as u64;
        assert_eq!(addr % GUEST_PAGE, 0);
        assert_eq!(vm.mem.read(addr, 0x3000).unwrap(), vec![0u8; 0x3000]);
        vm.mem.write(addr, b"graft").unwrap();
        assert_eq!(vm.mem.read(addr, 5).unwrap(), b"graft");

        // mprotect to read-only: writes must fail, reads still work.
        assert_eq!(
            syscall(&mut vm, crate::abi::syscalls::SYS_MPROTECT, [addr, 0x3000, 1, 0, 0, 0]),
            0
        );
        assert!(vm.mem.write(addr, b"x").is_err());
        assert_eq!(vm.mem.read(addr, 5).unwrap(), b"graft");

        // munmap the first page; the second page is still mapped.
        assert_eq!(
            syscall(&mut vm, crate::abi::syscalls::SYS_MUNMAP, [addr, GUEST_PAGE, 0, 0, 0, 0]),
            0
        );
        assert!(vm.mem.read(addr, 1).is_err());
        assert!(vm.mem.read(addr + GUEST_PAGE, 1).is_ok());
    }

    #[test]
    fn mrs_tpidr_heals_degenerate_tinfo_slot() {
        // bionic's __errno() = *[tls+8] + 0x308. If pthread_setspecific's TSD
        // store aliases tls+8 and leaves a small integer there, errno resolves
        // to an unmapped address and the guest faults. Reading TPIDR_EL0 must
        // restore the self-reference so errno stays inside the TLS block.
        let mut vm = Vm::new();
        // mrs x0, tpidr_el0 = 0xd53bd040 (little-endian).
        vm.mem.map(0x1000, vec![0x40, 0xd0, 0x3b, 0xd5]).unwrap();
        let tls = 0x0E00_1000u64;
        vm.mem.map(tls, vec![0u8; 0x1000]).unwrap();
        vm.cpu.pc = 0x1000;
        vm.cpu.tls = tls;
        vm.mem.write(tls + 8, &1u64.to_le_bytes()).unwrap(); // degenerate tinfo
        vm.step().unwrap();
        assert_eq!(vm.cpu.x[0], tls, "MRS TPIDR_EL0 returns the TLS pointer");
        assert_eq!(
            vm.mem.read_u64(tls + 8).unwrap(),
            tls,
            "the tinfo slot must be healed to a valid pointer"
        );
        // A valid tinfo pointer is left untouched.
        let good = 0x1234_5678u64;
        vm.mem.write(tls + 8, &good.to_le_bytes()).unwrap();
        vm.cpu.pc = 0x1000;
        vm.step().unwrap();
        assert_eq!(vm.mem.read_u64(tls + 8).unwrap(), good);
    }

    #[test]
    fn clone_settls_syncs_x28_and_tpidr() {
        // bionic on AArch64 uses x28 as the TLS pointer and keeps TPIDR_EL0
        // in sync with it. __errno() reads MRS tpidr_el0 while bionic's own
        // TLS writes go through [x28]; if clone(CLONE_SETTLS) sets only one,
        // a new thread's errno address resolves to garbage (observed as
        // PermissionDenied(0x309) during real init boot). Assert both the
        // tpidr mirror and x28 receive the child TLS pointer.
        const CLONE_VM: u64 = 0x100;
        const CLONE_SETTLS: u64 = 0x80000;
        let mut vm = Vm::new();
        let tls = 0x3000_0000u64;
        let ret = syscall(
            &mut vm,
            crate::abi::syscalls::SYS_CLONE,
            [CLONE_VM | CLONE_SETTLS, 0, 0, tls, 0, 0],
        );
        assert!(ret > 0, "clone must return a child tid");
        assert_eq!(vm.threads.len(), 1, "one child thread must be queued");
        let child = &vm.threads[0].cpu;
        assert_eq!(child.tls, tls, "child TPIDR_EL0 = tls argument");
        assert_eq!(child.x[28], tls, "child x28 must mirror TPIDR_EL0");
    }

    #[test]
    fn af_unix_server_syscalls_unblock_property_service() {
        // bionic's socket_local_server (used by init's property_service) does
        // socket(AF_UNIX) -> bind(path) -> fchownat(AT_SYMLINK_NOFOLLOW) ->
        // listen() -> epoll(accept). Before these were implemented bind/fchownat
        // returned ENOSYS and init logged
        // "start_property_service socket creation failed: ... Function not
        // implemented", then aborted. Assert the whole sequence now succeeds.
        use crate::abi::syscalls::*;
        let mut vm = Vm::new();
        let fd = syscall(&mut vm, SYS_SOCKET, [1, 1, 0, 0, 0, 0]);
        assert!(fd >= 0, "socket(AF_UNIX, SOCK_STREAM) must succeed");
        // sockaddr_un { sun_family = AF_UNIX(1), sun_path = "/dev/socket/x" }.
        let sockaddr = 0x1000;
        let mut sa = vec![0u8; 110];
        sa[..2].copy_from_slice(&1u16.to_le_bytes());
        sa[2..16].copy_from_slice(b"/dev/socket/x\0");
        vm.mem.map(sockaddr, sa).unwrap();
        assert_eq!(syscall(&mut vm, SYS_BIND, [fd as u64, sockaddr, 110, 0, 0, 0]), 0);
        // bind must register the path so the following chmod/chown find it.
        assert!(vm.fs.contains("/dev/socket/x"));
        assert_eq!(syscall(&mut vm, SYS_FCHOWNAT, [u64::MAX, sockaddr + 2, 0, 0, 0x100, 0]), 0);
        assert_eq!(syscall(&mut vm, SYS_FCHMODAT, [u64::MAX, sockaddr + 2, 0o600, 0, 0, 0]), 0);
        assert_eq!(syscall(&mut vm, SYS_LISTEN, [fd as u64, 4, 0, 0, 0, 0]), 0);
        assert_eq!(syscall(&mut vm, SYS_SETSOCKOPT, [fd as u64, 1, 2, 0x1000, 4, 0]), 0);
        // No clients during single-threaded boot: accept reports EAGAIN rather
        // than faulting, so the property service parks in epoll_wait.
        assert_eq!(syscall(&mut vm, SYS_ACCEPT, [fd as u64, 0, 0, 0, 0, 0]), EAGAIN);
        assert_eq!(syscall(&mut vm, SYS_ACCEPT4, [fd as u64, 0, 0, 0x800, 0, 0]), EAGAIN);
    }

    #[test]
    fn getrlimit_fills_both_words() {
        use crate::abi::syscalls::*;
        let mut vm = Vm::new();
        let rlim = 0x2000;
        vm.mem.map(rlim, vec![0u8; 16]).unwrap();
        assert_eq!(syscall(&mut vm, SYS_GETRLIMIT, [3, rlim, 0, 0, 0, 0]), 0);
        assert_eq!(vm.mem.read_u64(rlim).unwrap(), u64::MAX);
        assert_eq!(vm.mem.read_u64(rlim + 8).unwrap(), u64::MAX);
    }

    #[test]
    fn signal_and_process_syscalls_are_not_enosys() {
        use crate::abi::syscalls::*;
        let mut vm = Vm::new();
        // bionic abort() / pthread_kill paths: no signal delivery, but they
        // must succeed rather than return ENOSYS (which makes retries spin).
        assert_eq!(syscall(&mut vm, SYS_KILL, [1, 6, 0, 0, 0, 0]), 0);
        assert_eq!(syscall(&mut vm, SYS_TKILL, [2, 6, 0, 0, 0, 0]), 0);
        assert_eq!(syscall(&mut vm, SYS_TGKILL, [1, 2, 6, 0, 0, 0]), 0);
        assert_eq!(syscall(&mut vm, SYS_RT_SIGRETURN, [0; 6]), 0);
        assert_eq!(syscall(&mut vm, SYS_SIGALTSTACK, [0, 0, 0, 0, 0, 0]), 0);
        // wait4: no reapable zombies in this model -> ECHILD (not ENOSYS).
        assert_eq!(syscall(&mut vm, SYS_WAIT4, [u64::MAX, 0, 0, 0, 0, 0]), ECHILD);
        // waitid: init polls with WEXITED|WNOHANG|WNOWAIT. With no reapable
        // child the correct answer is SUCCESS with si_pid==0, NOT ECHILD —
        // init treats any errno as "waitid failed" (see the disassembly at
        // 0x110ea8). Also verify si_pid (+16) is cleared to 0.
        let si = 0x10000u64;
        vm.mem.map(si, vec![0u8; 64]).unwrap();
        vm.mem.write(si, &0xdead_beefu64.to_le_bytes()).unwrap();
        assert_eq!(syscall(&mut vm, SYS_WAITID, [0, 0, si, 0x1000005, 0, 0]), 0);
        let sibuf = vm.mem.read(si, 32).unwrap();
        assert_eq!(&sibuf[..], &[0u8; 32], "siginfo header (incl. si_pid) cleared");
        // Scheduling / misc queries all succeed harmlessly.
        assert_eq!(syscall(&mut vm, SYS_SCHED_YIELD, [0; 6]), 0);
        assert_eq!(syscall(&mut vm, SYS_GETPRIORITY, [0, 0, 0, 0, 0, 0]), 0);
        assert_eq!(syscall(&mut vm, SYS_UMASK, [0; 6]), 0);
        assert_eq!(syscall(&mut vm, SYS_CHDIR, [0, 0, 0, 0, 0, 0]), 0);
        // Process-group / session: init calls setpgid(0,0) before exec'ing
        // each service. ENOSYS here aborts boot ("setpgid failed: Function
        // not implemented"), so they must succeed.
        assert_eq!(syscall(&mut vm, SYS_SETPGID, [0, 0, 0, 0, 0, 0]), 0);
        assert_eq!(syscall(&mut vm, SYS_SETSID, [0; 6]), 0);
        assert_eq!(syscall(&mut vm, SYS_GETPGID, [0; 6]), vm.current_tid as i64);
        assert_eq!(syscall(&mut vm, SYS_GETSID, [0; 6]), vm.current_tid as i64);
        // Credential drop-privilege sequence from init's Service::Start():
        // setgroups -> setgid -> setuid. ENOSYS on any aborts the boot.
        assert_eq!(syscall(&mut vm, SYS_SETGROUPS, [0, 0, 0, 0, 0, 0]), 0);
        assert_eq!(syscall(&mut vm, SYS_SETGID, [0; 6]), 0);
        assert_eq!(syscall(&mut vm, SYS_SETUID, [0; 6]), 0);
        assert_eq!(syscall(&mut vm, SYS_SETREUID, [0, 0, 0, 0, 0, 0]), 0);
        assert_eq!(syscall(&mut vm, SYS_SETREGID, [0, 0, 0, 0, 0, 0]), 0);
        assert_eq!(syscall(&mut vm, SYS_SETRESUID, [0, 0, 0, 0, 0, 0]), 0);
        assert_eq!(syscall(&mut vm, SYS_SETRESGID, [0, 0, 0, 0, 0, 0]), 0);
        assert_eq!(syscall(&mut vm, SYS_GETGROUPS, [0, 0, 0, 0, 0, 0]), 0);
        // early-init rc commands: setrlimit (nice/nofile/memlock) and
        // symlink (/dev/net/tun). ENOSYS logs "... failed: Function not
        // implemented" for each; they must succeed no-ops here.
        assert_eq!(syscall(&mut vm, SYS_SETRLIMIT, [0, 0, 0, 0, 0, 0]), 0);
        assert_eq!(syscall(&mut vm, SYS_SYMLINKAT, [0, 0, 0, 0, 0, 0]), 0);
    }

    #[test]
    fn sleep_and_resource_queries_fill_guest_buffers() {
        use crate::abi::syscalls::*;
        let mut vm = Vm::new();
        let buf = 0x3000;
        vm.mem.map(buf, vec![0u8; 512]).unwrap();
        // nanosleep / clock_nanosleep return 0 immediately (no real sleep).
        assert_eq!(syscall(&mut vm, SYS_NANOSLEEP, [buf, buf + 16, 0, 0, 0, 0]), 0);
        assert_eq!(syscall(&mut vm, SYS_CLOCK_NANOSLEEP, [1, 0, buf, buf + 16, 0, 0]), 0);
        // prlimit64 get form fills {cur, max}.
        assert_eq!(syscall(&mut vm, SYS_PRLIMIT64, [3, 0, buf, 0, 0, 0]), 0);
        assert_eq!(vm.mem.read_u64(buf).unwrap(), u64::MAX);
        assert_eq!(vm.mem.read_u64(buf + 8).unwrap(), u64::MAX);
        // getcwd writes "/" and returns the buffer pointer.
        let ret = syscall(&mut vm, SYS_GETCWD, [buf, 8, 0, 0, 0, 0]);
        assert_eq!(ret, buf as i64);
        assert_eq!(&vm.mem.read(buf, 2).unwrap(), b"/\0");
    }

    #[test]
    fn prctl_capbset_read_terminates_enumeration() {
        use crate::abi::syscalls::*;
        let mut vm = Vm::new();
        // bionic's capability probe: PR_CAPBSET_READ(23, cap). Valid caps are
        // reported present; cap > CAP_LAST_CAP(40) must look like -1 (bit31 set)
        // so the `tbz w0,#31,loop` in init terminates instead of spinning.
        assert_eq!(syscall(&mut vm, SYS_PRCTL, [23, 40, 0, 0, 0, 0]), 1);
        assert_eq!(syscall(&mut vm, SYS_PRCTL, [23, 41, 0, 0, 0, 0]), -1);
        assert_eq!(syscall(&mut vm, SYS_PRCTL, [23, 1000, 0, 0, 0, 0]), -1);
        // Other prctls remain harmless no-ops.
        assert_eq!(syscall(&mut vm, SYS_PRCTL, [15, 0, 0, 0, 0, 0]), 0);
    }

    #[test]
    fn mmap_rejects_non_file_fds_and_bad_alignment() {
        let mut vm = Vm::new();
        // fd 1 is stdout (Fd::Out), which cannot be mapped -> ENODEV.
        assert_eq!(
            syscall(
                &mut vm,
                crate::abi::syscalls::SYS_MMAP,
                [0, 0x1000, 3, 0x02, 1, 0],
            ),
            crate::abi::syscalls::ENODEV
        );
        // Non-page-aligned offset is still invalid.
        assert_eq!(
            syscall(
                &mut vm,
                crate::abi::syscalls::SYS_MMAP,
                [0, 0x1000, 3, 0x22, u64::MAX, 1],
            ),
            crate::abi::syscalls::EINVAL
        );
    }

    #[test]
    fn mmap_read_shared_file_copies_contents() {
        let mut vm = Vm::new();
        // fd 0 is stdin backed by an in-memory byte source.
        vm.fs.add_file("/mmap_src", b"\x11\x22\x33\x44".to_vec());
        let fd = vm.fs.open("/mmap_src");
        assert!(fd >= 0);
        // MAP_SHARED (0x01), PROT_READ (1), off 0 -> file-backed mapping.
        let base = syscall(
            &mut vm,
            crate::abi::syscalls::SYS_MMAP,
            [0, 0x1000, 1, 0x01, fd as u64, 0],
        );
        assert!(base > 0, "file-backed mmap should succeed, got {base:#x}");
        assert_eq!(vm.mem.read_u32(base as u64).unwrap(), 0x4433_2211);
    }

    #[test]
    fn brk_grows_the_heap_on_demand() {
        let mut vm = Vm::new();
        let base = syscall(&mut vm, crate::abi::syscalls::SYS_BRK, [0; 6]);
        assert!(base > 0);
        let base = base as u64;
        let grown = base + 2 * 1024 * 1024;
        assert_eq!(
            syscall(&mut vm, crate::abi::syscalls::SYS_BRK, [grown, 0, 0, 0, 0, 0]),
            grown as i64
        );
        // The byte just below the new break is inside the grown mapping.
        vm.mem.write(grown - 16, b"heap").unwrap();
        assert_eq!(vm.mem.read(grown - 16, 4).unwrap(), b"heap");
    }

    #[test]
    fn writev_gathers_guest_iovecs() {
        let mut vm = Vm::new();
        vm.mem.map_zeroed(0x300000, 0x1000, Prot::RW).unwrap();
        vm.mem.write(0x300100, b"abc").unwrap();
        vm.mem.write(0x300200, b"def").unwrap();
        vm.mem.write_u64(0x300000, 0x300100).unwrap();
        vm.mem.write_u64(0x300008, 3).unwrap();
        vm.mem.write_u64(0x300010, 0x300200).unwrap();
        vm.mem.write_u64(0x300018, 3).unwrap();
        let n = syscall(
            &mut vm,
            crate::abi::syscalls::SYS_WRITEV,
            [1, 0x300000, 2, 0, 0, 0],
        );
        assert_eq!(n, 6);
        assert_eq!(vm.output, b"abcdef");
    }

    #[test]
    fn readv_scatters_a_guest_file() {
        let mut vm = Vm::new();
        vm.fs.add_file("/in", b"hello".to_vec());
        let fd = vm.fs.open("/in") as u64;
        vm.mem.map_zeroed(0x300000, 0x1000, Prot::RW).unwrap();
        vm.mem.write_u64(0x300000, 0x300100).unwrap();
        vm.mem.write_u64(0x300008, 2).unwrap();
        vm.mem.write_u64(0x300010, 0x300200).unwrap();
        vm.mem.write_u64(0x300018, 3).unwrap();
        let n = syscall(
            &mut vm,
            crate::abi::syscalls::SYS_READV,
            [fd, 0x300000, 2, 0, 0, 0],
        );
        assert_eq!(n, 5);
        assert_eq!(vm.mem.read(0x300100, 2).unwrap(), b"he");
        assert_eq!(vm.mem.read(0x300200, 3).unwrap(), b"llo");
    }

    // --- startup-critical syscalls bionic issues first -------------------

    #[test]
    fn uname_reports_a_linux_aarch64_guest() {
        use crate::abi::syscalls::SYS_UNAME;
        let mut vm = Vm::new();
        let buf = 0x300000u64;
        vm.mem.map_zeroed(buf, 0x1000, Prot::RW).unwrap();
        assert_eq!(syscall(&mut vm, SYS_UNAME, [buf, 0, 0, 0, 0, 0]), 0);
        assert_eq!(vm.mem.read(buf, 5).unwrap(), b"Linux");
        assert_eq!(vm.mem.read(buf + 4 * 65, 7).unwrap(), b"aarch64");
    }

    #[test]
    fn poll_reports_ready_fds_without_enosys() {
        // init's SELinux subcontext setup polls a socket; ENOSYS here was
        // reported as "poll() of subcontext socket failed: Function not
        // implemented" and led to a fatal abort.
        use crate::abi::syscalls::SYS_PPOLL;
        let mut vm = Vm::new();
        // fd 1 (stdout) is always writable. pollfd = {fd:i32, events:i16,
        // revents:i16}; request POLLOUT (4).
        let pfds = 0x300000u64;
        vm.mem.map_zeroed(pfds, 0x100, Prot::RW).unwrap();
        vm.mem.write(pfds, &1u32.to_le_bytes()).unwrap();
        vm.mem.write(pfds + 4, &4u16.to_le_bytes()).unwrap(); // events = POLLOUT
        assert_eq!(syscall(&mut vm, SYS_PPOLL, [pfds, 1, 0, 0, 0, 0]), 1);
        assert_eq!(
            u16::from_le_bytes(vm.mem.read(pfds + 6, 2).unwrap().try_into().unwrap()),
            4,
            "POLLOUT must be reported for stdout"
        );
    }

    #[test]
    fn poll_reports_pollnval_for_closed_fd() {
        // A stale descriptor must produce POLLNVAL (0x20) in revents and be
        // counted in the return value — the Linux poll(2) contract. Returning
        // 0 instead makes bionic's poll loop spin forever (real-image root
        // cause: init re-execs itself then ppoll's an fd exec already closed).
        use crate::abi::syscalls::SYS_PPOLL;
        let mut vm = Vm::new();
        let pfds = 0x300000u64;
        vm.mem.map_zeroed(pfds, 0x100, Prot::RW).unwrap();
        vm.mem.write(pfds, &999u32.to_le_bytes()).unwrap(); // fd 999 not open
        vm.mem.write(pfds + 4, &1u16.to_le_bytes()).unwrap(); // events = POLLIN
        assert_eq!(syscall(&mut vm, SYS_PPOLL, [pfds, 1, 0, 0, 0, 0]), 1);
        assert_eq!(
            u16::from_le_bytes(vm.mem.read(pfds + 6, 2).unwrap().try_into().unwrap()),
            0x20,
            "POLLNVAL must be reported for a closed fd"
        );
    }

    #[test]
    fn getrandom_fills_the_guest_buffer() {
        use crate::abi::syscalls::SYS_GETRANDOM;
        let mut vm = Vm::new();
        let buf = 0x300000u64;
        vm.mem.map_zeroed(buf, 0x1000, Prot::RW).unwrap();
        assert_eq!(syscall(&mut vm, SYS_GETRANDOM, [buf, 32, 0, 0, 0, 0]), 32);
        let data = vm.mem.read(buf, 32).unwrap();
        assert!(data.iter().any(|&b| b != 0), "random bytes must not be all zero");
    }

    #[test]
    fn clock_and_gettimeofday_fill_structs() {
        use crate::abi::syscalls::{SYS_CLOCK_GETTIME, SYS_GETTIMEOFDAY};
        let mut vm = Vm::new();
        let p = 0x300000u64;
        vm.mem.map_zeroed(p, 0x1000, Prot::RW).unwrap();

        // CLOCK_MONOTONIC counts from boot, so it must be small and non-zero —
        // reporting a wall clock here makes scudo's release-to-OS heuristic
        // believe decades have elapsed and drop live pages.
        assert_eq!(syscall(&mut vm, SYS_CLOCK_GETTIME, [1, p, 0, 0, 0, 0]), 0);
        let mono = vm.mem.read_u64(p).unwrap();
        assert!((1..1000).contains(&mono), "monotonic clock should start near boot, got {mono}");

        // CLOCK_REALTIME is a wall clock and must look like one.
        assert_eq!(syscall(&mut vm, SYS_CLOCK_GETTIME, [0, p, 0, 0, 0, 0]), 0);
        assert!(vm.mem.read_u64(p).unwrap() >= 1_700_000_000);

        // Monotonic time never runs backwards between two calls.
        assert_eq!(syscall(&mut vm, SYS_CLOCK_GETTIME, [1, p, 0, 0, 0, 0]), 0);
        assert!(vm.mem.read_u64(p).unwrap() >= mono);

        // CLOCK_BOOTTIME (7) is monotonic too: android::base::boot_clock::now()
        // — used by init's wait_for_file() timeout loop — calls it. Reporting a
        // wall-clock value here pins that loop forever. Cover the whole family.
        for clk in [4u64, 6, 7, 9] {
            assert_eq!(syscall(&mut vm, SYS_CLOCK_GETTIME, [clk, p, 0, 0, 0, 0]), 0);
            let v = vm.mem.read_u64(p).unwrap();
            assert!((1..1000).contains(&v), "clock {clk} should be boot-relative, got {v}");
        }

        assert_eq!(syscall(&mut vm, SYS_GETTIMEOFDAY, [p, 0, 0, 0, 0, 0]), 0);
        assert!(vm.mem.read_u64(p).unwrap() >= 1_700_000_000);
    }

    #[test]
    fn faccessat_readlinkat_and_affinity() {
        use crate::abi::syscalls::{
            SYS_FACCESSAT, SYS_READLINKAT, SYS_SCHED_GETAFFINITY,
        };
        let mut vm = Vm::new();
        let p = 0x300000u64;
        vm.mem.map_zeroed(p, 0x1000, Prot::RW).unwrap();
        vm.fs.add_file("/system/build.prop", b"ro.x=1".to_vec());

        vm.mem.write(p, b"/system/build.prop\0").unwrap();
        assert_eq!(syscall(&mut vm, SYS_FACCESSAT, [0, p, 0, 0, 0, 0]), 0);
        vm.mem.write(p, b"/nope\0").unwrap();
        assert_eq!(
            syscall(&mut vm, SYS_FACCESSAT, [0, p, 0, 0, 0, 0]),
            crate::abi::syscalls::ENOENT
        );

        vm.mem.write(p, b"/proc/self/exe\0").unwrap();
        let n = syscall(&mut vm, SYS_READLINKAT, [0, p, p + 0x100, 64, 0, 0]);
        assert_eq!(vm.mem.read(p + 0x100, n as usize).unwrap(), b"/system/bin/init");

        assert_eq!(
            syscall(&mut vm, SYS_SCHED_GETAFFINITY, [0, 8, p + 0x200, 0, 0, 0]),
            8
        );
        assert_eq!(vm.mem.read_u64(p + 0x200).unwrap(), 1);
    }

    #[test]
    fn bitfield_and_logical_immediate_helpers() {
        // LSL x, #3 is UBFM #61,#60; LSR x, #3 is UBFM #3,#63.
        assert_eq!(bitfield_value(true, 2, 61, 60, 0x123, 0), 0x918);
        assert_eq!(bitfield_value(true, 2, 3, 63, 0x918, 0), 0x123);
        // SBFM #0,#7 sign-extends a byte.
        assert_eq!(bitfield_value(true, 0, 0, 7, 0x80, 0), 0xffff_ffff_ffff_ff80);
        // The repeated 0xCCCC..CCCC bitmask (N=0, imms=57, immr=2).
        assert_eq!(
            decode_bitmask_immediate(true, 0, 57, 2),
            0xCCCC_CCCC_CCCC_CCCC
        );
        // The 0xAAAA...AAAA pattern (N=0, imms=60, immr=1).
        assert_eq!(
            decode_bitmask_immediate(true, 0, 60, 1),
            0xAAAA_AAAA_AAAA_AAAA
        );
    }

    #[test]
    fn logical_immediate_rn31_is_xzr_not_sp() {
        // Real bionic/libbase encoding of `mov x9, #0xaaaaaaaaaaaaaaaa`
        // (objdump alias of `orr x9, xzr, #0xaaaa...`), Rn==31.
        let mut vm = Vm::new();
        vm.cpu.sp = 0x0000_7fff_ffff_efef;
        vm.exec_one(decode(0xb201f3e9).unwrap(), 0).unwrap();
        // Must be the pure mask. The old bug read Rn==31 as SP, giving
        // SP|mask = 0xaaaaffffffefefea, which became a 2^52-byte malloc.
        assert_eq!(vm.cpu.x[9], 0xAAAA_AAAA_AAAA_AAAA);
    }

    /// USHL/SSHL take a *signed* per-lane shift amount: positive shifts left,
    /// negative shifts right (arithmetic for SSHL), and a magnitude >= lane
    /// width saturates to zero. Confirm the normal cases so the boundary
    /// encodings in the differential tester cannot mask a real regression.
    #[test]
    fn ushl_sshll_signed_lane_shift() {
        let mut vm = Vm::new();
        // v1.8h = [1,2,3,4,5,6,7,8]; v2.8h = [2,2,2,2,-1,-1,-1,-1].
        let mut v1 = 0u128;
        let mut v2 = 0u128;
        for i in 0..8u32 {
            v1 |= (i as u128 + 1) << (16 * i);
            let shift = if i < 4 { 2u16 } else { 0xffffu16 }; // -1
            v2 |= (shift as u128) << (16 * i);
        }
        vm.cpu.q[1] = v1;
        vm.cpu.q[2] = v2;
        // ushl v0.8h, v1.8h, v2.8h (unsigned: negatives are right shifts too)
        vm.exec_one(decode(0x6e624420).unwrap(), 0).unwrap();
        for i in 0..8u32 {
            let lane = ((vm.cpu.q[0] >> (16 * i)) & 0xffff) as u16;
            if i < 4 {
                assert_eq!(lane, (i as u16 + 1) << 2, "ushl left lane {i}");
            } else {
                assert_eq!(lane, (i as u16 + 1) >> 1, "ushl right lane {i}");
            }
        }
    }

    #[test]
    fn pmull_8h_is_distinct_from_1q() {
        // Real libcrypto GHASH code uses `pmull v0.8h, v5.8b, v0.8b`
        // (0x0e20e0a0). The decode key masks out the size field, so the
        // executor must use the real size bits: 0 = eight 8x8->16 carry-less
        // products, 3 = one 64x64->128 product.
        match decode(0x0e20e0a0).unwrap() {
            Insn::SimdV8 { op: 8, size: 0, q, rn, rm, rd, .. } => {
                assert_eq!((q, rn, rm, rd), (false, 5, 0, 0));
            }
            other => panic!("expected pmull.8h, got {other:?}"),
        }
        match decode(0x0eefe08b).unwrap() {
            Insn::SimdV8 { op: 8, size: 3, q, rn, rm, rd, .. } => {
                assert_eq!((q, rn, rm, rd), (false, 4, 15, 11));
            }
            other => panic!("expected pmull.1q, got {other:?}"),
        }

        let mut vm = Vm::new();
        // v5.8b = [0x02, 0x80, 0,0,0,0,0,0], v0.8b = [0x03, 0x02, 0,0,0,0,0,0]
        vm.cpu.q[5] = 0x0080_02;
        vm.cpu.q[0] = 0x0002_03;
        vm.exec_one(decode(0x0e20e0a0).unwrap(), 0).unwrap();
        // lane0: clmul(0x02,0x03) = 0x02 ^ 0x04 = 0x06
        // lane1: clmul(0x80,0x02) = 0x100
        assert_eq!(vm.cpu.q[0], 0x0100_0006, "8H pmull lanes");

        // PMULL2 .8H reads the upper 8 bytes of both sources.
        match decode(0x4e20e0a0).unwrap() {
            Insn::SimdV8 { op: 8, size: 0, q, .. } => assert!(q),
            other => panic!("expected pmull2.8h, got {other:?}"),
        }
        vm.cpu.q[5] = 0x02u128 << 64;
        vm.cpu.q[0] = 0x03u128 << 64;
        vm.exec_one(decode(0x4e20e0a0).unwrap(), 0).unwrap();
        assert_eq!(vm.cpu.q[0], 0x06, "pmull2 high bytes");

        // 1D->1Q: 0x8000000000000000 * 0x2 clmul = 0x1_0000000000000000.
        vm.cpu.q[4] = 0x8000_0000_0000_0000u128;
        vm.cpu.q[15] = 2;
        vm.exec_one(decode(0x0eefe08b).unwrap(), 0).unwrap();
        assert_eq!(vm.cpu.q[11], 0x1_0000_0000_0000_0000u128);
    }

    #[test]
    fn ext_8b_concatenates_only_low_halves() {
        // Real GHASH instruction `ext v16.8b, v5.8b, v5.8b, #1` (0x2e0508b0):
        // the 8B form concatenates the low 64 bits of each source, so the
        // wrap-around byte from Vm must land in result byte 7.
        match decode(0x2e0508b0).unwrap() {
            Insn::SimdExt { q, rn, rm, rd, imm } => {
                assert_eq!((q, rn, rm, rd, imm), (false, 5, 5, 16, 1));
            }
            other => panic!("expected ext.8b, got {other:?}"),
        }
        let mut vm = Vm::new();
        vm.cpu.q[5] = 0xefcd_ab89_6745_2301;
        vm.exec_one(decode(0x2e0508b0).unwrap(), 0).unwrap();
        assert_eq!(vm.cpu.q[16], 0x01ef_cdab_8967_4523);

        // 16B form `ext v3.16b, v1.16b, v2.16b, #8` keeps using 128-bit halves.
        vm.cpu.q[1] = 0x1111_1111_1111_1111_0706_0504_0302_0100;
        vm.cpu.q[2] = 0xffff_ffff_ffff_ffff_0f0e_0d0c_0b0a_0908;
        vm.exec_one(decode(0x6e024023).unwrap(), 0).unwrap();
        assert_eq!(vm.cpu.q[3], 0x0f0e_0d0c_0b0a_0908_1111_1111_1111_1111);
    }

    #[test]
    fn rev32_w_zero_extends() {
        // `rev w9, w9` (5ac00929) on a 32-bit zero-extended value must
        // byte-swap the low word and leave the high word clear. PCRE2's
        // link-patching loop relies on this: rev(0x53) >> 16 must be 0x53,
        // otherwise the BRA->KET link is written as 0 and match loops forever.
        let mut vm = Vm::new();
        vm.cpu.x[9] = 0x53;
        let insn = decode(0x5ac0_0929).unwrap();
        assert!(
            matches!(insn, Insn::OneSrc { op: 4, sf: false, .. }),
            "rev must decode as OneSrc, not Div: {insn:?}"
        );
        vm.exec_one(insn, 0).unwrap();
        assert_eq!(vm.cpu.x[9], 0x5300_0000, "rev w9,w9 of 0x53");
    }

    #[test]
    fn fcvtpu_rounds_toward_positive_infinity() {
        // `fcvtpu x8, s0` (9e290008) must round toward +inf. libunwindstack
        // uses this to size its unwind buffers; with the encoding undecoded
        // init's abort path stalled at 0x1026c138. Also cover fcvtzu/fcvtps
        // and the double-precision form to lock the whole 32-entry table.
        let mut vm = Vm::new();
        // s0 = 2.3 -> fcvtpu = 3 (toward +inf), fcvtzu = 2, fcvtps = 3.
        vm.cpu.q[0] = (2.3f32).to_bits() as u128;
        vm.exec_one(decode(0x9e29_0008).unwrap(), 0).unwrap();
        assert_eq!(vm.cpu.x[8], 3, "fcvtpu 2.3 -> 3");
        vm.cpu.q[0] = (2.3f32).to_bits() as u128;
        vm.exec_one(decode(0x9e39_0008).unwrap(), 0).unwrap();
        assert_eq!(vm.cpu.x[8], 2, "fcvtzu 2.3 -> 2");
        vm.cpu.q[0] = (2.3f32).to_bits() as u128;
        vm.exec_one(decode(0x9e28_0008).unwrap(), 0).unwrap();
        assert_eq!(vm.cpu.x[8], 3, "fcvtps 2.3 -> 3");
        // Negative: unsigned forms saturate to 0; fcvtps (signed, +inf) -> -2.
        vm.cpu.q[0] = (-2.3f32).to_bits() as u128;
        vm.exec_one(decode(0x9e29_0008).unwrap(), 0).unwrap();
        assert_eq!(vm.cpu.x[8], 0, "fcvtpu (unsigned) -2.3 -> 0");
        vm.cpu.q[0] = (-2.3f32).to_bits() as u128;
        vm.exec_one(decode(0x9e39_0008).unwrap(), 0).unwrap();
        assert_eq!(vm.cpu.x[8], 0, "fcvtzu -2.3 -> 0");
        vm.cpu.q[0] = (-2.3f32).to_bits() as u128;
        vm.exec_one(decode(0x9e28_0008).unwrap(), 0).unwrap();
        assert_eq!(vm.cpu.x[8] as i64, -2, "fcvtps (signed) -2.3 -> -2");
        // Double precision: fcvtpu x8, d0 with d0 = 2.3.
        vm.cpu.q[0] = (2.3f64).to_bits() as u128;
        vm.exec_one(decode(0x9e69_0008).unwrap(), 0).unwrap();
        assert_eq!(vm.cpu.x[8], 3, "fcvtpu(d) 2.3 -> 3");
    }

    #[test]
    fn execve_replaces_image_and_runs_new_entry() {
        // execve is the syscall Android init uses to launch each service
        // (apexd, ueventd, ...). A missing execve meant fork'd children kept
        // running init's own code and apexd.status never became ready. Here we
        // verify the image swap end-to-end: load a real ELF from the guest
        // filesystem, capture argv from the old address space, and confirm the
        // new program executes to a correct write/exit.
        use crate::abi::syscalls::SYS_EXECVE;
        let elf = include_bytes!("../tests/fixtures/hello.elf").to_vec();

        let mut vm = Vm::new();
        vm.fs.add_file("/program", elf);

        // Place the path string and argv = ["/program", NULL] in guest memory.
        let path_addr = 0x1000u64;
        vm.mem.map(path_addr, vec![0u8; 0x2000]).unwrap();
        vm.mem.write(path_addr, b"/program\0").unwrap();
        let argv_addr = 0x2000u64;
        vm.mem.write(argv_addr, &path_addr.to_le_bytes()).unwrap();
        vm.mem.write(argv_addr + 8, &0u64.to_le_bytes()).unwrap();

        let ret = syscall(
            &mut vm,
            SYS_EXECVE,
            [path_addr, argv_addr, 0, 0, 0, 0],
        );
        assert_eq!(ret, 0, "execve should succeed");
        // The CPU now points at the freshly linked program's entry point.
        assert_eq!(vm.cpu.pc, 0x400078, "pc must switch to the new entry");
        assert_eq!(vm.exe_path, "/program");

        // Run the new image: it writes "hello\n" then exits.
        vm.run(200).unwrap();
        assert_eq!(vm.output, b"hello\n", "new image must execute");
        assert_eq!(vm.exited, Some(0));
    }

    #[test]
    fn execve_missing_file_returns_enoent() {
        use crate::abi::syscalls::SYS_EXECVE;
        let mut vm = Vm::new();
        let path_addr = 0x1000u64;
        vm.mem.map(path_addr, vec![0u8; 0x1000]).unwrap();
        vm.mem.write(path_addr, b"/no/such/program\0").unwrap();
        let ret = syscall(&mut vm, SYS_EXECVE, [path_addr, 0, 0, 0, 0, 0]);
        assert_eq!(ret, crate::abi::syscalls::ENOENT);
        // A failed execve must not touch the running image.
        assert_eq!(vm.cpu.pc, 0);
    }

    #[test]
    fn execve_closes_cloexec_fds_but_keeps_duped_ones() {
        // Linux execve() closes O_CLOEXEC/SOCK_CLOEXEC descriptors. Android
        // init re-execs itself after SELinux setup; leaving a CLOEXEC
        // socketpair open leaves second-stage holding an orphan fd whose peer
        // was killed with the old thread set (observed: ppoll(fd=802) loop).
        use crate::abi::syscalls::{SYS_DUP, SYS_EXECVE, SYS_SOCKETPAIR};
        const SOCK_CLOEXEC: u64 = 0x8_0000;
        let elf = include_bytes!("../tests/fixtures/hello.elf").to_vec();

        let mut vm = Vm::new();
        vm.fs.add_file("/program", elf);

        // socketpair(AF_UNIX, SOCK_STREAM|SOCK_CLOEXEC, 0, sv) -> sv at 0x3000.
        let sv = 0x3000u64;
        vm.mem.map(sv, vec![0u8; 0x100]).unwrap();
        let ret = syscall(&mut vm, SYS_SOCKETPAIR, [1, 1 | SOCK_CLOEXEC, 0, sv, 0, 0]);
        assert_eq!(ret, 0);
        let fd_a = vm.mem.read_u32(sv).unwrap() as u64;
        let fd_b = vm.mem.read_u32(sv + 4).unwrap() as u64;
        assert!(vm.fs.fd_exists(fd_a) && vm.fs.fd_exists(fd_b));

        // dup(fd_a) clears CLOEXEC on the new fd.
        let fd_dup = syscall(&mut vm, SYS_DUP, [fd_a, 0, 0, 0, 0, 0]) as u64;
        assert!(vm.fs.fd_exists(fd_dup));

        // execve the test program.
        let path_addr = 0x1000u64;
        vm.mem.map(path_addr, vec![0u8; 0x1000]).unwrap();
        vm.mem.write(path_addr, b"/program\0").unwrap();
        let argv_addr = 0x2000u64;
        vm.mem.map(argv_addr, vec![0u8; 0x100]).unwrap();
        vm.mem.write(argv_addr, &path_addr.to_le_bytes()).unwrap();
        vm.mem.write(argv_addr + 8, &0u64.to_le_bytes()).unwrap();
        assert_eq!(syscall(&mut vm, SYS_EXECVE, [path_addr, argv_addr, 0, 0, 0, 0]), 0);

        // The two CLOEXEC socketpair ends are gone; the dup'd fd survives.
        assert!(!vm.fs.fd_exists(fd_a), "CLOEXEC fd_a must close on exec");
        assert!(!vm.fs.fd_exists(fd_b), "CLOEXEC fd_b must close on exec");
        assert!(vm.fs.fd_exists(fd_dup), "dup'd (non-CLOEXEC) fd must survive exec");
    }

    #[test]
        fn fork_child_survives_parent_execve() {
        // Android init's two-stage re-exec: PID 1 forks service processes,
        // then execve()s itself. A fork child is a separate process and MUST
        // survive the parent's execve — previously threads.clear() killed it,
        // orphaning its socketpair peer and stalling second-stage init in an
        // endless ppoll. Verify the child thread + its independent address
        // space snapshot stay alive across the parent's execve.
        use crate::abi::syscalls::{SYS_CLONE, SYS_EXECVE};
        const SIGCHLD: u64 = 17; // fork(): no CLONE_VM -> independent process
        let elf = include_bytes!("../tests/fixtures/hello.elf").to_vec();

        let mut vm = Vm::new();
        vm.fs.add_file("/program", elf);

        // Parent (PID 1) forks a child.
        assert_eq!(syscall(&mut vm, SYS_CLONE, [SIGCHLD, 0, 0, 0, 0, 0]), 2);
        assert_eq!(vm.current_pid, 1);
        assert_eq!(vm.threads.len(), 1, "fork child is a parked thread");
        let child = &vm.threads[0];
        assert_eq!(child.tid, 2);
        assert_eq!(child.pid, 2, "fork child gets its own PID");
        assert_ne!(child.pid, vm.current_pid);
        assert!(vm.address_spaces.contains_key(&2), "child has its own address space");

        // PID 1 execve()s itself. The child must survive.
        let path_addr = 0x1000u64;
        vm.mem.map(path_addr, vec![0u8; 0x1000]).unwrap();
        vm.mem.write(path_addr, b"/program\0").unwrap();
        let argv_addr = 0x2000u64;
        vm.mem.map(argv_addr, vec![0u8; 0x100]).unwrap();
        vm.mem.write(argv_addr, &path_addr.to_le_bytes()).unwrap();
        vm.mem.write(argv_addr + 8, &0u64.to_le_bytes()).unwrap();
        assert_eq!(syscall(&mut vm, SYS_EXECVE, [path_addr, argv_addr, 0, 0, 0, 0]), 0);

        assert_eq!(vm.current_pid, 1, "parent keeps its PID across execve");
        assert_eq!(vm.threads.len(), 1, "fork child survives parent execve");
        assert_eq!(vm.threads[0].pid, 2);
        assert!(vm.address_spaces.contains_key(&2), "child address space intact");
        assert_eq!(vm.exe_path, "/program", "parent image was replaced");

        // Switching to the child swaps in its (independent) address space.
        // (switch_thread only does context switching, no instruction exec.)
        assert!(vm.switch_thread(), "a runnable child exists to switch to");
        assert_eq!(vm.current_tid, 2, "scheduler runs the forked child");
        assert_eq!(vm.current_pid, 2, "running child's address space is loaded");
        assert_eq!(vm.exe_path, "/system/bin/init", "child sees its own pre-exec image");
    }

    #[test]
    fn startup_noops_return_zero() {
        use crate::abi::syscalls::{
            SYS_IOCTL, SYS_MADVISE, SYS_PRCTL, SYS_SET_ROBUST_LIST,
        };
        let mut vm = Vm::new();
        for nr in [SYS_PRCTL, SYS_MADVISE, SYS_SET_ROBUST_LIST, SYS_IOCTL] {
            assert_eq!(syscall(&mut vm, nr, [0; 6]), 0);
        }
    }

    // --- Binder IPC --------------------------------------------------------

    /// Open `/dev/binder` through openat and return the fd (asserting success).
    fn open_binder(vm: &mut Vm) -> u64 {
        use crate::abi::syscalls::{AT_FDCWD, SYS_OPENAT};
        let path = 0x10_0000u64;
        vm.mem.map(path, vec![0u8; 0x1000]).unwrap();
        vm.mem.write(path, b"/dev/binder\0").unwrap();
        let fd = syscall(vm, SYS_OPENAT, [(AT_FDCWD as u64), path, 0, 0, 0, 0]);
        assert!(fd >= 0, "openat(/dev/binder) must succeed");
        fd as u64
    }

    #[test]
    fn binder_open_and_version() {
        use crate::abi::binder::proto;
        use crate::abi::syscalls::SYS_IOCTL;
        let mut vm = Vm::new();
        let fd = open_binder(&mut vm);
        assert!(vm.fs.is_binder(fd));

        // BINDER_VERSION writes struct binder_version { int protocol_version }.
        let arg = 0x20_0000u64;
        vm.mem.map(arg, vec![0u8; 0x1000]).unwrap();
        assert_eq!(
            syscall(&mut vm, SYS_IOCTL, [fd, proto::IOCTL_VERSION, arg, 0, 0, 0]),
            0
        );
        assert_eq!(u32::from_le_bytes(vm.mem.read(arg, 4).unwrap().try_into().unwrap()), 7);
    }

    #[test]
    fn binder_write_read_enter_looper_emits_noop() {
        use crate::abi::binder::proto;
        use crate::abi::syscalls::SYS_IOCTL;
        let mut vm = Vm::new();
        let fd = open_binder(&mut vm);

        // struct binder_write_read with one BC_ENTER_LOOPER command.
        let bwr = 0x20_0000u64;
        let write_buf = 0x21_0000u64;
        let read_buf = 0x22_0000u64;
        vm.mem.map(bwr, vec![0u8; 0x1000]).unwrap();
        vm.mem.map(write_buf, vec![0u8; 0x1000]).unwrap();
        vm.mem.map(read_buf, vec![0u8; 0x1000]).unwrap();
        vm.mem.write(write_buf, &proto::BC_ENTER_LOOPER.to_le_bytes()).unwrap();

        let mut fields = [0u64; 6];
        fields[0] = 4;              // write_size
        fields[2] = write_buf;      // write_buffer
        fields[3] = 64;             // read_size
        fields[5] = read_buf;       // read_buffer
        let mut raw = Vec::new();
        for f in fields { raw.extend_from_slice(&f.to_le_bytes()); }
        vm.mem.write(bwr, &raw).unwrap();

        assert_eq!(
            syscall(&mut vm, SYS_IOCTL, [fd, proto::IOCTL_WRITE_READ, bwr, 0, 0, 0]),
            0
        );
        // read_consumed (field 4, offset 32) must be a BR_NOOP (4 bytes).
        let consumed = vm.mem.read_u64(bwr + 32).unwrap();
        assert_eq!(consumed, 4);
        let br = vm.mem.read_u64(read_buf).unwrap();
        assert_eq!(br as u32, proto::BR_NOOP);
    }

    #[test]
    fn binder_transaction_to_service_manager_replies() {
        use crate::abi::binder::proto;
        use crate::abi::syscalls::SYS_IOCTL;
        let mut vm = Vm::new();
        let fd = open_binder(&mut vm);

        let bwr = 0x20_0000u64;
        let write_buf = 0x21_0000u64;
        let read_buf = 0x22_0000u64;
        vm.mem.map(bwr, vec![0u8; 0x1000]).unwrap();
        vm.mem.map(write_buf, vec![0u8; 0x1000]).unwrap();
        vm.mem.map(read_buf, vec![0u8; 0x1000]).unwrap();

        // BC_TRANSACTION + 64-byte binder_transaction_data, target = handle 0
        // (context manager), code = ADD_SERVICE (3).
        let mut write = Vec::new();
        write.extend_from_slice(&proto::BC_TRANSACTION.to_le_bytes());
        let mut td = [0u8; 64];
        td[0..8].copy_from_slice(&0u64.to_le_bytes());   // target.handle = 0
        td[16..20].copy_from_slice(&3u32.to_le_bytes()); // code = ADD_SERVICE
        write.extend_from_slice(&td);
        vm.mem.write(write_buf, &write).unwrap();

        let mut fields = [0u64; 6];
        fields[0] = write.len() as u64; // write_size
        fields[2] = write_buf;
        fields[3] = 256;                // read_size
        fields[5] = read_buf;
        let mut raw = Vec::new();
        for f in fields { raw.extend_from_slice(&f.to_le_bytes()); }
        vm.mem.write(bwr, &raw).unwrap();

        assert_eq!(
            syscall(&mut vm, SYS_IOCTL, [fd, proto::IOCTL_WRITE_READ, bwr, 0, 0, 0]),
            0
        );
        // Expect BR_TRANSACTION_COMPLETE then BR_REPLY.
        let consumed = vm.mem.read_u64(bwr + 32).unwrap() as usize;
        assert!(consumed > 4, "must contain COMPLETE + REPLY");
        let br = vm.mem.read(read_buf, consumed).unwrap();
        let first = u32::from_le_bytes(br[0..4].try_into().unwrap());
        assert_eq!(first, proto::BR_TRANSACTION_COMPLETE);
        let second_off = 4; // COMPLETE has no payload
        let second = u32::from_le_bytes(br[second_off..second_off + 4].try_into().unwrap());
        assert_eq!(second, proto::BR_REPLY, "add_service must produce a BR_REPLY");
        assert_eq!(vm.binder.services.len(), 1, "service registry must gain an entry");
    }

    #[test]
    fn binder_status_ok() {
        use crate::abi::binder::{BinderBus, Transaction};
        let mut bus = BinderBus::new();
        let h = bus.services.add_service("surfaceflinger");
        assert_eq!(bus.services.get("surfaceflinger"), Some(h));
        bus.transact(Transaction { target: h, code: 1, data: vec![] }).unwrap();
        assert_eq!(bus.delivered().len(), 1);
    }

    /// Stage one BC_TRANSACTION (target = context manager) whose Parcel is a
    /// single String16, then run BINDER_WRITE_READ and return the read buffer
    /// bytes. Addresses are fixed and non-overlapping for test simplicity.
    fn sm_transaction(vm: &mut Vm, fd: u64, code: u32, name: &str) -> Vec<u8> {
        use crate::abi::binder::proto;
        use crate::abi::parcel;
        use crate::abi::syscalls::SYS_IOCTL;
        let bwr = 0x30_0000u64;
        let write_buf = 0x31_0000u64;
        let parcel_buf = 0x32_0000u64;
        let read_buf = 0x33_0000u64;

        let mut p = Vec::new();
        parcel::write_string16(&mut p, name);
        vm.mem.write(parcel_buf, &p).unwrap();

        let mut write = Vec::new();
        write.extend_from_slice(&proto::BC_TRANSACTION.to_le_bytes());
        let mut td = [0u8; 64];
        td[0..8].copy_from_slice(&0u64.to_le_bytes());            // target = mgr
        td[16..20].copy_from_slice(&code.to_le_bytes());
        td[32..40].copy_from_slice(&(p.len() as u64).to_le_bytes()); // data_size
        td[48..56].copy_from_slice(&parcel_buf.to_le_bytes());      // data.ptr.buffer
        write.extend_from_slice(&td);
        vm.mem.write(write_buf, &write).unwrap();

        let mut fields = [0u64; 6];
        fields[0] = write.len() as u64;
        fields[2] = write_buf;
        fields[3] = 256;
        fields[5] = read_buf;
        let mut raw = Vec::new();
        for f in fields { raw.extend_from_slice(&f.to_le_bytes()); }
        vm.mem.write(bwr, &raw).unwrap();

        assert_eq!(syscall(vm, SYS_IOCTL, [fd, proto::IOCTL_WRITE_READ, bwr, 0, 0, 0]), 0);
        let consumed = vm.mem.read_u64(bwr + 32).unwrap() as usize;
        vm.mem.read(read_buf, consumed).unwrap()
    }

    /// The BR_REPLY that follows BR_TRANSACTION_COMPLETE carries a 4-byte
    /// payload in the first word of data.ptr.buffer (offset 48 of the td).
    fn sm_reply_payload(read: &[u8]) -> i32 {
        let complete = 4usize; // BR_TRANSACTION_COMPLETE has no payload
        let br = u32::from_le_bytes(read[complete..complete + 4].try_into().unwrap());
        assert_eq!(br, crate::abi::binder::proto::BR_REPLY, "second command must be BR_REPLY");
        let td_off = complete + 4;
        i32::from_le_bytes(read[td_off + 48..td_off + 52].try_into().unwrap())
    }

    #[test]
    fn binder_add_then_get_service_roundtrip() {
        let mut vm = Vm::new();
        let fd = open_binder(&mut vm);
        for a in [0x30_0000u64, 0x31_0000, 0x32_0000, 0x33_0000] {
            vm.mem.map(a, vec![0u8; 0x1000]).unwrap();
        }

        // addService("surfaceflinger") -> reply status 0, registry gains entry.
        let add = sm_transaction(&mut vm, fd, 3, "surfaceflinger");
        assert_eq!(sm_reply_payload(&add), 0);
        assert_eq!(vm.binder.services.len(), 1);
        let expected = vm.binder.services.get("surfaceflinger").unwrap();
        assert!(expected > 0, "assigned handle must be non-zero");

        // getService("surfaceflinger") -> reply carries the real handle.
        let get = sm_transaction(&mut vm, fd, 1, "surfaceflinger");
        assert_eq!(sm_reply_payload(&get), expected as i32);

        // checkService("nonexistent") -> 0 (null binder / not found).
        let miss = sm_transaction(&mut vm, fd, 2, "nosuchservice");
        assert_eq!(sm_reply_payload(&miss), 0);
    }

    #[test]
    fn infinite_ppoll_with_no_ready_fd_parks_thread() {
        // Linux poll()/ppoll() with an infinite timeout never returns 0. When
        // no fd is ready and another thread could later produce data, the
        // caller must park (wait_fd) rather than spin — otherwise bionic's
        // poll() retry loop burns the entire step budget (init subcontext +
        // property service busy-poll regression).
        use crate::abi::syscalls::{SYS_PPOLL, SYS_SOCKET};
        let mut vm = Vm::new();
        // A second runnable thread makes has_runnable_other() true.
        vm.threads.push(Thread {
            cpu: Cpu::default(),
            tid: vm.next_tid,
            state: ThreadState::Runnable,
            wait_addr: 0,
            wait_fd: false,
            clear_tid: 0,
            pid: 2,
        });
        vm.next_tid += 1;
        // One unconnected socket with no data.
        let fd = syscall(&mut vm, SYS_SOCKET, [1, 1, 0, 0, 0, 0]) as u64;
        let pfds = 0x1000u64;
        vm.mem.map(pfds, vec![0u8; 0x100]).unwrap();
        // pollfd { fd, events=POLLIN, revents=0 }.
        let mut pfd = Vec::new();
        pfd.extend_from_slice(&(fd as u32).to_le_bytes());
        pfd.extend_from_slice(&1u16.to_le_bytes());
        pfd.extend_from_slice(&0u16.to_le_bytes());
        vm.mem.write(pfds, &pfd).unwrap();
        // timeout == NULL => infinite; sigmask == NULL.
        syscall(&mut vm, SYS_PPOLL, [pfds, 1, 0, 0, 0, 0]);
        assert_eq!(vm.current_state, ThreadState::Blocked);
        assert!(vm.pending_wait_fd);
        assert!(vm.pending_block);
    }

    #[test]
    fn zero_timeout_ppoll_returns_zero_without_parking() {
        // A genuine non-blocking poll (timeout {0,0}) must return 0 instead
        // of parking, or init's polling loops would deadlock.
        use crate::abi::syscalls::{SYS_PPOLL, SYS_SOCKET};
        let mut vm = Vm::new();
        vm.threads.push(Thread {
            cpu: Cpu::default(),
            tid: vm.next_tid,
            state: ThreadState::Runnable,
            wait_addr: 0,
            wait_fd: false,
            clear_tid: 0,
            pid: 2,
        });
        vm.next_tid += 1;
        let fd = syscall(&mut vm, SYS_SOCKET, [1, 1, 0, 0, 0, 0]) as u64;
        let pfds = 0x1000u64;
        vm.mem.map(pfds, vec![0u8; 0x100]).unwrap();
        let mut pfd = Vec::new();
        pfd.extend_from_slice(&(fd as u32).to_le_bytes());
        pfd.extend_from_slice(&1u16.to_le_bytes());
        pfd.extend_from_slice(&0u16.to_le_bytes());
        vm.mem.write(pfds, &pfd).unwrap();
        // timespec { tv_sec=0, tv_nsec=0 } at 0x2000.
        let ts = 0x2000u64;
        vm.mem.map(ts, vec![0u8; 0x20]).unwrap();
        let ret = syscall(&mut vm, SYS_PPOLL, [pfds, 1, ts, 0, 0, 0]);
        assert_eq!(ret, 0);
        assert_eq!(vm.current_state, ThreadState::Runnable);
        assert!(!vm.pending_block);
    }

    /// A real UMLAL from Bionic's SELinux-init SIMD scan loop was silently
    /// mis-decoded as FpCvtRound (its loose mask swallowed size=1 SIMD ops),
    /// corrupting the accumulator so the scan loop never terminated and ran
    /// off the guest VMA -> SIGSEGV -> "Attempted to kill init". Lock the
    /// decode and the widening multiply-add semantics here.
    #[test]
    fn umlal_decodes_and_accumulates() {
        // umlal v0.4s, v7.4h, v5.4h
        assert!(matches!(
            decode(0x2e6580e0),
            Ok(Insn::SimdMulAddLong { unsigned: true, high: false, accumulate: true, size: 1, rn: 7, rm: 5, rd: 0 })
        ));
        // smlal / umlal2 / smlal2
        assert!(matches!(
            decode(0x0e6580e0),
            Ok(Insn::SimdMulAddLong { unsigned: false, high: false, size: 1, .. })
        ));
        assert!(matches!(
            decode(0x6e6580e0),
            Ok(Insn::SimdMulAddLong { unsigned: true, high: true, size: 1, .. })
        ));
        // The old FpCvtRound mask must NOT grab these any more.
        assert!(!matches!(decode(0x2e6580e0), Ok(Insn::FpCvtRound { .. })));
        // ... but a genuine fcvtpu still decodes as FpCvtRound.
        assert!(matches!(decode(0x9e290008), Ok(Insn::FpCvtRound { .. })));

        let mut vm = Vm::new();
        // v7 = four 16-bit lanes 3,5,7,9 ; v5 = four 16-bit lanes 2,2,2,2
        vm.cpu.q[7] = 0x0009_0007_0005_0003u128;
        vm.cpu.q[5] = 0x0002_0002_0002_0002u128;
        vm.cpu.q[0] = 0; // empty accumulator (umlal accumulates into Vd)
        vm.exec_one(decode(0x2e6580e0).unwrap(), 0).unwrap();
        // 3*2=6, 5*2=10, 7*2=14, 9*2=18 -> 32-bit lanes
        assert_eq!(
            vm.cpu.q[0],
            0x0000_0012_0000_000e_0000_000a_0000_0006u128
        );
        // A second UMLAL accumulates (Vd += ...) rather than overwriting.
        vm.exec_one(decode(0x2e6580e0).unwrap(), 0).unwrap();
        assert_eq!(
            vm.cpu.q[0],
            0x0000_0024_0000_001c_0000_0014_0000_000cu128
        );

        // UMULL (no accumulate): umull v2.4s, v1.4h, v5.4h = 0x2e65c022,
        // the exact SIGILL insn that followed the UMLAL fix.
        assert!(matches!(
            decode(0x2e65c022),
            Ok(Insn::SimdMulAddLong { unsigned: true, high: false, accumulate: false, size: 1, rn: 1, rm: 5, rd: 2 })
        ));
        let mut vm = Vm::new();
        vm.cpu.q[1] = 0x0009_0007_0005_0003u128;
        vm.cpu.q[5] = 0x0002_0002_0002_0002u128;
        vm.cpu.q[2] = 0xdead_beef_dead_beef_dead_beef_dead_beefu128; // must be overwritten
        vm.exec_one(decode(0x2e65c022).unwrap(), 0).unwrap();
        // 3*2=6, 5*2=10, 7*2=14, 9*2=18, no accumulation of the old Vd.
        assert_eq!(
            vm.cpu.q[2],
            0x0000_0012_0000_000e_0000_000a_0000_0006u128
        );
    }

    /// The SELinux-init SIMD loop also uses UMAXV (horizontal unsigned max).
    /// 0x2e30a862 = umaxv b2, v3.8b used to decode as ILLEGAL -> SIGILL ->
    /// "Attempted to kill init! exitcode=0x4". Lock decode + reduce semantics
    /// for all four forms and make sure CMLT/CMLE (which share the mask) stay.
    #[test]
    fn simd_reduce_minmax_decodes_and_reduces() {
        assert!(matches!(
            decode(0x2e30a862),
            Ok(Insn::SimdReduceMinMax { unsigned: true, min: false, size: 0, q: false, rn: 3, rd: 2 })
        ));
        assert!(matches!(
            decode(0x0e30a862),
            Ok(Insn::SimdReduceMinMax { unsigned: false, min: false, .. })
        ));
        assert!(matches!(
            decode(0x2e31a862),
            Ok(Insn::SimdReduceMinMax { unsigned: true, min: true, .. })
        ));
        assert!(matches!(
            decode(0x0e31a862),
            Ok(Insn::SimdReduceMinMax { unsigned: false, min: true, .. })
        ));
        // The compare-with-zero forms that share narrow_key must be preserved.
        assert!(matches!(decode(0x0e20a800), Ok(Insn::SimdCmpZero { op: 0, .. })));
        assert!(matches!(decode(0x2e209800), Ok(Insn::SimdCmpZero { op: 1, .. })));

        let mut vm = Vm::new();
        // v3 = bytes 0x09,0x02,0x7f,0x04,0x00,0x10,0x03,0x06 (8 lanes)
        vm.cpu.q[3] = 0x0006_0300_1000_047f_0209u128;
        // umaxv b2,v3.8b -> max unsigned byte = 0x7f
        vm.exec_one(decode(0x2e30a862).unwrap(), 0).unwrap();
        assert_eq!(vm.cpu.q[2], 0x7f);
        // uminv b2,v3.8b -> min unsigned byte = 0x00
        vm.exec_one(decode(0x2e31a862).unwrap(), 0).unwrap();
        assert_eq!(vm.cpu.q[2], 0x00);

        // Signed reduce: v3 bytes include 0x7f (=127) and 0x80 (=-128).
        vm.cpu.q[3] = 0x0000_0000_0000_0080_7f02_0100u128;
        // smaxv b2,v3.8b -> max signed = 127 (0x7f)
        vm.exec_one(decode(0x0e30a862).unwrap(), 0).unwrap();
        assert_eq!(vm.cpu.q[2] as u64, 127);
        // sminv b2,v3.8b -> min signed = -128, sign-extended to 0xffff...80
        vm.exec_one(decode(0x0e31a862).unwrap(), 0).unwrap();
        assert_eq!(vm.cpu.q[2] as u64, (-128i64) as u64);
    }

    /// LD1R (load one element + replicate) is another instruction in the same
    /// Bionic SIMD loop: 0x4ddfc923 = ld1r {v3.4s}, [x9], #4 used to be ILLEGAL.
    #[test]
    fn ld1r_decodes_replicates_and_post_indexes() {
        assert!(matches!(
            decode(0x4ddfc923),
            Ok(Insn::SimdLd1R { q: true, size: 2, post: true, rn: 9, rt: 3, .. })
        ));
        // Must not be swallowed by the LDn/STn group.
        assert!(!matches!(decode(0x4ddfc923), Ok(Insn::SimdLdN { .. })));

        let mut vm = Vm::new();
        vm.mem.map_zeroed(0x1000, 0x100, Prot::RW).unwrap();
        // little-endian word 0x11223344 at [0x1000]
        vm.mem.write(0x1000, &0x11223344u32.to_le_bytes()).unwrap();
        vm.cpu.x[9] = 0x1000;
        // ld1r {v3.4s}, [x9], #4 -> v3 = four 32-bit lanes all 0x11223344
        vm.exec_one(decode(0x4ddfc923).unwrap(), 0).unwrap();
        assert_eq!(
            vm.cpu.q[3],
            0x11223344_11223344_11223344_11223344u128
        );
        assert_eq!(vm.cpu.x[9], 0x1004, "post-index must advance by element size");

        // byte form: ld1r {v3.16b}, [x9] = 0x4d40c123 (no post-index)
        vm.mem.write(0x1004, &[0x5au8]).unwrap();
        vm.cpu.x[9] = 0x1004;
        vm.exec_one(decode(0x4d40c123).unwrap(), 0).unwrap();
        assert_eq!(vm.cpu.q[3], 0x5a5a5a5a5a5a5a5a_5a5a5a5a5a5a5a5au128);
        assert_eq!(vm.cpu.x[9], 0x1004, "no post-index form leaves base unchanged");
    }

    /// MLA (vector multiply-add, no widening) appears in the same Bionic SIMD
    /// hash loop: 0x4ea39482 = mla v2.4s, v4.4s, v3.4s (Vd = Vd + Vn*Vm).
    /// It shares the three-same encoding with MUL but opcode[15:12]=0x9.
    #[test]
    fn simd_mla_decodes_and_accumulates() {
        match decode(0x4ea39482) {
            Ok(Insn::SimdThree { op: 20, size: 2, q: true, rn: 4, rm: 3, rd: 2 }) => {}
            other => panic!("mla mis-decoded: {:?}", other),
        }
        let mut vm = Vm::new();
        // v4 = [2,3,4,5] (32-bit lanes), v3 = [10,10,10,10], v2 = [100,0,0,0]
        vm.cpu.q[4] = 0x0000_0005_0000_0004_0000_0003_0000_0002u128;
        vm.cpu.q[3] = 0x0000_000a_0000_000a_0000_000a_0000_000au128;
        vm.cpu.q[2] = 0x0000_0000_0000_0000_0000_0000_0000_0064u128;
        vm.exec_one(decode(0x4ea39482).unwrap(), 0).unwrap();
        // 100+2*10=120, 0+3*10=30, 0+4*10=40, 0+5*10=50
        assert_eq!(
            vm.cpu.q[2],
            0x0000_0032_0000_0028_0000_001e_0000_0078u128
        );
    }

    /// LD1/ST1 single-element structure: {Vt.T}[index], [Xn{,#imm}].
    #[test]
    fn simd_ld1_st1_single_element() {
        use crate::mem::Prot;
        // ld1 {v0.s}[1], [x12] = 0x0d409180 (size=2, index=1, load, no post)
        match decode(0x0d409180) {
            Ok(Insn::SimdLd1Elem { load: true, size: 2, index: 1, post: false, rn: 12, rt: 0, .. }) => {}
            other => panic!("ld1.s mis-decoded: {:?}", other),
        }
        let mut vm = Vm::new();
        vm.mem.map_with_prot(0x20000, vec![0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88], Prot::RW).unwrap();
        vm.cpu.x[12] = 0x20000;
        vm.cpu.q[0] = 0xaabb_ccdd_1122_3344u128;
        vm.exec_one(decode(0x0d409180).unwrap(), 0).unwrap();
        // Read 4 bytes at [x12] = 0x44332211 into lane 1 (bits 32..63);
        // the lane-0 value 0x11223344 and upper 64 bits are preserved.
        assert_eq!(vm.cpu.q[0], 0x0000_0000_0000_0000_4433_2211_1122_3344u128);

        // st1 {v3.s}[0], [x5], #4 = 0x0d9f80a3 (size=2, index=0, store, post by 4)
        match decode(0x0d9f80a3) {
            Ok(Insn::SimdLd1Elem { load: false, size: 2, index: 0, post: true, rm: 31, rn: 5, rt: 3 }) => {}
            other => panic!("st1.s mis-decoded: {:?}", other),
        }
        let mut vm = Vm::new();
        vm.mem.map_with_prot(0x30000, vec![0u8; 8], Prot::RW).unwrap();
        vm.cpu.x[5] = 0x30000;
        vm.cpu.q[3] = 0xdead_beef_1234_5678u128;
        vm.exec_one(decode(0x0d9f80a3).unwrap(), 0).unwrap();
        assert_eq!(vm.mem.read(0x30000, 4).unwrap(), vec![0x78, 0x56, 0x34, 0x12]);
        assert_eq!(vm.cpu.x[5], 0x30004);

        // ld1 {v2.d}[1], [x13] = 0x4d4085a2 (size=3, index=1, load, q=1)
        match decode(0x4d4085a2) {
            Ok(Insn::SimdLd1Elem { load: true, size: 3, index: 1, post: false, rn: 13, rt: 2, .. }) => {}
            other => panic!("ld1.d mis-decoded: {:?}", other),
        }
        let mut vm = Vm::new();
        vm.mem.map_with_prot(
            0x40000,
            vec![0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08],
            Prot::RW,
        ).unwrap();
        vm.cpu.x[13] = 0x40000;
        vm.cpu.q[2] = 0xffff_ffff_ffff_ffff_0000_0000_0000_0000u128;
        vm.exec_one(decode(0x4d4085a2).unwrap(), 0).unwrap();
        assert_eq!(vm.cpu.q[2], 0x0807_0605_0403_0201_0000_0000_0000_0000u128);
    }

    /// SRI/SLI shift-and-insert preserve the correct Vd bits (ARMv8.0).
    #[test]
    fn simd_sri_sli_insert_semantics() {
        // sri v1.8b, v0.8b, #4 = 0x2f0c4401
        let mut vm = Vm::new();
        vm.cpu.q[0] = 0x0000_0000_0000_00aa;
        vm.cpu.q[1] = 0x0000_0000_0000_00f0;
        vm.exec_one(decode(0x2f0c4401).unwrap(), 0).unwrap();
        // SRI: (0xaa >> 4) | (0xf0 & 0xf0) = 0x0a | 0xf0 = 0xfa
        assert_eq!(vm.cpu.q[1] as u8, 0xfa);

        // sli v1.8b, v0.8b, #4 = 0x2f0c5401
        let mut vm = Vm::new();
        vm.cpu.q[0] = 0x0000_0000_0000_000a;
        vm.cpu.q[1] = 0x0000_0000_0000_0005;
        vm.exec_one(decode(0x2f0c5401).unwrap(), 0).unwrap();
        // SLI: (0x0a << 4) | (0x05 & 0x0f) = 0xa0 | 0x05 = 0xa5
        assert_eq!(vm.cpu.q[1] as u8, 0xa5);
    }
}
