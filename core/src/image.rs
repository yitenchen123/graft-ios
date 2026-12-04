//! EROFS guest image: validation plus a read-only reader.
//!
//! `system.erofs` is the read-only Android system image (LineageOS 24). To boot
//! the guest we must do more than check a magic number: the runtime has to walk
//! the image, find `/system/bin/init`, read `libc.so` and hand their bytes to
//! the ELF loader. This module is that reader — superblock, inodes, directory
//! blocks and the uncompressed data layouts.
//!
//! Supported data layouts: `FLAT_PLAIN` and `FLAT_INLINE`. A shipped Android
//! image normally stores its files `COMPRESSED` (LZ4), which this reader
//! reports as [`ImageError::UnsupportedLayout`] instead of returning garbage;
//! compressed-layout support is the next step on the boot path.

/// EROFS superblock magic (`EROFS_SUPER_MAGIC_V1`).
pub const EROFS_MAGIC: u32 = 0xE0F5_E1E2;
/// The superblock lives at byte 1024, after the boot sector area.
pub const EROFS_SUPER_OFFSET: usize = 1024;
/// Size of the on-disk superblock we read.
pub const EROFS_SUPER_SIZE: usize = 128;

const EROFS_INODE_LAYOUT_BIT: u16 = 0x0001;
const EROFS_INODE_DATALAYOUT_SHIFT: u16 = 1;
const EROFS_INODE_DATALAYOUT_MASK: u16 = 0x0007;
const EROFS_INODE_FLAT_PLAIN: u16 = 0;
const EROFS_INODE_COMPRESSED: u16 = 1;
const EROFS_INODE_FLAT_INLINE: u16 = 2;
const EROFS_INODE_CHUNK_BASED: u16 = 4;

const EROFS_XATTR_IBODY_HEADER: usize = 12;
const EROFS_DIRENT_SIZE: usize = 12;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageError {
    TooShort,
    BadMagic,
    TooSmall(u64),
    BadSuperblock,
    BadInode,
    UnsupportedLayout(u16),
    NotADirectory,
    NotFound,
    OutOfBounds,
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

/// Validate an EROFS superblock. `superblock` is the 128 bytes at file offset
/// 1024; `total_size` is the whole file size.
pub fn validate(superblock: &[u8], total_size: u64) -> Result<ImageInfo, ImageError> {
    if superblock.len() < 16 {
        return Err(ImageError::TooShort);
    }
    let magic = u32::from_le_bytes([superblock[0], superblock[1], superblock[2], superblock[3]]);
    if magic != EROFS_MAGIC {
        return Err(ImageError::BadMagic);
    }
    if total_size < 4096 {
        return Err(ImageError::TooSmall(total_size));
    }
    let blkszbits = superblock[12] as u32;
    if !(9..=16).contains(&blkszbits) {
        return Err(ImageError::BadSuperblock);
    }
    Ok(ImageInfo {
        size: total_size,
        magic,
        kind: ImageKind::Erofs,
        block_size: 1 << blkszbits,
        root_nid: u16::from_le_bytes([superblock[14], superblock[15]]),
        inodes: u64::from_le_bytes(superblock[16..24].try_into().unwrap()),
    })
}

/// Plan how the image is mounted into the guest: read-only system + writable
/// overlay. Returned as a stable string for the Swift UI / logs.
pub fn mount_plan(info: &ImageInfo) -> String {
    format!(
        "system.erofs(ro, {} bytes, {} inodes) + overlay(/data) -> /system;/vendor;/apex",
        info.size, info.inodes
    )
}

/// One directory entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dirent {
    pub nid: u64,
    pub name: String,
    pub file_type: u8,
}

/// One inode, with everything needed to read its data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Inode {
    pub nid: u64,
    pub datalayout: u16,
    pub mode: u16,
    pub size: u64,
    /// `raw_blkaddr` for the flat layouts.
    pub blkaddr: u32,
    pub ino: u32,
    /// Offset of the inode itself in the image.
    pub offset: usize,
    /// Offset of the inline tail (FLAT_INLINE only).
    pub inline_offset: usize,
    pub inode_size: usize,
}

impl Inode {
    pub fn is_dir(&self) -> bool {
        self.mode & 0o170000 == 0o040000
    }

    pub fn is_reg(&self) -> bool {
        self.mode & 0o170000 == 0o100000
    }

    pub fn is_symlink(&self) -> bool {
        self.mode & 0o170000 == 0o120000
    }
}

/// A read-only view over an EROFS image held in memory.
pub struct Erofs<'a> {
    data: &'a [u8],
    info: ImageInfo,
    block_size: usize,
    meta_offset: usize,
}

impl<'a> Erofs<'a> {
    pub fn open(data: &'a [u8]) -> Result<Self, ImageError> {
        if data.len() < EROFS_SUPER_OFFSET + EROFS_SUPER_SIZE {
            return Err(ImageError::TooShort);
        }
        let sb = &data[EROFS_SUPER_OFFSET..EROFS_SUPER_OFFSET + EROFS_SUPER_SIZE];
        let info = validate(sb, data.len() as u64)?;
        let meta_blkaddr = u32::from_le_bytes([sb[40], sb[41], sb[42], sb[43]]) as usize;
        let block_size = info.block_size as usize;
        Ok(Erofs {
            data,
            info,
            block_size,
            meta_offset: meta_blkaddr * block_size,
        })
    }

    pub fn info(&self) -> &ImageInfo {
        &self.info
    }

    fn inode_offset(&self, nid: u64) -> Result<usize, ImageError> {
        let offset = self
            .meta_offset
            .checked_add(nid as usize * 32)
            .ok_or(ImageError::BadInode)?;
        if offset + 32 > self.data.len() {
            return Err(ImageError::OutOfBounds);
        }
        Ok(offset)
    }

    fn u16(&self, at: usize) -> Result<u16, ImageError> {
        let b = self.data.get(at..at + 2).ok_or(ImageError::OutOfBounds)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }

    fn u32(&self, at: usize) -> Result<u32, ImageError> {
        let b = self.data.get(at..at + 4).ok_or(ImageError::OutOfBounds)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn u64(&self, at: usize) -> Result<u64, ImageError> {
        let b = self.data.get(at..at + 8).ok_or(ImageError::OutOfBounds)?;
        Ok(u64::from_le_bytes(b.try_into().unwrap()))
    }

    /// Read one inode by its node id.
    pub fn inode(&self, nid: u64) -> Result<Inode, ImageError> {
        let offset = self.inode_offset(nid)?;
        let format = self.u16(offset)?;
        let xattr_icount = self.u16(offset + 2)?;
        let mode = self.u16(offset + 4)?;
        let extended = format & EROFS_INODE_LAYOUT_BIT != 0;
        let inode_size = if extended { 64 } else { 32 };
        if offset + inode_size > self.data.len() {
            return Err(ImageError::OutOfBounds);
        }
        let (size, blkaddr, ino) = if extended {
            (
                self.u64(offset + 8)?,
                self.u32(offset + 16)?,
                self.u32(offset + 20)?,
            )
        } else {
            (
                self.u32(offset + 8)? as u64,
                self.u32(offset + 16)?,
                self.u32(offset + 20)?,
            )
        };
        let xattr_size = if xattr_icount == 0 {
            0
        } else {
            EROFS_XATTR_IBODY_HEADER + xattr_icount as usize * 4
        };
        let datalayout = (format >> EROFS_INODE_DATALAYOUT_SHIFT) & EROFS_INODE_DATALAYOUT_MASK;
        Ok(Inode {
            nid,
            datalayout,
            mode,
            size,
            blkaddr,
            ino,
            offset,
            inline_offset: offset + inode_size + xattr_size,
            inode_size,
        })
    }

    pub fn root(&self) -> Result<Inode, ImageError> {
        self.inode(self.info.root_nid as u64)
    }

    /// Read an inode's whole content.
    pub fn read(&self, inode: &Inode) -> Result<Vec<u8>, ImageError> {
        let size = inode.size as usize;
        match inode.datalayout {
            EROFS_INODE_FLAT_PLAIN => {
                let start = inode.blkaddr as usize * self.block_size;
                self.data
                    .get(start..start + size)
                    .map(|b| b.to_vec())
                    .ok_or(ImageError::OutOfBounds)
            }
            EROFS_INODE_FLAT_INLINE => {
                let tail = size % self.block_size;
                let head = size - tail;
                let mut out = Vec::with_capacity(size);
                if head > 0 {
                    let start = inode.blkaddr as usize * self.block_size;
                    let block = self
                        .data
                        .get(start..start + head)
                        .ok_or(ImageError::OutOfBounds)?;
                    out.extend_from_slice(block);
                }
                if tail > 0 {
                    let inline = self
                        .data
                        .get(inode.inline_offset..inode.inline_offset + tail)
                        .ok_or(ImageError::OutOfBounds)?;
                    out.extend_from_slice(inline);
                }
                Ok(out)
            }
            EROFS_INODE_COMPRESSED | EROFS_INODE_CHUNK_BASED => {
                Err(ImageError::UnsupportedLayout(inode.datalayout))
            }
            other => Err(ImageError::UnsupportedLayout(other)),
        }
    }

    /// List a directory's entries.
    pub fn read_dir(&self, inode: &Inode) -> Result<Vec<Dirent>, ImageError> {
        if !inode.is_dir() {
            return Err(ImageError::NotADirectory);
        }
        let data = self.read(inode)?;
        let mut out = Vec::new();
        let mut block_start = 0usize;
        while block_start + EROFS_DIRENT_SIZE <= data.len() {
            let block_end = (block_start + self.block_size).min(data.len());
            let block = &data[block_start..block_end];
            let first_nameoff = u16::from_le_bytes([block[8], block[9]]) as usize;
            if first_nameoff < EROFS_DIRENT_SIZE || first_nameoff > block.len() {
                break;
            }
            let count = first_nameoff / EROFS_DIRENT_SIZE;
            for i in 0..count {
                let at = i * EROFS_DIRENT_SIZE;
                if at + EROFS_DIRENT_SIZE > block.len() {
                    break;
                }
                let nid = u64::from_le_bytes(block[at..at + 8].try_into().unwrap());
                let nameoff =
                    u16::from_le_bytes([block[at + 8], block[at + 9]]) as usize;
                let file_type = block[at + 10];
                let name_end = if i + 1 < count {
                    let next = (i + 1) * EROFS_DIRENT_SIZE;
                    if next + EROFS_DIRENT_SIZE > block.len() {
                        block.len()
                    } else {
                        u16::from_le_bytes([block[next + 8], block[next + 9]]) as usize
                    }
                } else {
                    block.len()
                };
                if nameoff > name_end || name_end > block.len() {
                    continue;
                }
                let raw = &block[nameoff..name_end];
                let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
                out.push(Dirent {
                    nid,
                    name: String::from_utf8_lossy(&raw[..end]).into_owned(),
                    file_type,
                });
            }
            block_start += self.block_size;
        }
        Ok(out)
    }

    /// Resolve a `/`-separated path to an inode.
    pub fn lookup(&self, path: &str) -> Result<Inode, ImageError> {
        let mut inode = self.root()?;
        for part in path.split('/').filter(|p| !p.is_empty() && *p != ".") {
            if part == ".." {
                return Err(ImageError::NotFound);
            }
            let entries = self.read_dir(&inode)?;
            let found = entries
                .iter()
                .find(|e| e.name == part)
                .ok_or(ImageError::NotFound)?;
            inode = self.inode(found.nid)?;
        }
        Ok(inode)
    }

    /// Read a whole file by path.
    pub fn read_file(&self, path: &str) -> Result<Vec<u8>, ImageError> {
        let inode = self.lookup(path)?;
        self.read(&inode)
    }

    /// List a directory by path, without the `.` and `..` entries EROFS stores.
    pub fn list(&self, path: &str) -> Result<Vec<String>, ImageError> {
        let inode = if path.is_empty() || path == "/" {
            self.root()?
        } else {
            self.lookup(path)?
        };
        Ok(self
            .read_dir(&inode)?
            .into_iter()
            .map(|e| e.name)
            .filter(|n| n != "." && n != "..")
            .collect())
    }

    /// Whether a path exists.
    pub fn exists(&self, path: &str) -> bool {
        self.lookup(path).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn superblock(magic: u32, blkszbits: u8, root_nid: u16, inos: u64) -> [u8; EROFS_SUPER_SIZE] {
        let mut b = [0u8; EROFS_SUPER_SIZE];
        b[0..4].copy_from_slice(&magic.to_le_bytes());
        b[12] = blkszbits;
        b[14..16].copy_from_slice(&root_nid.to_le_bytes());
        b[16..24].copy_from_slice(&inos.to_le_bytes());
        b
    }

    #[test]
    fn validates_the_real_magic() {
        let sb = superblock(EROFS_MAGIC, 12, 36, 8);
        let info = validate(&sb, 8 * 1024 * 1024).unwrap();
        assert_eq!(info.kind, ImageKind::Erofs);
        assert_eq!(info.block_size, 4096);
        assert_eq!(info.root_nid, 36);
        assert!(mount_plan(&info).contains("overlay"));
    }

    #[test]
    fn rejects_a_wrong_magic_and_small_images() {
        // 0xE05F2447 is not an EROFS magic; an image claiming it must fail.
        let bogus = superblock(0xE05F_2447, 12, 36, 8);
        assert_eq!(validate(&bogus, 1024 * 1024), Err(ImageError::BadMagic));
        let sb = superblock(EROFS_MAGIC, 12, 36, 8);
        assert_eq!(validate(&sb, 1024), Err(ImageError::TooSmall(1024)));
        assert_eq!(validate(&sb[..4], 1024 * 1024), Err(ImageError::TooShort));
        let bad_block = superblock(EROFS_MAGIC, 3, 36, 8);
        assert_eq!(
            validate(&bad_block, 1024 * 1024),
            Err(ImageError::BadSuperblock)
        );
    }

    #[test]
    fn reads_the_real_fixture_image() {
        let bytes = std::fs::read("tests/fixtures/system-test.erofs")
            .expect("fixture image must exist");
        let fs = Erofs::open(&bytes).expect("fixture must open");
        assert_eq!(fs.info().block_size, 4096);
        let root = fs.root().expect("root inode");
        assert!(root.is_dir(), "root must be a directory");
        let names = fs.list("/").expect("root listing");
        assert!(!names.is_empty(), "root must not be empty");
        // Every entry resolves to an inode we can read.
        for name in &names {
            let inode = fs.lookup(&format!("/{name}")).expect("entry must resolve");
            if inode.is_dir() {
                let _ = fs.read_dir(&inode).expect("sub-directory must list");
            } else {
                let data = fs.read(&inode).expect("file must read");
                assert_eq!(data.len() as u64, inode.size);
            }
        }
    }

    #[test]
    fn reads_the_bundled_image() {
        // The image baked into the IPA must pass the same reader a real
        // LineageOS image goes through.
        let path = "../app/Graft/Resources/system.erofs";
        let bytes = std::fs::read(path)
            .unwrap_or_else(|e| panic!("bundled image missing at {path}: {e}"));
        let fs = Erofs::open(&bytes).expect("bundled image must open");
        let names = fs.list("/").expect("root listing");
        assert!(names.iter().any(|n| n == "system"), "expected /system, got {names:?}");
        assert!(fs.exists("/system/bin"), "expected /system/bin");
    }

    #[test]
    fn reports_missing_paths_and_non_directories() {
        let bytes = std::fs::read("tests/fixtures/system-test.erofs").unwrap();
        let fs = Erofs::open(&bytes).unwrap();
        assert_eq!(fs.lookup("/definitely-missing").unwrap_err(), ImageError::NotFound);
        assert!(!fs.exists("/definitely-missing"));
        if let Ok(file) = fs.lookup("/system/build.prop") {
            if file.is_reg() {
                assert_eq!(fs.read_dir(&file).unwrap_err(), ImageError::NotADirectory);
            }
        }
    }

    #[test]
    fn rejects_a_truncated_image() {
        let bytes = std::fs::read("tests/fixtures/system-test.erofs").unwrap();
        assert!(matches!(
            Erofs::open(&bytes[..512]),
            Err(ImageError::TooShort)
        ));
    }
}
