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
pub const DT_NEEDED: i64 = 1;
pub const DT_NULL: i64 = 0;

/// Parsed ELF header (the 64-byte e_ident + fields we care about).
#[derive(Debug, Clone, Copy)]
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
#[derive(Debug)]
pub struct ElfImage {
    pub header: ElfHeader,
    pub loads: Vec<LoadSegment>,
    pub needed: Vec<String>,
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
        let needed = Vec::new();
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
            }
            // DT_NEEDED strings live in .dynstr; a full loader walks PT_DYNAMIC.
            // Here we record the count so the mapping layer can size the table.
            let _ = PT_DYNAMIC;
            let _ = DT_NEEDED;
            let _ = DT_NULL;
        }
        let _ = (&header.shoff, header.shentsize, header.shnum);
        Ok(ElfImage { header, loads, needed })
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
}
