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

/// Interpreter / loader errors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InterpError {
    Elf(ElfError),
    Unmapped(u64),
    BadAlignment(u64),
    PermissionDenied(u64),
    AlreadyMapped(u64),
    InvalidInstruction(u32),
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
/// Anonymous `mmap` cursor. Sits between the loaded image/heap and the stack.
const MMAP_BASE: u64 = 0x0000_2000_0000_0000;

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
}

/// Instructions a thread runs before the scheduler preempts it.
const THREAD_QUANTUM: u64 = 20_000;
/// Upper bound on live guest threads; keeps a runaway guest from exhausting
/// host memory.
const MAX_THREADS: usize = 64;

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
    /// Local exclusive monitor: address reserved by the last LDXR/LDAXR of the
    /// running thread. Cleared on every context switch, mirroring hardware.
    pub exclusive: Option<u64>,
    /// When set, every `svc` is recorded in `syscall_log` (debugging aid).
    pub trace: bool,
    pub syscall_log: Vec<(u64, [u64; 6])>,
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
            next_tid: 2,
            current_state: ThreadState::Runnable,
            quantum: THREAD_QUANTUM,
            pending_block: false,
            restart_syscall: false,
            pending_wait_addr: 0,
            pending_wait_fd: false,
            exclusive: None,
            trace: false,
            syscall_log: Vec::new(),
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
            self.step()?;
        }
        Ok(())
    }

    /// Number of live threads, including the running one.
    pub fn thread_count(&self) -> usize {
        self.threads.len() + 1
    }

    /// Whether some *other* thread can make progress.
    fn has_runnable_other(&self) -> bool {
        self.threads.iter().any(|t| t.state == ThreadState::Runnable)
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
        self.current_tid = next.tid;
        self.current_state = next.state;
        self.tls = self.cpu.tls;
        // A reservation never survives a reschedule: the parked thread must
        // re-run its LDXR before its STXR can succeed.
        self.exclusive = None;
        self.threads.push(Thread {
            cpu: prev_cpu,
            tid: prev_tid,
            state: prev_state,
            wait_addr: self.pending_wait_addr,
            wait_fd: self.pending_wait_fd,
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
        match self
            .threads
            .iter()
            .position(|t| t.state == ThreadState::Runnable)
        {
            Some(idx) => {
                let next = self.threads.remove(idx);
                self.cpu = next.cpu;
                self.current_tid = next.tid;
                self.current_state = next.state;
                self.tls = self.cpu.tls;
                self.quantum = THREAD_QUANTUM;
            }
            None => self.exited = Some(code),
        }
    }

    /// Execute exactly one instruction (fetch + decode + execute).
    pub fn step(&mut self) -> Result<(), InterpError> {
        let pc = self.cpu.pc;
        let insn = self.mem.fetch_u32(pc)?;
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
            Insn::LogicalReg { sf, n, opc, shift, imm6, rn, rm, rd } => {
                // In logical instructions, register 31 is XZR (not SP).
                // ORR Rd, XZR, Rm is the canonical MOV-register alias.
                let a = if rn == 31 { 0 } else { read_reg(&self.cpu, rn as u8, sf) };
                let mut b = if rm == 31 {
                    0
                } else {
                    apply_shift(read_reg(&self.cpu, rm as u8, sf), shift, imm6, sf)
                };
                if n {
                    b = truncate(!b, sf);
                }
                let val = match opc {
                    0 => a & b,            // AND / BIC (n==1)
                    1 => a | b,            // ORR / ORN (n==1), also the MOV alias
                    2 => a ^ b,            // EOR / EON (n==1)
                    3 => a & b,            // ANDS / BICS (n==1)
                    _ => unreachable!(),
                };
                let val = truncate(val, sf);
                // In logical instructions Rd==31 is XZR (discard), never SP.
                if rd != 31 {
                    write_reg(&mut self.cpu, rd as u8, val, sf);
                }
                if opc == 3 {
                    // ANDS sets N/Z, clears C/V.
                    self.cpu.n = sign_bit(val, sf);
                    self.cpu.z = val == 0;
                    self.cpu.c = false;
                    self.cpu.v = false;
                }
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
            Insn::LoadStorePair { load, sf, pre, post, imm, rt, rt2, rn } => {
                let scale = if sf { 8u64 } else { 4 };
                let base = if rn == 31 { self.cpu.sp } else { self.cpu.x[rn as usize] };
                let addr = if post { base } else { base.wrapping_add(imm as u64) };
                if load {
                    let raw = self.mem.read(addr, scale as usize)?;
                    let mut buf = [0u8; 8];
                    buf[..raw.len()].copy_from_slice(&raw);
                    write_xzr(&mut self.cpu, rt as u8, u64::from_le_bytes(buf), sf);
                    let raw2 = self.mem.read(addr.wrapping_add(scale), scale as usize)?;
                    let mut buf2 = [0u8; 8];
                    buf2[..raw2.len()].copy_from_slice(&raw2);
                    write_xzr(&mut self.cpu, rt2 as u8, u64::from_le_bytes(buf2), sf);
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
            Insn::LoadStoreReg { store, signed, size, rn, rt, rm, option, scale } => {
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
                    let val = u64::from_le_bytes(buf);
                    let val = if signed && size < 3 {
                        sign_extend(val & ((1u64 << (size + 1) * 8) - 1), (size + 1) * 8) as u64
                    } else {
                        val
                    };
                    write_xzr(&mut self.cpu, rt as u8, val, size == 3 || signed);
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
                let a = read_reg(&self.cpu, rn as u8, sf);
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
            Insn::LoadStoreUnscaled { store, signed, size, pre, post, imm, rn, rt } => {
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
                        let shift = 64 - (size + 1) * 8;
                        val = (((val << shift) as i64) >> shift) as u64;
                    }
                    write_xzr(&mut self.cpu, rt as u8, val, size == 3);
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
                (true, SYS_TPIDR_EL0) => {
                    let v = read_xzr(&self.cpu, rt as u8, true);
                    self.cpu.tls = v;
                    self.tls = v;
                }
                (false, SYS_TPIDR_EL0) => {
                    let v = self.cpu.tls;
                    write_xzr(&mut self.cpu, rt as u8, v, true);
                }
                (false, SYS_CNTVCT_EL0) | (false, SYS_CNTPCT_EL0) => {
                    // Synthetic monotonic counter derived from executed steps.
                    let v = 1_700_000_000u64.wrapping_mul(1_000_000).wrapping_add(self.steps);
                    write_xzr(&mut self.cpu, rt as u8, v, true);
                }
                (false, SYS_CNTFRQ_EL0) => write_xzr(&mut self.cpu, rt as u8, 1_000_000, true),
                (false, SYS_DCZID_EL0) => write_xzr(&mut self.cpu, rt as u8, 0x10, true),
                (false, SYS_CTR_EL0) => write_xzr(&mut self.cpu, rt as u8, 0x0004_4404, true),
                (false, SYS_FPCR) => {
                    let v = self.cpu.fpcr;
                    write_xzr(&mut self.cpu, rt as u8, v, true);
                }
                (true, SYS_FPCR) => {
                    self.cpu.fpcr = read_xzr(&self.cpu, rt as u8, true);
                }
                (false, SYS_FPSR) => {
                    let v = self.cpu.fpsr;
                    write_xzr(&mut self.cpu, rt as u8, v, true);
                }
                (true, SYS_FPSR) => {
                    self.cpu.fpsr = read_xzr(&self.cpu, rt as u8, true);
                }
                (false, SYS_NZCV) => {
                    let v = (self.cpu.n as u64) << 31
                        | (self.cpu.z as u64) << 30
                        | (self.cpu.c as u64) << 29
                        | (self.cpu.v as u64) << 28;
                    write_xzr(&mut self.cpu, rt as u8, v, true);
                }
                (true, SYS_NZCV) => {
                    let v = read_xzr(&self.cpu, rt as u8, true);
                    self.cpu.n = v & (1 << 31) != 0;
                    self.cpu.z = v & (1 << 30) != 0;
                    self.cpu.c = v & (1 << 29) != 0;
                    self.cpu.v = v & (1 << 28) != 0;
                }
                (false, SYS_SP_EL0) => {
                    let v = self.cpu.sp;
                    write_xzr(&mut self.cpu, rt as u8, v, true);
                }
                (true, SYS_SP_EL0) => {
                    self.cpu.sp = read_xzr(&self.cpu, rt as u8, true);
                }
                _ => {}
            },
            Insn::Svc(imm) => {
                if imm != 0 {
                    return Err(InterpError::Unsupported("svc with imm != 0"));
                }
                // Advance past the `svc` *before* dispatching. A syscall may
                // terminate this thread and promote another one, and the
                // trailing pc write must never land on the newly scheduled CPU.
                if self.trace {
                    let nr = self.cpu.x[8];
                    let args = [
                        self.cpu.x[0],
                        self.cpu.x[1],
                        self.cpu.x[2],
                        self.cpu.x[3],
                        self.cpu.x[4],
                        self.cpu.x[5],
                    ];
                    if self.syscall_log.len() >= 512 {
                        self.syscall_log.remove(0);
                    }
                    self.syscall_log.push((nr, args));
                }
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
            Insn::SimdLdSt { store, bytes, pre, post, imm, rn, rt } => {
                let base = if rn == 31 { self.cpu.sp } else { self.cpu.x[rn as usize] };
                let addr = if post { base } else { base.wrapping_add(imm as u64) };
                if store {
                    let raw = self.cpu.q[rt as usize].to_le_bytes();
                    self.mem.write(addr, &raw[..bytes as usize])?;
                } else {
                    let raw = self.mem.read(addr, bytes as usize)?;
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
                let mask = if q { u128::MAX } else { u64::MAX as u128 };
                let v = if op >= 13 {
                    // BSL/BIF/BIT/ORN read the destination as a source operand.
                    let d = self.cpu.q[rd as usize];
                    let value = match op {
                        13 => (d & b) | (a & !b), // BIF: keep Vd where Vm==1, else Vn
                        14 => (d & !b) | (a & b), // BSL/BIT: take Vn where Vm==1
                        _ => a | !b,              // ORN
                    };
                    value & mask
                } else {
                    simd_three(op, size, q, a, b)
                };
                self.cpu.q[rd as usize] = v;
            }
            Insn::SimdCmpZero { op, size, q, rn, rd } => {
                let a = self.cpu.q[rn as usize];
                let mask = if q { u128::MAX } else { u64::MAX as u128 };
                let v = match op {
                    0 => simd_three(6, size, q, a, 0),
                    1 => simd_three(11, size, q, a, 0),
                    2 => simd_three(10, size, q, a, 0),
                    3 => simd_three(10, size, q, a, 0) ^ mask,
                    _ => simd_three(11, size, q, a, 0) ^ mask,
                };
                self.cpu.q[rd as usize] = v & mask;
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
            Insn::SimdRev { op, esize, q, rn, rd } => {
                let v = self.cpu.q[rn as usize];
                let lanes = if q { 128 / esize } else { 64 / esize };
                let mut out = 0u128;
                for i in 0..lanes {
                    let lane = q_lane(v, esize, i);
                    let r = if op == 3 {
                        lane.to_le_bytes().iter().map(|b| b.count_ones() as u64).sum::<u64>()
                    } else {
                        let bytes = (esize / 8) as usize;
                        let src = lane.to_le_bytes();
                        let mut rev = [0u8; 8];
                        for j in 0..bytes {
                            rev[j] = src[bytes - 1 - j];
                        }
                        u64::from_le_bytes(rev)
                    };
                    out |= (r as u128) << (i * esize);
                }
                self.cpu.q[rd as usize] = out;
            }
            Insn::SimdExt { q, rn, rm, rd, imm } => {
                let a = self.cpu.q[rn as usize];
                let b = self.cpu.q[rm as usize];
                let shift = imm * 8;
                let out = if shift == 0 {
                    b
                } else {
                    (b >> shift) | (a << (128 - shift))
                };
                self.cpu.q[rd as usize] = if q { out } else { out & 0xffff_ffff_ffff_ffff };
            }
            Insn::SimdPerm { op, size, q, rn, rm, rd } => {
                let a = self.cpu.q[rn as usize];
                let b = self.cpu.q[rm as usize];
                self.cpu.q[rd as usize] = simd_perm(op, size, q, a, b);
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
            Insn::SimdAddpScalar { rn, rd } => {
                let v = self.cpu.q[rn as usize];
                let sum = q_lane(v, 64, 0).wrapping_add(q_lane(v, 64, 1));
                self.cpu.q[rd as usize] = sum as u128;
            }
            Insn::FpBin { op, sf, rn, rm, rd } => {
                let a = self.cpu.q[rn as usize];
                let b = self.cpu.q[rm as usize];
                if sf {
                    let x = f64::from_bits(a as u64);
                    let y = f64::from_bits(b as u64);
                    let z = match op {
                        0 => x + y,
                        1 => x - y,
                        2 => x * y,
                        3 => x / y,
                        4 => x.max(y),
                        5 => x.min(y),
                        _ => -(x * y), // FNMUL
                    };
                    self.cpu.q[rd as usize] = z.to_bits() as u128;
                } else {
                    let x = f32::from_bits(a as u32);
                    let y = f32::from_bits(b as u32);
                    let z = match op {
                        0 => x + y,
                        1 => x - y,
                        2 => x * y,
                        3 => x / y,
                        4 => x.max(y),
                        5 => x.min(y),
                        _ => -(x * y), // FNMUL
                    };
                    self.cpu.q[rd as usize] = z.to_bits() as u128;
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
            Insn::FpCmp { sf, rn, rm } => {
                let a = self.cpu.q[rn as usize];
                let b = if rm == 0 { 0 } else { self.cpu.q[rm as usize] };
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
                    let value = if op == 0 {
                        (raw as i64) as f64 / scale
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
                    let int = if op == 2 {
                        value as i64 as u64
                    } else {
                        value as u64
                    };
                    write_xzr(&mut self.cpu, rd as u8, int, sf);
                }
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
            Insn::AtomicLdSt { store, size, rn, rt } => {
                let width = 1usize << size;
                let addr = read_reg(&self.cpu, rn as u8, true);
                if store {
                    let val = read_xzr(&self.cpu, rt as u8, size == 3).to_le_bytes();
                    self.mem.write(addr, &val[..width])?;
                } else {
                    let raw = self.mem.read(addr, width)?;
                    let mut buf = [0u8; 8];
                    buf[..width].copy_from_slice(&raw);
                    write_xzr(&mut self.cpu, rt as u8, u64::from_le_bytes(buf), size == 3);
                }
            }
            Insn::Exclusive { store, acquire: _, size, rs, rn, rt } => {
                let width = 1usize << size;
                let addr = read_reg(&self.cpu, rn as u8, true);
                if store {
                    let ok = self.exclusive == Some(addr);
                    if ok {
                        let val = read_xzr(&self.cpu, rt as u8, size == 3).to_le_bytes();
                        self.mem.write(addr, &val[..width])?;
                    }
                    self.exclusive = None;
                    write_xzr(&mut self.cpu, rs as u8, if ok { 0 } else { 1 }, false);
                } else {
                    let raw = self.mem.read(addr, width)?;
                    let mut buf = [0u8; 8];
                    buf[..width].copy_from_slice(&raw);
                    write_xzr(&mut self.cpu, rt as u8, u64::from_le_bytes(buf), size == 3);
                    self.exclusive = Some(addr);
                }
            }
            Insn::LseAtomic { op, size, rs, rn, rt } => {
                let width = 1usize << size;
                let addr = read_reg(&self.cpu, rn as u8, true);
                let raw = self.mem.read(addr, width)?;
                let mut buf = [0u8; 8];
                buf[..width].copy_from_slice(&raw);
                let old = u64::from_le_bytes(buf);
                let operand = read_xzr(&self.cpu, rs as u8, size == 3);
                let m = if width == 8 { u64::MAX } else { (1u64 << (width * 8)) - 1 };
                let (a, b) = (old & m, operand & m);
                let sh = 64 - (width as u32) * 8;
                let new = match op {
                    0 => a.wrapping_add(b),
                    1 => a & !b,
                    2 => a ^ b,
                    3 => a | b,
                    4 => {
                        if ((a << sh) as i64) >= ((b << sh) as i64) { a } else { b }
                    }
                    5 => {
                        if ((a << sh) as i64) <= ((b << sh) as i64) { a } else { b }
                    }
                    6 => {
                        if a >= b { a } else { b }
                    }
                    7 => {
                        if a <= b { a } else { b }
                    }
                    _ => b, // SWP
                } & m;
                self.mem.write(addr, &new.to_le_bytes()[..width])?;
                if rt != 31 {
                    write_xzr(&mut self.cpu, rt as u8, old, size == 3);
                }
            }
            Insn::LseCas { size, pair, rs, rn, rt } => {
                let width = 1usize << size;
                let addr = read_reg(&self.cpu, rn as u8, true);
                let count = if pair { 2usize } else { 1 };
                let mut equal = true;
                for i in 0..count {
                    let raw = self.mem.read(addr + (i * width) as u64, width)?;
                    let mut buf = [0u8; 8];
                    buf[..width].copy_from_slice(&raw);
                    let expected = read_xzr(&self.cpu, (rs as usize + i) as u8, size == 3);
                    if u64::from_le_bytes(buf) != expected {
                        equal = false;
                        break;
                    }
                }
                if equal {
                    for i in 0..count {
                        let val = read_xzr(&self.cpu, (rt as usize + i) as u8, size == 3);
                        self.mem.write(addr + (i * width) as u64, &val.to_le_bytes()[..width])?;
                    }
                }
                write_xzr(&mut self.cpu, rs as u8, if equal { 0 } else { 1 }, false);
            }
            Insn::CondCmp { sf, sub, reg, cond, rn, op2, nzcv } => {
                let a = read_xzr(&self.cpu, rn as u8, sf);
                if condition(&self.cpu, cond) {
                    let b = if reg {
                        read_xzr(&self.cpu, op2 as u8, sf)
                    } else {
                        op2 as u64
                    };
                    let result = if sub {
                        truncate(a.wrapping_sub(b), sf)
                    } else {
                        truncate(a.wrapping_add(b), sf)
                    };
                    set_add_sub_flags(&mut self.cpu, a, b, result, sub, sf);
                } else {
                    self.cpu.n = nzcv & 8 != 0;
                    self.cpu.z = nzcv & 4 != 0;
                    self.cpu.c = nzcv & 2 != 0;
                    self.cpu.v = nzcv & 1 != 0;
                }
            }
            Insn::Extr { sf, rn, rm, imms, rd } => {
                let hi = read_xzr(&self.cpu, rn as u8, sf);
                let lo = read_xzr(&self.cpu, rm as u8, sf);
                let val = if sf {
                    (((hi as u128) << 64) | (lo as u128)) >> imms
                } else {
                    ((((hi & 0xffff_ffff) as u128) << 32) | ((lo & 0xffff_ffff) as u128)) >> imms
                };
                write_xzr(&mut self.cpu, rd as u8, truncate(val as u64, sf), sf);
            }
            Insn::Data2Src { op, sf, rm, rn, rd } => {
                let a = read_xzr(&self.cpu, rn as u8, sf);
                let b = read_xzr(&self.cpu, rm as u8, sf);
                let bits = if sf { 64 } else { 32 };
                let m = width_mask(sf);
                let val = match op {
                    2 => {
                        if b == 0 { 0 } else { a / b }
                    }
                    3 => {
                        if b == 0 {
                            0
                        } else if sf {
                            (a as i64).checked_div(b as i64).unwrap_or(a as i64) as u64
                        } else {
                            let sa = a as u32 as i32;
                            let sb = b as u32 as i32;
                            (sa.checked_div(sb).unwrap_or(sa) as u32) as u64
                        }
                    }
                    8 => ((a << (b & (bits - 1))) & m) as u64,
                    9 => a >> (b & (bits - 1)),
                    10 => {
                        if sf {
                            ((a as i64) >> (b & 63)) as u64
                        } else {
                            (((a as u32 as i32) >> (b & 31)) as u32) as u64
                        }
                    }
                    11 => {
                        let s = b & (bits - 1);
                        if s == 0 {
                            a
                        } else {
                            ((a >> s) | (a << (bits - s))) & m
                        }
                    }
                    16..=23 => {
                        let bytes = match op {
                            16 | 20 => 1,
                            17 | 21 => 2,
                            18 | 22 => 4,
                            _ => 8,
                        };
                        let poly = if op >= 20 { 0x82F6_3B78 } else { 0xEDB8_8320 };
                        let crc = (a & 0xffff_ffff) as u32;
                        crc32_step(crc, b, bytes, poly) as u64
                    }
                    _ => 0,
                };
                write_xzr(&mut self.cpu, rd as u8, truncate(val, sf), sf);
            }
            Insn::Data1Src { op, sf, rn, rd } => {
                let v = read_xzr(&self.cpu, rn as u8, sf);
                let bits = if sf { 64 } else { 32 };
                let m = width_mask(sf);
                let val = match op {
                    0 => v.reverse_bits().wrapping_shr(64 - bits),
                    1 => {
                        let mut out = 0u64;
                        for i in 0..(bits / 16) {
                            let half = (v >> (i * 16)) & 0xffff;
                            out |= (half.swap_bytes() >> 48) << (i * 16);
                        }
                        out
                    }
                    2 => {
                        if sf {
                            let mut out = 0u64;
                            for i in 0..2 {
                                let w = (v >> (i * 32)) & 0xffff_ffff;
                                out |= w.swap_bytes().rotate_right(32) << (i * 32);
                            }
                            out
                        } else {
                            v.swap_bytes() >> 32
                        }
                    }
                    3 => v.swap_bytes().wrapping_shr(64 - bits),
                    4 => (v.leading_zeros() as u64).saturating_sub((64 - bits) as u64),
                    5 => {
                        if v == 0 || v == m {
                            (bits - 1) as u64
                        } else {
                            let x = if sf { v } else { (v as u32 as i32) as i64 as u64 };
                            let y = x ^ (x << 1);
                            let lz = if sf { y.leading_zeros() } else {
                                (y as u32).leading_zeros()
                            };
                            (lz.saturating_sub(1)) as u64
                        }
                    }
                    _ => 0,
                };
                write_xzr(&mut self.cpu, rd as u8, truncate(val, sf), sf);
            }
            Insn::AdcSbc { sf, sub, set_flags, rm, rn, rd } => {
                let m = width_mask(sf);
                let sign = 1u64 << (if sf { 63 } else { 31 });
                let a = read_xzr(&self.cpu, rn as u8, sf) & m;
                let b0 = read_xzr(&self.cpu, rm as u8, sf) & m;
                let carry = if self.cpu.c { 1u128 } else { 0 };
                let b = b0 as u128 + carry;
                let engadin = a as u128 + b;
                let r = engadin & m as u128;
                if sub {
                    let rsub = (a as u128).wrapping_sub(b);
                    let res = (rsub & m as u128) as u64;
                    if set_flags {
                        self.cpu.n = res & sign != 0;
                        self.cpu.z = res == 0;
                        self.cpu.c = a as u128 >= b;
                        self.cpu.v = ((a ^ res) & (b0 ^ res) & sign) != 0;
                    }
                    write_xzr(&mut self.cpu, rd as u8, res, sf);
                } else {
                    let res = r as u64;
                    if set_flags {
                        self.cpu.n = res & sign != 0;
                        self.cpu.z = res == 0;
                        self.cpu.c = engadin > m as u128;
                        self.cpu.v = ((a ^ res) & ((b as u64) ^ res) & sign) != 0;
                    }
                    write_xzr(&mut self.cpu, rd as u8, res, sf);
                }
            }
            Insn::MteGpr { op, rn, rm, rd } => {
                let a = read_xzr(&self.cpu, rn as u8, true);
                let b = read_xzr(&self.cpu, rm as u8, true);
                match op {
                    0 | 1 => {
                        let res = a.wrapping_sub(b);
                        write_xzr(&mut self.cpu, rd as u8, res, true);
                        if op == 1 {
                            self.cpu.n = (res as i64) < 0;
                            self.cpu.z = res == 0;
                            self.cpu.c = a >= b;
                            self.cpu.v = false;
                        }
                    }
                    _ => write_xzr(&mut self.cpu, rd as u8, a, true),
                }
            }
            Insn::MteMem { op, mode, rt, rn, imm } => {
                let base = read_reg(&self.cpu, rn as u8, true);
                let addr = base.wrapping_add(imm as u64);
                match op {
                    1 => {
                        // STZG: zero 16 bytes.
                        self.mem.write(addr, &[0u8; 16])?;
                    }
                    3 => {
                        // STZ2G: zero 32 bytes.
                        self.mem.write(addr, &[0u8; 32])?;
                    }
                    4 | 6 => {
                        // LDG / LDGM: untagged address in Rt.
                        if rt != 31 {
                            write_xzr(&mut self.cpu, rt as u8, addr, true);
                        }
                    }
                    _ => {}
                }
                // Offset modes 00/10 do not write back; 01 post, 11 pre.
                let wb = match mode {
                    1 => Some(base.wrapping_add(imm as u64)),
                    3 => Some(addr),
                    _ => None,
                };
                if let Some(nb) = wb {
                    write_reg(&mut self.cpu, rn as u8, nb, true);
                }
            }
            Insn::DcZva { rt } => {
                let addr = read_xzr(&self.cpu, rt as u8, true) & !63u64;
                self.mem.write(addr, &[0u8; 64])?;
            }
            Insn::MsrPstate { .. } => {}
            Insn::Brk => return Err(InterpError::Unsupported("brk")),
            Insn::SimdLdStReg { store, bytes, rn, rt, rm, option, s } => {
                let base = read_reg(&self.cpu, rn as u8, true);
                let raw = read_xzr(&self.cpu, rm as u8, true);
                let mut index = match option {
                    0b010 => raw & 0xffff_ffff,
                    0b110 => (raw as u32 as i32) as i64 as u64,
                    0b111 => raw,
                    _ => raw,
                };
                if s {
                    index = index.wrapping_shl(bytes.trailing_zeros());
                }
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
            Insn::SimdMulti { store, q, size, count, post, rm, rn, rt } => {
                let base = read_reg(&self.cpu, rn as u8, true);
                let bytes = if q { 16usize } else { 8 };
                for i in 0..count as usize {
                    let reg = ((rt as usize + i) & 0x1f) as usize;
                    let addr = base.wrapping_add((i * bytes) as u64);
                    if store {
                        let raw = self.cpu.q[reg].to_le_bytes();
                        self.mem.write(addr, &raw[..bytes])?;
                    } else {
                        let raw = self.mem.read(addr, bytes)?;
                        let mut buf = [0u8; 16];
                        buf[..raw.len()].copy_from_slice(&raw);
                        self.cpu.q[reg] = u128::from_le_bytes(buf);
                    }
                }
                let _ = size;
                if post {
                    let inc = if rm == 31 {
                        (count as u64) * bytes as u64
                    } else {
                        read_xzr(&self.cpu, rm as u8, true)
                    };
                    write_reg(&mut self.cpu, rn as u8, base.wrapping_add(inc), true);
                }
            }
            Insn::SimdRepl { q, size, count, rn, rt } => {
                let base = read_reg(&self.cpu, rn as u8, true);
                let esize = 8u32 << size;
                let raw = self.mem.read(base, (esize / 8) as usize)?;
                let mut buf = [0u8; 8];
                buf[..raw.len()].copy_from_slice(&raw);
                let elem = u64::from_le_bytes(buf);
                let m = lane_mask(esize) as u128;
                let lanes = if q { 128 / esize } else { 64 / esize };
                let mut out = 0u128;
                for i in 0..lanes {
                    out |= ((elem & lane_mask(esize)) as u128 & m) << (i * esize);
                }
                for i in 0..count as usize {
                    self.cpu.q[((rt as usize + i) & 0x1f)] = out;
                }
            }
            Insn::SimdNarrow { op, q, size, rn, rd } => {
                let src = self.cpu.q[rn as usize];
                let src_esize = 16u32 << size;
                let dst_esize = 8u32 << size;
                let count = 128 / src_esize;
                let dm = lane_mask(dst_esize);
                let mut out = if q { self.cpu.q[rd as usize] } else { 0u128 };
                for i in 0..count {
                    let v = q_lane(src, src_esize, i);
                    let signed = sext_lane(v, src_esize);
                    let smax = (dm >> 1) as i64;
                    let smin = -(smax as i64) - 1;
                    let narrowed = match op {
                        0 => v & dm, // XTN
                        1 => signed.clamp(smin, smax) as u64 & dm, // SQXTN
                        2 => if signed < 0 { 0 } else { v.min(dm) }, // UQXTN
                        _ => if signed < 0 { 0 } else { v.min(dm) }, // SQXTUN
                    };
                    let lane = i + if q { count } else { 0 };
                    out |= ((narrowed & dm) as u128) << (lane * dst_esize);
                }
                self.cpu.q[rd as usize] = out;
            }
            Insn::SimdShiftNarrow { round, q, size, shift, rn, rd } => {
                let src = self.cpu.q[rn as usize];
                let src_esize = 16u32 << size;
                let dst_esize = 8u32 << size;
                let count = 128 / src_esize;
                let dm = lane_mask(dst_esize);
                let mut out = if q { self.cpu.q[rd as usize] } else { 0u128 };
                for i in 0..count {
                    let v = q_lane(src, src_esize, i);
                    let mut r = if shift == 0 { v } else { v >> shift };
                    if round && shift > 0 {
                        r = (v + (1u64 << (shift - 1))) >> shift;
                    }
                    let lane = i + if q { count } else { 0 };
                    out |= ((r & dm) as u128) << (lane * dst_esize);
                }
                self.cpu.q[rd as usize] = out;
            }
            Insn::SimdPairwise { op, size, q, rn, rm, rd } => {
                let a = self.cpu.q[rn as usize];
                let b = self.cpu.q[rm as usize];
                let esize = 8u32 << size;
                let lanes = if q { 128 / esize } else { 64 / esize };
                let half = lanes / 2;
                let m = lane_mask(esize);
                let mut out = 0u128;
                for i in 0..half {
                    let x = q_lane(a, esize, 2 * i);
                    let y = q_lane(a, esize, 2 * i + 1);
                    let z = q_lane(b, esize, 2 * i);
                    let w = q_lane(b, esize, 2 * i + 1);
                    let lo = pairwise_op(op, esize, x, y, m);
                    let hi = pairwise_op(op, esize, z, w, m);
                    out |= (lo as u128) << (i * esize);
                    out |= (hi as u128) << ((i + half) * esize);
                }
                self.cpu.q[rd as usize] = out;
            }
            Insn::SimdAddlp { op, size, q, rn, rd } => {
                let a = self.cpu.q[rn as usize];
                let src_esize = 8u32 << size;
                let dst_esize = src_esize * 2;
                let out_lanes = if q { 128 / dst_esize } else { 64 / dst_esize };
                let signed = op == 0 || op == 2;
                let accumulate = op >= 2;
                let dm = lane_mask(dst_esize);
                let mut out = if accumulate { self.cpu.q[rd as usize] } else { 0u128 };
                for i in 0..out_lanes {
                    let x = q_lane(a, src_esize, 2 * i);
                    let y = q_lane(a, src_esize, 2 * i + 1);
                    let sum = if signed {
                        (sext_lane(x, src_esize) + sext_lane(y, src_esize)) as u64
                    } else {
                        x.wrapping_add(y)
                    } & dm;
                    let mut val = sum;
                    if accumulate {
                        val = val.wrapping_add(q_lane(out, dst_esize, i)) & dm;
                    }
                    let shift = i * dst_esize;
                    out = (out & !((dm as u128) << shift)) | ((val as u128) << shift);
                }
                self.cpu.q[rd as usize] = out;
            }
            Insn::SimdAcross { op, size, q, rn, rd } => {
                let a = self.cpu.q[rn as usize];
                let esize = 8u32 << size;
                let lanes = if q { 128 / esize } else { 64 / esize };
                let dst_esize = if op == 1 || op == 2 { esize * 2 } else { esize };
                let mut acc: i128 = 0;
                let mut first = true;
                for i in 0..lanes {
                    let v = q_lane(a, esize, i);
                    match op {
                        0 => acc += v as i128,
                        1 | 2 => acc += sext_lane(v, esize) as i128,
                        3 => {
                            let u = v as i128;
                            acc = if first { u } else { acc.max(u) };
                        }
                        4 => {
                            let s = sext_lane(v, esize) as i128;
                            acc = if first { s } else { acc.max(s) };
                        }
                        5 => {
                            let u = v as i128;
                            acc = if first { u } else { acc.min(u) };
                        }
                        _ => {
                            let s = sext_lane(v, esize) as i128;
                            acc = if first { s } else { acc.min(s) };
                        }
                    }
                    first = false;
                }
                let mask = if dst_esize >= 128 {
                    u128::MAX
                } else {
                    (1u128 << dst_esize) - 1
                };
                self.cpu.q[rd as usize] = (acc as u128) & mask;
            }
            Insn::SimdShiftReg { signed, size, q, rn, rm, rd } => {
                let a = self.cpu.q[rn as usize];
                let b = self.cpu.q[rm as usize];
                let esize = 8u32 << size;
                let lanes = if q { 128 / esize } else { 64 / esize };
                let m = lane_mask(esize);
                let mut out = 0u128;
                for i in 0..lanes {
                    let x = q_lane(a, esize, i);
                    let shift = q_lane(b, esize, i) as i64;
                    let r = if shift >= 0 {
                        let s = shift as u32;
                        if s >= esize { 0 } else { (x << s) & m }
                    } else {
                        let s = (-shift) as u32;
                        if signed {
                            let sx = sext_lane(x, esize);
                            if s >= esize {
                                if sx < 0 { m } else { 0 }
                            } else {
                                ((sx >> s) as u64) & m
                            }
                        } else if s >= esize {
                            0
                        } else {
                            x >> s
                        }
                    };
                    out |= (r as u128) << (i * esize);
                }
                self.cpu.q[rd as usize] = out;
            }
            Insn::SimdTbl { q, len, tbx, rn, rm, rd } => {
                let idx = self.cpu.q[rm as usize];
                let mut table = [0u8; 64];
                for i in 0..(len as usize + 1) {
                    let reg = ((rn as usize + i) & 0x1f) as usize;
                    let bytes = self.cpu.q[reg].to_le_bytes();
                    table[i * 16..(i + 1) * 16].copy_from_slice(&bytes);
                }
                let table_len = (len as usize + 1) * 16;
                let mut out_bytes = if tbx { self.cpu.q[rd as usize].to_le_bytes() } else { [0u8; 16] };
                let lanes = if q { 16 } else { 8 };
                for i in 0..lanes {
                    let index = idx.to_le_bytes()[i] as usize;
                    if index < table_len {
                        out_bytes[i] = table[index];
                    } else if !tbx {
                        out_bytes[i] = 0;
                    }
                }
                self.cpu.q[rd as usize] = u128::from_le_bytes(out_bytes);
            }
            Insn::SimdIns { q, size, index, rn, rd } => {
                let esize = 8u32 << size;
                let val = read_xzr(&self.cpu, rn as u8, size == 3);
                let m = lane_mask(esize) as u128;
                let shift = index * esize;
                let cur = self.cpu.q[rd as usize];
                let _ = q;
                self.cpu.q[rd as usize] = (cur & !(m << shift)) | ((val as u128 & m) << shift);
            }
            Insn::SimdMovImm { q, op, cmode, o2, imm8, rd } => {
                if cmode == 0xf {
                    // FMOV Vd.T, #imm8.
                    let bits = if o2 { 16 } else { 32 };
                    let f = vfp_expand_imm(imm8, false);
                    let elem = if bits == 32 { f as u64 } else { f as u64 & 0xffff };
                    let m = lane_mask(bits);
                    let lanes = if q { 128 / bits } else { 64 / bits };
                    let mut out = 0u128;
                    for i in 0..lanes {
                        out |= ((elem & m) as u128) << (i * bits);
                    }
                    self.cpu.q[rd as usize] = out;
                } else if let Some(v) = simd_modified_imm(q, op, cmode, imm8) {
                    self.cpu.q[rd as usize] = v;
                }
            }
            Insn::FpSel { sf, cond, rn, rm, rd } => {
                let val = if condition(&self.cpu, cond) {
                    self.cpu.q[rn as usize]
                } else {
                    self.cpu.q[rm as usize]
                };
                let mask: u128 = if sf { u128::MAX } else { 0xffff_ffff };
                self.cpu.q[rd as usize] = val & mask;
            }
            Insn::FpCc { sf, rn, rm, nzcv } => {
                let a = f64_reg(self.cpu.q[rn as usize], sf);
                let b = f64_reg(self.cpu.q[rm as usize], sf);
                if a.is_nan() || b.is_nan() {
                    self.cpu.n = false;
                    self.cpu.z = false;
                    self.cpu.c = true;
                    self.cpu.v = true;
                } else if a == b {
                    self.cpu.n = nzcv & 8 != 0;
                    self.cpu.z = true;
                    self.cpu.c = nzcv & 2 != 0;
                    self.cpu.v = nzcv & 1 != 0;
                } else if a < b {
                    self.cpu.n = nzcv & 8 != 0;
                    self.cpu.z = false;
                    self.cpu.c = false;
                    self.cpu.v = nzcv & 1 != 0;
                } else {
                    self.cpu.n = nzcv & 8 != 0;
                    self.cpu.z = false;
                    self.cpu.c = true;
                    self.cpu.v = nzcv & 1 != 0;
                }
            }
            Insn::LoadStore { store, signed, size, imm12, rn, rt } => {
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
                    write_xzr(&mut self.cpu, rt as u8, val, scale == 8 || signed);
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

    pub(crate) fn fill_random(&mut self, n: usize) -> Vec<u8> {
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
        match nr {
            SYS_WRITE => {
                // write(fd, buf, len)
                let data = self.mem.read(a1, a2 as usize)?;
                let n = self.fs.write(a0, &data, &mut self.output);
                if n > 0 {
                    self.wake_readers();
                }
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
            SYS_OPENAT => {
                // openat(dirfd, pathname, flags, mode) — decode NUL-terminated path.
                let path = self.read_cstring(a1)?;
                self.cpu.x[0] = self.fs.open_at(a0 as i64, &path, a2) as u64;
            }
            SYS_CLOSE => {
                self.cpu.x[0] = self.fs.close(a0) as u64;
            }
            SYS_DUP | SYS_DUP3 => {
                self.cpu.x[0] = self.fs.dup(a0) as u64;
            }
            SYS_FCNTL => {
                // F_GETFL/F_SETFL are accepted as no-ops; descriptors are always
                // in the state the guest expects.
                self.cpu.x[0] = 0;
            }
            SYS_PIPE2 => {
                let (r, w) = self.fs.pipe2();
                if r < 0 {
                    self.cpu.x[0] = r as u64;
                } else {
                    // The kernel ABI is `int pipefd[2]`: two 32-bit descriptors.
                    self.mem.write(a0, &(r as i32).to_le_bytes())?;
                    self.mem.write(a0 + 4, &(w as i32).to_le_bytes())?;
                    self.cpu.x[0] = 0;
                }
            }
            SYS_SOCKETPAIR => {
                // socketpair(domain, type, protocol, sv[2])
                let (x, y) = self.fs.socketpair();
                if x < 0 {
                    self.cpu.x[0] = x as u64;
                } else {
                    self.mem.write(a3, &(x as i32).to_le_bytes())?;
                    self.mem.write(a3 + 4, &(y as i32).to_le_bytes())?;
                    self.cpu.x[0] = 0;
                }
            }
            SYS_EVENTFD2 => {
                self.cpu.x[0] = self.fs.eventfd2() as u64;
            }
            SYS_EPOLL_CREATE1 => {
                self.cpu.x[0] = self.fs.epoll_create1() as u64;
            }
            SYS_EPOLL_CTL => {
                // epoll_ctl(epfd, op, fd, event) — event is a packed 12-byte
                // struct: u32 events at +0, u64 data at +4.
                let events = if a3 != 0 { self.mem.read_u32(a3)? } else { 0 };
                let data = if a3 != 0 { self.mem.read_u64(a3 + 4)? } else { 0 };
                self.cpu.x[0] = self.fs.epoll_ctl(a0, a1, a2, events, data) as u64;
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
                        self.cpu.x[0] = ready.len() as u64;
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
                // clone(flags, stack, parent_tid, tls, child_tid) with
                // CLONE_VM shares this address space, which is exactly what
                // bionic's pthread_create needs.
                const CLONE_VM: u64 = 0x0000_0100;
                const CLONE_SETTLS: u64 = 0x0008_0000;
                if a0 & CLONE_VM == 0 {
                    // fork(): a separate address space is not supported yet.
                    self.cpu.x[0] = ENOSYS as u64;
                } else if self.threads.len() + 1 >= MAX_THREADS {
                    self.cpu.x[0] = EAGAIN as u64;
                } else {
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
                        child.tls = a3;
                    }
                    let tid = self.next_tid;
                    self.next_tid += 1;
                    self.threads.push(Thread {
                        cpu: child,
                        tid,
                        state: ThreadState::Runnable,
                        wait_addr: 0,
                        wait_fd: false,
                    });
                    self.cpu.x[0] = tid;
                    // Let the new thread run soon.
                    self.quantum = 1;
                }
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
            SYS_PRCTL | SYS_MADVISE | SYS_SET_ROBUST_LIST | SYS_IOCTL => {
                // Thread naming, VMA naming, robust-list registration and
                // stdio ioctls are all accepted as no-ops.
                self.cpu.x[0] = 0;
            }
            SYS_SCHED_GETAFFINITY => {
                // Report a single CPU; the guest is single-threaded today.
                if a2 != 0 {
                    self.mem.write(a2, &1u64.to_le_bytes())?;
                }
                self.cpu.x[0] = 8;
            }
            SYS_CLOCK_GETTIME => {
                // Synthetic monotonic clock derived from executed steps.
                let mut ts = [0u8; 16];
                let sec = 1_700_000_000u64 + self.steps / 1000;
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
            _ => {
                // Unknown syscalls surface ENOSYS rather than aborting, so a
                // guest can probe optional features and fall back gracefully.
                self.cpu.x[0] = ENOSYS as u64;
            }
        }
        Ok(())
    }

    /// `writev(fd, iov, iovcnt)` — gather up to `IOV_MAX` guest buffers.
    fn sys_writev(&mut self, fd: u64, iov: u64, count: u64) -> Result<i64, InterpError> {
        const IOV_MAX: u64 = 1024;
        if count > IOV_MAX {
            return Ok(EINVAL);
        }
        let mut total: i64 = 0;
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
            let data = self.mem.read(base, len)?;
            let written = self.fs.write(fd, &data, &mut self.output);
            if written < 0 {
                return Ok(written);
            }
            total += written;
        }
        Ok(total)
    }

    /// `readv(fd, iov, iovcnt)` — scatter the guest fd into `iov` buffers.
    fn sys_readv(&mut self, fd: u64, iov: u64, count: u64) -> Result<i64, InterpError> {
        const IOV_MAX: u64 = 1024;
        if count > IOV_MAX {
            return Ok(EINVAL);
        }
        let mut total: i64 = 0;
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

    /// Linux AArch64 `mmap(addr, len, prot, flags, fd, off)`.
    ///
    /// Only anonymous private mappings are supported today. A file-backed
    /// request returns `ENODEV` instead of pretending a zero page is the file.
    fn sys_mmap(&mut self, addr: u64, len: u64, prot: u64, flags: u64, _fd: u64, off: u64) -> i64 {
        const MAP_PRIVATE: u64 = 0x02;
        const MAP_FIXED: u64 = 0x10;
        const MAP_ANONYMOUS: u64 = 0x20;
        const MAP_FIXED_NOREPLACE: u64 = 0x100000;

        if len == 0 || off % GUEST_PAGE != 0 {
            return EINVAL;
        }
        if flags & MAP_ANONYMOUS == 0 {
            // No guest file-backed mmap yet; fail closed rather than alias a
            // zero-filled range to a file the caller expects to read.
            return ENODEV;
        }
        if flags & MAP_PRIVATE == 0 {
            // Shared anonymous mappings have observable write-back semantics
            // that this single-address-space model does not implement.
            return EINVAL;
        }
        if prot & !0b111 != 0 {
            return EINVAL;
        }

        let len = match len.checked_add(GUEST_PAGE - 1) {
            Some(v) => v / GUEST_PAGE * GUEST_PAGE,
            None => return ENOMEM,
        };
        if self.trace && len >= 16 << 20 {
            eprintln!(
                "[mmap] len={:#x} addr={:#x} prot={:#x} flags={:#x} pc={:#x}",
                len, addr, prot, flags, self.cpu.pc
            );
        }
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
        if self.mem.map_zeroed(base, len, page_prot).is_err() {
            return ENOMEM;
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
    LogicalReg { sf: bool, n: bool, opc: u32, shift: u32, imm6: u32, rn: u32, rm: u32, rd: u32 },
    Adr { adrp: bool, rd: u32, imm: i64 },
    AddSub { sf: bool, sub: bool, set_flags: bool, imm12: u32, shift: u32, rn: u32, rd: u32 },
    /// ADD/SUB (shifted register) — required by virtually every real guest.
    AddSubReg { sf: bool, sub: bool, set_flags: bool, shift: u32, rm: u32, imm6: u32, rn: u32, rd: u32 },
    /// ADD/SUB (extended register), e.g. `add x8, x29, w14, sxtw`.
    AddSubExt { sf: bool, sub: bool, set_flags: bool, option: u32, imm3: u32, rm: u32, rn: u32, rd: u32 },
    /// LDP/STP, 32/64-bit, signed offset / pre-index / post-index.
    LoadStorePair { load: bool, sf: bool, pre: bool, post: bool, imm: i64, rt: u32, rt2: u32, rn: u32 },
    /// LDR/STR (register offset); `signed` covers LDRSB/LDRSH/LDRSW.
    LoadStoreReg { store: bool, signed: bool, size: u32, rn: u32, rt: u32, rm: u32, option: u32, scale: bool },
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
    LoadStoreUnscaled { store: bool, signed: bool, size: u32, pre: bool, post: bool, imm: i64, rn: u32, rt: u32 },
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
    LoadStore { store: bool, signed: bool, size: u32, imm12: u32, rn: u32, rt: u32 },
    /// MRS/MSR of the system registers bionic touches (TPIDR_EL0, counters).
    SystemReg { msr: bool, reg: u32, rt: u32 },
    /// SIMD&FP load/store (unsigned offset / pre/post imm9).
    SimdLdSt { store: bool, bytes: u32, pre: bool, post: bool, imm: i64, rn: u32, rt: u32 },
    /// SIMD&FP LDP/STP.
    SimdLdStPair { store: bool, bytes: u32, pre: bool, post: bool, imm: i64, rt: u32, rt2: u32, rn: u32 },
    /// SMOV/UMOV: copy a vector element into a general-purpose register.
    SimdToGp { signed: bool, wide: bool, size: u32, index: u32, rn: u32, rd: u32 },
    /// DUP Vd.T, Wn/Xn: splat a general register across all lanes.
    SimdDupGp { q: bool, size: u32, rn: u32, rd: u32 },
    /// ADD/SUB/AND/ORR/EOR/BIC/CMEQ/MUL (vector, same width).
    SimdThree { op: u32, size: u32, q: bool, rn: u32, rm: u32, rd: u32 },
    /// Compare-against-zero (2-register misc): `op` is
    /// 0=CMEQ 1=CMGE 2=CMGT 3=CMLE 4=CMLT.
    SimdCmpZero { op: u32, size: u32, q: bool, rn: u32, rd: u32 },
    /// SHL/USHR (vector, immediate).
    SimdShiftImm { logical_right: bool, size: u32, q: bool, imm: u32, rn: u32, rd: u32 },
    /// REV64/REV32/REV16, CNT (vector).
    SimdRev { op: u32, esize: u32, q: bool, rn: u32, rd: u32 },
    /// EXT: byte-wise extract from the concatenation Vn:Vm.
    SimdExt { q: bool, rn: u32, rm: u32, rd: u32, imm: u32 },
    /// ZIP1/UZP1/TRN1.
    SimdPerm { op: u32, size: u32, q: bool, rn: u32, rm: u32, rd: u32 },
    /// UADDL/UADDL2/SADDL: widening pairwise add.
    SimdWidenAdd { signed: bool, q: bool, size: u32, rn: u32, rm: u32, rd: u32 },
    /// ADDP Dd, Vn.2D (scalar pairwise add).
    SimdAddpScalar { rn: u32, rd: u32 },
    /// Scalar FP binary op: 0=FADD 1=FSUB 2=FMUL 3=FDIV 4=FMAX 5=FMIN.
    FpBin { op: u32, sf: bool, rn: u32, rm: u32, rd: u32 },
    /// Scalar FP unary: 0=FABS 1=FNEG 2=FSQRT.
    FpUnary { op: u32, sf: bool, rn: u32, rd: u32 },
    /// FCMP/FCMPE (Rm==0 compares against +0.0).
    FpCmp { sf: bool, rn: u32, rm: u32 },
    /// FCVT between single and double.
    FpCvtPrec { to_double: bool, rn: u32, rd: u32 },
    /// Int <-> FP conversion. op: 0=SCVTF 1=UCVTF 2=FCVTZS 3=FCVTZU.
    /// `sf` is the integer width (64-bit), `double` the FP precision,
    /// `shift` the optional fixed-point scale.
    FpCvt { op: u32, sf: bool, double: bool, shift: u32, rn: u32, rd: u32 },
    /// FMOV Sd/Dd, #imm8.
    FpMovImm { sf: bool, imm8: u32, rd: u32 },
    /// FMOV scalar register-to-register.
    FpMovReg { sf: bool, rn: u32, rd: u32 },
    /// FMOV between a general register and a scalar FP register.
    FpGp { to_gp: bool, sf: bool, rn: u32, rd: u32 },
    /// TBZ/TBNZ.
    Tbz { nonzero: bool, rt: u32, bit: u32, imm: i64 },
    /// LDAR/LDARB/LDARH and STLR/STLRB/STLRH (acquire/release single).
    AtomicLdSt { store: bool, size: u32, rn: u32, rt: u32 },
    /// LDXR/LDAXR and STXR/STLXR (exclusive monitor).
    Exclusive { store: bool, acquire: bool, size: u32, rs: u32, rn: u32, rt: u32 },
    /// LSE atomic memory op (LDADD..SWP); `op` is the LSE_* opcode.
    LseAtomic { op: u32, size: u32, rs: u32, rn: u32, rt: u32 },
    /// LSE CAS (`pair == false`) or CASP (`pair == true`).
    LseCas { size: u32, pair: bool, rs: u32, rn: u32, rt: u32 },
    /// CCMP/CCMN: conditional compare.
    CondCmp { sf: bool, sub: bool, reg: bool, cond: u32, rn: u32, op2: u32, nzcv: u32 },
    /// EXTR: extract a register pair at a bit offset.
    Extr { sf: bool, rn: u32, rm: u32, imms: u32, rd: u32 },
    /// Data-processing (2 source): LSLV/LSRV/ASRV/RORV/UDIV/SDIV/CRC32*.
    /// `op` is the raw opcode field (bits 15:10).
    Data2Src { op: u32, sf: bool, rm: u32, rn: u32, rd: u32 },
    /// Data-processing (1 source): RBIT/REV16/REV32/REV/CLZ/CLS.
    Data1Src { op: u32, sf: bool, rn: u32, rd: u32 },
    /// ADC/ADCS/SBC/SBCS.
    AdcSbc { sf: bool, sub: bool, set_flags: bool, rm: u32, rn: u32, rd: u32 },
    /// MTE GPR helper: 0=SUBP 1=SUBPS 2=IRG 3=GMI.
    MteGpr { op: u32, rn: u32, rm: u32, rd: u32 },
    /// MTE memory op: 0=STG 1=STZG 2=ST2G 3=STZ2G 4=LDG 5=STGM 6=LDGM.
    MteMem { op: u32, mode: u32, rt: u32, rn: u32, imm: i64 },
    /// DC ZVA (zero a cache block).
    DcZva { rt: u32 },
    /// MSR <pstatefield>, #imm — accepted and ignored.
    MsrPstate { imm: u32 },
    /// BRK.
    Brk,
    /// SIMD&FP load/store (register offset).
    SimdLdStReg { store: bool, bytes: u32, rn: u32, rt: u32, rm: u32, option: u32, s: bool },
    /// LD1/ST1..LD4/ST4 structure load/store (optionally post-indexed).
    SimdMulti { store: bool, q: bool, size: u32, count: u32, post: bool, rm: u32, rn: u32, rt: u32 },
    /// LD1R/LD2R/LD3R/LD4R (load single element and replicate).
    SimdRepl { q: bool, size: u32, count: u32, rn: u32, rt: u32 },
    /// XTN/XTN2/SQXTN/UQXTN/SQXTUN: `op` is 0=XTN 1=SQXTN 2=UQXTN 3=SQXTUN.
    SimdNarrow { op: u32, q: bool, size: u32, rn: u32, rd: u32 },
    /// SHRN/SHRN2/RSHRN/RSHRN2.
    SimdShiftNarrow { round: bool, q: bool, size: u32, shift: u32, rn: u32, rd: u32 },
    /// ADDP/UMAXP/SMAXP/UMINP/SMINP: `op` is 0..4 in that order.
    SimdPairwise { op: u32, size: u32, q: bool, rn: u32, rm: u32, rd: u32 },
    /// ADDLP/UADDLP/SADALP/UADALP: `op` 0=SADDLP 1=UADDLP 2=SADALP 3=UADALP.
    SimdAddlp { op: u32, size: u32, q: bool, rn: u32, rd: u32 },
    /// ADDV/UADDLV/SADDLV/UMAXV/SMAXV/UMINV/SMINV: `op` 0..6 in that order.
    SimdAcross { op: u32, size: u32, q: bool, rn: u32, rd: u32 },
    /// USHL/SSHL (vector shift by register).
    SimdShiftReg { signed: bool, size: u32, q: bool, rn: u32, rm: u32, rd: u32 },
    /// TBL/TBX.
    SimdTbl { q: bool, len: u32, tbx: bool, rn: u32, rm: u32, rd: u32 },
    /// INS (general): insert a GPR into a vector lane.
    SimdIns { q: bool, size: u32, index: u32, rn: u32, rd: u32 },
    /// MOVI/MVNI (vector immediate).
    SimdMovImm { q: bool, op: bool, cmode: u32, o2: bool, imm8: u32, rd: u32 },
    /// FCSEL.
    FpSel { sf: bool, cond: u32, rn: u32, rm: u32, rd: u32 },
    /// FCCMP/FCCMPE.
    FpCc { sf: bool, rn: u32, rm: u32, nzcv: u32 },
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
/// 10=CMGT(signed) 11=CMGE(signed) 12=CMTST
fn simd_three(op: u32, size: u32, q: bool, a: u128, b: u128) -> u128 {
    let esize = 8u32 << size;
    let lanes = if q { 128 / esize } else { 64 / esize };
    let m = lane_mask(esize);
    let mut out = 0u128;
    for i in 0..lanes {
        let x = q_lane(a, esize, i);
        let y = q_lane(b, esize, i);
        let z = match op {
            0 => x.wrapping_add(y) & m,
            1 => x.wrapping_sub(y) & m,
            2 => x & y,
            3 => x | y,
            4 => x ^ y,
            5 => x & !y,
            6 => {
                if x == y {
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
                if sext_lane(x, esize) > sext_lane(y, esize) {
                    m
                } else {
                    0
                }
            }
            11 => {
                if sext_lane(x, esize) >= sext_lane(y, esize) {
                    m
                } else {
                    0
                }
            }
            12 => {
                if x & y != 0 {
                    m
                } else {
                    0
                }
            }
            _ => x.wrapping_mul(y) & m,
        };
        out |= (z as u128) << (i * esize);
    }
    out
}

/// Sign-extend one lane of `esize` bits to an i64.
fn sext_lane(v: u64, esize: u32) -> i64 {
    if esize >= 64 {
        v as i64
    } else {
        let sh = 64 - esize;
        ((v << sh) as i64) >> sh
    }
}

/// Pairwise reduce two lanes: 0=ADDP 1=UMAXP 2=SMAXP 3=UMINP 4=SMINP.
fn pairwise_op(op: u32, esize: u32, x: u64, y: u64, m: u64) -> u64 {
    match op {
        0 => x.wrapping_add(y) & m,
        1 => x.max(y),
        2 => {
            if sext_lane(x, esize) >= sext_lane(y, esize) { x } else { y }
        }
        3 => x.min(y),
        _ => {
            if sext_lane(x, esize) <= sext_lane(y, esize) { x } else { y }
        }
    }
}

/// Read a scalar FP register, widening single to double.
fn f64_reg(q: u128, sf: bool) -> f64 {
    if sf {
        f64::from_bits(q as u64)
    } else {
        f32::from_bits(q as u32) as f64
    }
}

/// 0=ZIP1 1=UZP1 2=TRN1.
fn simd_perm(op: u32, size: u32, q: bool, a: u128, b: u128) -> u128 {
    let esize = 8u32 << size;
    let lanes = if q { 128 / esize } else { 64 / esize };
    let half = lanes / 2;
    let mut out = 0u128;
    for i in 0..half {
        let (lo, hi) = match op {
            0 => (q_lane(a, esize, i), q_lane(b, esize, i)),
            1 => (q_lane(a, esize, 2 * i), q_lane(b, esize, 2 * i)),
            _ => (q_lane(a, esize, 2 * i), q_lane(b, esize, 2 * i)),
        };
        out |= (lo as u128) << (i * esize);
        out |= (hi as u128) << ((i + half) * esize);
    }
    out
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

/// ARM `AdvSIMDExpandImm` for MOVI/MVNI. `cmode == 0xf` selects FMOV and is
/// handled by the scalar FP path, so it returns `None` here.
fn simd_modified_imm(q: bool, op: bool, cmode: u32, imm8: u32) -> Option<u128> {
    if cmode == 0xf {
        return None;
    }
    if cmode == 0xe && op {
        // `MOVI Vd.2D, #imm8`: operand is a 64-bit *bitmask*, each imm8 bit
        // selecting a 0x00 or 0xFF byte. This is the form `movi v0.2d, #0`
        // (and #all-ones) uses; it is not MVNI's 8-bit splat.
        let mut elem = 0u64;
        for i in 0..8 {
            if (imm8 >> i) & 1 != 0 {
                elem |= 0xffu64 << (i * 8);
            }
        }
        return Some(if q {
            elem as u128 | ((elem as u128) << 64)
        } else {
            elem as u128
        });
    }
    let (esize, shift, msl) = if cmode == 0xe {
        (8u32, 0u32, false)
    } else if cmode & 0x8 != 0 {
        (16u32, ((cmode >> 1) & 1) * 8, cmode & 1 != 0)
    } else {
        (32u32, ((cmode >> 1) & 3) * 8, cmode & 1 != 0)
    };
    let mut elem = (imm8 as u64) << shift;
    if msl && shift > 0 {
        elem |= (1u64 << shift) - 1;
    }
    let m = lane_mask(esize);
    elem &= m;
    if op {
        elem = (!elem) & m; // MVNI
    }
    let lanes = if q { 128 / esize } else { 64 / esize };
    let mut out = 0u128;
    for i in 0..lanes {
        out |= (elem as u128) << (i * esize);
    }
    Some(out)
}

/// Bitwise reflected CRC32 update, as implemented by the ARMv8 CRC32/CRC32C
/// instructions. `poly` is the reflected polynomial.
fn crc32_step(crc: u32, data: u64, bytes: u32, poly: u32) -> u32 {
    let mut c = crc;
    for i in 0..(bytes * 8) {
        let bit = ((data >> i) & 1) as u32;
        let mix = (c ^ bit) & 1;
        c = (c >> 1) ^ (poly & 0u32.wrapping_sub(mix));
    }
    c
}

/// Pack an AArch64 system-register name into one u32.
pub const fn sysreg_key(op1: u32, crn: u32, crm: u32, op2: u32) -> u32 {
    (op1 << 11) | (crn << 7) | (crm << 3) | op2
}

const SYS_TPIDR_EL0: u32 = sysreg_key(3, 13, 0, 2);
const SYS_TPIDRRO_EL0: u32 = sysreg_key(3, 13, 0, 3);
const SYS_CNTFRQ_EL0: u32 = sysreg_key(3, 14, 0, 0);
const SYS_CNTPCT_EL0: u32 = sysreg_key(3, 14, 0, 1);
const SYS_CNTVCT_EL0: u32 = sysreg_key(3, 14, 0, 2);
const SYS_CTR_EL0: u32 = sysreg_key(3, 0, 0, 1);
const SYS_DCZID_EL0: u32 = sysreg_key(3, 0, 0, 7);
const SYS_FPCR: u32 = sysreg_key(3, 4, 4, 0);
const SYS_FPSR: u32 = sysreg_key(3, 4, 4, 1);
const SYS_NZCV: u32 = sysreg_key(3, 4, 2, 0);
const SYS_DAIF: u32 = sysreg_key(3, 4, 2, 1);
const SYS_SP_EL0: u32 = sysreg_key(0, 4, 1, 0);

/// Decode one 32-bit AArch64 instruction into the supported subset.
pub fn decode(insn: u32) -> Result<Insn, InterpError> {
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
    // Logical shifted register: sf opc 01010 shift N Rm imm6 Rn Rd.
    // N==1 selects the inverted forms (BIC/ORN/EON/BICS).
    if (insn >> 24) & 0x1f == 0x0a {
        return Ok(Insn::LogicalReg {
            sf: (insn >> 31) & 1 == 1,
            n: (insn >> 21) & 1 == 1,
            opc: (insn >> 29) & 0x3,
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
    if matches!(insn, 0xd503201f | 0xd5033f9f | 0xd5033fbf | 0xd5033fdf) {
        return Ok(Insn::Nop); // NOP / DSB / DMB / ISB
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
        return Ok(Insn::LoadStore {
            store: opc == 0,
            signed: opc == 2,
            size: (insn >> 30) & 0x3,
            imm12: (insn >> 10) & 0xfff,
            rn: (insn >> 5) & 0x1f,
            rt: insn & 0x1f,
        });
    }
    // LDP / STP (integer), signed offset / pre-index / post-index.
    if (insn >> 26) & 1 == 0 && insn & 0x3a000000 == 0x28000000 {
        let opc = (insn >> 30) & 0x3;
        let mode = (insn >> 23) & 0x3;
        let sf = opc == 2;
        let scale = if sf { 8i64 } else { 4 };
        return Ok(Insn::LoadStorePair {
            load: (insn >> 22) & 1 == 1,
            sf,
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
    // ---- Atomic / exclusive / LSE / MTE ----
    // LDAR/STLR/STLLRB...: bit23 == 1, bits[29:24] == 001000, low == 0x7ff.
    // Bit23 separates LDAR/STLR from the exclusive LDXR/STXR forms, which
    // share bits[21:10] == 0x7ff.
    if (insn >> 24) & 0x3f == 0x08 && (insn >> 23) & 1 == 1 && (insn >> 10) & 0xfff == 0x7ff {
        return Ok(Insn::AtomicLdSt {
            store: (insn >> 22) & 1 == 0,
            size: (insn >> 30) & 3,
            rn: (insn >> 5) & 0x1f,
            rt: insn & 0x1f,
        });
    }
    // LDXR/LDAXR/STXR/STLXR.
    if (insn >> 24) & 0x3f == 0x08
        && (insn >> 21) & 1 == 0
        && (insn >> 10) & 0x1f == 0x1f
        && (insn >> 23) & 1 == 0
    {
        let load = (insn >> 22) & 1 == 1;
        if !load || (insn >> 16) & 0x1f == 0x1f {
            return Ok(Insn::Exclusive {
                store: !load,
                acquire: (insn >> 15) & 1 == 1,
                size: (insn >> 30) & 3,
                rs: (insn >> 16) & 0x1f,
                rn: (insn >> 5) & 0x1f,
                rt: insn & 0x1f,
            });
        }
    }
    // CAS / CASP.
    if (insn >> 24) & 0x3f == 0x08 && (insn >> 21) & 1 == 1 && (insn >> 10) & 0x1f == 0x1f
    {
        return Ok(Insn::LseCas {
            size: (insn >> 30) & 3,
            pair: (insn >> 23) & 1 == 0,
            rs: (insn >> 16) & 0x1f,
            rn: (insn >> 5) & 0x1f,
            rt: insn & 0x1f,
        });
    }
    // LSE atomic memory operations (LDADD/LDCLR/LDEOR/LDSET/LD{S,U}{MAX,MIN}/SWP).
    if (insn >> 24) & 0x3f == 0x38 && (insn >> 21) & 1 == 1 && (insn >> 10) & 0x3 == 0 {
        let op = (insn >> 12) & 0xf;
        if op <= 8 {
            return Ok(Insn::LseAtomic {
                op,
                size: (insn >> 30) & 3,
                rs: (insn >> 16) & 0x1f,
                rn: (insn >> 5) & 0x1f,
                rt: insn & 0x1f,
            });
        }
    }
    // MTE memory ops (STG/STZG/ST2G/STZ2G/LDG/STGM/LDGM).
    if (insn >> 24) & 0xff == 0xd9 && (insn >> 21) & 1 == 1 {
        let opc = (insn >> 22) & 3;
        let mode = (insn >> 10) & 3;
        let op = match (opc, mode) {
            (0, _) => Some(0u32),
            (1, 0) => Some(4),
            (1, _) => Some(1),
            (2, 0) => Some(5),
            (2, _) => Some(2),
            (3, 0) => Some(6),
            (3, _) => Some(3),
            _ => None,
        };
        if let Some(op) = op {
            return Ok(Insn::MteMem {
                op,
                mode,
                rt: insn & 0x1f,
                rn: (insn >> 5) & 0x1f,
                imm: sign_extend(((insn >> 12) & 0x1ff) as u64, 9) * 16,
            });
        }
    }
    // BRK.
    if insn & 0xffe0001f == 0xd4200000 {
        return Ok(Insn::Brk);
    }
    // LDR / STR (register offset). opc 00=STR 01=LDR 10=LDRS*X 11=LDRS*W.
    if insn & 0x3f200c00 == 0x38200800 {
        let opc = (insn >> 22) & 0x3;
        if !(opc == 3 && (insn >> 30) & 0x3 == 3) {
            return Ok(Insn::LoadStoreReg {
                store: opc == 0,
                signed: opc >= 2,
                size: (insn >> 30) & 0x3,
                rn: (insn >> 5) & 0x1f,
                rt: insn & 0x1f,
                rm: (insn >> 16) & 0x1f,
                option: (insn >> 13) & 0x7,
                scale: (insn >> 12) & 1 == 1,
            });
        }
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
        if opc != 3 {
            let mode = (insn >> 10) & 0x3;
            return Ok(Insn::LoadStoreUnscaled {
                store: opc == 0,
                signed: opc >= 2,
                size: (insn >> 30) & 0x3,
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
    // EXTR.
    if (insn >> 23) & 0x3f == 0b100111
        && (insn >> 29) & 0x3 == 0
        && (insn >> 21) & 1 == 0
        && (insn >> 22) & 1 == (insn >> 31) & 1
    {
        return Ok(Insn::Extr {
            sf: (insn >> 31) & 1 == 1,
            rm: (insn >> 16) & 0x1f,
            imms: (insn >> 10) & 0x3f,
            rn: (insn >> 5) & 0x1f,
            rd: insn & 0x1f,
        });
    }
    // ADC / ADCS / SBC / SBCS.
    if insn & 0x1fe0fc00 == 0x1a000000 {
        return Ok(Insn::AdcSbc {
            sf: (insn >> 31) & 1 == 1,
            sub: (insn >> 30) & 1 == 1,
            set_flags: (insn >> 29) & 1 == 1,
            rm: (insn >> 16) & 0x1f,
            rn: (insn >> 5) & 0x1f,
            rd: insn & 0x1f,
        });
    }
    // CCMP / CCMN.
    if insn & 0x3fe0_0410 == 0x3a40_0000 {
        return Ok(Insn::CondCmp {
            sf: (insn >> 31) & 1 == 1,
            sub: (insn >> 30) & 1 == 1,
            reg: (insn >> 11) & 1 == 0,
            cond: (insn >> 12) & 0xf,
            rn: (insn >> 5) & 0x1f,
            op2: (insn >> 16) & 0x1f,
            nzcv: insn & 0xf,
        });
    }
    // Data-processing (2 source) / (1 source) and MTE GPR helpers.
    if (insn >> 21) & 0xff == 0xd6 && (insn >> 29) & 1 == 0 {
        let sf = (insn >> 31) & 1 == 1;
        let rn = (insn >> 5) & 0x1f;
        let rd = insn & 0x1f;
        let rm = (insn >> 16) & 0x1f;
        let op = (insn >> 10) & 0x3f;
        if (insn >> 30) & 1 == 1 {
            // 1-source: RBIT/REV16/REV32/REV/CLZ/CLS.
            if (insn >> 16) & 0x1f == 0 && op <= 5 {
                return Ok(Insn::Data1Src { op, sf, rn, rd });
            }
        } else {
            match op {
                0 => return Ok(Insn::MteGpr { op: 0, rn, rm, rd }), // SUBP
                4 => return Ok(Insn::MteGpr { op: 2, rn, rm, rd }), // IRG
                5 => return Ok(Insn::MteGpr { op: 3, rn, rm, rd }), // GMI
                2 | 3 => {
                    return Ok(Insn::Div { sf, signed: op == 3, rm, rn, rd });
                }
                8..=11 | 16..=23 => return Ok(Insn::Data2Src { op, sf, rm, rn, rd }),
                _ => {}
            }
        }
    }
    // SUBPS (MTE, sets flags).
    if (insn >> 21) & 0xff == 0xd6 && (insn >> 30) & 1 == 0 && (insn >> 29) & 1 == 1
        && (insn >> 10) & 0x3f == 0
    {
        return Ok(Insn::MteGpr {
            op: 1,
            rn: (insn >> 5) & 0x1f,
            rm: (insn >> 16) & 0x1f,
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
    // MRS / MSR (system register) plus the system instructions we accept.
    if insn & 0xffc0_0000 == 0xd500_0000 {
        let l = (insn >> 21) & 1 == 1;
        let o0 = (insn >> 19) & 0x3;
        let op1 = (insn >> 16) & 0x7;
        let crn = (insn >> 12) & 0xf;
        let crm = (insn >> 8) & 0xf;
        let op2 = (insn >> 5) & 0x7;
        let rt = insn & 0x1f;
        if o0 == 3 {
            return Ok(Insn::SystemReg {
                msr: !l,
                reg: sysreg_key(op1, crn, crm, op2),
                rt,
            });
        }
        if !l && o0 == 1 && (op1, crn, crm, op2) == (3, 7, 4, 1) {
            return Ok(Insn::DcZva { rt });
        }
        if !l && o0 == 0 {
            return Ok(Insn::MsrPstate { imm: rt });
        }
        return Ok(Insn::Nop);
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
    // SIMD&FP load/store (register offset).
    if insn & 0x3f200c00 == 0x3c200800 {
        let size = (insn >> 30) & 0x3;
        let opc = (insn >> 22) & 0x3;
        let bytes = simd_access_bytes(size, opc)?;
        return Ok(Insn::SimdLdStReg {
            store: opc & 1 == 0,
            bytes,
            rn: (insn >> 5) & 0x1f,
            rt: insn & 0x1f,
            rm: (insn >> 16) & 0x1f,
            option: (insn >> 13) & 0x7,
            s: (insn >> 12) & 1 == 1,
        });
    }
    // SIMD&FP load/store, unsigned offset (V=1, bit24=1).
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
    // LD1/ST1..LD4/ST4 structure and LD1R..LD4R replicate loads.
    let struct_mode = (insn >> 23) & 0x7f;
    if struct_mode == 0x18 || struct_mode == 0x19 || struct_mode == 0x1a {
        let q = (insn >> 30) & 1 == 1;
        let size = (insn >> 10) & 0x3;
        if struct_mode == 0x1a {
            let opcode = (insn >> 12) & 0xf;
            let count = match opcode {
                0xc => 1 + ((insn >> 21) & 1),
                0xe => 3 + ((insn >> 21) & 1),
                _ => 0,
            };
            if count != 0 {
                return Ok(Insn::SimdRepl {
                    q,
                    size,
                    count,
                    rn: (insn >> 5) & 0x1f,
                    rt: insn & 0x1f,
                });
            }
        } else {
            let post = struct_mode == 0x19;
            let opcode = (insn >> 12) & 0xf;
            let count = match opcode {
                0x7 => 1u32,
                0xa => 2,
                0x6 => 3,
                0x2 => 4,
                0x8 => 2,
                0x4 => 3,
                0x0 => 4,
                _ => 0,
            };
            if count != 0 {
                return Ok(Insn::SimdMulti {
                    store: (insn >> 22) & 1 == 0,
                    q,
                    size,
                    count,
                    post,
                    rm: (insn >> 16) & 0x1f,
                    rn: (insn >> 5) & 0x1f,
                    rt: insn & 0x1f,
                });
            }
        }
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
    // EXT.
    if insn & 0x3fe00000 == 0x2e000000 {
        return Ok(Insn::SimdExt {
            q: (insn >> 30) & 1 == 1,
            rn: (insn >> 5) & 0x1f,
            rm: (insn >> 16) & 0x1f,
            rd: insn & 0x1f,
            imm: (insn >> 11) & 0xf,
        });
    }
    // REV64 / REV32 / REV16 / CNT.
    let rev_key = insn & 0x3f20fc00;
    let (rev_op, rev_esize) = match rev_key {
        0x0e200800 => (0u32, 64u32),
        0x2e200800 => (1, 32),
        0x0e201800 => (2, 16),
        0x0e205800 => (3, 8),
        _ => (99, 0),
    };
    if rev_op != 99 {
        return Ok(Insn::SimdRev {
            op: rev_op,
            esize: rev_esize,
            q: (insn >> 30) & 1 == 1,
            rn: (insn >> 5) & 0x1f,
            rd: insn & 0x1f,
        });
    }
    // ZIP1 / UZP1 / TRN1.
    let perm_key = insn & 0x3fa0fc00;
    let perm_op = match perm_key {
        0x0e803800 => 0u32,
        0x0e801800 => 1,
        0x0e802800 => 2,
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
    // XTN/XTN2/SQXTN/UQXTN/SQXTUN narrow family.
    let narrow_key = insn & 0x3f3ffc00;
    if narrow_key == 0x0e212800 || narrow_key == 0x0e214800
        || narrow_key == 0x2e214800 || narrow_key == 0x2e212800
    {
        let op = match narrow_key {
            0x0e212800 => 0u32,
            0x0e214800 => 1,
            0x2e214800 => 2,
            _ => 3,
        };
        return Ok(Insn::SimdNarrow {
            op,
            q: (insn >> 30) & 1 == 1,
            size: (insn >> 22) & 0x3,
            rn: (insn >> 5) & 0x1f,
            rd: insn & 0x1f,
        });
    }
    // SHRN/SHRN2/RSHRN/RSHRN2. `size` is derived from the imm range rule.
    let shrn_key = insn & 0x3f80fc00;
    if shrn_key == 0x0f008400 || shrn_key == 0x0f008c00 {
        let imm = (insn >> 16) & 0x7f;
        let mut size = None;
        for s in 0..3u32 {
            let esize = 8u32 << s;
            if imm > esize && imm <= 2 * esize {
                size = Some(s);
                break;
            }
        }
        if let Some(size) = size {
            let esize = 8u32 << size;
            return Ok(Insn::SimdShiftNarrow {
                round: shrn_key == 0x0f008c00,
                q: (insn >> 30) & 1 == 1,
                size,
                shift: 2 * esize - imm,
                rn: (insn >> 5) & 0x1f,
                rd: insn & 0x1f,
            });
        }
    }
    // Compare against zero: CMEQ/CMGE/CMGT/CMLE/CMLT.
    let cz_key = insn & 0x3f3ffc00;
    let cz_op = match cz_key {
        0x0e209800 => Some(0u32),
        0x2e208800 => Some(1),
        0x0e208800 => Some(2),
        0x2e209800 => Some(3),
        0x0e20a800 => Some(4),
        _ => None,
    };
    if let Some(op) = cz_op {
        return Ok(Insn::SimdCmpZero {
            op,
            size: (insn >> 22) & 0x3,
            q: (insn >> 30) & 1 == 1,
            rn: (insn >> 5) & 0x1f,
            rd: insn & 0x1f,
        });
    }
    // ADDLP/UADDLP/SADALP/UADALP.
    let addlp_key = insn & 0x3f3ffc00;
    let addlp_op = match addlp_key {
        0x0e202800 => Some(0u32),
        0x2e202800 => Some(1),
        0x0e206800 => Some(2),
        0x2e206800 => Some(3),
        _ => None,
    };
    if let Some(op) = addlp_op {
        return Ok(Insn::SimdAddlp {
            op,
            size: (insn >> 22) & 0x3,
            q: (insn >> 30) & 1 == 1,
            rn: (insn >> 5) & 0x1f,
            rd: insn & 0x1f,
        });
    }
    // Pairwise: ADDP/UMAXP/SMAXP/UMINP/SMINP.
    let pair_key = insn & 0x3f20fc00;
    let pair_op = match pair_key {
        0x0e20bc00 => Some(0u32),
        0x2e20a400 => Some(1),
        0x0e20a400 => Some(2),
        0x2e20ac00 => Some(3),
        0x0e20ac00 => Some(4),
        _ => None,
    };
    if let Some(op) = pair_op {
        return Ok(Insn::SimdPairwise {
            op,
            size: (insn >> 22) & 0x3,
            q: (insn >> 30) & 1 == 1,
            rn: (insn >> 5) & 0x1f,
            rm: (insn >> 16) & 0x1f,
            rd: insn & 0x1f,
        });
    }
    // Across lanes: ADDV/UADDLV/SADDLV/UMAXV/SMAXV/UMINV/SMINV.
    let across_key = insn & 0x3f3ffc00;
    let across_op = match across_key {
        0x0e31b800 => Some(0u32),
        0x2e303800 => Some(1),
        0x0e303800 => Some(2),
        0x2e30a800 => Some(3),
        0x0e30a800 => Some(4),
        0x2e31a800 => Some(5),
        0x0e31a800 => Some(6),
        _ => None,
    };
    if let Some(op) = across_op {
        return Ok(Insn::SimdAcross {
            op,
            size: (insn >> 22) & 0x3,
            q: (insn >> 30) & 1 == 1,
            rn: (insn >> 5) & 0x1f,
            rd: insn & 0x1f,
        });
    }
    // USHL / SSHL.
    let shreg_key = insn & 0x3f20fc00;
    if shreg_key == 0x2e204400 || shreg_key == 0x0e204400 {
        return Ok(Insn::SimdShiftReg {
            signed: shreg_key == 0x0e204400,
            size: (insn >> 22) & 0x3,
            q: (insn >> 30) & 1 == 1,
            rn: (insn >> 5) & 0x1f,
            rm: (insn >> 16) & 0x1f,
            rd: insn & 0x1f,
        });
    }
    // TBL / TBX.
    if (insn >> 21) & 1 == 0
        && (insn >> 29) & 1 == 0
        && (insn >> 10) & 0x3 == 0
        && (insn >> 12) & 0xf <= 6
    {
        let len = ((insn >> 13) & 0x3) + 1;
        return Ok(Insn::SimdTbl {
            q: (insn >> 30) & 1 == 1,
            len,
            tbx: (insn >> 12) & 1 == 1,
            rn: (insn >> 5) & 0x1f,
            rm: (insn >> 16) & 0x1f,
            rd: insn & 0x1f,
        });
    }
    // INS (general): insert a GPR into a vector lane.
    if insn & 0x3fe0fc00 == 0x0e001c00 {
        let imm5 = (insn >> 16) & 0x1f;
        if imm5 != 0 {
            let size = imm5.trailing_zeros();
            return Ok(Insn::SimdIns {
                q: (insn >> 30) & 1 == 1,
                size,
                index: imm5 >> (size + 1),
                rn: (insn >> 5) & 0x1f,
                rd: insn & 0x1f,
            });
        }
    }
    // Integer three-same: ADD/SUB/CMEQ/MUL plus the comparison group.
    let three_key = insn & 0x3f20fc00;
    let three_op = match three_key {
        0x0e208400 => 0u32,
        0x2e208400 => 1,
        0x2e208c00 => 6,
        0x0e209c00 => 9,
        0x0e203400 => 10, // CMGT (signed)
        0x2e203400 => 7,  // CMHI (unsigned)
        0x0e203c00 => 11, // CMGE (signed)
        0x2e203c00 => 8,  // CMHS (unsigned)
        0x0e208c00 => 12, // CMTST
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
    // Logical three-same: AND/BIC/ORR/ORN/EOR/BSL/BIT/BIF.
    let logic_key = insn & 0x3fe0fc00;
    let logic_op = match logic_key {
        0x0e201c00 => 2u32, // AND
        0x0e601c00 => 5,    // BIC
        0x0ea01c00 => 3,    // ORR
        0x0ee01c00 => 15,   // ORN
        0x2e201c00 => 4,    // EOR
        0x2e601c00 => 14,   // BSL (same function as BIT)
        0x2ea01c00 => 14,   // BIT
        0x2ee01c00 => 13,   // BIF (inverted selector)
        _ => 99,
    };
    if logic_op != 99 {
        return Ok(Insn::SimdThree {
            op: logic_op,
            size: 0,
            q: (insn >> 30) & 1 == 1,
            rn: (insn >> 5) & 0x1f,
            rm: (insn >> 16) & 0x1f,
            rd: insn & 0x1f,
        });
    }
    // MOVI/MVNI (vector immediate) and FMOV (vector immediate).
    if insn & 0x9ff8_0000 == 0x0f00_0000 {
        let q = (insn >> 30) & 1 == 1;
        let op = (insn >> 29) & 1 == 1;
        let cmode = (insn >> 12) & 0xf;
        let o2 = (insn >> 11) & 1 == 1;
        let imm8 = (((insn >> 16) & 0x7) << 5) | ((insn >> 5) & 0x1f);
        return Ok(Insn::SimdMovImm { q, op, cmode, o2, imm8, rd: insn & 0x1f });
    }
    // Scalar FP: FMOV (GP), FMOV (imm), FMOV (reg), conversions.
    let fp_key = insn & 0xffe0fc00;
    let fp2_key = insn & 0xff60fc00;
    // FCSEL.
    if insn & 0xffe00c00 == 0x1e200c00 || insn & 0xffe00c00 == 0x1e600c00 {
        return Ok(Insn::FpSel {
            sf: insn & 0xffe00c00 == 0x1e600c00,
            cond: (insn >> 12) & 0xf,
            rn: (insn >> 5) & 0x1f,
            rm: (insn >> 16) & 0x1f,
            rd: insn & 0x1f,
        });
    }
    // FCCMP / FCCMPE.
    if insn & 0xffe00c00 == 0x1e200400 || insn & 0xffe00c00 == 0x1e600400 {
        return Ok(Insn::FpCc {
            sf: insn & 0xffe00c00 == 0x1e600400,
            rn: (insn >> 5) & 0x1f,
            rm: (insn >> 16) & 0x1f,
            nzcv: insn & 0xf,
        });
    }
    // FNMUL (folded into FpBin op 6).
    if fp2_key == 0x1e208800 || fp2_key == 0x1e608800 {
        return Ok(Insn::FpBin {
            op: 6,
            sf: fp2_key == 0x1e608800,
            rn: (insn >> 5) & 0x1f,
            rm: (insn >> 16) & 0x1f,
            rd: insn & 0x1f,
        });
    }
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
    if fp_key == 0x1e202000 || fp_key == 0x1e602000 {
        return Ok(Insn::FpCmp {
            sf: fp_key == 0x1e602000,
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
    // UBFM/SBFM extract bits [imms:immr]; when imms < immr the field wraps
    // around the top of the register, which is a rotate-right by `immr`.
    let (field, field_bits) = if imms >= immr {
        (v >> immr, imms - immr + 1)
    } else {
        (((v >> immr) | (v << (bits - immr))) & m, imms + 1)
    };
    let field_mask = if field_bits >= bits {
        m
    } else {
        (1u64 << field_bits) - 1
    };
    match opc {
        2 => field & field_mask, // UBFM
        0 => {
            // SBFM: sign-extend the extracted field.
            let shift = 64 - field_bits;
            (((field << shift) as i64) >> shift) as u64 & m
        }
        _ => (dst & !field_mask) | (field & field_mask), // BFM (approximation)
    }
}

/// ARM `DecodeBitMasks` for logical-immediate instructions (AND/ORR/EOR/ANDS
/// with N:immr:imms). Returns the replicated/rotated immediate.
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
    fn mmap_rejects_file_backed_and_bad_alignment() {
        let mut vm = Vm::new();
        assert_eq!(
            syscall(
                &mut vm,
                crate::abi::syscalls::SYS_MMAP,
                [0, 0x1000, 3, 0x02, 0, 0],
            ),
            crate::abi::syscalls::ENODEV
        );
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
        assert_eq!(syscall(&mut vm, SYS_CLOCK_GETTIME, [1, p, 0, 0, 0, 0]), 0);
        assert!(vm.mem.read_u64(p).unwrap() >= 1_700_000_000);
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
}
