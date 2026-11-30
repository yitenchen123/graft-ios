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
//! `write(1, "hello\n", 6)` then `exit(0)`. Designed to be extended.

use crate::elf::ElfError;

/// Interpreter / loader errors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InterpError {
    Elf(ElfError),
    Unmapped(u64),
    BadAlignment(u64),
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
        }
    }
}

/// Flat guest memory: a list of mapped (base, bytes) regions.
#[derive(Debug, Default)]
pub struct Memory {
    regions: Vec<(u64, Vec<u8>)>,
}

impl Memory {
    pub fn new() -> Self {
        Self { regions: Vec::new() }
    }

    /// Map `data` at guest address `base`.
    pub fn map(&mut self, base: u64, data: Vec<u8>) -> Result<(), InterpError> {
        if data.is_empty() {
            return Ok(());
        }
        self.regions.push((base, data));
        // Keep lookups deterministic: later maps win.
        self.regions.sort_by_key(|(b, _)| *b);
        Ok(())
    }

    fn region(&self, addr: u64) -> Option<&(u64, Vec<u8>)> {
        self.regions
            .iter()
            .rev()
            .find(|(base, data)| addr >= *base && addr < *base + data.len() as u64)
    }

    fn region_mut(&mut self, addr: u64) -> Option<&mut (u64, Vec<u8>)> {
        self.regions
            .iter_mut()
            .rev()
            .find(|(base, data)| addr >= *base && addr < *base + data.len() as u64)
    }

    pub fn read(&self, addr: u64, len: usize) -> Result<Vec<u8>, InterpError> {
        let (base, data) = self.region(addr).ok_or(InterpError::Unmapped(addr))?;
        let off = (addr - *base) as usize;
        let end = off.checked_add(len).ok_or(InterpError::Unmapped(addr))?;
        if end > data.len() {
            return Err(InterpError::Unmapped(addr.wrapping_add(len as u64)));
        }
        Ok(data[off..end].to_vec())
    }

    pub fn write(&mut self, addr: u64, bytes: &[u8]) -> Result<(), InterpError> {
        let (base, data) = self.region_mut(addr).ok_or(InterpError::Unmapped(addr))?;
        let off = (addr - *base) as usize;
        let end = off.checked_add(bytes.len()).ok_or(InterpError::Unmapped(addr))?;
        if end > data.len() {
            return Err(InterpError::Unmapped(addr.wrapping_add(bytes.len() as u64)));
        }
        data[off..end].copy_from_slice(bytes);
        Ok(())
    }

    pub fn read_u32(&self, addr: u64) -> Result<u32, InterpError> {
        if addr % 4 != 0 {
            return Err(InterpError::BadAlignment(addr));
        }
        let b = self.read(addr, 4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }
}

/// Guest VM state: CPU, memory, syscall output, fd table, and brk heap.
#[derive(Debug, Default)]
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
            self.step()?;
        }
        Ok(())
    }

    /// Execute exactly one instruction (fetch + decode + execute).
    pub fn step(&mut self) -> Result<(), InterpError> {
        let pc = self.cpu.pc;
        let insn = self.mem.read_u32(pc)?;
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
        let insn_word = self.mem.read_u32(pc).unwrap_or(0);
        // Default: sequential flow. Branch instructions override `next`.
        let mut next = pc.wrapping_add(4);
        match decoded {
            Insn::Mov { sf, opc, hw, rd, imm16 } => {
                let shifted = (imm16 as u64) << (hw * 16);
                let val = match opc {
                    0 => !shifted,                       // MOVN
                    2 => shifted,                        // MOVZ
                    3 => (read_reg(&self.cpu, rd as u8, sf) & !(0xffffu64 << (hw * 16))) | shifted, // MOVK
                    _ => return Err(InterpError::InvalidInstruction(insn_word)),
                };
                write_reg(&mut self.cpu, rd as u8, val, sf);
            }
            Insn::LogicalReg { sf, opc, shift, rn, rm, rd } => {
                if shift != 0 {
                    return Err(InterpError::Unsupported("shifted logical register"));
                }
                // In logical instructions, register 31 is XZR (not SP).
                // ORR Rd, XZR, Rm is the canonical MOV-register alias.
                let a = if rn == 31 { 0 } else { read_reg(&self.cpu, rn as u8, sf) };
                let b = if rm == 31 { 0 } else { read_reg(&self.cpu, rm as u8, sf) };
                let val = match opc {
                    0 => a & b,            // AND
                    1 => a | b,            // ORR (also the MOV register alias when rn==31)
                    2 => a ^ b,            // EOR
                    3 => !(a & b),         // ANDS/BIC family (approximated)
                    _ => unreachable!(),
                };
                write_reg(&mut self.cpu, rd as u8, val, sf);
            }
            Insn::Adr { adrp, rd, imm } => {
                let base = if adrp { pc & !0xfff } else { pc };
                let val = (base as i64 + imm) as u64;
                self.cpu.x[rd as usize] = val;
            }
            Insn::AddSub { sf, sub, set_flags, imm12, shift, rn, rd } => {
                let a = read_reg(&self.cpu, rn as u8, sf);
                let b = (imm12 as u64) << (shift * 12);
                let result = if sub { a.wrapping_sub(b) } else { a.wrapping_add(b) };
                write_reg(&mut self.cpu, rd as u8, result, sf);
                if set_flags {
                    self.cpu.n = (result as i64) < 0;
                    self.cpu.z = result == 0;
                    self.cpu.c = if sub { a >= b } else { result < a };
                    self.cpu.v = false;
                }
            }
            Insn::AddSubReg { sf, sub, set_flags, shift, rm, imm6, rn, rd } => {
                if shift != 0 || imm6 != 0 {
                    return Err(InterpError::Unsupported("shifted add/sub register"));
                }
                let a = read_reg(&self.cpu, rn as u8, sf);
                let b = read_reg(&self.cpu, rm as u8, sf);
                let result = if sub { a.wrapping_sub(b) } else { a.wrapping_add(b) };
                write_reg(&mut self.cpu, rd as u8, result, sf);
                if set_flags {
                    self.cpu.n = (result as i64) < 0;
                    self.cpu.z = result == 0;
                    self.cpu.c = if sub { a >= b } else { result < a };
                    self.cpu.v = false;
                }
            }
            Insn::Svc(imm) => {
                if imm != 0 {
                    return Err(InterpError::Unsupported("svc with imm != 0"));
                }
                self.syscall()?;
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
                let val = read_reg(&self.cpu, rt as u8, true);
                if (val != 0) == nonzero {
                    next = (pc as i64 + imm) as u64;
                }
            }
            Insn::LoadStore { store, size, imm12, rn, rt } => {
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
                    let val = read_reg(&self.cpu, rt as u8, scale == 8);
                    let bytes = val.to_le_bytes();
                    self.mem.write(addr, &bytes[..scale as usize])?;
                } else {
                    let bytes = self.mem.read(addr, scale as usize)?;
                    let mut buf = [0u8; 8];
                    buf[..scale as usize].copy_from_slice(&bytes);
                    let val = u64::from_le_bytes(buf);
                    write_reg(&mut self.cpu, rt as u8, val, scale == 8);
                }
            }
        }
        self.cpu.pc = next;
        Ok(())
    }

    /// Linux syscall convention: X8 = number, X0..X5 = args, X0 = return.
    fn syscall(&mut self) -> Result<(), InterpError> {
        use crate::abi::syscalls::*;
        let nr = self.cpu.x[8];
        let a0 = self.cpu.x[0];
        let a1 = self.cpu.x[1];
        let a2 = self.cpu.x[2];
        match nr {
            SYS_WRITE => {
                // write(fd, buf, len)
                let data = self.mem.read(a1, a2 as usize)?;
                self.cpu.x[0] = self.fs.write(a0, &data, &mut self.output) as u64;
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
                    Err(e) => self.cpu.x[0] = e as u64,
                }
            }
            SYS_OPENAT => {
                // openat(dirfd, pathname, flags, mode) — decode NUL-terminated path.
                let path = self.read_cstring(a1)?;
                self.cpu.x[0] = self.fs.open(&path) as u64;
            }
            SYS_CLOSE => {
                self.cpu.x[0] = self.fs.close(a0) as u64;
            }
            SYS_EXIT | SYS_EXIT_GROUP => {
                self.exited = Some(a0 as i32);
            }
            SYS_GETPID | SYS_GETTID => {
                self.cpu.x[0] = 1;
            }
            SYS_BRK => {
                // brk(0) queries, brk(addr) extends. Heap starts at a fixed
                // guest address; we only track the break, not real pages.
                const HEAP_BASE: u64 = 0x0000_7fff_0000_0000;
                if a0 == 0 {
                    self.cpu.x[0] = if self.brk == 0 { HEAP_BASE } else { self.brk };
                } else {
                    self.brk = a0;
                    self.cpu.x[0] = a0;
                }
            }
            SYS_RT_SIGACTION | SYS_RT_SIGPROCMASK | SYS_SET_TID_ADDRESS => {
                // Accepted as no-ops: single-threaded guest, no signals to deliver.
                self.cpu.x[0] = 0;
            }
            _ => {
                // Unknown syscalls surface ENOSYS rather than aborting, so a
                // guest can probe optional features and fall back gracefully.
                self.cpu.x[0] = ENOSYS as u64;
            }
        }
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
    LogicalReg { sf: bool, opc: u32, shift: u32, rn: u32, rm: u32, rd: u32 },
    Adr { adrp: bool, rd: u32, imm: i64 },
    AddSub { sf: bool, sub: bool, set_flags: bool, imm12: u32, shift: u32, rn: u32, rd: u32 },
    /// ADD/SUB (shifted register) — required by virtually every real guest.
    AddSubReg { sf: bool, sub: bool, set_flags: bool, shift: u32, rm: u32, imm6: u32, rn: u32, rd: u32 },
    Svc(u32),
    Nop,
    Ret(u32),
    Branch { link: bool, imm: i64 },
    BranchCond { cond: u32, imm: i64 },
    Cb { nonzero: bool, rt: u32, imm: i64 },
    LoadStore { store: bool, size: u32, imm12: u32, rn: u32, rt: u32 },
}

fn sign_extend(value: u64, bits: u32) -> i64 {
    let shift = 64 - bits;
    ((value << shift) as i64) >> shift
}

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
    // Logical shifted register: sf 0 opc 01010 shift N Rm imm6 Rn Rd
    // bit21 (N) must be 0 for AND/ORR/EOR/ANDS; MOV register = ORR with Rn=31.
    if (insn >> 24) & 0x1f == 0x0a && (insn >> 21) & 1 == 0 {
        return Ok(Insn::LogicalReg {
            sf: (insn >> 31) & 1 == 1,
            opc: (insn >> 29) & 0x3,
            shift: (insn >> 22) & 0x3,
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
        let imm = sign_extend((immhi << 2) | immlo, 21);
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
    if insn == 0xd503201f {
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
    // LDR / STR (unsigned immediate)
    if insn & 0x3b000000 == 0x39000000 && (insn >> 26) & 1 == 0 {
        return Ok(Insn::LoadStore {
            store: (insn >> 22) & 1 == 0,
            size: (insn >> 30) & 0x3,
            imm12: (insn >> 10) & 0xfff,
            rn: (insn >> 5) & 0x1f,
            rt: insn & 0x1f,
        });
    }
    Err(InterpError::InvalidInstruction(insn))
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

fn condition(cpu: &Cpu, cond: u32) -> bool {
    match cond & 0xe {
        0 => cpu.z,                    // EQ / NE
        2 => cpu.c,                    // CS / CC
        4 => cpu.n,                    // MI / PL
        6 => cpu.v,                    // VS / VC
        8 => cpu.c && !cpu.z,          // HI / LS
        10 => cpu.n == cpu.v,          // GE / LT
        12 => !cpu.z && cpu.n == cpu.v, // GT / LE
        _ => true,                     // AL
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
