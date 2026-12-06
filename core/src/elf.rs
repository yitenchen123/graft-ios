//! Minimal ELF64 loader/parser for Android `arm64-v8a` shared objects.
//!
//! iOS `dyld` only understands Mach-O. To load a game's `libil2cpp.so` we
//! parse the ELF ourselves: validate the header, walk program headers, map
//! `PT_LOAD` segments at `p_vaddr`, apply relocations, then hand control to
//! the guest entry. This module owns ELF parsing, dynamic-symbol access and
//! RELA iteration; `crate::loader` applies the fixups into `crate::mem`'s page
//! store while the segments are still writable.

use std::collections::HashMap;

pub const ET_DYN: u16 = 3;
pub const EM_AARCH64: u16 = 183;
pub const PT_LOAD: u32 = 1;
pub const PT_TLS: u32 = 7;

/// One thread-local storage template (`PT_TLS`).
///
/// `filesz` bytes at `offset` are the initialised image (`.tdata`); the rest
/// up to `memsz` is zero-filled per thread (`.tbss`).
#[derive(Debug, Clone, Copy, Default)]
pub struct TlsSegment {
    pub offset: u64,
    pub vaddr: u64,
    pub filesz: u64,
    pub memsz: u64,
    pub align: u64,
}
pub const PT_DYNAMIC: u32 = 2;
pub const DT_NULL: i64 = 0;
pub const DT_NEEDED: i64 = 1;
pub const DT_PLTRELSZ: i64 = 2;
pub const DT_STRTAB: i64 = 5;
pub const DT_SYMTAB: i64 = 6;
pub const DT_RELA: i64 = 7;
pub const DT_RELASZ: i64 = 8;
pub const DT_STRSZ: i64 = 10;
pub const DT_SYMENT: i64 = 11;
pub const DT_JMPREL: i64 = 23;
/// Plain REL table (16-byte entries, implicit addend in the slot).
pub const DT_REL: i64 = 17;
pub const DT_RELSZ: i64 = 18;
pub const DT_HASH: i64 = 4;
pub const DT_GNU_HASH: i64 = 0x6fff_fef5;

// AArch64 dynamic relocation types used by Android `arm64-v8a` libraries.
pub const R_AARCH64_NONE: u32 = 0;
pub const R_AARCH64_ABS64: u32 = 257;
pub const R_AARCH64_GLOB_DAT: u32 = 1025;
pub const R_AARCH64_JUMP_SLOT: u32 = 1026;
pub const R_AARCH64_RELATIVE: u32 = 1027;
pub const R_AARCH64_TLS_DTPMOD64: u32 = 1028;
pub const R_AARCH64_TLS_DTPREL64: u32 = 1029;
pub const R_AARCH64_TLS_TPREL64: u32 = 1030;
pub const R_AARCH64_TLSDESC: u32 = 1031;
/// IFUNC resolver: the loader calls `base+addend` and stores the result.
pub const R_AARCH64_IRELATIVE: u32 = 1032;

/// Parsed ELF header (the 64-byte e_ident + fields we care about).
#[derive(Debug, Clone, Copy, Default)]
pub struct ElfHeader {
    pub etype: u16,
    pub machine: u16,
    pub entry: u64,
    pub phoff: u64,
    pub phentsize: u16,
    pub phnum: u16,
    pub shoff: u64,
    pub shentsize: u16,
    pub shnum: u16,
}

/// One `PT_LOAD` segment to map into the guest address space.
#[derive(Debug, Clone, Copy)]
pub struct LoadSegment {
    pub offset: u64,
    pub vaddr: u64,
    pub filesz: u64,
    pub memsz: u64,
    pub flags: u32, // PF_X=1, PF_W=2, PF_R=4
}

/// Map a virtual address to a file offset using the PT_LOAD file extents.
fn segment_offset(loads: &[LoadSegment], vaddr: u64) -> Option<usize> {
    loads.iter().find_map(|s| {
        if vaddr >= s.vaddr && vaddr < s.vaddr.checked_add(s.filesz)? {
            let delta = vaddr - s.vaddr;
            let off = s.offset.checked_add(delta)?;
            usize::try_from(off).ok()
        } else {
            None
        }
    })
}

/// Errors from ELF parsing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ElfError {
    TooShort,
    BadMagic,
    NotElf64,
    NotAarch64,
    BadProgramHeader,
    /// A dynamic symbol entry or its name is malformed/out of bounds.
    BadSymbol,
    /// A necessary dynamic symbol could not be resolved.
    UnresolvedSymbol(String),
    /// The relocation type is not implemented; fail closed instead of writing
    /// a guessed value into guest memory.
    UnsupportedRelocation(u32),
}

/// A parsed ELF image, ready for mapping.
#[derive(Debug, Default)]
pub struct ElfImage {
    pub header: ElfHeader,
    pub loads: Vec<LoadSegment>,
    /// Sonames referenced via DT_NEEDED, decoded from .dynstr.
    pub needed: Vec<String>,
    /// Virtual address of the dynamic string table (DT_STRTAB).
    pub strtab_vaddr: Option<u64>,
    /// Size of the dynamic string table (DT_STRSZ).
    pub strtab_size: Option<u64>,
    /// Virtual address of the dynamic symbol table (DT_SYMTAB).
    pub symtab_vaddr: Option<u64>,
    /// Size of one dynamic symbol entry (DT_SYMENT, normally 24).
    pub syment: Option<u64>,
    /// Virtual address of the RELA relocation table (DT_RELA).
    pub tls: Option<TlsSegment>,
    pub rela_vaddr: Option<u64>,
    /// Byte size of the RELA table (DT_RELASZ).
    pub rela_size: Option<u64>,
    /// Virtual address of the PLT RELA table (DT_JMPREL).
    pub jmprel_vaddr: Option<u64>,
    /// Byte size of the PLT RELA table (DT_PLTRELSZ).
    pub jmprel_size: Option<u64>,
    /// Virtual address of the SysV hash table (DT_HASH); its `nchain` field is
    /// the exact dynamic-symbol count.
    pub hash_vaddr: Option<u64>,
    /// Virtual address of the GNU hash table (DT_GNU_HASH), used when no SysV
    /// hash is present (modern Android libraries).
    pub gnu_hash_vaddr: Option<u64>,
    /// DT_REL / DT_RELSZ: plain REL entries (addend lives in the slot).
    pub rel_vaddr: Option<u64>,
    pub rel_size: Option<u64>,
    /// DT_ANDROID_REL / DT_ANDROID_RELSZ: APS2-packed REL entries.
    pub android_rel_vaddr: Option<u64>,
    pub android_rel_size: Option<u64>,
    /// DT_ANDROID_RELR / DT_ANDROID_RELRSZ: packed relative relocations.
    pub relr_vaddr: Option<u64>,
    pub relr_size: Option<u64>,
}

/// One entry from the dynamic symbol table (`.dynsym`).
///
/// `st_value` is the symbol's virtual address; for an ET_DYN image it is
/// relative to the image's load base, which is zero in the current loader
/// (segments are mapped at `p_vaddr`). Undefined symbols (`shndx == 0`) carry
/// a name for the resolver.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DynSymbol {
    pub name: String,
    pub value: u64,
    pub size: u64,
    pub shndx: u16,
    pub bind: u8,
    pub typ: u8,
}

impl DynSymbol {
    pub fn is_defined(&self) -> bool {
        self.shndx != 0
    }

    /// `STB_WEAK`: the reference may resolve to null without error.
    pub fn is_weak(&self) -> bool {
        self.bind == 2
    }
}

/// One EL64 RELA relocation (24 bytes: r_offset, r_info, r_addend).
#[derive(Debug, Clone, Copy)]
pub struct Rela {
    pub offset: u64,
    pub info: u64,
    pub addend: i64,
}

impl Rela {
    pub fn sym(&self) -> u32 {
        (self.info >> 32) as u32
    }
    pub fn reloc_type(&self) -> u32 {
        self.info as u32 & 0xffff_ffff
    }
}

impl ElfImage {
    /// Parse an in-memory ELF64 image.
    pub fn parse(bytes: &[u8]) -> Result<Self, ElfError> {
        if bytes.len() < 64 {
            return Err(ElfError::TooShort);
        }
        // e_ident magic + class(64=2) + little endian(1)
        if &bytes[0..4] != b"\x7fELF" {
            return Err(ElfError::BadMagic);
        }
        if bytes[4] != 2 || bytes[5] != 1 {
            return Err(ElfError::NotElf64);
        }
        let rd16 = |off: usize| u16::from_le_bytes([bytes[off], bytes[off + 1]]);
        let rd32 = |off: usize| {
            u32::from_le_bytes([bytes[off], bytes[off + 1], bytes[off + 2], bytes[off + 3]])
        };
        let rd64 = |off: usize| {
            let mut b = [0u8; 8];
            b.copy_from_slice(&bytes[off..off + 8]);
            u64::from_le_bytes(b)
        };

        let header = ElfHeader {
            etype: rd16(16),
            machine: rd16(18),
            entry: rd64(24),
            phoff: rd64(32),
            phentsize: rd16(54),
            phnum: rd16(56),
            shoff: rd64(40),
            shentsize: rd16(58),
            shnum: rd16(60),
        };
        if header.machine != EM_AARCH64 {
            return Err(ElfError::NotAarch64);
        }
        if header.phentsize != 0 && header.phentsize < 56 {
            return Err(ElfError::BadProgramHeader);
        }

        let mut loads = Vec::new();
        let mut tls: Option<TlsSegment> = None;
        // Raw (tag, value) pairs harvested from PT_DYNAMIC.
        let mut dynamic: Vec<(i64, u64)> = Vec::new();
        for i in 0..header.phnum as usize {
            let off = header.phoff as usize + i * header.phentsize as usize;
            if off + 56 > bytes.len() {
                return Err(ElfError::BadProgramHeader);
            }
            let p_type = rd32(off);
            if p_type == PT_LOAD {
                loads.push(LoadSegment {
                    offset: rd64(off + 8),
                    vaddr: rd64(off + 16),
                    filesz: rd64(off + 32),
                    memsz: rd64(off + 40),
                    flags: rd32(off + 4),
                });
            } else if p_type == PT_TLS {
                tls = Some(TlsSegment {
                    offset: rd64(off + 8),
                    vaddr: rd64(off + 16),
                    filesz: rd64(off + 32),
                    memsz: rd64(off + 40),
                    align: rd64(off + 48).max(1),
                });
            } else if p_type == PT_DYNAMIC {
                let d_off = rd64(off + 8) as usize;
                let d_size = rd64(off + 32) as usize;
                if d_off + d_size > bytes.len() {
                    return Err(ElfError::BadProgramHeader);
                }
                let mut j = d_off;
                while j + 16 <= d_off + d_size {
                    let tag = rd64(j) as i64;
                    let val = rd64(j + 8);
                    if tag == DT_NULL {
                        break;
                    }
                    dynamic.push((tag, val));
                    j += 16;
                }
            }
        }

        // Resolve DT_* virtual addresses to file offsets via the load segments.
        let vaddr_to_offset = |vaddr: u64| -> Option<usize> { segment_offset(&loads, vaddr) };

        let mut needed = Vec::new();
        let mut strtab_vaddr = None;
        let mut strtab_size = None;
        let mut symtab_vaddr = None;
        let mut syment = None;
        let mut rela_vaddr = None;
        let mut rela_size = None;
        let mut rel_vaddr = None;
        let mut rel_size = None;
        let mut android_rel_vaddr = None;
        let mut android_rel_size = None;
        let mut relr_vaddr = None;
        let mut relr_size = None;
        let mut jmprel_vaddr = None;
        let mut jmprel_size = None;
        let mut hash_vaddr = None;
        let mut gnu_hash_vaddr = None;
        let mut needed_offsets = Vec::new();

        for (tag, val) in &dynamic {
            match *tag {
                DT_NEEDED => needed_offsets.push(*val as usize),
                DT_STRTAB => strtab_vaddr = Some(*val),
                DT_STRSZ => strtab_size = Some(*val),
                DT_SYMTAB => symtab_vaddr = Some(*val),
                DT_SYMENT => syment = Some(*val),
                DT_RELA => rela_vaddr = Some(*val),
                DT_RELASZ => rela_size = Some(*val),
                DT_REL => rel_vaddr = Some(*val),
                DT_RELSZ => rel_size = Some(*val),
                // Android's APS2 packed relocation stream and RELR table. These
                // carry every non-PLT relocation in modern bionic libraries, so
                // skipping them leaves .data.rel.ro full of null pointers.
                0x6000_0011 => android_rel_vaddr = Some(*val),
                0x6000_0012 => android_rel_size = Some(*val),
                0x6fff_e000 => relr_vaddr = Some(*val),
                0x6fff_e001 => relr_size = Some(*val),
                DT_JMPREL => jmprel_vaddr = Some(*val),
                DT_PLTRELSZ => jmprel_size = Some(*val),
                DT_HASH => hash_vaddr = Some(*val),
                DT_GNU_HASH => gnu_hash_vaddr = Some(*val),
                _ => {}
            }
        }

        // Decode DT_NEEDED strings from .dynstr.
        if let Some(sv) = strtab_vaddr {
            if let Some(str_off) = vaddr_to_offset(sv) {
                for name_off in needed_offsets {
                    let Some(start) = str_off.checked_add(name_off) else {
                        continue;
                    };
                    if start >= bytes.len() {
                        continue;
                    }
                    let end = (start..bytes.len())
                        .find(|&k| bytes[k] == 0)
                        .unwrap_or(bytes.len());
                    if let Ok(s) = std::str::from_utf8(&bytes[start..end]) {
                        needed.push(s.to_string());
                    }
                }
            }
        }

        let _ = (&header.shoff, header.shentsize, header.shnum);
        if std::env::var_os("GRAFT_TRACE_RELOC").is_some() {
            eprintln!(
                "elfparse: dyn_tags={} rela={:?}/{:?} arel={:?}/{:?} relr={:?}/{:?} jmprel={:?}/{:?}",
                dynamic.len(), rela_vaddr, rela_size, android_rel_vaddr, android_rel_size,
                relr_vaddr, relr_size, jmprel_vaddr, jmprel_size
            );
        }
        Ok(ElfImage {
            header,
            loads,
            needed,
            strtab_vaddr,
            strtab_size,
            symtab_vaddr,
            syment,
            tls,
            rela_vaddr,
            rela_size,
            jmprel_vaddr,
            jmprel_size,
            hash_vaddr,
            gnu_hash_vaddr,
            rel_vaddr,
            rel_size,
            android_rel_vaddr,
            android_rel_size,
            relr_vaddr,
            relr_size,
        })
    }

    /// Resolve a virtual address to its file offset via the PT_LOAD segments.
    pub fn vaddr_to_offset(&self, vaddr: u64) -> Option<usize> {
        segment_offset(&self.loads, vaddr)
    }

    /// Read one dynamic symbol by index.
    ///
    /// Bounds are checked against both the symbol table's PT_LOAD segment and
    /// the underlying file; malformed input returns `BadSymbol` / `BadProgramHeader`
    /// instead of indexing out of bounds.
    pub fn symbol_at(&self, bytes: &[u8], index: u32) -> Result<DynSymbol, ElfError> {
        let symtab = self.symtab_vaddr.ok_or(ElfError::BadProgramHeader)?;
        let syment = self.syment.unwrap_or(24);
        if syment < 24 {
            return Err(ElfError::BadProgramHeader);
        }
        let entry_vaddr = (index as u64)
            .checked_mul(syment)
            .and_then(|off| symtab.checked_add(off))
            .ok_or(ElfError::BadProgramHeader)?;
        let file_off = self
            .vaddr_to_offset(entry_vaddr)
            .ok_or(ElfError::BadProgramHeader)?;
        let entry_end = file_off.checked_add(24).ok_or(ElfError::BadSymbol)?;
        let entry = bytes.get(file_off..entry_end).ok_or(ElfError::BadSymbol)?;

        let st_name = u32::from_le_bytes([entry[0], entry[1], entry[2], entry[3]]);
        let st_info = entry[4];
        let st_shndx = u16::from_le_bytes([entry[6], entry[7]]);
        let mut value = [0u8; 8];
        value.copy_from_slice(&entry[8..16]);
        let mut size = [0u8; 8];
        size.copy_from_slice(&entry[16..24]);

        let name = if st_name == 0 {
            String::new()
        } else {
            let raw = self.symbol_name(bytes, st_name)?;
            // Android exports versioned symbols (`memcpy@LIBC`,
            // `...AndroidUnwinder@@LIBUNWINDSTACK`). The version is an
            // annotation, not part of the link name: both the definition and
            // the reference must collapse to the bare symbol, or every
            // versioned import looks unresolved.
            match raw.split_once('@') {
                Some((base, _)) => base.to_string(),
                None => raw,
            }
        };

        Ok(DynSymbol {
            name,
            value: u64::from_le_bytes(value),
            size: u64::from_le_bytes(size),
            shndx: st_shndx,
            bind: st_info >> 4,
            typ: st_info & 0x0f,
        })
    }

    fn symbol_name(&self, bytes: &[u8], name_off: u32) -> Result<String, ElfError> {
        let strtab = self.strtab_vaddr.ok_or(ElfError::BadProgramHeader)?;
        let strsz = self.strtab_size.ok_or(ElfError::BadProgramHeader)?;
        if name_off as u64 >= strsz {
            return Err(ElfError::BadSymbol);
        }
        let str_off = self
            .vaddr_to_offset(strtab)
            .ok_or(ElfError::BadProgramHeader)?;
        let start = str_off
            .checked_add(name_off as usize)
            .ok_or(ElfError::BadSymbol)?;
        let limit = str_off
            .checked_add(usize::try_from(strsz).map_err(|_| ElfError::BadSymbol)?)
            .ok_or(ElfError::BadSymbol)?;
        if limit > bytes.len() {
            return Err(ElfError::BadSymbol);
        }
        let end = bytes[start..limit]
            .iter()
            .position(|&b| b == 0)
            .map(|p| start + p)
            .ok_or(ElfError::BadSymbol)?;
        std::str::from_utf8(&bytes[start..end])
            .map(|s| s.to_string())
            .map_err(|_| ElfError::BadSymbol)
    }

    /// Number of dynamic symbols, from DT_HASH (`nchain`) or DT_GNU_HASH.
    pub fn symbol_count(&self, bytes: &[u8]) -> Result<usize, ElfError> {
        if let Some(v) = self.hash_vaddr {
            let off = self.vaddr_to_offset(v).ok_or(ElfError::BadProgramHeader)?;
            return sysv_hash_count(bytes, off);
        }
        if let Some(v) = self.gnu_hash_vaddr {
            let off = self.vaddr_to_offset(v).ok_or(ElfError::BadProgramHeader)?;
            return gnu_hash_count(bytes, off);
        }
        Ok(0)
    }

    /// Decode every dynamic symbol. Needed to build the global symbol table
    /// when linking a dependency graph.
    pub fn symbols(&self, bytes: &[u8]) -> Result<Vec<DynSymbol>, ElfError> {
        let count = self.symbol_count(bytes)?;
        let mut out = Vec::with_capacity(count);
        for i in 0..count {
            out.push(self.symbol_at(bytes, i as u32)?);
        }
        Ok(out)
    }

    /// Parse the `.rela.dyn` relocation table (DT_RELA / DT_RELASZ).
    pub fn relocations(&self, bytes: &[u8]) -> Result<Vec<Rela>, ElfError> {
        let mut out = Vec::new();
        if let (Some(vaddr), Some(size)) = (self.rela_vaddr, self.rela_size) {
            out.extend(self.parse_rela(bytes, vaddr, size)?);
        }
        if let (Some(vaddr), Some(size)) = (self.rel_vaddr, self.rel_size) {
            out.extend(self.parse_rel(bytes, vaddr, size)?);
        }
        if let (Some(vaddr), Some(size)) = (self.android_rel_vaddr, self.android_rel_size) {
            out.extend(self.parse_android_rel(bytes, vaddr, size)?);
        }
        if let (Some(vaddr), Some(size)) = (self.relr_vaddr, self.relr_size) {
            out.extend(self.parse_relr(bytes, vaddr, size)?);
        }
        Ok(out)
    }

    /// Parse the `.rela.plt` relocation table (DT_JMPREL / DT_PLTRELSZ).
    pub fn jmprel_relocations(&self, bytes: &[u8]) -> Result<Vec<Rela>, ElfError> {
        match (self.jmprel_vaddr, self.jmprel_size) {
            (Some(vaddr), Some(size)) => self.parse_rela(bytes, vaddr, size),
            _ => Ok(Vec::new()),
        }
    }

    fn parse_rela(&self, bytes: &[u8], vaddr: u64, size: u64) -> Result<Vec<Rela>, ElfError> {
        if size == 0 {
            return Ok(Vec::new());
        }
        let offset = self
            .vaddr_to_offset(vaddr)
            .ok_or(ElfError::BadProgramHeader)?;
        let size = usize::try_from(size).map_err(|_| ElfError::BadProgramHeader)?;
        let end = offset
            .checked_add(size)
            .ok_or(ElfError::BadProgramHeader)?;
        if end > bytes.len() {
            return Err(ElfError::BadProgramHeader);
        }
        let rd64 = |off: usize| {
            let mut b = [0u8; 8];
            b.copy_from_slice(&bytes[off..off + 8]);
            u64::from_le_bytes(b)
        };
        let mut out = Vec::with_capacity(size / 24);
        let mut j = offset;
        while j + 24 <= end {
            out.push(Rela {
                offset: rd64(j),
                info: rd64(j + 8),
                addend: rd64(j + 16) as i64,
            });
            j += 24;
        }
        Ok(out)
    }

    /// Read the implicit addend of a REL relocation out of the file image.
    fn slot_addend(&self, bytes: &[u8], vaddr: u64) -> i64 {
        match self.vaddr_to_offset(vaddr) {
            Some(off) if off + 8 <= bytes.len() => {
                let mut b = [0u8; 8];
                b.copy_from_slice(&bytes[off..off + 8]);
                u64::from_le_bytes(b) as i64
            }
            _ => 0,
        }
    }

    /// Plain REL entries: 16 bytes each, addend taken from the target slot.
    fn parse_rel(&self, bytes: &[u8], vaddr: u64, size: u64) -> Result<Vec<Rela>, ElfError> {
        if size == 0 {
            return Ok(Vec::new());
        }
        let offset = self
            .vaddr_to_offset(vaddr)
            .ok_or(ElfError::BadProgramHeader)?;
        let size = usize::try_from(size).map_err(|_| ElfError::BadProgramHeader)?;
        let end = offset.checked_add(size).ok_or(ElfError::BadProgramHeader)?;
        if end > bytes.len() {
            return Err(ElfError::BadProgramHeader);
        }
        let rd64 = |off: usize| {
            let mut b = [0u8; 8];
            b.copy_from_slice(&bytes[off..off + 8]);
            u64::from_le_bytes(b)
        };
        let mut out = Vec::with_capacity(size / 16);
        let mut j = offset;
        while j + 16 <= end {
            let at = rd64(j);
            let info = rd64(j + 8);
            out.push(Rela {
                offset: at,
                info,
                addend: self.slot_addend(bytes, at),
            });
            j += 16;
        }
        Ok(out)
    }

    /// Decode Android's APS2 packed relocation stream (DT_ANDROID_REL).
    ///
    /// The stream is "APS2" followed by a run of SLEB128 values grouped so that
    /// a batch of relocations can share an offset delta, an `r_info` and an
    /// addend. Android's own linker emits this for every non-PLT relocation in
    /// prebuilt system libraries, which is why a plain `.rela.dyn` reader sees
    /// nothing at all for them.
    fn parse_android_rel(
        &self,
        bytes: &[u8],
        vaddr: u64,
        size: u64,
    ) -> Result<Vec<Rela>, ElfError> {
        if size == 0 {
            return Ok(Vec::new());
        }
        let offset = self
            .vaddr_to_offset(vaddr)
            .ok_or(ElfError::BadProgramHeader)?;
        let size = usize::try_from(size).map_err(|_| ElfError::BadProgramHeader)?;
        let end = offset.checked_add(size).ok_or(ElfError::BadProgramHeader)?;
        if end > bytes.len() || size < 4 {
            return Err(ElfError::BadProgramHeader);
        }
        if &bytes[offset..offset + 4] != b"APS2" {
            return Err(ElfError::BadProgramHeader);
        }
        let mut cur = offset + 4;
        let mut sleb = |cur: &mut usize| -> Result<i64, ElfError> {
            let mut result: i64 = 0;
            let mut shift = 0u32;
            loop {
                if *cur >= end {
                    return Err(ElfError::BadProgramHeader);
                }
                let byte = bytes[*cur];
                *cur += 1;
                result |= ((byte & 0x7f) as i64) << shift;
                shift += 7;
                if byte & 0x80 == 0 {
                    if shift < 64 && byte & 0x40 != 0 {
                        result |= -1i64 << shift;
                    }
                    return Ok(result);
                }
            }
        };

        let reloc_count = sleb(&mut cur)?;
        let mut reloc_offset = sleb(&mut cur)?;
        let mut out = Vec::new();
        let mut remaining = reloc_count;
        let mut info: i64 = 0;
        let mut addend: i64 = 0;
        while remaining > 0 {
            let group_size = sleb(&mut cur)?;
            let flags = sleb(&mut cur)?;
            const GROUPED_BY_INFO: i64 = 1;
            const GROUPED_BY_OFFSET_DELTA: i64 = 2;
            const GROUPED_BY_ADDEND: i64 = 4;
            const HAS_ADDEND: i64 = 8;

            let grouped_offset = flags & GROUPED_BY_OFFSET_DELTA != 0;
            let grouped_info = flags & GROUPED_BY_INFO != 0;
            let grouped_addend = flags & GROUPED_BY_ADDEND != 0;
            let has_addend = flags & HAS_ADDEND != 0;

            let offset_delta = if grouped_offset { sleb(&mut cur)? } else { 0 };
            if grouped_info {
                info = sleb(&mut cur)?;
            }
            if grouped_addend && has_addend {
                addend = sleb(&mut cur)?;
            }

            for _ in 0..group_size {
                if grouped_offset {
                    reloc_offset = reloc_offset.wrapping_add(offset_delta);
                } else {
                    reloc_offset = reloc_offset.wrapping_add(sleb(&mut cur)?);
                }
                // r_info is *not* a running delta: every non-grouped entry
                // stores it in full. Accumulating here multiplies symbol
                // indices and turns relocations into garbage.
                if !grouped_info {
                    info = sleb(&mut cur)?;
                }
                if has_addend && !grouped_addend {
                    addend = addend.wrapping_add(sleb(&mut cur)?);
                }
                let at = reloc_offset as u64;
                out.push(Rela {
                    offset: at,
                    info: info as u64,
                    // DT_ANDROID_RELA always carries explicit addends; a group
                    // without HAS_ADDEND means "addend is zero", not "read the
                    // slot" (that rule only applies to plain REL tables).
                    addend: if has_addend { addend } else { 0 },
                });
                remaining -= 1;
                if remaining == 0 {
                    break;
                }
            }
        }
        Ok(out)
    }

    /// Decode DT_ANDROID_RELR: alternating addresses and 63-bit bitmaps.
    fn parse_relr(&self, bytes: &[u8], vaddr: u64, size: u64) -> Result<Vec<Rela>, ElfError> {
        if size == 0 {
            return Ok(Vec::new());
        }
        let offset = self
            .vaddr_to_offset(vaddr)
            .ok_or(ElfError::BadProgramHeader)?;
        let size = usize::try_from(size).map_err(|_| ElfError::BadProgramHeader)?;
        let end = offset.checked_add(size).ok_or(ElfError::BadProgramHeader)?;
        if end > bytes.len() {
            return Err(ElfError::BadProgramHeader);
        }
        let rd64 = |off: usize| {
            let mut b = [0u8; 8];
            b.copy_from_slice(&bytes[off..off + 8]);
            u64::from_le_bytes(b)
        };
        let mut out = Vec::new();
        let mut base: u64 = 0;
        let mut j = offset;
        while j + 8 <= end {
            let entry = rd64(j);
            j += 8;
            if entry & 1 == 0 {
                base = entry;
                out.push(Rela {
                    offset: base,
                    info: R_AARCH64_RELATIVE as u64,
                    addend: self.slot_addend(bytes, base),
                });
                base = base.wrapping_add(8);
            } else {
                let mut bits = entry >> 1;
                let mut k = 0u64;
                while bits != 0 {
                    if bits & 1 != 0 {
                        let at = base.wrapping_add(k * 8);
                        out.push(Rela {
                            offset: at,
                            info: R_AARCH64_RELATIVE as u64,
                            addend: self.slot_addend(bytes, at),
                        });
                    }
                    bits >>= 1;
                    k += 1;
                }
                base = base.wrapping_add(63 * 8);
            }
        }
        Ok(out)
    }

    /// A bionic-style soname → resolved path map used during relocation.
    pub fn plan_relocations(&self, provided: &HashMap<String, u64>) -> Result<Vec<(String, u64)>, ElfError> {
        let mut out = Vec::new();
        for name in &self.needed {
            let addr = provided
                .get(name)
                .copied()
                .ok_or_else(|| ElfError::UnresolvedSymbol(name.clone()))?;
            out.push((name.clone(), addr));
        }
        Ok(out)
    }
}

fn rd_u32_at(bytes: &[u8], off: usize) -> Result<u32, ElfError> {
    bytes
        .get(off..off + 4)
        .map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
        .ok_or(ElfError::BadProgramHeader)
}

/// `nchain` from a SysV hash table is the exact dynamic-symbol count.
fn sysv_hash_count(bytes: &[u8], off: usize) -> Result<usize, ElfError> {
    let _nbucket = rd_u32_at(bytes, off)?;
    Ok(rd_u32_at(bytes, off + 4)? as usize)
}

/// Walk a GNU hash table to find the highest symbol index. `symoffset` is the
/// first symbol covered by the buckets; every bucket chain ends with a word
/// whose low bit is set.
fn gnu_hash_count(bytes: &[u8], off: usize) -> Result<usize, ElfError> {
    let nbuckets = rd_u32_at(bytes, off)? as usize;
    let symoffset = rd_u32_at(bytes, off + 4)? as usize;
    let bloom_size = rd_u32_at(bytes, off + 8)? as usize;
    let buckets_off = off
        .checked_add(16)
        .and_then(|x| x.checked_add(bloom_size.checked_mul(8)?))
        .ok_or(ElfError::BadProgramHeader)?;
    let chain_off = buckets_off
        .checked_add(nbuckets.checked_mul(4).ok_or(ElfError::BadProgramHeader)?)
        .ok_or(ElfError::BadProgramHeader)?;
    // No bucket can reference more than one symbol per 4-byte chain word.
    let cap = bytes.len() / 4 + 1;
    let mut count = symoffset;
    for i in 0..nbuckets {
        let mut idx = rd_u32_at(bytes, buckets_off + i * 4)? as usize;
        if idx == 0 || idx < symoffset {
            continue;
        }
        loop {
            if idx >= cap || idx < symoffset {
                return Err(ElfError::BadSymbol);
            }
            let chain = rd_u32_at(bytes, chain_off + (idx - symoffset) * 4)?;
            if idx + 1 > count {
                count = idx + 1;
            }
            if chain & 1 == 1 {
                break;
            }
            idx += 1;
        }
    }
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn minimal_elf() -> Vec<u8> {
        let mut b = vec![0u8; 128];
        b[0..4].copy_from_slice(b"\x7fELF");
        b[4] = 2; // ELF64
        b[5] = 1; // little endian
        b[16..18].copy_from_slice(&ET_DYN.to_le_bytes());
        b[18..20].copy_from_slice(&EM_AARCH64.to_le_bytes());
        b[54..56].copy_from_slice(&56u16.to_le_bytes()); // phentsize
        b[56..58].copy_from_slice(&1u16.to_le_bytes());  // phnum
        b[32..40].copy_from_slice(&64u64.to_le_bytes()); // phoff
        // one PT_LOAD at offset 64
        b[64..68].copy_from_slice(&PT_LOAD.to_le_bytes());
        b[72..80].copy_from_slice(&0u64.to_le_bytes());   // offset
        b[80..88].copy_from_slice(&0x1000u64.to_le_bytes()); // vaddr
        b[96..104].copy_from_slice(&16u64.to_le_bytes()); // filesz
        b[104..112].copy_from_slice(&32u64.to_le_bytes()); // memsz
        b
    }

    #[test]
    fn parses_minimal_elf() {
        let img = ElfImage::parse(&minimal_elf()).unwrap();
        assert_eq!(img.loads.len(), 1);
        assert_eq!(img.loads[0].vaddr, 0x1000);
        assert_eq!(img.loads[0].memsz, 32);
    }

    #[test]
    fn rejects_bad_magic() {
        let mut b = minimal_elf();
        b[0] = 0;
        assert!(matches!(ElfImage::parse(&b), Err(ElfError::BadMagic)));
    }

    #[test]
    fn parses_dynamic_needed() {
        let bytes = std::fs::read("tests/fixtures/dyn.so").unwrap();
        let img = ElfImage::parse(&bytes).unwrap();
        assert_eq!(img.needed, vec!["libc.so"]);
        assert_eq!(img.strtab_size, Some(9)); // "\0libc.so\0"
    }

    #[test]
    fn minimal_elf_has_no_dynamic() {
        let img = ElfImage::parse(&minimal_elf()).unwrap();
        assert!(img.needed.is_empty());
        assert!(img.strtab_vaddr.is_none());
        assert!(img.relocations(&minimal_elf()).unwrap().is_empty());
    }

    #[test]
    fn sysv_hash_count_is_nchain() {
        let mut b = vec![0u8; 16];
        b[4..8].copy_from_slice(&7u32.to_le_bytes());
        assert_eq!(sysv_hash_count(&b, 0).unwrap(), 7);
    }

    #[test]
    fn gnu_hash_count_walks_chains() {
        // nbuckets=2, symoffset=3, bloom_size=0 → buckets at 16, chains at 24.
        // bucket0 → 3 (terminates), bucket1 → 5→6→7 (terminates at 7).
        let mut b = vec![0u8; 64];
        b[0..4].copy_from_slice(&2u32.to_le_bytes());
        b[4..8].copy_from_slice(&3u32.to_le_bytes());
        b[16..20].copy_from_slice(&3u32.to_le_bytes());
        b[20..24].copy_from_slice(&5u32.to_le_bytes());
        b[24..28].copy_from_slice(&1u32.to_le_bytes()); // idx 3 end
        b[32..36].copy_from_slice(&0u32.to_le_bytes()); // idx 5 continue
        b[36..40].copy_from_slice(&0u32.to_le_bytes()); // idx 6 continue
        b[40..44].copy_from_slice(&1u32.to_le_bytes()); // idx 7 end
        assert_eq!(gnu_hash_count(&b, 0).unwrap(), 8);
    }
}
