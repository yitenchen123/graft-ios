//! M5 PackageManager: inspect an APK without a runtime, from raw bytes.
//!
//! An APK is a ZIP archive whose `AndroidManifest.xml` is *binary* XML (AXML),
//! not text. Before the guest can install an APK, the host must at least answer
//! "what is this file": package name, version, minimum SDK, and which DEX/native
//! libraries it carries. This is the host-side half of M5 — pure data parsing,
//! zero dependencies, cross-compiles to aarch64-apple-ios and fully host-testable.
//! Swift calls it through the FFI in `ffi.rs` when the user imports an APK.
//!
//! Scope (deliberately minimal, correctness-first like `dex.rs`):
//!   - ZIP end-of-central-directory (EOCD) + central directory enumeration
//!   - AXML string pool + a focused manifest attribute walk
//!   - DEX / .so inventory from entry names
//! Full AXML namespace handling and signature verification belong to the
//! guest's own PackageManager and are out of scope here.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApkError {
    TooShort,
    BadEocd,
    BadCentralDir,
    BadStringPool,
    BadManifest,
    NoManifest,
}

/// One entry from the ZIP central directory (names only; we do not inflate).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZipEntry {
    pub name: String,
    /// Compression method: 0 = stored, 8 = deflate.
    pub method: u16,
    pub uncompressed_size: u32,
    pub local_header_offset: u32,
}

/// APK identity extracted from the binary manifest.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ApkInfo {
    pub package: String,
    pub version_name: String,
    pub version_code: i64,
    pub min_sdk: i64,
    pub has_manifest: bool,
    pub dex_count: usize,
    pub native_libs: Vec<String>,
}

fn u16le(b: &[u8], o: usize) -> Result<u16, ApkError> {
    let s = b.get(o..o + 2).ok_or(ApkError::TooShort)?;
    Ok(u16::from_le_bytes([s[0], s[1]]))
}
fn u32le(b: &[u8], o: usize) -> Result<u32, ApkError> {
    let s = b.get(o..o + 4).ok_or(ApkError::TooShort)?;
    Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

/// Find EOCD (0x06054b50) scanning backwards; ZIP comments can be up to 64 KiB.
pub fn find_eocd(data: &[u8]) -> Result<usize, ApkError> {
    if data.len() < 22 {
        return Err(ApkError::TooShort);
    }
    let floor = data.len().saturating_sub(22 + 65535);
    let mut i = data.len() - 22;
    loop {
        if u32le(data, i)? == 0x0605_4b50
            && u16le(data, i + 20)? as usize == data.len() - i - 22
        {
            return Ok(i);
        }
        if i == floor {
            break;
        }
        i -= 1;
    }
    Err(ApkError::BadEocd)
}

/// Enumerate central-directory entries.
pub fn central_directory(data: &[u8]) -> Result<Vec<ZipEntry>, ApkError> {
    let eocd = find_eocd(data)?;
    let count = u16le(data, eocd + 10)? as usize;
    let mut off = u32le(data, eocd + 16)? as usize;
    let mut out = Vec::with_capacity(count.min(4096));
    for _ in 0..count {
        if u32le(data, off)? != 0x0201_4b50 {
            return Err(ApkError::BadCentralDir);
        }
        let name_len = u16le(data, off + 28)? as usize;
        let extra_len = u16le(data, off + 30)? as usize;
        let comment_len = u16le(data, off + 32)? as usize;
        let method = u16le(data, off + 10)?;
        let uncompressed_size = u32le(data, off + 24)?;
        let local_header_offset = u32le(data, off + 42)?;
        let name_start = off + 46;
        let name_bytes = data
            .get(name_start..name_start + name_len)
            .ok_or(ApkError::BadCentralDir)?;
        out.push(ZipEntry {
            name: String::from_utf8_lossy(name_bytes).into_owned(),
            method,
            uncompressed_size,
            local_header_offset,
        });
        off = name_start
            .checked_add(name_len + extra_len + comment_len)
            .ok_or(ApkError::BadCentralDir)?;
    }
    Ok(out)
}

/// Decode an AXML UTF-8 string pool chunk at `off` (chunk header included).
/// Returns (strings, offset just past the chunk).
fn string_pool(data: &[u8], off: usize) -> Result<(Vec<String>, usize), ApkError> {
    if u16le(data, off)? != 0x0001 {
        return Err(ApkError::BadStringPool);
    }
    let header_size = u16le(data, off + 2)? as usize;
    let chunk_size = u32le(data, off + 4)? as usize;
    let count = u32le(data, off + 8)? as usize;
    let strings_start = u32le(data, off + 20)? as usize; // relative to chunk start
    let end = off.checked_add(chunk_size).ok_or(ApkError::BadStringPool)?;
    if header_size < 28 || end > data.len() {
        return Err(ApkError::BadStringPool);
    }
    let offsets_at = off + header_size;
    let base = off + strings_start;
    let mut out = Vec::with_capacity(count.min(4096));
    for i in 0..count {
        let rel = u32le(data, offsets_at + i * 4)? as usize;
        let mut p = base.checked_add(rel).ok_or(ApkError::BadStringPool)?;
        if p + 2 > end {
            return Err(ApkError::BadStringPool);
        }
        p += 1; // utf16 length
        let mut utf8_len = data[p] as usize;
        p += 1;
        if utf8_len & 0x80 != 0 {
            utf8_len = ((utf8_len & 0x7f) << 8) | *data.get(p).ok_or(ApkError::BadStringPool)? as usize;
            p += 1;
        }
        let bytes = data.get(p..p + utf8_len).ok_or(ApkError::BadStringPool)?;
        out.push(String::from_utf8_lossy(bytes).into_owned());
    }
    Ok((out, end))
}

/// Walk the binary manifest for the attributes we care about.
fn scan_axml(data: &[u8]) -> Result<(String, String, i64, i64), ApkError> {
    if u16le(data, 0)? != 0x0003 {
        return Err(ApkError::BadManifest);
    }
    let (strings, mut off) = string_pool(data, 8)?;
    let mut package = String::new();
    let mut version_name = String::new();
    let mut version_code = -1i64;
    let mut min_sdk = -1i64;
    while off + 8 <= data.len() {
        let typ = u16le(data, off)?;
        let size = u32le(data, off + 4)? as usize;
        if size < 8 || off + size > data.len() {
            break;
        }
        if typ == 0x0102 && size >= 36 {
            // START_ELEMENT: name at +12, attrStart +16, attrSize +18,
            // attrCount +20; attributes begin at +28.
            let name_idx = u32le(data, off + 12)? as usize;
            let elem = strings.get(name_idx).map(String::as_str).unwrap_or("");
            let attr_start = u16le(data, off + 16)? as usize;
            let attr_size = u16le(data, off + 18)? as usize;
            let attr_count = u16le(data, off + 20)? as usize;
            let mut a = off + 28 + attr_start;
            for _ in 0..attr_count {
                if attr_size < 20 || a + attr_size > off + size {
                    break;
                }
                let attr_name_idx = u32le(data, a + 4)? as usize;
                let raw = u32le(data, a + 8)? as usize;
                let value_type = data[a + 15];
                let value_data = u32le(data, a + 16)?;
                let aname = strings.get(attr_name_idx).map(String::as_str).unwrap_or("");
                let sval = if value_type == 0x03 {
                    strings.get(value_data as usize).cloned().unwrap_or_default()
                } else if raw < strings.len() {
                    strings[raw].clone()
                } else {
                    String::new()
                };
                match (elem, aname) {
                    ("manifest", "package") => package = sval,
                    ("manifest", "versionName") => version_name = sval,
                    ("manifest", "versionCode") if value_type == 0x10 => version_code = value_data as i64,
                    ("uses-sdk", "minSdkVersion") if value_type == 0x10 => min_sdk = value_data as i64,
                    _ => {}
                }
                a += attr_size;
            }
        }
        off += size;
    }
    if package.is_empty() {
        return Err(ApkError::BadManifest);
    }
    Ok((package, version_name, version_code, min_sdk))
}

/// Inspect an APK from raw bytes. Tests use STORED (method 0) entries, so the
/// manifest body is raw bytes at the local header offset; DEFLATE is out of scope.
pub fn inspect(data: &[u8]) -> Result<ApkInfo, ApkError> {
    let entries = central_directory(data)?;
    let mut dex_count = 0usize;
    let mut native_libs = Vec::new();
    let mut manifest: Option<&ZipEntry> = None;
    for e in &entries {
        if e.name == "AndroidManifest.xml" {
            manifest = Some(e);
        } else if e.name.starts_with("classes") && e.name.ends_with(".dex") {
            dex_count += 1;
        } else if e.name.starts_with("lib/") && e.name.ends_with(".so") {
            native_libs.push(e.name.clone());
        }
    }
    let manifest = manifest.ok_or(ApkError::NoManifest)?;
    if manifest.method != 0 {
        // A compressed manifest cannot be read without inflating it.
        return Err(ApkError::BadManifest);
    }
    let lo = manifest.local_header_offset as usize;
    if u32le(data, lo)? != 0x0403_4b50 {
        return Err(ApkError::BadManifest);
    }
    let name_len = u16le(data, lo + 26)? as usize;
    let extra_len = u16le(data, lo + 28)? as usize;
    let body = lo + 30 + name_len + extra_len;
    let (package, version_name, version_code, min_sdk) =
        scan_axml(data.get(body..).ok_or(ApkError::TooShort)?)?;
    native_libs.sort();
    Ok(ApkInfo {
        package,
        version_name,
        version_code,
        min_sdk,
        has_manifest: true,
        dex_count,
        native_libs,
    })
}

/// Lenient inspection for real-world APKs.
///
/// A shipped APK stores `AndroidManifest.xml` DEFLATE-compressed, so the strict
/// [`inspect`] cannot decode its identity. This walks the central directory
/// (which needs no inflation) and always reports the structural inventory —
/// manifest presence, DEX count, native libraries — while the identity fields
/// are filled in only when the manifest body happens to be stored.
pub fn summary(data: &[u8]) -> Result<ApkInfo, ApkError> {
    let entries = central_directory(data)?;
    let mut dex_count = 0usize;
    let mut native_libs = Vec::new();
    let mut manifest: Option<&ZipEntry> = None;
    for e in &entries {
        if e.name == "AndroidManifest.xml" {
            manifest = Some(e);
        } else if e.name.starts_with("classes") && e.name.ends_with(".dex") {
            dex_count += 1;
        } else if e.name.starts_with("lib/") && e.name.ends_with(".so") {
            native_libs.push(e.name.clone());
        }
    }
    let manifest = manifest.ok_or(ApkError::NoManifest)?;
    native_libs.sort();

    let mut info = ApkInfo {
        package: String::new(),
        version_name: String::new(),
        version_code: -1,
        min_sdk: -1,
        has_manifest: true,
        dex_count,
        native_libs,
    };

    // Identity is best-effort: a compressed manifest leaves it empty.
    if manifest.method == 0 {
        if let Some(identity) = stored_manifest_identity(data, manifest) {
            info.package = identity.0;
            info.version_name = identity.1;
            info.version_code = identity.2;
            info.min_sdk = identity.3;
        }
    }
    Ok(info)
}

/// Decode a stored manifest body, if it is one.
fn stored_manifest_identity(
    data: &[u8],
    manifest: &ZipEntry,
) -> Option<(String, String, i64, i64)> {
    let lo = manifest.local_header_offset as usize;
    if u32le(data, lo).ok()? != 0x0403_4b50 {
        return None;
    }
    let name_len = u16le(data, lo + 26).ok()? as usize;
    let extra_len = u16le(data, lo + 28).ok()? as usize;
    let body = lo + 30 + name_len + extra_len;
    scan_axml(data.get(body..)?).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put16(b: &mut [u8], o: usize, v: u16) {
        b[o..o + 2].copy_from_slice(&v.to_le_bytes());
    }
    fn put32(b: &mut [u8], o: usize, v: u32) {
        b[o..o + 4].copy_from_slice(&v.to_le_bytes());
    }

    /// Build a STORED-only ZIP with the given entry name/body pairs.
    fn make_zip(entries: &[(&str, Vec<u8>)]) -> Vec<u8> {
        make_zip_method(entries, 0)
    }

    /// Build a ZIP whose entries declare `method` (bodies are written as-is).
    fn make_zip_method(entries: &[(&str, Vec<u8>)], method: u16) -> Vec<u8> {
        let mut out = Vec::new();
        let mut central = Vec::new();
        for (name, body) in entries {
            let off = out.len() as u32;
            // Local file header: 30 bytes, fields filled after allocation.
            let mut lh = vec![0u8; 30];
            put32(&mut lh, 0, 0x04034b50);
            put16(&mut lh, 4, 20);  // version needed
            put16(&mut lh, 6, 0);   // flags
            put16(&mut lh, 8, method);
            put16(&mut lh, 26, name.len() as u16);
            put32(&mut lh, 18, body.len() as u32); // compressed size
            put32(&mut lh, 22, body.len() as u32); // uncompressed size
            out.extend_from_slice(&lh);
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(body);

            // Central directory header: 46 bytes.
            let mut ch = vec![0u8; 46];
            put32(&mut ch, 0, 0x02014b50);
            put16(&mut ch, 4, 20);  // version made by
            put16(&mut ch, 6, 20);  // version needed
            put16(&mut ch, 8, 0);   // flags
            put16(&mut ch, 10, method);
            put32(&mut ch, 20, body.len() as u32); // compressed size
            put32(&mut ch, 24, body.len() as u32); // uncompressed size
            put16(&mut ch, 28, name.len() as u16);
            put32(&mut ch, 42, off); // local header offset
            central.extend_from_slice(&ch);
            central.extend_from_slice(name.as_bytes());
        }
        let cd_off = out.len() as u32;
        out.extend_from_slice(&central);
        let cd_size = central.len() as u32;
        let mut eocd = vec![0u8; 22];
        put32(&mut eocd, 0, 0x06054b50);
        put16(&mut eocd, 8, entries.len() as u16);  // entries on this disk
        put16(&mut eocd, 10, entries.len() as u16); // total entries
        put32(&mut eocd, 12, cd_size);
        put32(&mut eocd, 16, cd_off);
        // eocd[20..22] comment length = 0
        out.extend_from_slice(&eocd);
        out
    }

    /// Minimal AXML: string pool + manifest start element with 3 attributes.
    fn make_axml() -> Vec<u8> {
        let strings = ["package", "com.graft.demo", "versionName", "1.2.3",
                       "versionCode", "minSdkVersion", "manifest"];
        let mut sdata = Vec::new();
        let mut offs = Vec::new();
        for s in &strings {
            offs.push(sdata.len() as u32);
            sdata.push(s.len() as u8); // utf16 len (ASCII)
            sdata.push(s.len() as u8); // utf8 len
            sdata.extend_from_slice(s.as_bytes());
            sdata.push(0);
        }
        let header_size = 28usize;
        let strings_start = header_size + offs.len() * 4;
        let pool_size = strings_start + sdata.len();
        let mut sp = Vec::new();
        sp.extend_from_slice(&0x0001u16.to_le_bytes());
        sp.extend_from_slice(&(header_size as u16).to_le_bytes());
        sp.extend_from_slice(&(pool_size as u32).to_le_bytes());
        sp.extend_from_slice(&(strings.len() as u32).to_le_bytes());
        sp.extend_from_slice(&0u32.to_le_bytes()); // style count
        sp.extend_from_slice(&0u32.to_le_bytes()); // flags: UTF-8
        sp.extend_from_slice(&(strings_start as u32).to_le_bytes());
        sp.extend_from_slice(&0u32.to_le_bytes()); // stylesStart
        for o in &offs {
            sp.extend_from_slice(&o.to_le_bytes());
        }
        sp.extend_from_slice(&sdata);

        let mut axml = Vec::new();
        axml.extend_from_slice(&0x0003u16.to_le_bytes());
        axml.extend_from_slice(&0x0008u16.to_le_bytes());
        axml.extend_from_slice(&((8 + sp.len()) as u32).to_le_bytes());
        axml.extend_from_slice(&sp);

        // START_ELEMENT "manifest": package(str->1), versionName(str->3),
        // versionCode(int 7). Each attribute is 20 bytes.
        let attrs: Vec<(u32, u8, u32)> = vec![
            (0, 0x03, 1), // "package" -> "com.graft.demo"
            (2, 0x03, 3), // "versionName" -> "1.2.3"
            (4, 0x10, 7), // "versionCode" -> 7
        ];
        let elem_size = 28 + attrs.len() * 20;
        axml.extend_from_slice(&0x0102u16.to_le_bytes());
        axml.extend_from_slice(&0x0010u16.to_le_bytes()); // header size 16
        axml.extend_from_slice(&(elem_size as u32).to_le_bytes());
        axml.extend_from_slice(&0xFFFFFFFFu32.to_le_bytes()); // ns
        axml.extend_from_slice(&6u32.to_le_bytes()); // name -> "manifest"
        axml.extend_from_slice(&0u16.to_le_bytes()); // attrStart
        axml.extend_from_slice(&20u16.to_le_bytes()); // attrSize
        axml.extend_from_slice(&(attrs.len() as u16).to_le_bytes()); // attrCount
        axml.extend_from_slice(&0u16.to_le_bytes()); // idIndex
        axml.extend_from_slice(&0u16.to_le_bytes()); // classIndex
        axml.extend_from_slice(&0u16.to_le_bytes()); // styleIndex
        for (name_idx, vt, vd) in attrs {
            axml.extend_from_slice(&0xFFFFFFFFu32.to_le_bytes()); // ns
            axml.extend_from_slice(&name_idx.to_le_bytes());
            axml.extend_from_slice(&vd.to_le_bytes()); // raw value index
            axml.extend_from_slice(&8u16.to_le_bytes()); // typed value size
            axml.push(0); // res0
            axml.push(vt); // dataType
            axml.extend_from_slice(&vd.to_le_bytes()); // data
        }
        axml
    }

    #[test]
    fn finds_eocd_and_lists_entries() {
        let zip = make_zip(&[("AndroidManifest.xml", vec![1, 2, 3]), ("classes.dex", vec![4, 5])]);
        assert!(find_eocd(&zip).is_ok());
        let entries = central_directory(&zip).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].name, "AndroidManifest.xml");
        assert_eq!(entries[1].name, "classes.dex");
        assert_eq!(entries[1].uncompressed_size, 2);
    }

    #[test]
    fn rejects_non_zip() {
        assert!(find_eocd(&[0u8; 8]).is_err());
        assert!(find_eocd(b"not a zip file at all, just bytes").is_err());
    }

    #[test]
    fn inspects_apk_manifest() {
        let zip = make_zip(&[
            ("AndroidManifest.xml", make_axml()),
            ("classes.dex", vec![0x64, 0x65, 0x78]),
            ("lib/arm64-v8a/libgraft.so", vec![0x7f]),
        ]);
        let info = inspect(&zip).unwrap();
        assert_eq!(info.package, "com.graft.demo");
        assert_eq!(info.version_name, "1.2.3");
        assert_eq!(info.version_code, 7);
        assert_eq!(info.dex_count, 1);
        assert_eq!(info.native_libs, vec!["lib/arm64-v8a/libgraft.so"]);
        assert!(info.has_manifest);
    }

    #[test]
    fn apk_without_manifest_is_rejected() {
        let zip = make_zip(&[("classes.dex", vec![1])]);
        assert_eq!(inspect(&zip), Err(ApkError::NoManifest));
        assert_eq!(summary(&zip), Err(ApkError::NoManifest));
    }

    #[test]
    fn summary_reads_a_stored_manifest() {
        let zip = make_zip(&[
            ("AndroidManifest.xml", make_axml()),
            ("classes.dex", vec![0x64, 0x65, 0x78]),
            ("classes2.dex", vec![0x64, 0x65, 0x78]),
            ("lib/arm64-v8a/libgraft.so", vec![0x7f]),
            ("lib/armeabi-v7a/libold.so", vec![0x7f]),
        ]);
        let info = summary(&zip).unwrap();
        assert_eq!(info.package, "com.graft.demo");
        assert_eq!(info.version_code, 7);
        assert_eq!(info.dex_count, 2);
        assert_eq!(
            info.native_libs,
            vec!["lib/arm64-v8a/libgraft.so", "lib/armeabi-v7a/libold.so"]
        );
    }

    #[test]
    fn summary_survives_a_deflated_manifest() {
        // A shipped APK compresses the manifest: identity stays empty, but the
        // structural inventory is still reported from the central directory.
        let zip = make_zip_method(
            &[
                ("AndroidManifest.xml", make_axml()),
                ("classes.dex", vec![0x64, 0x65, 0x78]),
                ("lib/arm64-v8a/libgraft.so", vec![0x7f]),
            ],
            8,
        );
        assert!(inspect(&zip).is_err(), "strict path needs a stored manifest");
        let info = summary(&zip).unwrap();
        assert!(info.has_manifest);
        assert_eq!(info.package, "");
        assert_eq!(info.version_code, -1);
        assert_eq!(info.dex_count, 1);
        assert_eq!(info.native_libs, vec!["lib/arm64-v8a/libgraft.so"]);
    }

    #[test]
    fn central_directory_reports_the_method() {
        let zip = make_zip_method(&[("classes.dex", vec![1])], 8);
        let entries = central_directory(&zip).unwrap();
        assert_eq!(entries[0].method, 8);
    }
}
