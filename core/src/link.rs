//! Multi-library dynamic linking.
//!
//! Android's `init`, `zygote` and every native library are dynamically linked
//! against bionic. [`crate::loader`] can map a *single* ELF at its link-time
//! address; this module adds what real Android needs:
//!
//! - follow `DT_NEEDED` and load each dependency at a distinct base address;
//! - build one global symbol table from every loaded library's `.dynsym`;
//! - apply `RELATIVE` / `GLOB_DAT` / `JUMP_SLOT` / `ABS64` relocations with the
//!   correct per-library load bias;
//! - fail closed (never bind a guessed address) when a symbol truly cannot be
//!   resolved.
//!
//! The dependency bytes come from a [`LibraryProvider`] — on device that is the
//! EROFS image (`/system/lib64/...`), so a real image links without any extra
//! plumbing.

use crate::elf::{
    ElfError, ElfImage, R_AARCH64_ABS64, R_AARCH64_GLOB_DAT, R_AARCH64_IRELATIVE,
    R_AARCH64_JUMP_SLOT, R_AARCH64_NONE, R_AARCH64_RELATIVE, R_AARCH64_TLSDESC,
    R_AARCH64_TLS_DTPMOD64, R_AARCH64_TLS_DTPREL64, R_AARCH64_TLS_TPREL64,
};
use crate::interp::{InterpError, Vm};
use crate::loader::{NoSymbols, SymbolResolver};
use crate::mem::{align_up, Prot, GUEST_PAGE, HEAP_INITIAL};
use std::collections::HashMap;

/// First base address handed to a dependency (the main image loads at 0).
pub const FIRST_DEP_BASE: u64 = 0x1000_0000;
/// Every library base is aligned to 64 KiB so mappings never share a page.
const BASE_ALIGN: u64 = 0x1_0000;
/// Guest base of the per-thread static TLS block (below the stub page).
const TLS_BASE: u64 = 0x0E00_0000;

/// Supplies the bytes of a shared library by soname.
pub trait LibraryProvider {
    fn provide(&self, soname: &str) -> Option<Vec<u8>>;
}

/// A [`LibraryProvider`] backed by an EROFS system image.
pub struct ErofsProvider<'a, 'd>(pub &'a crate::image::Erofs<'d>);

impl LibraryProvider for ErofsProvider<'_, '_> {
    fn provide(&self, soname: &str) -> Option<Vec<u8>> {
        // Standard bionic search order for arm64.
        const DIRS: [&str; 6] = [
            "/system/lib64",
            "/system/lib",
            "/vendor/lib64",
            "/vendor/lib",
            "/apex/com.android.runtime/lib64",
            "/apex/com.android.runtime/lib",
        ];
        DIRS.iter()
            .find_map(|dir| self.0.read_path(&format!("{dir}/{soname}")).ok())
    }
}

/// One library placed in the guest address space.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedLibrary {
    pub soname: String,
    pub base: u64,
    pub span: u64,
    pub symbols: usize,
}

/// A linked process: a ready-to-run VM plus the load map.
#[derive(Debug)]
pub struct Linked {
    pub vm: Vm,
    pub libraries: Vec<LoadedLibrary>,
}

struct PendingLib {
    soname: String,
    bytes: Vec<u8>,
    base: u64,
    image: ElfImage,
    span: u64,
}

fn span_of(image: &ElfImage) -> Result<u64, InterpError> {
    let mut span = 0u64;
    for seg in &image.loads {
        let end = seg
            .vaddr
            .checked_add(seg.memsz)
            .ok_or(InterpError::Unsupported("segment span overflow"))?;
        span = span.max(end);
    }
    Ok(span.max(GUEST_PAGE))
}

/// Link a main image and its `DT_NEEDED` graph against a provider.
pub fn link(main: &[u8], provider: &dyn LibraryProvider) -> Result<Linked, InterpError> {
    link_with_resolver(main, provider, &NoSymbols)
}

/// Link with a host resolver consulted for symbols no guest library defines.
pub fn link_with_resolver(
    main: &[u8],
    provider: &dyn LibraryProvider,
    host: &dyn SymbolResolver,
) -> Result<Linked, InterpError> {
    link_with_resolver_at(main, provider, host, 0)
}

/// Link with an explicit load bias (`slide`) applied to every mapping.
///
/// Native execution needs `guest VA == host VA`: the rebased ELF is copied
/// verbatim into an `mmap` region at the same addresses the linker resolved,
/// so ADRP/ADR and every load/store run natively on the host CPU (iDroid's
/// fixed-window technique). Existing callers use `slide == 0` and are unchanged.
pub fn link_with_resolver_at(
    main: &[u8],
    provider: &dyn LibraryProvider,
    host: &dyn SymbolResolver,
    slide: u64,
) -> Result<Linked, InterpError> {
    let main_image = ElfImage::parse(main)?;
    let main_span = span_of(&main_image)?;
    let mut libs = vec![PendingLib {
        soname: "<main>".to_string(),
        bytes: main.to_vec(),
        base: slide,
        image: main_image,
        span: main_span,
    }];
    let tls_base = TLS_BASE.wrapping_add(slide);

    // Breadth-first: load every dependency reachable through DT_NEEDED.
    let mut next_base = FIRST_DEP_BASE.wrapping_add(slide);
    let mut seen: HashMap<String, ()> = HashMap::new();
    let mut i = 0;
    while i < libs.len() {
        let needed = libs[i].image.needed.clone();
        for soname in needed {
            if seen.contains_key(&soname) {
                continue;
            }
            seen.insert(soname.clone(), ());
            let bytes = provider.provide(&soname).ok_or_else(|| {
                InterpError::Elf(ElfError::UnresolvedSymbol(format!("library {soname}")))
            })?;
            let image = ElfImage::parse(&bytes)?;
            let span = span_of(&image)?;
            let base = next_base;
            next_base = align_up(
                next_base
                    .checked_add(span)
                    .ok_or(InterpError::Unsupported("address space overflow"))?,
                BASE_ALIGN,
            );
            libs.push(PendingLib {
                soname,
                bytes,
                base,
                image,
                span,
            });
        }
        i += 1;
    }

    let mut vm = Vm::new();
    // Rebase the guest mmap allocator above the slide so native mmaps never
    // collide with the loaded image / TLS / heap.
    vm.mmap_cursor = crate::interp::MMAP_BASE.wrapping_add(slide);
    let mut max_end = 0u64;

    // Map every PT_LOAD writable first so relocations can touch rodata.
    for lib in &libs {
        for seg in &lib.image.loads {
            let start = seg.offset as usize;
            let end = start
                .checked_add(seg.filesz as usize)
                .ok_or(InterpError::Unsupported("segment offset overflow"))?;
            if end > lib.bytes.len() {
                return Err(InterpError::Unmapped(seg.vaddr.saturating_add(seg.filesz)));
            }
            let mut data = lib.bytes[start..end].to_vec();
            if seg.memsz > seg.filesz {
                let memsz = usize::try_from(seg.memsz)
                    .map_err(|_| InterpError::Unsupported("segment too large"))?;
                data.resize(memsz, 0);
            }
            let addr = lib
                .base
                .checked_add(seg.vaddr)
                .ok_or(InterpError::Unsupported("segment address overflow"))?;
            vm.mem.map_with_prot(addr, data, Prot::RW)?;
            max_end = max_end.max(addr.saturating_add(seg.memsz));
        }
    }

    // ---- Static TLS -------------------------------------------------
    // AArch64 places each module's TLS *before* the thread pointer, so a
    // variable at offset `o` inside module `m` lives at
    //   TP - (total_tls - m_offset - o)
    // i.e. its TPREL relocation is `m_offset + o - total_tls` (negative).
    // All modules are laid out back to back and one thread pointer is set.
    let mut lib_tls: Vec<Option<(u64, u64)>> = Vec::with_capacity(libs.len()); // (offset, memsz)
    let mut tls_total: u64 = 0;
    for lib in &libs {
        match lib.image.tls {
            Some(t) if t.memsz > 0 => {
                let align = if t.align == 0 { 1 } else { t.align };
                tls_total = align_up(tls_total, align);
                lib_tls.push(Some((tls_total, t.memsz)));
                tls_total += t.memsz;
            }
            _ => lib_tls.push(None),
        }
    }
    if tls_total > 0 {
        tls_total = align_up(tls_total, 16);
        // Layout in the TLS page:
        //   [TLS_BASE .. TLS_BASE+tls_total)      module .tdata blocks
        //   [tp-8]                                dtv pointer (bionic reads
        //                                         TP[-8] in its TLS slot
        //                                         allocator; a null here made
        //                                         it write to address 0)
        //   [tp]                                  TCB (self + thread-id slot)
        //   [dtv_base .. +4096)                   minimal 256-slot dtv array
        let dtv_base = tls_base + tls_total + 0x100;
        let span = align_up(tls_total + 0x2000, GUEST_PAGE);
        vm.mem.map_zeroed(tls_base, span, Prot::RW)?;
        // Copy each module's .tdata initialiser into its slot.
        for (lib, slot) in libs.iter().zip(lib_tls.iter()) {
            if let (Some(t), Some((off, _))) = (lib.image.tls, slot) {
                if t.filesz > 0 {
                    let start = t.offset as usize;
                    let end = start
                        .checked_add(t.filesz as usize)
                        .ok_or(InterpError::Unsupported("tls offset overflow"))?;
                    if end > lib.bytes.len() {
                        return Err(InterpError::Unsupported("tls template out of range"));
                    }
                    vm.mem
                        .write(tls_base + off, &lib.bytes[start..end])?;
                }
            }
        }
        // TP sits just past the last module's block and doubles as the base
        // of a minimal TCB. bionic reaches `__errno` as `[[TP+8]] + 0x308`
        // (thread-id slot -> pthread_internal_t -> errno field); pointing the
        // slot back at the TCB keeps every such access inside the mapped,
        // writable block instead of dereferencing null.
        let tp = tls_base + tls_total + 16;
        vm.mem.write(tp, &tp.to_le_bytes())?;        // [TP+0] self
        vm.mem.write(tp + 8, &tp.to_le_bytes())?;    // [TP+8] thread id slot
        // [TP-8] = dtv pointer. bionic's __tls_get_addr / TLS slot allocator
        // loads TP[-8] as the dtv base and stores dtv[slot] = {ptr, gen}.
        // Provide a 256-entry dtv (16 bytes each) with generation 1 so the
        // stores land in mapped, writable memory instead of address 0.
        vm.mem.write(tp - 8, &dtv_base.to_le_bytes())?;
        vm.mem.write(dtv_base, &1u64.to_le_bytes())?; // dtv[0].counter
        vm.cpu.tls = tp;
        vm.tls = tp;
    }

    // One global symbol table across all libraries (first definition wins).
    // (address, ELF symbol type). Type 10 (STT_GNU_IFUNC) means the address is
    // a resolver that must be called before use.
    let mut globals: HashMap<String, (u64, u32)> = HashMap::new();
    for lib in &libs {
        for sym in lib.image.symbols(&lib.bytes)? {
            if sym.is_defined() && !sym.name.is_empty() {
                // Do not let ld-android's `__loader_*` trap stubs win: this
                // runtime links processes itself, so those symbols must fall
                // through to the host trampoline below.
                if sym.name.starts_with("__loader_") {
                    continue;
                }
                globals
                    .entry(sym.name)
                    .or_insert_with(|| (lib.base.wrapping_add(sym.value), sym.typ as u32));
            }
        }
    }

    // TLS symbol table: bare name -> offset inside the static TLS block.
    // A TLS symbol's `st_value` is relative to its module's TLS template, so
    // the block offset is `module_offset + st_value`.
    let mut tls_globals: HashMap<String, u64> = HashMap::new();
    for (li, lib) in libs.iter().enumerate() {
        if let Some((off, _)) = lib_tls[li] {
            for sym in lib.image.symbols(&lib.bytes)? {
                if sym.is_defined() && sym.typ == 6 && !sym.name.is_empty() {
                    tls_globals.entry(sym.name).or_insert(off + sym.value);
                }
            }
        }
    }

    // Apply relocations with each library's load bias.
    let mut used_stub = false;
    let mut stub_page_mapped = false;
    for (li, lib) in libs.iter().enumerate() {
        let mut relocs = lib.image.relocations(&lib.bytes)?;
        let jp = lib.image.jmprel_relocations(&lib.bytes)?;
        if std::env::var_os("GRAFT_TRACE_RELOC").is_some() {
            eprintln!(
                "relocs {}: dyn={} jmprel={} rela={:?}/{:?} arel={:?}/{:?} relr={:?}/{:?}",
                lib.soname, relocs.len(), jp.len(),
                lib.image.rela_vaddr, lib.image.rela_size,
                lib.image.android_rel_vaddr, lib.image.android_rel_size,
                lib.image.relr_vaddr, lib.image.relr_size
            );
        }
        relocs.extend(jp);
        for reloc in relocs {
            let value = match reloc.reloc_type() {
                R_AARCH64_NONE => continue,
                R_AARCH64_RELATIVE => lib.base.wrapping_add(reloc.addend as u64),
                // IFUNC: the initialised GOT slot must hold the *implementation*
                // address that the resolver returns, not the resolver itself.
                R_AARCH64_IRELATIVE => {
                    // AArch64 Android images normally carry the addend in the
                    // RELA entry, but REL-style tables leave it in the slot.
                    let mut addend = reloc.addend as u64;
                    if addend == 0 {
                        let at = lib.base.wrapping_add(reloc.offset);
                        if let Ok(v) = vm.mem.read_u64(at) {
                            addend = v;
                        }
                    }
                    let resolver = lib.base.wrapping_add(addend);
                    if std::env::var_os("GRAFT_TRACE_RELOC").is_some() {
                        eprintln!(
                            "irelative {} at {:#x} resolver={:#x} addend={:#x}",
                            lib.soname, lib.base.wrapping_add(reloc.offset), resolver, reloc.addend
                        );
                    }
                    run_guest_resolver(&mut vm, resolver)?
                }
                R_AARCH64_ABS64 | R_AARCH64_GLOB_DAT | R_AARCH64_JUMP_SLOT => {
                    let sym = lib.image.symbol_at(&lib.bytes, reloc.sym())?;
                    let symbol_addr = if sym.is_defined() {
                        let addr = lib.base.wrapping_add(sym.value);
                        if sym.typ == 10 {
                            run_guest_resolver(&mut vm, addr)?
                        } else {
                            addr
                        }
                    } else {
                        if sym.name.is_empty() {
                            return Err(InterpError::Elf(ElfError::UnresolvedSymbol(
                                "<unnamed>".into(),
                            )));
                        }
                        let resolved = globals
                            .get(&sym.name)
                            .copied()
                            .or_else(|| host.resolve(&sym.name).map(|a| (a, 0)))
                            .or_else(|| {
                                // Diagnostic-only imports (backtrace) get a
                                // shared zero-returning guest trampoline.
                                let a = crate::abi::stubs::stub_address(&sym.name);
                                if a.is_some() {
                                    used_stub = true;
                                }
                                a.map(|addr| (addr, 0))
                            });
                        match resolved {
                            Some((a, typ)) => {
                                if typ == 10 {
                                    run_guest_resolver(&mut vm, a)?
                                } else {
                                    a
                                }
                            }
                            // A weak undefined symbol is explicitly optional
                            // (Android splits e.g. CallStack into
                            // libutilscallstack.so; libutils keeps weak refs).
                            // ELF semantics bind it to null, and the caller
                            // tests for null before use.
                            None if sym.is_weak() => 0,
                            None => {
                                return Err(InterpError::Elf(ElfError::UnresolvedSymbol(
                                    sym.name.clone(),
                                )))
                            }
                        }
                    };
                    symbol_addr.wrapping_add(reloc.addend as u64)
                }
                R_AARCH64_TLS_DTPMOD64 => 1, // one module: this process
                R_AARCH64_TLS_DTPREL64 | R_AARCH64_TLS_TPREL64 => {
                    let sym = lib.image.symbol_at(&lib.bytes, reloc.sym())?;
                    let block_off = lib_tls[li]
                        .map(|(o, _)| o)
                        .ok_or(InterpError::Unsupported("TLS reloc in a module without PT_TLS"))?;
                    // sym_idx 0 (empty name) means "no symbol": the addend
                    // is already an offset into this module's TLS template.
                    let var_off = if sym.is_defined() && sym.typ == 6 {
                        block_off + sym.value
                    } else if !sym.name.is_empty() {
                        match tls_globals.get(&sym.name) {
                            Some(v) => *v,
                            None => {
                                return Err(InterpError::Elf(ElfError::UnresolvedSymbol(
                                    sym.name,
                                )))
                            }
                        }
                    } else {
                        block_off
                    };
                    let mut v = var_off.wrapping_add(reloc.addend as u64);
                    if reloc.reloc_type() == R_AARCH64_TLS_TPREL64 {
                        // TP sits at the end of the block; lib TLS is below it.
                        v = v.wrapping_sub(tls_total);
                    }
                    v
                }
                R_AARCH64_TLSDESC => {
                    let sym = lib.image.symbol_at(&lib.bytes, reloc.sym())?;
                    let block_off = lib_tls[li]
                        .map(|(o, _)| o)
                        .ok_or(InterpError::Unsupported("TLSDESC in a module without PT_TLS"))?;
                    // sym_idx 0 (empty name) means "no symbol": the addend
                    // is already an offset into this module's TLS template.
                    let var_off = if sym.is_defined() && sym.typ == 6 {
                        block_off + sym.value
                    } else if !sym.name.is_empty() {
                        match tls_globals.get(&sym.name) {
                            Some(v) => *v,
                            None => {
                                return Err(InterpError::Elf(ElfError::UnresolvedSymbol(
                                    sym.name,
                                )))
                            }
                        }
                    } else {
                        block_off
                    };
                    let arg = var_off
                        .wrapping_add(reloc.addend as u64)
                        .wrapping_sub(tls_total);
                    if !stub_page_mapped {
                        crate::abi::stubs::install(&mut vm)?;
                        stub_page_mapped = true;
                    }
                    let at = lib.base.wrapping_add(reloc.offset);
                    vm.mem.write(at, &crate::abi::stubs::TLSDESC_RESOLVER.to_le_bytes())?;
                    vm.mem.write(at.wrapping_add(8), &arg.to_le_bytes())?;
                    continue;
                }
                other => {
                    return Err(InterpError::Elf(ElfError::UnsupportedRelocation(other)));
                }
            };
            let at = lib.base.wrapping_add(reloc.offset);
            if std::env::var_os("GRAFT_TRACE_RELOC").is_some()
                && (0x270980..0x270a40).contains(&(at - lib.base))
            {
                eprintln!("write {} at {at:#x} = {value:#x}", lib.soname);
            }
            vm.mem.write(at, &value.to_le_bytes())?;
        }
    }

    // Seal segments to their final permissions.
    for lib in &libs {
        for seg in &lib.image.loads {
            if seg.memsz != 0 {
                vm.mem.protect(
                    lib.base.wrapping_add(seg.vaddr),
                    seg.memsz,
                    Prot::from_elf_flags(seg.flags),
                )?;
            }
        }
    }

    let heap_base = align_up(max_end.max(slide + 0x0001_0000), GUEST_PAGE);
    let heap_end = heap_base
        .checked_add(HEAP_INITIAL)
        .ok_or(InterpError::Unsupported("heap overflow"))?;
    vm.mem.map_zeroed(heap_base, HEAP_INITIAL, Prot::RW)?;
    vm.heap_base = heap_base;
    vm.heap_limit = heap_end;
    vm.brk = heap_base;

    if used_stub && !stub_page_mapped {
        crate::abi::stubs::install(&mut vm)?;
    }

    let entry = libs[0].base.wrapping_add(libs[0].image.header.entry);
    crate::loader::setup_initial_stack(&mut vm, entry)?;
    vm.cpu.pc = entry;

    let libraries = libs
        .iter()
        .map(|l| LoadedLibrary {
            soname: l.soname.clone(),
            base: l.base,
            span: l.span,
            symbols: globals.len(),
        })
        .collect();

    Ok(Linked { vm, libraries })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::elf::{EM_AARCH64, ET_DYN, PT_DYNAMIC, PT_LOAD};

    const SEG_VADDR: u64 = 0x1_0000;
    const DYN_OFF: usize = 0xB0;
    const STR_OFF: usize = 0x140;
    const SYM_OFF: usize = 0x150;
    const HASH_OFF: usize = 0x180;
    const RELA_OFF: usize = 0x198;
    const TOTAL: usize = 0x1C8;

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

    /// Build an ET_DYN. `defines_foo` = true makes this `libfoo.so` (exports
    /// `foo`); false makes it the main image, which needs `libfoo.so` and
    /// relocates against `foo` via GLOB_DAT plus one RELATIVE.
    fn build_lib(defines_foo: bool) -> Vec<u8> {
        let mut b = vec![0u8; TOTAL];
        b[0..4].copy_from_slice(b"\x7fELF");
        b[4] = 2;
        b[5] = 1;
        b[6] = 1;
        put16(&mut b, 16, ET_DYN);
        put16(&mut b, 18, EM_AARCH64);
        put32(&mut b, 20, 1);
        put64(&mut b, 24, 0x1_0400); // e_entry
        put64(&mut b, 32, 64); // e_phoff
        put16(&mut b, 52, 64);
        put16(&mut b, 54, 56);
        put16(&mut b, 56, 2);
        put16(&mut b, 58, 64);

        phdr(&mut b, 64, PT_LOAD, 5, 0, SEG_VADDR, TOTAL as u64, 0x1000, 0x1000);
        phdr(
            &mut b,
            120,
            PT_DYNAMIC,
            6,
            DYN_OFF as u64,
            SEG_VADDR + DYN_OFF as u64,
            0x90,
            0x90,
            8,
        );

        // ".dynstr": \0 libfoo.so \0 foo \0
        let dynstr = b"\0libfoo.so\0foo\0";
        b[STR_OFF..STR_OFF + dynstr.len()].copy_from_slice(dynstr);
        let v = |off: usize| SEG_VADDR + off as u64;

        let mut tags: Vec<(i64, u64)> = vec![
            (5, v(STR_OFF)),                 // DT_STRTAB
            (10, dynstr.len() as u64),       // DT_STRSZ
            (6, v(SYM_OFF)),                 // DT_SYMTAB
            (11, 24),                        // DT_SYMENT
            (4, v(HASH_OFF)),                // DT_HASH
        ];
        if !defines_foo {
            tags.push((1, 1));                          // DT_NEEDED "libfoo.so"
            tags.push((7, v(RELA_OFF)));                // DT_RELA
            tags.push((8, 48));                         // DT_RELASZ
        }
        tags.push((0, 0));
        for (i, (tag, val)) in tags.iter().enumerate() {
            put64(&mut b, DYN_OFF + i * 16, *tag as u64);
            put64(&mut b, DYN_OFF + i * 16 + 8, *val);
        }

        // .dynsym[1] = "foo".
        let sym = SYM_OFF + 24;
        put32(&mut b, sym, 11); // st_name -> "foo"
        b[sym + 4] = 0x12; // GLOBAL | FUNC
        put16(&mut b, sym + 6, if defines_foo { 1 } else { 0 });
        put64(&mut b, sym + 8, if defines_foo { SEG_VADDR + 0x800 } else { 0 });

        // SysV hash: nbucket=1, nchain=2, bucket[0]=1, chain=[0,1].
        put32(&mut b, HASH_OFF, 1);
        put32(&mut b, HASH_OFF + 4, 2);
        put32(&mut b, HASH_OFF + 8, 1);
        put32(&mut b, HASH_OFF + 12, 0);
        put32(&mut b, HASH_OFF + 16, 1);

        if !defines_foo {
            // GLOB_DAT(foo) at 0x10900, RELATIVE(+0x1234) at 0x10908.
            put64(&mut b, RELA_OFF, SEG_VADDR + 0x900);
            put64(&mut b, RELA_OFF + 8, (1u64 << 32) | R_AARCH64_GLOB_DAT as u64);
            put64(&mut b, RELA_OFF + 16, 0);
            put64(&mut b, RELA_OFF + 24, SEG_VADDR + 0x908);
            put64(&mut b, RELA_OFF + 32, R_AARCH64_RELATIVE as u64);
            put64(&mut b, RELA_OFF + 40, 0x1234);
        }
        b
    }

    struct OneLib(Vec<u8>);
    impl LibraryProvider for OneLib {
        fn provide(&self, soname: &str) -> Option<Vec<u8>> {
            if soname == "libfoo.so" {
                Some(self.0.clone())
            } else {
                None
            }
        }
    }

    struct NoLibs;
    impl LibraryProvider for NoLibs {
        fn provide(&self, _: &str) -> Option<Vec<u8>> {
            None
        }
    }

    #[test]
    fn links_a_dependency_and_resolves_glob_dat() {
        let linked = link(&build_lib(false), &OneLib(build_lib(true))).unwrap();
        assert_eq!(linked.libraries.len(), 2);
        let foo = linked
            .libraries
            .iter()
            .find(|l| l.soname == "libfoo.so")
            .expect("libfoo must be loaded");
        assert_eq!(foo.base, FIRST_DEP_BASE);

        // GLOB_DAT(foo) points at libfoo's definition, biased by its base.
        assert_eq!(
            linked.vm.mem.read_u64(SEG_VADDR + 0x900).unwrap(),
            foo.base + SEG_VADDR + 0x800
        );
        // RELATIVE resolves against the main image's own base (0).
        assert_eq!(linked.vm.mem.read_u64(SEG_VADDR + 0x908).unwrap(), 0x1234);
        // Entry is the main image's entry, base 0.
        assert_eq!(linked.vm.cpu.pc, 0x1_0400);
    }

    #[test]
    fn a_single_image_links_without_dependencies() {
        let linked = link(&build_lib(true), &NoLibs).unwrap();
        assert_eq!(linked.libraries.len(), 1);
        assert_eq!(linked.libraries[0].soname, "<main>");
    }

    #[test]
    fn a_missing_dependency_fails_closed() {
        let err = link(&build_lib(false), &NoLibs).unwrap_err();
        assert!(
            matches!(err, InterpError::Elf(ElfError::UnresolvedSymbol(ref s)) if s.contains("libfoo.so")),
            "unexpected error: {err:?}"
        );
    }
}

/// Call an IFUNC resolver inside the guest and return its result.
///
/// AArch64 IFUNC resolvers take no arguments, read CPU feature bits from
/// `AT_HWCAP`/`AT_HWCAP2`, and return the chosen implementation in `x0`.
/// We run them on a scratch copy of the CPU state with `x30` as the sentinel
/// so a stray `ret` cannot escape into unmapped memory.
fn run_guest_resolver(vm: &mut crate::interp::Vm, entry: u64) -> Result<u64, InterpError> {
    let saved = vm.cpu.clone();
    vm.mem.set_exec_anywhere(true);
    vm.cpu.pc = entry;
    vm.cpu.x[30] = 0;
    vm.cpu.x[0] = 0;
    vm.cpu.x[1] = 0;
    let mut out = entry;
    for _ in 0..200_000 {
        if vm.cpu.pc == 0 {
            out = vm.cpu.x[0];
            break;
        }
        vm.step()?;
    }
    vm.mem.set_exec_anywhere(false);
    vm.cpu = saved;
    Ok(out)
}
