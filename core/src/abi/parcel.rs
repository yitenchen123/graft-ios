//! Android Parcel wire format (the subset Binder service discovery needs).
//!
//! A servicemanager request is a Parcel whose leading field is the service
//! name, written as `String16`: an `int32` code-unit count followed by that
//! many little-endian UTF-16 code units, padded to a 4-byte boundary. A client
//! may prepend `writeInterfaceToken()` ("android.os.IServiceManager"), so name
//! extraction scans the first few string fields and skips the token.
//!
//! This module is intentionally free of guest-memory dependencies: it works on
//! plain byte slices so it can be unit-tested without a Vm.

/// Decode one Parcel `String16` at `off`.
///
/// Returns `(text, offset_after_padding)`. A length of -1 (null string) decodes
/// to the empty string. Lengths above 4096 code units are rejected as a sanity
/// guard against malformed guest data.
pub fn read_string16(buf: &[u8], off: usize) -> Option<(String, usize)> {
    if off + 4 > buf.len() {
        return None;
    }
    let len = i32::from_le_bytes(buf[off..off + 4].try_into().ok()?);
    if len < 0 {
        return Some((String::new(), off + 4));
    }
    let len = len as usize;
    if len > 4096 {
        return None;
    }
    let bytes = len.checked_mul(2)?;
    let end = off.checked_add(4)?.checked_add(bytes)?;
    if end > buf.len() {
        return None;
    }
    let units: Vec<u16> = buf[off + 4..end]
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    let text = String::from_utf16_lossy(&units);
    // Parcel aligns every field to a 4-byte boundary.
    let next = ((end + 3) & !3).min(buf.len());
    Some((text, next))
}

/// Encode a `String16` (with 4-byte alignment padding) into `out`.
pub fn write_string16(out: &mut Vec<u8>, s: &str) {
    let units: Vec<u16> = s.encode_utf16().collect();
    out.extend_from_slice(&(units.len() as i32).to_le_bytes());
    for u in units {
        out.extend_from_slice(&u.to_le_bytes());
    }
    while out.len() % 4 != 0 {
        out.push(0);
    }
}

/// Extract the service name from a servicemanager request Parcel.
///
/// Scans up to four leading `String16` fields and returns the first that looks
/// like a service name: non-empty, ASCII service-name characters only, no
/// dots (which rules out the `"android.os.IServiceManager"` interface token),
/// and at most 64 bytes. Returns `None` when nothing plausible is present.
pub fn service_name(parcel: &[u8]) -> Option<String> {
    let mut off = 0usize;
    for _ in 0..4 {
        let (s, next) = read_string16(parcel, off)?;
        let plausible = !s.is_empty()
            && s.len() <= 64
            && !s.contains('.')
            && s.bytes().all(|b| b.is_ascii_graphic());
        if plausible {
            return Some(s);
        }
        if next <= off {
            break;
        }
        off = next;
        if off >= parcel.len() {
            break;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn string16_roundtrip_ascii() {
        let mut p = Vec::new();
        write_string16(&mut p, "surfaceflinger");
        let (s, next) = read_string16(&p, 0).unwrap();
        assert_eq!(s, "surfaceflinger");
        assert_eq!(next, p.len());
    }

    #[test]
    fn string16_roundtrip_needs_padding() {
        // 3 UTF-16 units = 6 bytes -> 4+6=10 -> padded to 12.
        let mut p = Vec::new();
        write_string16(&mut p, "abc");
        assert_eq!(p.len(), 12);
        let (s, next) = read_string16(&p, 0).unwrap();
        assert_eq!(s, "abc");
        assert_eq!(next, 12);
    }

    #[test]
    fn string16_roundtrip_unicode() {
        let mut p = Vec::new();
        write_string16(&mut p, "sérvice");
        let (s, _) = read_string16(&p, 0).unwrap();
        assert_eq!(s, "sérvice");
    }

    #[test]
    fn service_name_from_bare_parcel() {
        let mut p = Vec::new();
        write_string16(&mut p, "activity");
        assert_eq!(service_name(&p).as_deref(), Some("activity"));
    }

    #[test]
    fn service_name_skips_interface_token() {
        let mut p = Vec::new();
        write_string16(&mut p, "android.os.IServiceManager");
        write_string16(&mut p, "package");
        assert_eq!(service_name(&p).as_deref(), Some("package"));
    }

    #[test]
    fn service_name_rejects_malformed() {
        assert_eq!(service_name(&[]), None);
        assert_eq!(service_name(&[0xff, 0xff, 0xff, 0x7f]), None); // len too big
        let mut p = Vec::new();
        write_string16(&mut p, "android.os.IServiceManager");
        assert_eq!(service_name(&p), None); // only a token, no name
    }
}
