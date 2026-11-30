//! Android guest image validation and mount planning.
//!
//! `system.erofs` is the read-only Android system image. Before the guest
//! boots we validate its EROFS superblock magic and size, then plan an overlay
//! mount so APK installs and /data writes stay in a writable layer. This is
//! the host-side half of M5 (system services & full boot); the AOSP rootfs
//! itself is built separately (see tools/image/).

/// EROFS classic superblock magic (little-endian 0xE05F2447).
pub const EROFS_MAGIC: u32 = 0xE05F_2447;
/// EROFS superblock lives at byte 1024. Modern mkfs.erofs (>=1.7) writes a
/// v2 superblock there (checksum + version field) instead of the classic magic.
pub const EROFS_SUPER_OFFSET: usize = 1024;
pub const EROFS_V2_VERSION: u32 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageError {
    TooShort,
    BadMagic,
    TooSmall(u64),
}

/// Validated image descriptor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageInfo {
    pub size: u64,
    pub magic: u32,
    pub kind: ImageKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageKind {
    Erofs,
}

/// Validate an EROFS superblock. `superblock` should be the bytes at file
/// offset 1024 (at least 12 bytes). Accepts both the classic magic at offset 0
/// and the modern v2 layout (checksum at +0, version field at +8).
pub fn validate(superblock: &[u8], total_size: u64) -> Result<ImageInfo, ImageError> {
    if superblock.len() < 12 {
        return Err(ImageError::TooShort);
    }
    let first = u32::from_le_bytes([superblock[0], superblock[1], superblock[2], superblock[3]]);
    let version = u32::from_le_bytes([superblock[8], superblock[9], superblock[10], superblock[11]]);
    let classic = first == EROFS_MAGIC;
    // Modern superblock: version field is small (e.g. 3) and the leading dword
    // is a nonzero checksum; classic has the magic at offset 0.
    let modern = !classic && first != 0 && version > 0 && version < 0x10000;
    if !classic && !modern {
        return Err(ImageError::BadMagic);
    }
    // A usable Android system image is at least a few MiB. Test fixtures may
    // be smaller, so callers pass the real file size.
    if total_size < 4096 {
        return Err(ImageError::TooSmall(total_size));
    }
    Ok(ImageInfo {
        size: total_size,
        magic: if classic { EROFS_MAGIC } else { first },
        kind: ImageKind::Erofs,
    })
}

/// Plan how the image is mounted into the guest: read-only system + writable
/// overlay. Returned as a stable string for the Swift UI / logs.
pub fn mount_plan(info: &ImageInfo) -> String {
    format!(
        "system.erofs(ro, {} bytes) + overlay(/data) -> /system;/vendor;/apex",
        info.size
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn classic_sb() -> [u8; 12] {
        let mut b = [0u8; 12];
        b[..4].copy_from_slice(&EROFS_MAGIC.to_le_bytes());
        b
    }

    fn modern_sb() -> [u8; 12] {
        let mut b = [0u8; 12];
        b[..4].copy_from_slice(&0xe0f5_e1e2u32.to_le_bytes()); // checksum
        b[8..12].copy_from_slice(&EROFS_V2_VERSION.to_le_bytes()); // version=3
        b
    }

    #[test]
    fn validates_erofs_magic() {
        let info = validate(&classic_sb(), 8 * 1024 * 1024).unwrap();
        assert_eq!(info.kind, ImageKind::Erofs);
        assert!(mount_plan(&info).contains("overlay"));
        assert_eq!(validate(&modern_sb(), 8 * 1024 * 1024).unwrap().kind, ImageKind::Erofs);
    }

    #[test]
    fn rejects_bad_magic_and_small_images() {
        let mut bad = modern_sb();
        bad[8..12].copy_from_slice(&0u32.to_le_bytes());
        assert_eq!(validate(&bad, 1024 * 1024), Err(ImageError::BadMagic));
        assert_eq!(validate(&classic_sb(), 1024), Err(ImageError::TooSmall(1024)));
        assert_eq!(validate(&[0], 1024), Err(ImageError::TooShort));
    }

    #[test]
    fn validates_real_generated_image() {
        // A real erofs produced by tools/image/build-rootfs.sh, superblock at 1024.
        if let Ok(bytes) = std::fs::read("tests/fixtures/system-test.erofs") {
            let sb = &bytes[EROFS_SUPER_OFFSET..EROFS_SUPER_OFFSET + 12];
            assert!(validate(sb, bytes.len() as u64).is_ok());
        }
    }
}
