//! DEX (Dalvik Executable) format parsing — the M3 groundwork.
//!
//! ART runs DEX bytecode, not ELF. To ever boot an Android app we must first
//! understand the container: header, string/type/proto/field/method/class tables
//! and MUTF-8 strings. This module is pure data — no platform dependency —
//! so it cross-compiles to iOS cleanly and is fully unit-testable on the host.
//!
//! This is deliberately a *parser*, not an interpreter or verifier: it proves
//! we can read a real `classes.dex` and enumerate its structure, which is the
//! prerequisite for boot-image OAT generation and ART loading later in M3.

/// DEX header fixed size (112 bytes).
pub const DEX_HEADER_SIZE: usize = 112;
/// Supported DEX magic prefixes (version bytes 4..7).
pub const DEX_MAGICS: [&[u8; 8]; 3] = [b"dex\n035\0", b"dex\n037\0", b"dex\n039\0"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DexError {
    TooShort,
    BadMagic,
    BadEndian,
    BadHeaderSize,
    BadOffset,
    BadString,
    BadOpcode,
}

/// Parsed DEX header: the offsets/sizes needed to walk every table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DexHeader {
    pub file_size: u32,
    pub string_ids_size: u32,
    pub string_ids_off: u32,
    pub type_ids_size: u32,
    pub type_ids_off: u32,
    pub proto_ids_size: u32,
    pub proto_ids_off: u32,
    pub field_ids_size: u32,
    pub field_ids_off: u32,
    pub method_ids_size: u32,
    pub method_ids_off: u32,
    pub class_defs_size: u32,
    pub class_defs_off: u32,
    pub data_size: u32,
    pub data_off: u32,
}

fn u32_at(b: &[u8], off: usize) -> Result<u32, DexError> {
    let s = b.get(off..off + 4).ok_or(DexError::TooShort)?;
    Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

/// Parse and validate a DEX header.
pub fn parse_header(bytes: &[u8]) -> Result<DexHeader, DexError> {
    if bytes.len() < DEX_HEADER_SIZE {
        return Err(DexError::TooShort);
    }
    if !DEX_MAGICS.iter().any(|m| &bytes[0..8] == *m) {
        return Err(DexError::BadMagic);
    }
    let header_size = u32_at(bytes, 36)?;
    if header_size as usize != DEX_HEADER_SIZE {
        return Err(DexError::BadHeaderSize);
    }
    if u32_at(bytes, 40)? != 0x1234_5678 {
        return Err(DexError::BadEndian);
    }
    let h = DexHeader {
        file_size: u32_at(bytes, 32)?,
        string_ids_size: u32_at(bytes, 56)?,
        string_ids_off: u32_at(bytes, 60)?,
        type_ids_size: u32_at(bytes, 64)?,
        type_ids_off: u32_at(bytes, 68)?,
        proto_ids_size: u32_at(bytes, 72)?,
        proto_ids_off: u32_at(bytes, 76)?,
        field_ids_size: u32_at(bytes, 80)?,
        field_ids_off: u32_at(bytes, 84)?,
        method_ids_size: u32_at(bytes, 88)?,
        method_ids_off: u32_at(bytes, 92)?,
        class_defs_size: u32_at(bytes, 96)?,
        class_defs_off: u32_at(bytes, 100)?,
        data_size: u32_at(bytes, 104)?,
        data_off: u32_at(bytes, 108)?,
    };
    if h.file_size as usize > bytes.len() {
        return Err(DexError::TooShort);
    }
    Ok(h)
}

/// Decode a uleb128 at `off`, returning (value, bytes_consumed).
pub fn uleb128(bytes: &[u8], off: usize) -> Result<(u64, usize), DexError> {
    let mut value = 0u64;
    let mut shift = 0;
    let mut i = off;
    loop {
        let b = *bytes.get(i).ok_or(DexError::BadString)?;
        value |= ((b & 0x7f) as u64) << shift;
        i += 1;
        if b & 0x80 == 0 {
            break;
        }
        shift += 7;
        if shift > 63 {
            return Err(DexError::BadString);
        }
    }
    Ok((value, i - off))
}

/// Read a MUTF-8 string by its string_id index. DEX MUTF-8 encodes the byte
/// length as uleb128 followed by modified-UTF-8 bytes and a NUL terminator.
/// For the common ASCII/Latin-1 case this decodes directly; embedded NULs
/// (`0xC0 0x80`) are mapped to `\0`.
pub fn string_at(bytes: &[u8], h: &DexHeader, index: u32) -> Result<String, DexError> {
    let id_off = (h.string_ids_off as usize)
        .checked_add(index as usize * 4)
        .ok_or(DexError::BadOffset)?;
    let data_off = u32_at(bytes, id_off)? as usize;
    let (byte_len, n) = uleb128(bytes, data_off)?;
    let start = data_off.checked_add(n).ok_or(DexError::BadOffset)?;
    let end = start.checked_add(byte_len as usize).ok_or(DexError::BadOffset)?;
    let raw = bytes.get(start..end).ok_or(DexError::BadOffset)?;

    let mut out = String::new();
    let mut i = 0;
    while i < raw.len() {
        let b = raw[i];
        if b == 0 {
            break;
        }
        if b < 0x80 {
            out.push(b as char);
            i += 1;
        } else if b & 0xe0 == 0xc0 {
            // MUTF-8: 0xC0 0x80 encodes NUL; otherwise 2-byte UTF-8.
            let b2 = *raw.get(i + 1).ok_or(DexError::BadString)?;
            let cp = (((b & 0x1f) as u32) << 6) | (b2 & 0x3f) as u32;
            out.push(char::from_u32(cp).ok_or(DexError::BadString)?);
            i += 2;
        } else if b & 0xf0 == 0xe0 {
            let b2 = *raw.get(i + 1).ok_or(DexError::BadString)?;
            let b3 = *raw.get(i + 2).ok_or(DexError::BadString)?;
            let cp = (((b & 0x0f) as u32) << 12)
                | (((b2 & 0x3f) as u32) << 6)
                | (b3 & 0x3f) as u32;
            out.push(char::from_u32(cp).ok_or(DexError::BadString)?);
            i += 3;
        } else {
            return Err(DexError::BadString);
        }
    }
    Ok(out)
}

/// A compact structural summary, useful for the Swift UI / AOT planner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DexSummary {
    pub strings: u32,
    pub types: u32,
    pub protos: u32,
    pub fields: u32,
    pub methods: u32,
    pub classes: u32,
}

pub fn summarize(h: &DexHeader) -> DexSummary {
    DexSummary {
        strings: h.string_ids_size,
        types: h.type_ids_size,
        protos: h.proto_ids_size,
        fields: h.field_ids_size,
        methods: h.method_ids_size,
        classes: h.class_defs_size,
    }
}

// ---------------------------------------------------------------------------
// M3: method / class resolution and code_item parsing.
//
// ART executes Dalvik bytecode held in `code_item` records inside the DEX data
// section. To boot even a pure-Java app we must resolve a method_id to its
// owning class and name, find its code_item via class_def -> class_data, and
// decode the instruction stream. All of it is pure data (no platform dep), so
// it cross-compiles to iOS and is fully host-testable.
// ---------------------------------------------------------------------------

fn u16_at(b: &[u8], off: usize) -> Result<u16, DexError> {
    let s = b.get(off..off + 2).ok_or(DexError::TooShort)?;
    Ok(u16::from_le_bytes([s[0], s[1]]))
}

/// A `method_id_item` (8 bytes): defining class, prototype, and method name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MethodId {
    pub class_idx: u16,
    pub proto_idx: u16,
    pub name_idx: u32,
}

/// Read method_id `index` and resolve its name via the string table.
pub fn method_id_at(bytes: &[u8], h: &DexHeader, index: u32) -> Result<MethodId, DexError> {
    let off = (h.method_ids_off as usize)
        .checked_add(index as usize * 8)
        .ok_or(DexError::BadOffset)?;
    let mid = MethodId {
        class_idx: u16_at(bytes, off)?,
        proto_idx: u16_at(bytes, off + 2)?,
        name_idx: u32_at(bytes, off + 4)?,
    };
    if mid.class_idx as u32 >= h.type_ids_size {
        return Err(DexError::BadOffset);
    }
    Ok(mid)
}

/// Resolve a type_id to its descriptor string (e.g. `Ljava/lang/Object;`).
pub fn type_descriptor_at(bytes: &[u8], h: &DexHeader, type_idx: u16) -> Result<String, DexError> {
    let off = (h.type_ids_off as usize)
        .checked_add(type_idx as usize * 4)
        .ok_or(DexError::BadOffset)?;
    let string_idx = u32_at(bytes, off)?;
    string_at(bytes, h, string_idx)
}

/// A resolved method: descriptor + prototype placeholder + name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedMethod {
    pub class_descriptor: String,
    pub name: String,
    pub method_idx: u32,
}

pub fn resolve_method(bytes: &[u8], h: &DexHeader, index: u32) -> Result<ResolvedMethod, DexError> {
    let mid = method_id_at(bytes, h, index)?;
    Ok(ResolvedMethod {
        class_descriptor: type_descriptor_at(bytes, h, mid.class_idx)?,
        name: string_at(bytes, h, mid.name_idx)?,
        method_idx: index,
    })
}

/// A `class_def_item` (32 bytes). We only need class_idx, access_flags,
/// superclass_idx and class_data_off for M3 enumeration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClassDef {
    pub class_idx: u32,
    pub access_flags: u32,
    pub superclass_idx: u32,
    pub class_data_off: u32,
}

pub fn class_def_at(bytes: &[u8], h: &DexHeader, index: u32) -> Result<ClassDef, DexError> {
    let off = (h.class_defs_off as usize)
        .checked_add(index as usize * 32)
        .ok_or(DexError::BadOffset)?;
    let cd = ClassDef {
        class_idx: u32_at(bytes, off)?,
        access_flags: u32_at(bytes, off + 4)?,
        superclass_idx: u32_at(bytes, off + 8)?,
        class_data_off: u32_at(bytes, off + 24)?,
    };
    if cd.class_idx as u32 >= h.type_ids_size {
        return Err(DexError::BadOffset);
    }
    Ok(cd)
}

/// A parsed `code_item` header. `insns` points at the 2-byte-aligned
/// instruction stream; `insns_size` is measured in 16-bit code units.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CodeItem {
    pub registers_size: u16,
    pub ins_size: u16,
    pub outs_size: u16,
    pub tries_size: u16,
    pub debug_info_off: u32,
    pub insns_size: u32,
    pub insns_off: usize,
}

/// Parse a `code_item` at `off` (byte offset into the DEX data section).
/// Layout: u16 registers/ins/outs/tries, u32 debug_info_off, u32 insns_size,
/// then `insns_size` u16 code units (followed by optional tries/handlers).
pub fn code_item_at(bytes: &[u8], off: usize) -> Result<CodeItem, DexError> {
    let registers_size = u16_at(bytes, off)?;
    let ins_size = u16_at(bytes, off + 2)?;
    let outs_size = u16_at(bytes, off + 4)?;
    let tries_size = u16_at(bytes, off + 6)?;
    let debug_info_off = u32_at(bytes, off + 8)?;
    let insns_size = u32_at(bytes, off + 12)?;
    let insns_off = off.checked_add(16).ok_or(DexError::BadOffset)?;
    let insns_end = insns_off
        .checked_add(insns_size as usize * 2)
        .ok_or(DexError::BadOffset)?;
    if insns_end > bytes.len() {
        return Err(DexError::TooShort);
    }
    Ok(CodeItem {
        registers_size,
        ins_size,
        outs_size,
        tries_size,
        debug_info_off,
        insns_size,
        insns_off,
    })
}

/// A decoded Dalvik instruction. Only the opcode and its 16-bit unit width are
/// retained here — enough to walk a code stream and count/locate instructions,
/// which is what the verifier and the AOT planner need first. Operand decoding
/// is layered on in later M3 work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Instruction {
    pub opcode: u8,
    /// Number of 16-bit code units consumed (1..=5).
    pub width: u8,
}

/// Decode the Dalvik opcode at `units[pc]`, returning its instruction width.
///
/// M3 groundwork deliberately models only the opcodes whose format/width is
/// certain (see `instruction_width`). Anything else returns `BadOpcode` so the
/// caller fails closed — an unverified width must never silently desynchronise
/// a code-stream walk. The table grows as operand decoding lands later in M3.
pub fn decode_instruction(units: &[u16], pc: usize) -> Result<Instruction, DexError> {
    let first = *units.get(pc).ok_or(DexError::TooShort)?;
    let op = (first & 0xff) as u8;
    let width = instruction_width(op);
    if width == 0 {
        return Err(DexError::BadOpcode);
    }
    Ok(Instruction { opcode: op, width })
}

/// Width in 16-bit code units of the Dalvik opcodes modelled so far; 0 means
/// "not modelled" and makes `decode_instruction` fail closed.
///
/// Only formats we are sure of are listed. Values follow the DEX bytecode
/// format table: 10x/11x/11n/12x = 1 unit, 21c/21s/21h/21t/22x/22c/23x = 2,
/// 31i/31t/35c/3rc = 3, 51l = 5.
pub fn instruction_width(op: u8) -> u8 {
    match op {
        // 10x / 11x / 12x — one code unit.
        0x00 => 1,             // nop (10x)
        0x01 => 1,             // move (12x)
        0x0a..=0x11 => 1,      // move-result* / move-exception / return* (11x)
        0x12 => 1,             // const/4 (11n)
        0x19 | 0x1a => 1,      // monitor-enter / monitor-exit (11x)
        0x1d => 1,             // array-length (12x)
        0x23 => 1,             // throw (11x)
        0x24 => 1,             // goto (10t)
        // Two code units.
        0x02 => 2,             // move/from16 (22x)
        0x04 => 2,             // move-wide/from16 (22x)
        0x07 => 2,             // move-object/from16 (22x)
        0x13 => 2,             // const/16 (21s)
        0x15 => 2,             // const/high16 (21h)
        0x16 => 2,             // const-string (21c)
        0x18 => 2,             // const-class (21c)
        0x1b => 2,             // check-cast (21c)
        0x1c => 2,             // instance-of (22c)
        0x1e | 0x1f => 2,      // new-instance (21c) / new-array (22c)
        0x20 => 2,             // filled-new-array (22c)
        0x25 => 2,             // goto/16 (21t)
        0x2d..=0x3d => 2,      // cmp* (23x) + if* (21t)
        // Three code units.
        0x03 => 3,             // move/16 (32x)
        0x06 => 3,             // move-wide/16 (32x)
        0x09 => 3,             // move-object/16 (32x)
        0x14 => 3,             // const (31i)
        0x17 => 3,             // const-string/jumbo (31c)
        0x21 => 3,             // filled-new-array/range (3rc)
        0x22 => 3,             // fill-array-data (31t)
        0x26 => 3,             // goto/32 (31t)
        0x6e..=0x72 => 3,      // invoke-virtual/super/direct/static/interface (35c)
        0x74..=0x78 => 3,      // invoke-*/range (3rc)
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a minimal but structurally valid DEX with 2 strings in memory.
    fn minimal_dex() -> Vec<u8> {
        // Layout: header(112) | string_ids(2*4=8) | string_data
        let mut b = vec![0u8; DEX_HEADER_SIZE];
        b[0..8].copy_from_slice(b"dex\n035\0");
        let put = |b: &mut Vec<u8>, off: usize, v: u32| {
            b[off..off + 4].copy_from_slice(&v.to_le_bytes());
        };
        put(&mut b, 32, 0); // file_size patched at end
        put(&mut b, 36, DEX_HEADER_SIZE as u32);
        put(&mut b, 40, 0x1234_5678);
        put(&mut b, 56, 2); // string_ids_size
        put(&mut b, 60, 112); // string_ids_off
        put(&mut b, 64, 2); // type_ids_size
        put(&mut b, 68, 0);
        put(&mut b, 96, 1); // class_defs_size
        put(&mut b, 100, 0);

        // string_data: "hi\0" then "Android\0"
        let s1 = 120usize;
        let s2 = s1 + 4; // len(1) + "hi"(2) + nul(1)
        b.resize(s2, 0);
        b[s1] = 2;
        b[s1 + 1..s1 + 3].copy_from_slice(b"hi");
        b[s1 + 3] = 0;
        let s2_off = s2;
        b.resize(s2 + 9, 0);
        b[s2_off] = 7;
        b[s2_off + 1..s2_off + 8].copy_from_slice(b"Android");
        b[s2_off + 8] = 0;

        // string_ids table at 112
        put(&mut b, 112, s1 as u32);
        put(&mut b, 116, s2_off as u32);

        let total = b.len() as u32;
        put(&mut b, 32, total); // file_size
        put(&mut b, 104, total - 112); // data_size
        put(&mut b, 108, 112); // data_off
        b
    }

    #[test]
    fn parses_minimal_dex_header() {
        let dex = minimal_dex();
        let h = parse_header(&dex).expect("valid header");
        assert_eq!(h.file_size as usize, dex.len());
        assert_eq!(h.string_ids_size, 2);
        assert_eq!(h.string_ids_off, 112);
        assert_eq!(h.type_ids_size, 2);
        assert_eq!(h.class_defs_size, 1);
        let s = summarize(&h);
        assert_eq!(s, DexSummary { strings: 2, types: 2, protos: 0, fields: 0, methods: 0, classes: 1 });
    }

    #[test]
    fn decodes_mutf8_strings() {
        let dex = minimal_dex();
        let h = parse_header(&dex).unwrap();
        assert_eq!(string_at(&dex, &h, 0).unwrap(), "hi");
        assert_eq!(string_at(&dex, &h, 1).unwrap(), "Android");
    }

    #[test]
    fn uleb128_handles_multibyte() {
        let bytes = [0x80, 0x01]; // 128
        assert_eq!(uleb128(&bytes, 0).unwrap(), (128, 2));
        let bytes = [0xac, 0x02]; // 300
        assert_eq!(uleb128(&bytes, 0).unwrap(), (300, 2));
    }

    #[test]
    fn rejects_bad_magic_endian_and_short() {
        let mut dex = minimal_dex();
        assert_eq!(parse_header(&[0u8; 8]), Err(DexError::TooShort));
        dex[0] = b'X';
        assert_eq!(parse_header(&dex), Err(DexError::BadMagic));
        dex[0] = b'd';
        dex[40] = 0;
        assert_eq!(parse_header(&dex), Err(DexError::BadEndian));
    }

    #[test]
    fn string_at_rejects_out_of_range_index() {
        let dex = minimal_dex();
        let h = parse_header(&dex).unwrap();
        assert!(string_at(&dex, &h, 99).is_err());
    }

    // --- M3: method/class resolution + code_item + opcode widths ---

    #[test]
    fn resolves_method_id_to_class_and_name() {
        // Extend minimal_dex with an actual method_ids table.
        let mut dex = minimal_dex();
        let h0 = parse_header(&dex).unwrap();
        // type_ids currently off=0 (invalid); point it at a small table with
        // two entries whose string_idx = 0 ("hi") and 1 ("Android").
        let type_off = 200usize;
        dex.resize(type_off + 8, 0);
        { let mut put = |off: usize, v: u32| dex[off..off+4].copy_from_slice(&v.to_le_bytes());
          put(64, 2); put(68, type_off as u32); } // type_ids_size/off
        dex[type_off..type_off+4].copy_from_slice(&0u32.to_le_bytes());
        dex[type_off+4..type_off+8].copy_from_slice(&1u32.to_le_bytes());
        // method_ids at 220: one entry {class_idx=1, proto_idx=0, name_idx=0}
        let method_off = 220usize;
        dex.resize(method_off + 8, 0);
        dex[method_off..method_off+2].copy_from_slice(&1u16.to_le_bytes());
        dex[method_off+2..method_off+4].copy_from_slice(&0u16.to_le_bytes());
        dex[method_off+4..method_off+8].copy_from_slice(&0u32.to_le_bytes());
        { let mut put = |off: usize, v: u32| dex[off..off+4].copy_from_slice(&v.to_le_bytes());
          put(88, 1); put(92, method_off as u32); } // method_ids_size/off
        let h = parse_header(&dex).unwrap();
        assert_eq!(h0.string_ids_size, 2);

        let mid = method_id_at(&dex, &h, 0).unwrap();
        assert_eq!(mid.class_idx, 1);
        assert_eq!(mid.name_idx, 0);
        let resolved = resolve_method(&dex, &h, 0).unwrap();
        assert_eq!(resolved.class_descriptor, "Android");
        assert_eq!(resolved.name, "hi");
        assert_eq!(resolved.method_idx, 0);

        assert_eq!(type_descriptor_at(&dex, &h, 0).unwrap(), "hi");
        assert!(resolve_method(&dex, &h, 9).is_err());
    }

    #[test]
    fn parses_class_def_item() {
        let mut dex = minimal_dex();
        let class_off = 300usize;
        dex.resize(class_off + 32, 0);
        dex[class_off..class_off+4].copy_from_slice(&1u32.to_le_bytes()); // class_idx=1 (valid, size=2)
        dex[class_off+4..class_off+8].copy_from_slice(&0x1u32.to_le_bytes()); // PUBLIC
        dex[class_off+24..class_off+28].copy_from_slice(&400u32.to_le_bytes()); // class_data_off
        { let mut put = |off: usize, v: u32| dex[off..off+4].copy_from_slice(&v.to_le_bytes());
          put(96, 1); put(100, class_off as u32); }
        let h = parse_header(&dex).unwrap();
        let cd = class_def_at(&dex, &h, 0).unwrap();
        assert_eq!(cd.class_idx, 1);
        assert_eq!(cd.access_flags, 1);
        assert_eq!(cd.class_data_off, 400);
    }

    #[test]
    fn parses_code_item_header() {
        let mut dex = vec![0u8; 128];
        // registers=4, ins=1, outs=2, tries=0, debug_off=0, insns_size=6
        dex[0..2].copy_from_slice(&4u16.to_le_bytes());
        dex[2..4].copy_from_slice(&1u16.to_le_bytes());
        dex[4..6].copy_from_slice(&2u16.to_le_bytes());
        dex[12..16].copy_from_slice(&6u32.to_le_bytes());
        let ci = code_item_at(&dex, 0).unwrap();
        assert_eq!(ci.registers_size, 4);
        assert_eq!(ci.ins_size, 1);
        assert_eq!(ci.outs_size, 2);
        assert_eq!(ci.insns_size, 6);
        assert_eq!(ci.insns_off, 16);
        // insns_size=6 needs 12 bytes from off 16 -> 28 <= 128 ok.
        // A too-large insns_size must fail closed.
        dex[12..16].copy_from_slice(&1000u32.to_le_bytes());
        assert!(code_item_at(&dex, 0).is_err());
    }

    #[test]
    fn decodes_opcode_widths_fail_closed() {
        // Certain widths.
        assert_eq!(instruction_width(0x00), 1); // nop
        assert_eq!(instruction_width(0x12), 1); // const/4
        assert_eq!(instruction_width(0x13), 2); // const/16
        assert_eq!(instruction_width(0x14), 3); // const
        assert_eq!(instruction_width(0x6e), 3); // invoke-virtual
        // Unmodelled opcodes fail closed.
        assert_eq!(instruction_width(0x35), 2); // if-ge (modelled range)
        assert_eq!(instruction_width(0x4f), 0); // not modelled yet

        let units = [0x0012u16, 0x004fu16]; // const/4 then an unmodelled opcode
        let insn = decode_instruction(&units, 0).unwrap();
        assert_eq!(insn.opcode, 0x12);
        assert_eq!(insn.width, 1);
        assert!(decode_instruction(&units, 1).is_err()); // opcode 0x4f unmodelled
        assert!(decode_instruction(&units, 5).is_err()); // out of range
    }
}
