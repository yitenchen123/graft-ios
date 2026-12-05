//! Android guest image access (EROFS read-only filesystem).
//!
//! `system.erofs` is the read-only Android system image. To boot a guest the
//! runtime must do more than check a magic number: it has to read files out of
//! the image (`/system/bin/init`, `build.prop`, native libraries). This module
//! implements the on-disk EROFS structures needed for that:
//!
//! - superblock at byte 1024 (magic `0xE0F5E1E2`, `blkszbits`, `root_nid`,
//!   `inos`, `meta_blkaddr`);
//! - compact (32 B) and extended (64 B) inodes;
//! - `FLAT_PLAIN` (layout 0) and `FLAT_INLINE` (layout 2) file data;
//! - single-block directories (`erofs_dirent`, 12 B, names packed at the end).
//!
//! Compressed (layout 1) and chunk-based (layout 4) data are reported as
//! [`ImageError::UnsupportedLayout`] rather than silently misread: a real AOSP
//! image uses them, and pretending would be worse than failing honestly.

/// EROFS filesystem magic (`EROFS_SUPER_MAGIC_V1`).
pub const EROFS_MAGIC: u32 = 0xE0F5_E1E2;
/// EROFS superblock lives at byte 1024 of the image.
pub const EROFS_SUPER_OFFSET: usize = 1024;
/// Size of the EROFS superblock on disk.
pub const EROFS_SUPER_SIZE: usize = 128;
/// The inode data-layout lives in bits 1..3 of `i_format`.
pub const EROFS_INODE_DATALAYOUT_SHIFT: u32 = 1;
/// Compact inode size on disk.
pub const EROFS_INODE_COMPACT_SIZE: usize = 32;
/// Extended inode size on disk (bit 0 of `i_format` set).
pub const EROFS_INODE_EXTENDED_SIZE: usize = 64;
/// `struct erofs_dirent` size.
pub const EROFS_DIRENT_SIZE: usize = 12;
/// Root `nid` field offset within the superblock.
const SB_BLKSZBITS: usize = 12;
const SB_ROOT_NID: usize = 14;
const SB_INOS: usize = 16;
const SB_META_BLKADDR: usize = 40;

/// `EROFS_INODE_FLAT_PLAIN`.
pub const LAYOUT_FLAT_PLAIN: u8 = 0;
/// `EROFS_INODE_FLAT_COMPRESSION`.
pub const LAYOUT_COMPRESSED: u8 = 1;
/// `EROFS_INODE_FLAT_INLINE`.
pub const LAYOUT_FLAT_INLINE: u8 = 2;
/// `EROFS_INODE_CHUNK_BASED`.
pub const LAYOUT_CHUNK_BASED: u8 = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageError {
    TooShort,
    BadMagic,
    BadBlockSize,
    TooSmall(u64),
    /// A field points outside the image. The `&'static str` names the field.
    OutOfBounds(&'static str),
    BadInode(u16),
    NotFound,
    NotDirectory,
    /// The inode uses a data layout this reader does not decode yet.
    UnsupportedLayout(u8),
}

/// Validated image descriptor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageInfo {
    pub size: u64,
    pub magic: u32,
    pub kind: ImageKind,
    pub block_size: u32,
    pub root_nid: u16,
    pub inodes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageKind {
    Erofs,
}

fn rd_u16(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([b[off], b[off + 1]])
}
fn rd_u32(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}
fn rd_u64(b: &[u8], off: usize) -> u64 {
    let mut v = [0u8; 8];
    v.copy_from_slice(&b[off..off + 8]);
    u64::from_le_bytes(v)
}

/// Validate an EROFS superblock. `superblock` must be the bytes at file
/// offset 1024 and at least 13 bytes long; callers normally pass the whole
/// 128-byte superblock.
pub fn validate(superblock: &[u8], total_size: u64) -> Result<ImageInfo, ImageError> {
    if superblock.len() < 13 {
        return Err(ImageError::TooShort);
    }
    let magic = rd_u32(superblock, 0);
    if magic != EROFS_MAGIC {
        return Err(ImageError::BadMagic);
    }
    let blkszbits = superblock[SB_BLKSZBITS];
    if !(9..=16).contains(&blkszbits) {
        return Err(ImageError::BadBlockSize);
    }
    if total_size < 4096 {
        return Err(ImageError::TooSmall(total_size));
    }
    Ok(ImageInfo {
        size: total_size,
        magic,
        kind: ImageKind::Erofs,
        block_size: 1 << blkszbits,
        root_nid: if superblock.len() >= SB_ROOT_NID + 2 {
            rd_u16(superblock, SB_ROOT_NID)
        } else {
            0
        },
        inodes: if superblock.len() >= SB_INOS + 8 {
            rd_u64(superblock, SB_INOS)
        } else {
            0
        },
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

/// One inode, decoded from its on-disk form.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Inode {
    pub nid: u16,
    pub format: u16,
    pub layout: u8,
    pub mode: u16,
    pub size: u64,
    /// For `FLAT_PLAIN`, the start block of the data.
    pub raw_blkaddr: u32,
    /// Byte offset of the inode within the image (inline data follows it).
    pub offset: usize,
    /// Byte length of the on-disk inode (32 or 64).
    pub inode_size: usize,
}

impl Inode {
    pub fn is_dir(&self) -> bool {
        self.mode & 0o170000 == 0o040000
    }
    pub fn is_file(&self) -> bool {
        self.mode & 0o170000 == 0o100000
    }
}

/// One directory entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntry {
    pub name: String,
    pub nid: u16,
    pub file_type: u8,
}

/// A read-only EROFS image backed by an in-memory byte slice.
pub struct Erofs<'a> {
    data: &'a [u8],
    block_size: usize,
    meta_blkaddr: usize,
    root_nid: u16,
    inodes: u64,
}

impl<'a> Erofs<'a> {
    /// Open an image, validating the superblock.
    pub fn open(data: &'a [u8]) -> Result<Self, ImageError> {
        let start = EROFS_SUPER_OFFSET;
        let end = start + EROFS_SUPER_SIZE;
        if data.len() < end {
            return Err(ImageError::TooShort);
        }
        let sb = &data[start..end];
        let info = validate(sb, data.len() as u64)?;
        let meta_blkaddr = rd_u32(sb, SB_META_BLKADDR) as usize;
        let block_size = info.block_size as usize;
        // Inode 0 lives at meta_blkaddr*block_size; inode n at n*32 bytes
        // after that. Reject metadata pointing outside the image up front.
        let meta_off = meta_blkaddr
            .checked_mul(block_size)
            .ok_or(ImageError::OutOfBounds("meta_blkaddr"))?;
        if meta_off > data.len() {
            return Err(ImageError::OutOfBounds("meta_blkaddr"));
        }
        Ok(Self {
            data,
            block_size,
            meta_blkaddr,
            root_nid: info.root_nid,
            inodes: info.inodes,
        })
    }

    pub fn block_size(&self) -> usize {
        self.block_size
    }
    pub fn root_nid(&self) -> u16 {
        self.root_nid
    }
    pub fn inode_count(&self) -> u64 {
        self.inodes
    }

    /// Byte offset of an inode's 32-byte slot.
    ///
    /// EROFS `nid`s are block-relative slot indices, not dense inode numbers
    /// (the root's nid can be far larger than `s_inos`), so only the resulting
    /// offset is bounds-checked.
    fn inode_slot(&self, nid: u16) -> Result<usize, ImageError> {
        let off = self
            .meta_blkaddr
            .checked_mul(self.block_size)
            .and_then(|m| m.checked_add(nid as usize * EROFS_INODE_COMPACT_SIZE))
            .ok_or(ImageError::BadInode(nid))?;
        if off + EROFS_INODE_COMPACT_SIZE > self.data.len() {
            return Err(ImageError::BadInode(nid));
        }
        Ok(off)
    }

    /// Decode an inode by `nid`.
    pub fn inode(&self, nid: u16) -> Result<Inode, ImageError> {
        let off = self.inode_slot(nid)?;
        let format = rd_u16(self.data, off);
        let extended = format & 1 == 1;
        let layout = ((format >> EROFS_INODE_DATALAYOUT_SHIFT) & 0x7) as u8;
        let mode = rd_u16(self.data, off + 4);
        let inode_size = if extended {
            EROFS_INODE_EXTENDED_SIZE
        } else {
            EROFS_INODE_COMPACT_SIZE
        };
        if off + inode_size > self.data.len() {
            return Err(ImageError::BadInode(nid));
        }
        // Compact: i_size is u32 at +8. Extended: u64 at +8.
        let size = if extended {
            rd_u64(self.data, off + 8)
        } else {
            rd_u32(self.data, off + 8) as u64
        };
        // i_u (union) occupies +16 in both forms; for FLAT_PLAIN it is the
        // start block of the file data.
        let raw_blkaddr = rd_u32(self.data, off + 16);
        Ok(Inode {
            nid,
            format,
            layout,
            mode,
            size,
            raw_blkaddr,
            offset: off,
            inode_size,
        })
    }

    /// Read a file's bytes. Only `FLAT_PLAIN` and `FLAT_INLINE` are decoded.
    pub fn read_data(&self, inode: &Inode) -> Result<Vec<u8>, ImageError> {
        let len = usize::try_from(inode.size)
            .map_err(|_| ImageError::OutOfBounds("i_size"))?;
        let start = match inode.layout {
            LAYOUT_FLAT_PLAIN => (inode.raw_blkaddr as usize)
                .checked_mul(self.block_size)
                .ok_or(ImageError::OutOfBounds("raw_blkaddr"))?,
            LAYOUT_FLAT_INLINE => inode
                .offset
                .checked_add(inode.inode_size)
                .ok_or(ImageError::OutOfBounds("inline data"))?,
            other => return Err(ImageError::UnsupportedLayout(other)),
        };
        let end = start
            .checked_add(len)
            .ok_or(ImageError::OutOfBounds("data"))?;
        if end > self.data.len() {
            return Err(ImageError::OutOfBounds("data"));
        }
        Ok(self.data[start..end].to_vec())
    }

    /// List a directory's entries (excluding `.` and `..`).
    pub fn read_dir(&self, inode: &Inode) -> Result<Vec<DirEntry>, ImageError> {
        if !inode.is_dir() {
            return Err(ImageError::NotDirectory);
        }
        let data = self.read_data(inode)?;
        Ok(parse_dir_block(&data))
    }

    /// Resolve an absolute path (`/system/bin/init`) to an inode.
    pub fn lookup(&self, path: &str) -> Result<Inode, ImageError> {
        let mut current = self.inode(self.root_nid)?;
        for component in path.split('/').filter(|c| !c.is_empty()) {
            if component == "." {
                continue;
            }
            if component == ".." {
                return Err(ImageError::NotFound);
            }
            let entries = self.read_dir(&current)?;
            let entry = entries
                .iter()
                .find(|e| e.name == component)
                .ok_or(ImageError::NotFound)?;
            current = self.inode(entry.nid)?;
        }
        Ok(current)
    }

    /// Read a whole file by absolute path.
    pub fn read_path(&self, path: &str) -> Result<Vec<u8>, ImageError> {
        let inode = self.lookup(path)?;
        if inode.is_dir() {
            return Err(ImageError::NotDirectory);
        }
        self.read_data(&inode)
    }

    /// True when `path` resolves to any inode.
    pub fn exists(&self, path: &str) -> bool {
        self.lookup(path).is_ok()
    }
}

/// Parse one directory block. EROFS packs fixed 12-byte dirents at the start
/// and the NUL-free names after them; entry `i`'s name runs from `nameoff[i]`
/// to `nameoff[i+1]` (or the end of the block for the last entry).
fn parse_dir_block(data: &[u8]) -> Vec<DirEntry> {
    if data.len() < EROFS_DIRENT_SIZE {
        return Vec::new();
    }
    let first_nameoff = rd_u16(data, 8) as usize;
    // The name area starts at the first entry's nameoff, so the number of
    // dirents is exactly `first_nameoff / 12`. Reject nonsense instead of
    // reading arbitrary bytes as names.
    if first_nameoff < EROFS_DIRENT_SIZE
        || first_nameoff % EROFS_DIRENT_SIZE != 0
        || first_nameoff > data.len()
    {
        return Vec::new();
    }
    let count = first_nameoff / EROFS_DIRENT_SIZE;
    let mut out = Vec::new();
    for i in 0..count {
        let base = i * EROFS_DIRENT_SIZE;
        if base + EROFS_DIRENT_SIZE > data.len() {
            break;
        }
        let nid64 = rd_u64(data, base);
        let nameoff = rd_u16(data, base + 8) as usize;
        let file_type = data[base + 10];
        let name_end = if i + 1 < count {
            rd_u16(data, (i + 1) * EROFS_DIRENT_SIZE + 8) as usize
        } else {
            data.len()
        };
        if nameoff < first_nameoff || nameoff > data.len() || name_end < nameoff || name_end > data.len()
        {
            continue;
        }
        let raw = &data[nameoff..name_end];
        let name_bytes = raw.split(|&b| b == 0).next().unwrap_or(&[]);
        if let Ok(name) = std::str::from_utf8(name_bytes) {
            if name == "." || name == ".." {
                continue;
            }
            out.push(DirEntry {
                name: name.to_string(),
                nid: nid64 as u16,
                file_type,
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The bundled real EROFS fixture (produced by mkfs.erofs) has this tree:
    ///   /system/bin/hello   (a real AArch64 ELF)
    ///   /system/bin/sh
    ///   /system/build.prop
    ///   /system/framework, /system/lib64
    fn fixture() -> Vec<u8> {
        std::fs::read("tests/fixtures/system-test.erofs")
            .expect("missing tests/fixtures/system-test.erofs")
    }

    fn classic_sb() -> [u8; 16] {
        let mut b = [0u8; 16];
        b[..4].copy_from_slice(&EROFS_MAGIC.to_le_bytes());
        b[SB_BLKSZBITS] = 12; // 4096-byte blocks
        b
    }

    #[test]
    fn validates_erofs_magic() {
        let info = validate(&classic_sb(), 8 * 1024 * 1024).unwrap();
        assert_eq!(info.kind, ImageKind::Erofs);
        assert_eq!(info.block_size, 4096);
        assert!(mount_plan(&info).contains("overlay"));
    }

    #[test]
    fn rejects_bad_magic_blocksize_and_small_images() {
        let mut bad = classic_sb();
        bad[..4].copy_from_slice(&0xE05F_2447u32.to_le_bytes());
        assert_eq!(validate(&bad, 1024 * 1024), Err(ImageError::BadMagic));
        let mut bad_bs = classic_sb();
        bad_bs[SB_BLKSZBITS] = 3; // 8 bytes: impossible
        assert_eq!(validate(&bad_bs, 1024 * 1024), Err(ImageError::BadBlockSize));
        assert_eq!(validate(&classic_sb(), 1024), Err(ImageError::TooSmall(1024)));
        assert_eq!(validate(&[0; 4], 1024 * 1024), Err(ImageError::TooShort));
    }

    #[test]
    fn opens_the_real_fixture_superblock() {
        let bytes = fixture();
        let fs = Erofs::open(&bytes).unwrap();
        assert_eq!(fs.block_size(), 4096);
        assert_eq!(fs.root_nid(), 36);
        assert_eq!(fs.inode_count(), 8);
    }

    #[test]
    fn lists_root_and_descends_into_system() {
        let bytes = fixture();
        let fs = Erofs::open(&bytes).unwrap();
        let root = fs.inode(fs.root_nid()).unwrap();
        assert!(root.is_dir());
        let names: Vec<_> = fs.read_dir(&root).unwrap().into_iter().map(|e| e.name).collect();
        assert_eq!(names, vec!["system"]);

        let system = fs.lookup("/system").unwrap();
        assert!(system.is_dir());
        let sys_names: Vec<_> =
            fs.read_dir(&system).unwrap().into_iter().map(|e| e.name).collect();
        for expected in ["bin", "build.prop", "framework", "lib64"] {
            assert!(sys_names.iter().any(|n| n == expected), "missing {expected}");
        }
    }

    #[test]
    fn reads_a_file_out_of_the_image() {
        let bytes = fixture();
        let fs = Erofs::open(&bytes).unwrap();
        let build_prop = fs.read_path("/system/build.prop").unwrap();
        let text = String::from_utf8_lossy(&build_prop);
        assert!(!text.is_empty());
        assert!(text.contains('='), "build.prop should look like key=value: {text:?}");
    }

    #[test]
    fn reads_the_guest_elf_out_of_the_image() {
        let bytes = fixture();
        let fs = Erofs::open(&bytes).unwrap();
        let hello = fs.read_path("/system/bin/hello").unwrap();
        // A real AArch64 ELF, not a placeholder: magic + machine.
        assert_eq!(&hello[..4], b"\x7fELF");
        assert_eq!(hello[4], 2, "ELF64");
        assert_eq!(u16::from_le_bytes([hello[18], hello[19]]), 183, "EM_AARCH64");
        assert!(hello.len() > 500, "unexpectedly small ELF: {}", hello.len());
    }

    #[test]
    fn missing_path_is_not_found_and_compressed_is_reported() {
        let bytes = fixture();
        let fs = Erofs::open(&bytes).unwrap();
        assert_eq!(fs.lookup("/system/bin/nope"), Err(ImageError::NotFound));
        assert!(!fs.exists("/nope"));
        // Synthesise an inode with the compressed layout to prove we fail
        // closed instead of reading garbage.
        let mut fs = Erofs::open(&bytes).unwrap();
        let root = fs.inode(fs.root_nid()).unwrap();
        fs.inodes = fs.inodes.max(root.nid as u64 + 1);
        let fake = Inode {
            layout: LAYOUT_COMPRESSED,
            ..root
        };
        assert_eq!(fs.read_data(&fake), Err(ImageError::UnsupportedLayout(LAYOUT_COMPRESSED)));
    }
}
