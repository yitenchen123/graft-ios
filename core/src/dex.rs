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
}
