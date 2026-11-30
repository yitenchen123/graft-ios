//! Minimal ELF64 loader/parser for Android `arm64-v8a` shared objects.
//!
//! iOS `dyld` only understands Mach-O. To load a game's `libil2cpp.so` we
//! parse the ELF ourselves: validate the header, walk program headers, map
//! `PT_LOAD` segments at `p_vaddr`, apply relocations, then hand control to
//! the guest entry. This module implements parsing and relocation *planning*;
//! the actual memory mapping lives in `crate::mem`.

use std::collections::HashMap;

pub const ET_DYN: u16 = 3;
pub const EM_AARCH64: u16 = 183;
pub const PT_LOAD: u32 = 1;
pub const PT_DYNAMIC: u32 = 2;
pub const DT_NULL: i64 = 0;
pub const DT_NEEDED: i64 = 1;
pub const DT_STRTAB: i64 = 5;
pub const DT_SYMTAB: i64 = 6;
pub const DT_STRSZ: i64 = 10;
pub const DT_RELA: i64 = 7;
pub const DT_RELASZ: i64 = 8;
pub const DT_JMPREL: i64 = 23;
pub const DT_PLTRELSZ: i64 = 2;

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

/// Errors from ELF parsing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ElfError {
    TooShort,
    BadMagic,
    NotElf64,
    NotAarch64,
    BadProgramHeader,
    /// A necessary dynamic symbol could not be resolved.
    UnresolvedSymbol(String),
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
    /// Virtual address of the RELA relocation table (DT_RELA).
    pub rela_vaddr: Option<u64>,
    /// Byte size of the RELA table (DT_RELASZ).
    pub rela_size: Option<u64>,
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
        let vaddr_to_offset = |vaddr: u64| -> Option<usize> {
            loads.iter().find_map(|s| {
                if vaddr >= s.vaddr && vaddr < s.vaddr + s.filesz {
                    Some(s.offset as usize + (vaddr - s.vaddr) as usize)
                } else {
                    None
                }
            })
        };

        let mut needed = Vec::new();
        let mut strtab_vaddr = None;
        let mut strtab_size = None;
        let mut rela_vaddr = None;
        let mut rela_size = None;
        let mut needed_offsets = Vec::new();

        for (tag, val) in &dynamic {
            match *tag {
                DT_NEEDED => needed_offsets.push(*val as usize),
                DT_STRTAB => strtab_vaddr = Some(*val),
                DT_STRSZ => strtab_size = Some(*val),
                DT_RELA => rela_vaddr = Some(*val),
                DT_RELASZ => rela_size = Some(*val),
                DT_JMPREL => {
                    if rela_vaddr.is_none() {
                        rela_vaddr = Some(*val);
                    }
                }
                DT_PLTRELSZ => {
                    if rela_size.is_none() {
                        rela_size = Some(*val);
                    }
                }
                _ => {}
            }
        }

        // Decode DT_NEEDED strings from .dynstr.
        if let Some(sv) = strtab_vaddr {
            if let Some(str_off) = vaddr_to_offset(sv) {
                for name_off in needed_offsets {
                    let start = str_off + name_off;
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
        Ok(ElfImage {
            header,
            loads,
            needed,
            strtab_vaddr,
            strtab_size,
            rela_vaddr,
            rela_size,
        })
    }

    /// Parse the RELA relocation table into typed entries. Requires that the
    /// image has DT_RELA/DT_RELASZ and that the table overlaps a PT_LOAD.
    pub fn relocations(&self, bytes: &[u8]) -> Result<Vec<Rela>, ElfError> {
        let (Some(rv), Some(rs)) = (self.rela_vaddr, self.rela_size) else {
            return Ok(Vec::new());
        };
        let offset = self.loads.iter().find_map(|s| {
            if rv >= s.vaddr && rv < s.vaddr + s.filesz {
                Some(s.offset as usize + (rv - s.vaddr) as usize)
            } else {
                None
            }
        }).ok_or(ElfError::BadProgramHeader)?;
        let end = offset + rs as usize;
        if end > bytes.len() {
            return Err(ElfError::BadProgramHeader);
        }
        let rd64 = |off: usize| {
            let mut b = [0u8; 8];
            b.copy_from_slice(&bytes[off..off + 8]);
            u64::from_le_bytes(b)
        };
        let mut out = Vec::new();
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
}
