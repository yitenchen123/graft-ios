//! Android guest image access (EROFS read-only filesystem).
//!
//! `system.erofs` is the read-only Android system image. To boot a guest the
//! runtime must do more than check a magic number: it has to read files out of
//! the image (`/system/bin/init`, `build.prop`, native libraries). This module
//! implements the on-disk EROFS structures needed for that:
//!
//! - superblock at byte 1024 (magic `0xE0F5E1E2`, `blkszbits`, `root_nid`,
//!   `inos`, `meta_blkaddr`);
//! - compact (32 B) and extended (64 B) inodes, plus the inline xattr body that
//!   sits between an inode and its tail-packing data;
//! - `FLAT_PLAIN` (layout 0) and `FLAT_INLINE` (layout 2) file data;
//! - `z_erofs` compressed inodes (layout 1 "full" and layout 3 "compact"
//!   lcluster indexes), including big physical clusters, PLAIN (stored)
//!   clusters, holes and LZ4 physical clusters;
//! - single-block directories (`erofs_dirent`, 12 B, names packed at the end).
//!
//! Chunk-based (layout 4) data, extent-metadata compression, fragment/packed
//! inodes and non-LZ4 algorithms are reported as
//! [`ImageError::UnsupportedLayout`] / [`ImageError::UnsupportedFeature`]
//! rather than silently misread: a real AOSP image uses them, and pretending
//! would be worse than failing honestly.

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
/// `EROFS_INODE_COMPRESSED_FULL`: 8-byte lcluster index array.
pub const LAYOUT_COMPRESSED_FULL: u8 = 1;
/// `EROFS_INODE_FLAT_INLINE`.
pub const LAYOUT_FLAT_INLINE: u8 = 2;
/// `EROFS_INODE_COMPRESSED_COMPACT`: bit-packed lcluster indexes.
pub const LAYOUT_COMPRESSED_COMPACT: u8 = 3;
/// `EROFS_INODE_CHUNK_BASED`.
pub const LAYOUT_CHUNK_BASED: u8 = 4;

/// `Z_EROFS_COMPRESSION_LZ4`.
pub const Z_ALGO_LZ4: u8 = 0;

/// lcluster types stored in the low two bits of an index entry.
const LCLUSTER_PLAIN: u8 = 0;
const LCLUSTER_HEAD1: u8 = 1;
const LCLUSTER_NONHEAD: u8 = 2;
const LCLUSTER_HEAD2: u8 = 3;

/// `Z_EROFS_ADVISE_*` bits in the per-inode map header.
const ADVISE_COMPACTED_2B: u16 = 0x0001;
const ADVISE_EXTENTS: u16 = 0x0001;
const ADVISE_BIG_PCLUSTER_1: u16 = 0x0002;
const ADVISE_BIG_PCLUSTER_2: u16 = 0x0004;
const ADVISE_INLINE_PCLUSTER: u16 = 0x0008;
const ADVISE_INTERLACED_PCLUSTER: u16 = 0x0010;
const ADVISE_FRAGMENT_PCLUSTER: u16 = 0x0020;
/// Bit 7 of `h_clusterbits`: the whole file lives in the packed inode.
const FRAGMENT_INODE_BIT: u8 = 7;

/// `Z_EROFS_LI_*` bits inside a non-compact index entry.
const LI_TYPE_MASK: u16 = 0x0003;
const LI_HOLE: u16 = 1 << 14;
const LI_D0_CBLKCNT: u16 = 1 << 11;
/// Same flag as encoded in a compacted index entry.
const COMPACT_D0_CBLKCNT: u32 = 1 << 11;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageError {
    TooShort,
    BadMagic,
    BadBlockSize,
    TooSmall(u64),
    /// A field points outside the image. The `&'static str` names the field.
    OutOfBounds(&'static str),
    BadInode(u64),
    NotFound,
    NotDirectory,
    /// The inode uses a data layout this reader does not decode yet.
    UnsupportedLayout(u8),
    /// A z_erofs feature this reader does not implement (named).
    UnsupportedFeature(&'static str),
    /// The compression metadata is self-inconsistent.
    Corrupt(&'static str),
    /// A physical cluster failed to decompress.
    Decompress(&'static str),
}

/// Validated image descriptor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageInfo {
    pub size: u64,
    pub magic: u32,
    pub kind: ImageKind,
    pub block_size: u32,
    pub root_nid: u64,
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
            rd_u16(superblock, SB_ROOT_NID) as u64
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
    pub nid: u64,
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
    /// Byte length of the inline xattr body that follows the inode and
    /// precedes any inline / tail-packed data.
    pub xattr_isize: usize,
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
    pub nid: u64,
    pub file_type: u8,
}

/// Decoded `z_erofs_map_header` of a compressed inode.
#[derive(Debug, Clone, Copy)]
struct ZHeader {
    advise: u16,
    /// `true` for layout 3 (bit-packed index), `false` for layout 1 (full).
    compact: bool,
    lclusterbits: u32,
    /// Algorithm for HEAD1 and HEAD2 lclusters respectively.
    algo: [u8; 2],
}

impl ZHeader {
    /// Either big-pcluster flavour is enabled for this inode.
    fn big_any(&self) -> bool {
        self.advise & (ADVISE_BIG_PCLUSTER_1 | ADVISE_BIG_PCLUSTER_2) != 0
    }
    /// The compact index only honours `BIG_PCLUSTER_1`.
    fn big1(&self) -> bool {
        self.advise & ADVISE_BIG_PCLUSTER_1 != 0
    }
    /// Which big-pcluster bit applies to a head lcluster of this type.
    fn big_for(&self, headtype: u8) -> bool {
        if headtype == LCLUSTER_HEAD1 {
            self.advise & ADVISE_BIG_PCLUSTER_1 != 0
        } else {
            self.advise & ADVISE_BIG_PCLUSTER_2 != 0
        }
    }
}

/// One decoded lcluster index entry.
#[derive(Debug, Clone, Copy)]
struct LCluster {
    ltype: u8,
    clusterofs: u32,
    /// Physical block of the head lcluster (0 for NONHEAD).
    pblk: u32,
    /// Number of lclusters to the head for NONHEAD entries.
    #[allow(dead_code)]
    delta0: u32,
    /// Physical block count, when the entry carries `D0_CBLKCNT`.
    cblks: Option<u32>,
    /// Sparse hole: the logical range reads as zeroes.
    hole: bool,
}

/// A read-only EROFS image backed by an in-memory byte slice.
pub struct Erofs<'a> {
    data: &'a [u8],
    block_size: usize,
    meta_blkaddr: usize,
    root_nid: u64,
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
    pub fn root_nid(&self) -> u64 {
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
    fn inode_slot(&self, nid: u64) -> Result<usize, ImageError> {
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
    pub fn inode(&self, nid: u64) -> Result<Inode, ImageError> {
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
        // i_xattr_icount lives at +2; the shared xattr body is 12 bytes plus
        // 4 bytes per extra entry.
        let icount = rd_u16(self.data, off + 2) as usize;
        let xattr_isize = if icount == 0 { 0 } else { 12 + 4 * (icount - 1) };
        Ok(Inode {
            nid,
            format,
            layout,
            mode,
            size,
            raw_blkaddr,
            offset: off,
            inode_size,
            xattr_isize,
        })
    }

    /// Read a file's bytes. `FLAT_PLAIN`, `FLAT_INLINE` and both z_erofs
    /// compressed layouts are decoded.
    pub fn read_data(&self, inode: &Inode) -> Result<Vec<u8>, ImageError> {
        let len = usize::try_from(inode.size)
            .map_err(|_| ImageError::OutOfBounds("i_size"))?;
        match inode.layout {
            LAYOUT_COMPRESSED_FULL | LAYOUT_COMPRESSED_COMPACT => {
                return self.read_compressed(inode);
            }
            LAYOUT_FLAT_PLAIN => {
                let start = (inode.raw_blkaddr as usize)
                    .checked_mul(self.block_size)
                    .ok_or(ImageError::OutOfBounds("raw_blkaddr"))?;
                let end = start
                    .checked_add(len)
                    .ok_or(ImageError::OutOfBounds("data"))?;
                if end > self.data.len() {
                    return Err(ImageError::OutOfBounds("data"));
                }
                return Ok(self.data[start..end].to_vec());
            }
            LAYOUT_FLAT_INLINE => {
                // Only the *last*, partial block is tail-packed after the
                // inode; everything before it lives in whole blocks starting
                // at `raw_blkaddr`.
                let blksz = self.block_size;
                let flat = len & !(blksz - 1);
                let tail = len - flat;
                let mut out = vec![0u8; len];
                if flat > 0 {
                    let start = (inode.raw_blkaddr as usize)
                        .checked_mul(blksz)
                        .ok_or(ImageError::OutOfBounds("raw_blkaddr"))?;
                    let end = start
                        .checked_add(flat)
                        .ok_or(ImageError::OutOfBounds("data"))?;
                    if end > self.data.len() {
                        return Err(ImageError::OutOfBounds("data"));
                    }
                    out[..flat].copy_from_slice(&self.data[start..end]);
                }
                if tail > 0 {
                    let start = inode
                        .offset
                        .checked_add(inode.inode_size)
                        .and_then(|o| o.checked_add(inode.xattr_isize))
                        .ok_or(ImageError::OutOfBounds("inline data"))?;
                    let end = start
                        .checked_add(tail)
                        .ok_or(ImageError::OutOfBounds("inline data"))?;
                    if end > self.data.len() {
                        return Err(ImageError::OutOfBounds("inline data"));
                    }
                    out[flat..].copy_from_slice(&self.data[start..end]);
                }
                return Ok(out);
            }
            other => return Err(ImageError::UnsupportedLayout(other)),
        }
    }

    /// Where a z_erofs inode's map header starts: the inode body, its inline
    /// xattrs, aligned up to 8 bytes.
    fn z_map_base(&self, inode: &Inode) -> Result<usize, ImageError> {
        inode
            .offset
            .checked_add(inode.inode_size)
            .and_then(|o| o.checked_add(inode.xattr_isize))
            .map(|o| (o + 7) & !7)
            .ok_or(ImageError::OutOfBounds("map header"))
    }

    /// Decode the 8-byte `z_erofs_map_header` of a compressed inode.
    fn z_header(&self, inode: &Inode) -> Result<ZHeader, ImageError> {
        let base = self.z_map_base(inode)?;
        if base + 8 > self.data.len() {
            return Err(ImageError::OutOfBounds("map header"));
        }
        let advise = rd_u16(self.data, base + 4);
        let algotype = self.data[base + 6];
        let clusterbits = self.data[base + 7];
        if clusterbits & (1 << FRAGMENT_INODE_BIT) != 0 {
            return Err(ImageError::UnsupportedFeature(
                "whole file packed into a fragment inode",
            ));
        }
        if advise & (ADVISE_INLINE_PCLUSTER | ADVISE_FRAGMENT_PCLUSTER) != 0 {
            return Err(ImageError::UnsupportedFeature(
                "inline / fragment physical cluster",
            ));
        }
        let compact = inode.layout == LAYOUT_COMPRESSED_COMPACT;
        if !compact && advise & ADVISE_EXTENTS != 0 {
            return Err(ImageError::UnsupportedFeature("extent metadata"));
        }
        let lclusterbits = (self.block_size.trailing_zeros()) + (clusterbits & 0x0f) as u32;
        if lclusterbits > 16 {
            return Err(ImageError::Corrupt("lclusterbits"));
        }
        Ok(ZHeader {
            advise,
            compact,
            lclusterbits,
            algo: [algotype & 0x0f, (algotype >> 4) & 0x0f],
        })
    }

    /// Load one lcluster index entry, in either the full (8-byte) or the
    /// bit-packed compact form.
    fn z_lcluster(
        &self,
        hdr: &ZHeader,
        map_base: usize,
        totalidx: u64,
        lcn: u64,
    ) -> Result<LCluster, ImageError> {
        if lcn >= totalidx {
            return Err(ImageError::OutOfBounds("lcluster index"));
        }
        if hdr.compact {
            self.z_lcluster_compact(hdr, map_base, totalidx, lcn)
        } else {
            self.z_lcluster_full(hdr, map_base, lcn)
        }
    }

    /// `z_erofs_load_full_lcluster`: 8 bytes per lcluster, starting 16 bytes
    /// after the aligned end of the inode (map header + one spare slot).
    fn z_lcluster_full(
        &self,
        hdr: &ZHeader,
        map_base: usize,
        lcn: u64,
    ) -> Result<LCluster, ImageError> {
        let pos = map_base
            .checked_add(16)
            .and_then(|p| p.checked_add((lcn as usize) * 8))
            .ok_or(ImageError::OutOfBounds("lcluster index"))?;
        if pos + 8 > self.data.len() {
            return Err(ImageError::OutOfBounds("lcluster index"));
        }
        let advise = rd_u16(self.data, pos);
        let ltype = (advise & LI_TYPE_MASK) as u8;
        if ltype == LCLUSTER_NONHEAD {
            let mut delta0 = rd_u16(self.data, pos + 4) as u32;
            let mut cblks = None;
            if delta0 & (LI_D0_CBLKCNT as u32) != 0 {
                if !hdr.big_any() {
                    return Err(ImageError::Corrupt("CBLKCNT without big pcluster"));
                }
                cblks = Some(delta0 & !(LI_D0_CBLKCNT as u32));
                delta0 = 1;
            }
            return Ok(LCluster {
                ltype,
                clusterofs: 1u32 << hdr.lclusterbits,
                pblk: 0,
                delta0,
                cblks,
                hole: false,
            });
        }
        let hole = advise & LI_HOLE != 0;
        Ok(LCluster {
            ltype,
            clusterofs: rd_u16(self.data, pos + 2) as u32,
            pblk: if hole { 0 } else { rd_u32(self.data, pos + 4) },
            delta0: 0,
            cblks: None,
            hole,
        })
    }

    /// `z_erofs_load_compact_lcluster`: variable-width bit-packed records,
    /// packed in groups of 2 or 16 entries, with the block address of each
    /// group stored in the last 4 bytes of the group.
    fn z_lcluster_compact(
        &self,
        hdr: &ZHeader,
        map_base: usize,
        totalidx: u64,
        lcn: u64,
    ) -> Result<LCluster, ImageError> {
        let lclusterbits = hdr.lclusterbits;
        if lclusterbits > 14 {
            return Err(ImageError::Corrupt("compact lclusterbits"));
        }
        // The compact index starts right after the map header.
        let ebase = map_base + 8;
        // The first group of 4-byte records holds fewer entries when the
        // index does not start on a 32-byte boundary.
        let compacted_4b_initial = (((32 - ebase % 32) / 4) & 7) as u64;
        let compacted_2b = if hdr.advise & ADVISE_COMPACTED_2B != 0
            && compacted_4b_initial < totalidx
        {
            (totalidx - compacted_4b_initial) / 16 * 16
        } else {
            0
        };
        let mut pos = ebase as u64;
        let mut amortizedshift = 2u32;
        let mut lcn = lcn;
        if lcn >= compacted_4b_initial {
            pos += compacted_4b_initial * 4;
            lcn -= compacted_4b_initial;
            if lcn < compacted_2b {
                amortizedshift = 1;
            } else {
                pos += compacted_2b * 2;
                lcn -= compacted_2b;
            }
        }
        pos += lcn << amortizedshift;

        // Records are 4 bytes (2 per group) or 2 bytes (16 per group); each
        // group ends with the 4-byte base block address of the group.
        let record = 1u64 << amortizedshift;
        let vcnt: u64 = if record == 4 && lclusterbits <= 14 {
            2
        } else if record == 2 && lclusterbits <= 12 {
            16
        } else {
            return Err(ImageError::Corrupt("compact index geometry"));
        };
        let group_bytes = vcnt << amortizedshift;
        let lobits = lclusterbits.max(12);
        let encodebits = ((group_bytes - 4) * 8) / vcnt;

        let bytes = pos & (group_bytes - 1);
        let in_off = (pos - bytes) as usize;
        let i = bytes >> amortizedshift;

        let decode = |idx: u64| -> Result<(u32, u8), ImageError> {
            let bit = encodebits * idx;
            let at = in_off
                .checked_add((bit / 8) as usize)
                .ok_or(ImageError::OutOfBounds("compact index"))?;
            if at + 4 > self.data.len() {
                return Err(ImageError::OutOfBounds("compact index"));
            }
            let v = rd_u32(self.data, at) >> ((bit & 7) as u32);
            Ok((v & ((1u32 << lobits) - 1), ((v >> lobits) & 3) as u8))
        };

        let (lo, ltype) = decode(i)?;
        let big = hdr.big1();

        if ltype == LCLUSTER_NONHEAD {
            let clusterofs = 1u32 << lclusterbits;
            let delta0;
            let mut cblks = None;
            if lo & COMPACT_D0_CBLKCNT != 0 {
                if !big {
                    return Err(ImageError::Corrupt("CBLKCNT without big pcluster"));
                }
                cblks = Some(lo & !COMPACT_D0_CBLKCNT);
                delta0 = 1;
            } else if i + 1 != vcnt {
                delta0 = lo;
            } else {
                // The last record of a group shares its delta with the
                // previous one, which is stored relative to it.
                let (plo, ptype) = decode(i - 1)?;
                let base = if ptype != LCLUSTER_NONHEAD {
                    0
                } else if plo & COMPACT_D0_CBLKCNT != 0 {
                    1
                } else {
                    plo
                };
                delta0 = base + 1;
            }
            return Ok(LCluster {
                ltype,
                clusterofs,
                pblk: 0,
                delta0,
                cblks,
                hole: false,
            });
        }

        let mut nblk: i64 = if big { 0 } else { 1 };
        let mut walk = i as i64;
        while walk > 0 {
            walk -= 1;
            let (dlo, dtype) = decode(walk as u64)?;
            if dtype != LCLUSTER_NONHEAD {
                nblk += 1;
                continue;
            }
            if !big {
                walk -= dlo as i64;
                if walk >= 0 {
                    nblk += 1;
                }
                continue;
            }
            if dlo & COMPACT_D0_CBLKCNT != 0 {
                walk -= 1;
                nblk += (dlo & !COMPACT_D0_CBLKCNT) as i64;
                continue;
            }
            if dlo <= 1 {
                return Err(ImageError::Corrupt("compact delta"));
            }
            walk -= dlo as i64 - 2;
        }

        let pblk_at = in_off
            .checked_add((group_bytes as usize) - 4)
            .ok_or(ImageError::OutOfBounds("compact index"))?;
        if pblk_at + 4 > self.data.len() {
            return Err(ImageError::OutOfBounds("compact index"));
        }
        let pblk = (rd_u32(self.data, pblk_at) as i64 + nblk) as u32;
        Ok(LCluster {
            ltype,
            clusterofs: lo,
            pblk,
            delta0: 0,
            cblks: None,
            hole: false,
        })
    }

    /// Read a `z_erofs`-compressed inode: walk the lcluster index, group the
    /// lclusters into physical clusters and materialise each one.
    fn read_compressed(&self, inode: &Inode) -> Result<Vec<u8>, ImageError> {
        let hdr = self.z_header(inode)?;
        let lcluster_size = 1u64 << hdr.lclusterbits;
        let totalidx = inode.size.div_ceil(lcluster_size).max(1);
        let ebase = self.z_map_base(inode)?;
        let blksz = self.block_size as u64;

        let mut out = vec![0u8; usize::try_from(inode.size).map_err(|_| {
            ImageError::OutOfBounds("i_size")
        })?];

        let mut lcn = 0u64;
        let mut budget = totalidx + 1;
        while (lcn << hdr.lclusterbits) < inode.size {
            budget = budget
                .checked_sub(1)
                .ok_or(ImageError::Corrupt("lcluster walk does not terminate"))?;
            let head = self.z_lcluster(&hdr, ebase, totalidx, lcn)?;
            if head.ltype == LCLUSTER_NONHEAD {
                return Err(ImageError::Corrupt("physical cluster without a head"));
            }
            let la = (lcn << hdr.lclusterbits) | head.clusterofs as u64;
            if la >= inode.size {
                break;
            }

            // Scan forward for the next head: it bounds this physical
            // cluster's logical length, and a NONHEAD carrying CBLKCNT
            // gives its physical length when big pclusters are in use.
            let big = hdr.big_for(head.ltype);
            let mut cblks: Option<u32> = if big { None } else { Some(1) };
            let mut saw_nonhead = false;
            let mut end = inode.size;
            let mut next_head: Option<u64> = None;
            let mut j = lcn + 1;
            while j < totalidx && (j << hdr.lclusterbits) < inode.size {
                let n = self.z_lcluster(&hdr, ebase, totalidx, j)?;
                if n.ltype == LCLUSTER_NONHEAD {
                    if !saw_nonhead {
                        saw_nonhead = true;
                        if big {
                            cblks = Some(n.cblks.ok_or(ImageError::Corrupt(
                                "big pcluster without CBLKCNT",
                            ))?);
                        }
                    }
                } else {
                    end = (j << hdr.lclusterbits) + n.clusterofs as u64;
                    next_head = Some(j);
                    break;
                }
                j += 1;
            }
            let cblks = cblks.unwrap_or(1).max(1);
            let llen = end
                .checked_sub(la)
                .ok_or(ImageError::Corrupt("physical cluster length"))?
                .min(inode.size - la);
            let plen = cblks as u64 * blksz;
            let dst_at = usize::try_from(la).map_err(|_| ImageError::OutOfBounds("la"))?;
            let dst_len = usize::try_from(llen).map_err(|_| ImageError::OutOfBounds("llen"))?;
            if dst_at + dst_len > out.len() {
                return Err(ImageError::Corrupt("physical cluster past i_size"));
            }

            if head.hole {
                // Already zero-filled.
            } else if head.ltype == LCLUSTER_PLAIN {
                self.copy_plain(
                    &hdr,
                    la,
                    head.pblk as u64 * blksz,
                    plen,
                    &mut out[dst_at..dst_at + dst_len],
                )?;
            } else {
                let algo = if head.ltype == LCLUSTER_HEAD2 {
                    hdr.algo[1]
                } else {
                    hdr.algo[0]
                };
                if algo != Z_ALGO_LZ4 {
                    return Err(ImageError::UnsupportedFeature("non-LZ4 algorithm"));
                }
                let pa = head.pblk as u64 * blksz;
                let src_end = pa
                    .checked_add(plen)
                    .ok_or(ImageError::OutOfBounds("pcluster"))?;
                if src_end > self.data.len() as u64 {
                    return Err(ImageError::OutOfBounds("pcluster"));
                }
                let src = &self.data[pa as usize..src_end as usize];
                let margin = crate::lz4::input_margin(src);
                if margin >= src.len() {
                    return Err(ImageError::Corrupt("empty physical cluster"));
                }
                crate::lz4::decompress_into(
                    &src[margin..],
                    &mut out[dst_at..dst_at + dst_len],
                    dst_len,
                )
                .map_err(|_| ImageError::Decompress("LZ4 physical cluster"))?;
            }

            match next_head {
                Some(n) => lcn = n,
                None => break,
            }
        }
        Ok(out)
    }

    /// Materialise a PLAIN (stored, uncompressed) physical cluster.
    ///
    /// In the default "shifted" layout the bytes at the cluster's first block
    /// already correspond to the logical start of the cluster. In the
    /// interlaced layout the first block is rotated: the part of the block
    /// before the cluster's block offset is moved to the end.
    fn copy_plain(
        &self,
        hdr: &ZHeader,
        la: u64,
        pa: u64,
        plen: u64,
        dst: &mut [u8],
    ) -> Result<(), ImageError> {
        if dst.len() as u64 > plen {
            return Err(ImageError::Corrupt("plain cluster shorter than its extent"));
        }
        let src_end = pa
            .checked_add(dst.len() as u64)
            .ok_or(ImageError::OutOfBounds("plain cluster"))?;
        if src_end > self.data.len() as u64 {
            return Err(ImageError::OutOfBounds("plain cluster"));
        }
        let src = &self.data[pa as usize..src_end as usize];
        if hdr.advise & ADVISE_INTERLACED_PCLUSTER == 0 {
            dst.copy_from_slice(src);
            return Ok(());
        }
        let blksz = self.block_size;
        if plen > blksz as u64 {
            return Err(ImageError::UnsupportedFeature("interlaced big pcluster"));
        }
        // The block is rotated by the cluster's offset inside its own block.
        let skip = (la as usize) & (blksz - 1);
        let rightpart = (blksz - skip).min(dst.len());
        dst[..rightpart].copy_from_slice(&src[skip..skip + rightpart]);
        let left = dst.len() - rightpart;
        if left > 0 {
            dst[rightpart..].copy_from_slice(&src[..left]);
        }
        Ok(())
    }

    /// List a directory's entries (excluding `.` and `..`).
    pub fn read_dir(&self, inode: &Inode) -> Result<Vec<DirEntry>, ImageError> {
        if !inode.is_dir() {
            return Err(ImageError::NotDirectory);
        }
        let data = self.read_data(inode)?;
        // EROFS lays out each *block* of a directory independently: fixed
        // 12-byte dirents then names, restarting per block. A directory
        // larger than one block (e.g. /system/lib64 with 771 entries) must
        // therefore be parsed block by block, not as one contiguous run.
        let blk = self.block_size as usize;
        let mut out = Vec::new();
        for chunk in data.chunks(blk) {
            out.extend(parse_dir_block(chunk));
        }
        Ok(out)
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
                nid: nid64,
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
    fn missing_path_is_not_found_and_chunked_layout_is_reported() {
        let bytes = fixture();
        let fs = Erofs::open(&bytes).unwrap();
        assert_eq!(fs.lookup("/system/bin/nope"), Err(ImageError::NotFound));
        assert!(!fs.exists("/nope"));
        // Synthesise an inode with the chunk-based layout to prove we fail
        // closed instead of reading garbage.
        let root = fs.inode(fs.root_nid()).unwrap();
        let fake = Inode {
            layout: LAYOUT_CHUNK_BASED,
            ..root
        };
        assert_eq!(
            fs.read_data(&fake),
            Err(ImageError::UnsupportedLayout(LAYOUT_CHUNK_BASED))
        );
    }

    // ---- real z_erofs / LZ4 images (built by fixtures/build_system_lz4.sh) ----

    fn lz4_fixture(name: &str) -> Vec<u8> {
        std::fs::read(format!("tests/fixtures/{name}")).expect("missing LZ4 fixture")
    }

    /// 64-byte runs: highly compressible.
    fn big_content(n: usize) -> Vec<u8> {
        (0..n).map(|i| (((i >> 6) % 251) & 0xFF) as u8).collect()
    }

    /// xorshift64 stream: incompressible, so mkfs emits PLAIN lclusters.
    fn xorshift(seed: u64, n: usize) -> Vec<u8> {
        let mut s = seed;
        let mut out = Vec::with_capacity(n);
        while out.len() < n {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            out.push(((s >> 24) & 0xFF) as u8);
        }
        out
    }

    fn mix_content() -> Vec<u8> {
        let mut v = big_content(32_768);
        v.extend_from_slice(&xorshift(0x9E37_79B9_7F4A_7C15, 32_768));
        v
    }

    /// Every compressed fixture must decode byte-for-byte to what the build
    /// script wrote, whatever lcluster index layout it ended up using.
    fn check_lz4_image(name: &str) {
        let bytes = lz4_fixture(name);
        let fs = Erofs::open(&bytes).unwrap();
        assert_eq!(fs.block_size(), 4096, "{name}");

        let big = fs.read_path("/lib/big.bin").unwrap_or_else(|e| panic!("{name}: {e:?}"));
        assert_eq!(big, big_content(40_000), "{name}: big.bin");

        let rand = fs.read_path("/lib/rand.bin").unwrap_or_else(|e| panic!("{name}: {e:?}"));
        assert_eq!(rand, xorshift(0x243F_6A88_85A3_08D3, 20_000), "{name}: rand.bin");

        let mix = fs.read_path("/lib/mix.bin").unwrap_or_else(|e| panic!("{name}: {e:?}"));
        assert_eq!(mix, mix_content(), "{name}: mix.bin");

        let hello = fs.read_path("/bin/hello").unwrap_or_else(|e| panic!("{name}: {e:?}"));
        assert_eq!(&hello[..4], b"\x7fELF", "{name}: hello");

        let small = fs.read_path("/etc/small.txt").unwrap_or_else(|e| panic!("{name}: {e:?}"));
        assert_eq!(small, b"graft\n", "{name}: small.txt");

        let libc = fs.read_path("/lib/libc.so").unwrap_or_else(|e| panic!("{name}: {e:?}"));
        assert_eq!(&libc[..4], b"\x7fELF", "{name}: libc.so");
    }

    #[test]
    fn reads_compacted_lz4_image() {
        check_lz4_image("system-lz4.erofs");
    }

    #[test]
    fn reads_big_pcluster_lz4_image() {
        check_lz4_image("system-lz4-bigpcl.erofs");
    }

    #[test]
    fn reads_full_index_lz4_image() {
        check_lz4_image("system-lz4-full.erofs");
    }

    #[test]
    fn compressed_inodes_really_are_compressed() {
        // Guard against the fixtures silently degrading to flat inodes, which
        // would make the three tests above pass without testing anything.
        for name in [
            "system-lz4.erofs",
            "system-lz4-bigpcl.erofs",
            "system-lz4-full.erofs",
        ] {
            let bytes = lz4_fixture(name);
            let fs = Erofs::open(&bytes).unwrap();
            let big = fs.lookup("/lib/big.bin").unwrap();
            assert!(
                matches!(big.layout, LAYOUT_COMPRESSED_FULL | LAYOUT_COMPRESSED_COMPACT),
                "{name}: big.bin is layout {}",
                big.layout
            );
        }
    }
}
