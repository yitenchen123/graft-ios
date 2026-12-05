//! ELF → guest VM loader.
//!
//! Maps a real AArch64 ELF's `PT_LOAD` segments into the interpreter's guest
//! memory and sets the entry point. This is the first concrete step of the
//! execution chain: without it the ELF parser in `elf.rs` only produced a
//! plan that nothing consumed.
//!
//! The loader is deliberately honest about what it does today:
//! - segments are mapped writable, then sealed to their final `p_flags`;
//! - a real guest stack is mapped and an initial argc/argv/envp/auxv frame is
//!   written (no host argv is fabricated);
//! - an initial brk heap is reserved at the first page after the image.
//!
//! Dynamic RELA relocations are applied while the segments are still writable:
//! `R_AARCH64_RELATIVE` from `r_addend`, imported symbols through the
//! [`SymbolResolver`] hook. Unsupported relocation types fail closed rather
//! than writing a guessed value.

use crate::elf::{
    ElfError, ElfImage, R_AARCH64_ABS64, R_AARCH64_GLOB_DAT, R_AARCH64_JUMP_SLOT,
    R_AARCH64_NONE, R_AARCH64_RELATIVE,
};
use crate::interp::{InterpError, Vm};
use crate::mem::{align_up, Memory, Prot, GUEST_PAGE, HEAP_INITIAL};

/// Conventional AArch64 Linux user stack.
pub const STACK_TOP: u64 = 0x0000_7fff_fff0_0000;
pub const STACK_SIZE: u64 = 8 * 1024 * 1024;
/// Lowest heap address for images whose segments end below 64 KiB.
const MIN_HEAP_BASE: u64 = 0x0001_0000;

/// Resolve an undefined dynamic symbol to a guest-visible address.
///
/// The default loader uses [`NoSymbols`], which fails closed. A future
/// bionic→Darwin symbol dispatcher will implement this trait; tests can inject
/// a fixed resolver without changing the loader.
pub trait SymbolResolver {
    fn resolve(&self, name: &str) -> Option<u64>;
}

/// Default resolver: no host symbols are visible, so unresolved imports are an
/// error rather than a silent zero.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoSymbols;

impl SymbolResolver for NoSymbols {
    fn resolve(&self, _name: &str) -> Option<u64> {
        None
    }
}

/// Load an AArch64 ELF image into a fresh VM ready to execute.
pub fn load(bytes: &[u8]) -> Result<Vm, InterpError> {
    load_with_resolver(bytes, &NoSymbols)
}

/// Load with an explicit undefined-symbol resolver.
pub fn load_with_resolver(
    bytes: &[u8],
    resolver: &dyn SymbolResolver,
) -> Result<Vm, InterpError> {    let image = ElfImage::parse(bytes)?;
    let mut vm = Vm::new();
    let mut max_end = 0u64;

    for seg in &image.loads {
        let start = seg.offset as usize;
        let end = start
            .checked_add(seg.filesz as usize)
            .ok_or(InterpError::Unsupported("segment offset overflow"))?;
        if end > bytes.len() {
            return Err(InterpError::Unmapped(seg.vaddr.saturating_add(seg.filesz)));
        }

        // Zero-fill the bss tail (memsz > filesz) to mirror ELF semantics.
        let mut data = bytes[start..end].to_vec();
        if seg.memsz > seg.filesz {
            let memsz = usize::try_from(seg.memsz)
                .map_err(|_| InterpError::Unsupported("segment too large"))?;
            data.resize(memsz, 0);
        }

        // Map writable first: relocations and loader-side fixups may need to
        // touch read-only segments before they are sealed.
        vm.mem.map_with_prot(seg.vaddr, data, Prot::RW)?;
        max_end = max_end.max(seg.vaddr.saturating_add(seg.memsz));
    }

    // Apply relocations while every segment is still writable. Once they are
    // sealed to p_flags, a relocation aimed at a read-only page will fail
    // rather than silently skipping a needed fixup.
    apply_relocations(&mut vm.mem, &image, bytes, resolver)?;

    // Seal every segment to its final ELF permissions. `protect` rounds
    // outward to guest pages; overlapping segments resolve to the last write.
    for seg in &image.loads {
        if seg.memsz != 0 {
            vm.mem.protect(
                seg.vaddr,
                seg.memsz,
                Prot::from_elf_flags(seg.flags),
            )?;
        }
    }

    let heap_base = align_up(max_end.max(MIN_HEAP_BASE), GUEST_PAGE);
    let heap_end = heap_base
        .checked_add(HEAP_INITIAL)
        .ok_or(InterpError::Unsupported("heap overflow"))?;
    let stack_base = STACK_TOP - STACK_SIZE;
    if heap_end >= stack_base {
        return Err(InterpError::Unsupported("address space exhausted"));
    }
    vm.mem.map_zeroed(heap_base, HEAP_INITIAL, Prot::RW)?;
    vm.heap_base = heap_base;
    vm.heap_limit = heap_end;
    vm.brk = heap_base;

    setup_initial_stack(&mut vm, AuxvInfo::from_image_at(&image, 0))?;
    vm.cpu.pc = image.header.entry;
    Ok(vm)
}

/// Load a guest ELF that lives inside an already-mounted filesystem.
///
/// This is the path real Android takes: `/system/bin/init` is not a host file,
/// it is an inode inside the shipped image (usually an LZ4-compressed one).
pub fn load_from_fs(fs: &crate::vfs::MountTable, path: &str) -> Result<Vm, InterpError> {
    let bytes = fs
        .read_at(path, 0, usize::MAX)
        .ok_or(InterpError::Unsupported(
            "guest ELF not found in the mounted filesystem",
        ))?;
    load(&bytes)
}

/// Boot a guest straight out of an EROFS image: read `path` from the image,
/// load it, and mount the same image at `/` so the guest sees its own
/// filesystem. The image bytes are shared through an `Arc`, never copied.
pub fn boot_from_erofs(image: std::sync::Arc<[u8]>, path: &str) -> Result<Vm, InterpError> {
    let mut table = crate::vfs::MountTable::new();
    table.mount(
        "/",
        Box::new(crate::vfs::ErofsSource::new(std::sync::Arc::clone(&image))),
        true,
    );
    let mut vm = load_from_fs(&table, path)?;
    vm.fs.mount("/", Box::new(crate::vfs::ErofsSource::new(image)), true);
    Ok(vm)
}

/// Program-header facts a guest can read out of its auxv.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct AuxvInfo {
    pub entry: u64,
    /// Guest address of the ELF program-header table (0 when unavailable).
    pub phdr: u64,
    pub phnum: u64,
    pub phentsize: u64,
    /// Load address of the dynamic linker; 0 for a static executable.
    pub base: u64,
}

impl AuxvInfo {
    /// Derive the auxv facts from a parsed image loaded at `base`.
    pub(crate) fn from_image_at(image: &ElfImage, base: u64) -> Self {
        let header = &image.header;
        let phoff = header.phoff;
        let phdr = image
            .loads
            .iter()
            .find(|s| phoff >= s.offset && phoff < s.offset.saturating_add(s.filesz))
            .map(|s| base.wrapping_add(s.vaddr).wrapping_add(phoff - s.offset))
            .unwrap_or(0);
        Self {
            entry: base.wrapping_add(header.entry),
            phdr,
            phnum: header.phnum as u64,
            phentsize: header.phentsize as u64,
            // AT_BASE is the *interpreter's* load address. Graft maps the
            // executable itself at `base` and has no separate linker image
            // here, so the kernel-accurate value for a static guest is 0.
            base: 0,
        }
    }
}

/// Build the initial AArch64 Linux process stack.
///
/// Layout at `sp`:
/// `argc`, `argv[0..argc]`, NULL, `envp[0..]`, NULL, `auxv` pairs, AT_NULL.
/// Graft does not know a real program path yet, so it uses the stable name
/// `graft` rather than pretending argv[0] came from the host.
pub(crate) fn setup_initial_stack(vm: &mut Vm, aux: AuxvInfo) -> Result<(), InterpError> {
    const AT_NULL: u64 = 0;
    const AT_PHDR: u64 = 3;
    const AT_PHENT: u64 = 4;
    const AT_PHNUM: u64 = 5;
    const AT_PAGESZ: u64 = 6;
    const AT_BASE: u64 = 7;
    const AT_FLAGS: u64 = 8;
    const AT_ENTRY: u64 = 9;
    const AT_UID: u64 = 11;
    const AT_EUID: u64 = 12;
    const AT_GID: u64 = 13;
    const AT_EGID: u64 = 14;
    const AT_PLATFORM: u64 = 15;
    const AT_HWCAP: u64 = 16;
    const AT_CLKTCK: u64 = 17;
    const AT_SECURE: u64 = 23;
    const AT_HWCAP2: u64 = 26;
    const AT_RANDOM: u64 = 25;
    const AT_EXECFN: u64 = 31;
    const AT_MINSIGSTKSZ: u64 = 51;

    // Only what the interpreter can actually execute: a base ARMv8.0-A core
    // with Advanced SIMD. Advertising more (LSE atomics, SVE, crypto) would
    // make a guest take code paths whose instructions we reject.
    const HWCAP_FP: u64 = 1 << 0;
    const HWCAP_ASIMD: u64 = 1 << 1;
    const HWCAP_EVTSTRM: u64 = 1 << 2;
    const HWCAP_FPHP: u64 = 1 << 9;
    const HWCAP_ASIMDHP: u64 = 1 << 10;
    const HWCAP_CPUID: u64 = 1 << 11;
    const HWCAP: u64 =
        HWCAP_FP | HWCAP_ASIMD | HWCAP_EVTSTRM | HWCAP_FPHP | HWCAP_ASIMDHP | HWCAP_CPUID;

    let stack_base = STACK_TOP - STACK_SIZE;
    vm.mem.map_zeroed(stack_base, STACK_SIZE, Prot::RW)?;

    let mut sp = STACK_TOP;
    let name = b"graft\0";
    sp -= name.len() as u64;
    vm.mem.write(sp, name)?;
    let argv0 = sp;

    let platform = b"aarch64\0";
    sp -= platform.len() as u64;
    vm.mem.write(sp, platform)?;
    let at_platform = sp;

    // AT_RANDOM: bionic seeds its stack guard and arc4random state from these
    // 16 bytes, and `__libc_safe_arc4random_buf` *requires* a non-null
    // pointer. SplitMix64 keeps a boot reproducible; the guest never needs
    // entropy that is unpredictable to the host.
    let mut state = aux.entry ^ 0x9e37_79b9_7f4a_7c15;
    let mut random = [0u8; 16];
    for chunk in random.chunks_mut(8) {
        state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^= z >> 31;
        chunk.copy_from_slice(&z.to_le_bytes());
    }
    sp -= random.len() as u64;
    vm.mem.write(sp, &random)?;
    let at_random = sp;

    let mut words: Vec<u64> = Vec::new();
    words.push(1); // argc
    words.push(argv0); // argv[0]
    words.push(0); // argv terminator
    words.push(0); // envp terminator
    words.extend_from_slice(&[AT_PAGESZ, GUEST_PAGE]);
    words.extend_from_slice(&[AT_PHDR, aux.phdr]);
    words.extend_from_slice(&[AT_PHENT, aux.phentsize]);
    words.extend_from_slice(&[AT_PHNUM, aux.phnum]);
    words.extend_from_slice(&[AT_BASE, aux.base]);
    words.extend_from_slice(&[AT_FLAGS, 0]);
    words.extend_from_slice(&[AT_ENTRY, aux.entry]);
    words.extend_from_slice(&[AT_UID, 0]);
    words.extend_from_slice(&[AT_EUID, 0]);
    words.extend_from_slice(&[AT_GID, 0]);
    words.extend_from_slice(&[AT_EGID, 0]);
    words.extend_from_slice(&[AT_SECURE, 0]);
    words.extend_from_slice(&[AT_HWCAP, HWCAP]);
    words.extend_from_slice(&[AT_HWCAP2, 0]);
    words.extend_from_slice(&[AT_PLATFORM, at_platform]);
    words.extend_from_slice(&[AT_CLKTCK, 100]);
    words.extend_from_slice(&[AT_RANDOM, at_random]);
    words.extend_from_slice(&[AT_EXECFN, argv0]);
    words.extend_from_slice(&[AT_MINSIGSTKSZ, 5120]);
    words.push(AT_NULL);
    words.push(0);

    let frame_len = (words.len() * 8) as u64;
    sp = sp
        .checked_sub(frame_len)
        .ok_or(InterpError::Unsupported("stack frame overflow"))?;
    sp &= !0xf; // AArch64 SP must stay 16-byte aligned.
    if sp < stack_base {
        return Err(InterpError::Unsupported("initial stack does not fit"));
    }
    let mut bytes = Vec::with_capacity(words.len() * 8);
    for word in words {
        bytes.extend_from_slice(&word.to_le_bytes());
    }
    vm.mem.write(sp, &bytes)?;
    vm.cpu.sp = sp;
    Ok(())
}

/// Apply every dynamic relocation the loader understands.
///
/// `R_AARCH64_RELATIVE` is resolved in-place from `r_addend`; imported symbols
/// go through `SymbolResolver`. Unsupported types fail closed.
fn apply_relocations(
    mem: &mut Memory,
    image: &ElfImage,
    bytes: &[u8],
    resolver: &dyn SymbolResolver,
) -> Result<(), InterpError> {
    for reloc in image.relocations(bytes)? {
        apply_one(mem, image, bytes, resolver, &reloc)?;
    }
    for reloc in image.jmprel_relocations(bytes)? {
        apply_one(mem, image, bytes, resolver, &reloc)?;
    }
    Ok(())
}

fn apply_one(
    mem: &mut Memory,
    image: &ElfImage,
    bytes: &[u8],
    resolver: &dyn SymbolResolver,
    reloc: &crate::elf::Rela,
) -> Result<(), InterpError> {
    let value = match reloc.reloc_type() {
        R_AARCH64_NONE => return Ok(()),
        // Segments are mapped at p_vaddr, so the load bias is 0.
        R_AARCH64_RELATIVE => reloc.addend as u64,
        R_AARCH64_ABS64 | R_AARCH64_GLOB_DAT | R_AARCH64_JUMP_SLOT => {
            let symbol = image.symbol_at(bytes, reloc.sym())?;
            let symbol_value = if symbol.is_defined() {
                symbol.value
            } else {
                if symbol.name.is_empty() {
                    return Err(InterpError::Elf(ElfError::UnresolvedSymbol(
                        "<unnamed>".into(),
                    )));
                }
                resolver.resolve(&symbol.name).ok_or_else(|| {
                    InterpError::Elf(ElfError::UnresolvedSymbol(symbol.name.clone()))
                })?
            };
            symbol_value.wrapping_add(reloc.addend as u64)
        }
        other => {
            return Err(InterpError::Elf(ElfError::UnsupportedRelocation(other)));
        }
    };

    mem.write(reloc.offset, &value.to_le_bytes())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::elf::{
        DT_JMPREL, DT_NULL, DT_PLTRELSZ, DT_RELA, DT_RELASZ, DT_STRTAB, DT_STRSZ, DT_SYMENT,
        DT_SYMTAB, EM_AARCH64, ET_DYN, PT_DYNAMIC, PT_LOAD, R_AARCH64_GLOB_DAT,
        R_AARCH64_JUMP_SLOT, R_AARCH64_RELATIVE,
    };
    use crate::mem::HEAP_INITIAL;

    const BASE: u64 = 0x400000;

    fn put16(b: &mut [u8], off: usize, v: u16) {
        b[off..off + 2].copy_from_slice(&v.to_le_bytes());
    }

    fn put32(b: &mut [u8], off: usize, v: u32) {
        b[off..off + 4].copy_from_slice(&v.to_le_bytes());
    }

    fn put64(b: &mut [u8], off: usize, v: u64) {
        b[off..off + 8].copy_from_slice(&v.to_le_bytes());
    }

    fn phdr(
        b: &mut [u8],
        off: usize,
        p_type: u32,
        flags: u32,
        offset: u64,
        vaddr: u64,
        filesz: u64,
        memsz: u64,
        align: u64,
    ) {
        put32(b, off, p_type);
        put32(b, off + 4, flags);
        put64(b, off + 8, offset);
        put64(b, off + 16, vaddr);
        put64(b, off + 24, vaddr);
        put64(b, off + 32, filesz);
        put64(b, off + 40, memsz);
        put64(b, off + 48, align);
    }

    #[derive(Clone, Copy)]
    enum RelocKind {
        Relative,
        GlobDatDefined,
        GlobDatUndefined,
        JmpSlotDefined,
        Unsupported,
    }

    /// Build a minimal ET_DYN with one PT_LOAD and a PT_DYNAMIC carrying
    /// `.dynsym`/`.dynstr` plus one RELA entry.
    fn reloc_fixture(kind: RelocKind) -> Vec<u8> {
        const PHOFF: usize = 64;
        const PHENTSIZE: usize = 56;
        const DYN_OFF: usize = 0xb0;
        const DYN_SIZE: usize = 0x80;
        const STR_OFF: usize = 0x130;
        const SYM_OFF: usize = 0x140;
        const RELA_OFF: usize = 0x170;
        const TOTAL: usize = 0x188;

        let dynstr = b"\0foo\0";
        let (reloc_type, sym_index, addend, shndx, value, use_jmprel) = match kind {
            RelocKind::Relative => (R_AARCH64_RELATIVE, 0u32, 0x1234i64, 0u16, 0u64, false),
            RelocKind::GlobDatDefined => {
                (R_AARCH64_GLOB_DAT, 1u32, 0i64, 1u16, BASE + 0x900, false)
            }
            RelocKind::GlobDatUndefined => (R_AARCH64_GLOB_DAT, 1u32, 0i64, 0u16, 0u64, false),
            RelocKind::JmpSlotDefined => {
                (R_AARCH64_JUMP_SLOT, 1u32, 0i64, 1u16, BASE + 0x900, true)
            }
            RelocKind::Unsupported => (999u32, 0u32, 0i64, 0u16, 0u64, false),
        };

        let mut b = vec![0u8; TOTAL];

        // ELF header.
        b[0..4].copy_from_slice(b"\x7fELF");
        b[4] = 2; // ELF64
        b[5] = 1; // little endian
        b[6] = 1; // current version
        put16(&mut b, 16, ET_DYN);
        put16(&mut b, 18, EM_AARCH64);
        put32(&mut b, 20, 1);
        put64(&mut b, 32, PHOFF as u64);
        put16(&mut b, 52, 64); // e_ehsize
        put16(&mut b, 54, PHENTSIZE as u16);
        put16(&mut b, 56, 2); // e_phnum
        put16(&mut b, 58, 64); // e_shentsize
        put16(&mut b, 60, 0); // e_shnum

        // R+X only: if relocations were applied after sealing instead of
        // before, the write below would fail with PermissionDenied.
        phdr(&mut b, PHOFF, PT_LOAD, 5, 0, BASE, TOTAL as u64, 0x1000, 0x1000);
        phdr(
            &mut b,
            PHOFF + PHENTSIZE,
            PT_DYNAMIC,
            6,
            DYN_OFF as u64,
            BASE + DYN_OFF as u64,
            DYN_SIZE as u64,
            DYN_SIZE as u64,
            8,
        );

        let mut tags: Vec<(i64, u64)> = vec![
            (DT_STRTAB, BASE + STR_OFF as u64),
            (DT_STRSZ, dynstr.len() as u64),
            (DT_SYMTAB, BASE + SYM_OFF as u64),
            (DT_SYMENT, 24),
        ];
        if use_jmprel {
            tags.push((DT_JMPREL, BASE + RELA_OFF as u64));
            tags.push((DT_PLTRELSZ, 24));
        } else {
            tags.push((DT_RELA, BASE + RELA_OFF as u64));
            tags.push((DT_RELASZ, 24));
        }
        tags.push((DT_NULL, 0));
        tags.resize(8, (DT_NULL, 0));
        for (i, (tag, val)) in tags.iter().enumerate() {
            put64(&mut b, DYN_OFF + i * 16, *tag as u64);
            put64(&mut b, DYN_OFF + i * 16 + 8, *val);
        }

        b[STR_OFF..STR_OFF + dynstr.len()].copy_from_slice(dynstr);

        // .dynsym[0] is the reserved null symbol. [1] is "foo".
        let sym = SYM_OFF + 24;
        put32(&mut b, sym, 1); // st_name -> "foo"
        b[sym + 4] = 0x12; // GLOBAL | FUNC
        put16(&mut b, sym + 6, shndx);
        put64(&mut b, sym + 8, value);

        // One RELA entry.
        put64(&mut b, RELA_OFF, BASE + 0x800);
        put64(
            &mut b,
            RELA_OFF + 8,
            ((sym_index as u64) << 32) | reloc_type as u64,
        );
        put64(&mut b, RELA_OFF + 16, addend as u64);
        b
    }

    struct FixedResolver;

    impl SymbolResolver for FixedResolver {
        fn resolve(&self, name: &str) -> Option<u64> {
            if name == "foo" {
                Some(0xdead_beef)
            } else {
                None
            }
        }
    }

    #[test]
    fn applies_relative_relocation_before_sealing() {
        let bytes = reloc_fixture(RelocKind::Relative);
        let vm = load(&bytes).unwrap();
        assert_eq!(vm.mem.read_u64(BASE + 0x800).unwrap(), 0x1234);
    }

    #[test]
    fn binds_defined_dynamic_symbol_without_resolver() {
        let bytes = reloc_fixture(RelocKind::GlobDatDefined);
        let vm = load(&bytes).unwrap();
        assert_eq!(vm.mem.read_u64(BASE + 0x800).unwrap(), BASE + 0x900);
    }

    #[test]
    fn applies_jmprel_relocations() {
        let bytes = reloc_fixture(RelocKind::JmpSlotDefined);
        let vm = load(&bytes).unwrap();
        assert_eq!(vm.mem.read_u64(BASE + 0x800).unwrap(), BASE + 0x900);
    }

    #[test]
    fn unresolved_symbol_fails_closed_unless_resolver_provides_it() {
        let bytes = reloc_fixture(RelocKind::GlobDatUndefined);
        let err = load(&bytes).unwrap_err();
        assert_eq!(
            err,
            InterpError::Elf(ElfError::UnresolvedSymbol("foo".into()))
        );

        let vm = load_with_resolver(&bytes, &FixedResolver).unwrap();
        assert_eq!(vm.mem.read_u64(BASE + 0x800).unwrap(), 0xdead_beef);
    }

    #[test]
    fn unsupported_relocation_fails_closed() {
        let bytes = reloc_fixture(RelocKind::Unsupported);
        let err = load(&bytes).unwrap_err();
        assert_eq!(
            err,
            InterpError::Elf(ElfError::UnsupportedRelocation(999))
        );
    }

    #[test]
    fn loads_hello_fixture() {
        let elf = include_bytes!("../tests/fixtures/hello.elf");
        let mut vm = load(elf).unwrap();
        assert_eq!(vm.cpu.pc, 0x400078);
        vm.run(100).unwrap();
        assert_eq!(vm.output, b"hello\n");
        assert_eq!(vm.exited, Some(0));
    }

    #[test]
    fn runs_m2_syscall_chain() {
        // Real ARM64 firmware: brk(0) -> openat("/hello") -> read -> write -> exit.
        let elf = include_bytes!("../tests/fixtures/syscalls.elf");
        let mut vm = load(elf).unwrap();
        vm.fs.add_file("/hello", b"M2-OK\n".to_vec());
        vm.run(200).unwrap();
        assert_eq!(vm.output, b"M2-OK\n");
        assert_eq!(vm.exited, Some(0));
        // The chain exercised brk(0) query, openat, read, write and exit;
        // reaching a correct output proves all of them resolved.
    }

    #[test]
    fn maps_stack_and_initial_frame() {
        let elf = include_bytes!("../tests/fixtures/hello.elf");
        let mut vm = load(elf).unwrap();
        let sp = vm.cpu.sp;
        assert_eq!(sp % 16, 0, "SP must be 16-byte aligned");
        assert!(vm.mem.is_range_mapped(sp, 16));
        assert_eq!(vm.mem.read_u64(sp).unwrap(), 1, "argc = 1");
        let argv0 = vm.mem.read_u64(sp + 8).unwrap();
        assert_eq!(vm.mem.read(argv0, 6).unwrap(), b"graft\0");
        // Writing below SP (the stack grows down) must succeed (RW).
        assert!(vm.mem.write(sp - 0x100, b"ok").is_ok());
    }

    #[test]
    fn reserves_a_growable_heap() {
        let elf = include_bytes!("../tests/fixtures/hello.elf");
        let vm = load(elf).unwrap();
        assert!(vm.heap_base >= 0x400000);
        assert_eq!(vm.brk, vm.heap_base);
        assert_eq!(vm.heap_limit, vm.heap_base + HEAP_INITIAL);
        assert!(vm.mem.is_range_mapped(vm.heap_base, HEAP_INITIAL));
    }
}
