//! Guest virtual filesystem: a mount table plus read-only sources.
//!
//! Android's userland expects a real filesystem: `init` reads `/init.rc`,
//! bionic `dlopen`s `/system/lib64/libc.so`, ART mmaps `.odex` files. Graft
//! cannot hand the guest a Darwin path, so it builds a small VFS in userspace:
//!
//! - [`ErofsSource`] exposes the shipped `system.erofs` read-only, without
//!   copying files out of the image;
//! - [`MemSource`] is a writable tmpfs used for `/dev`, `/proc`, `/data` stubs;
//! - [`MountTable`] resolves a guest path by longest matching prefix.
//!
//! Everything here is plain data plus trait objects, so the interpreter's
//! `GuestFs` can hold mounts without borrowing the image buffer.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

/// What a path resolves to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeKind {
    File,
    Dir,
    Symlink,
    Other,
}

/// Result of a `stat`-like query.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Node {
    pub kind: NodeKind,
    pub size: u64,
    pub mode: u16,
}

impl Node {
    pub fn file(size: u64) -> Self {
        Node { kind: NodeKind::File, size, mode: 0o100644 }
    }

    pub fn dir() -> Self {
        Node { kind: NodeKind::Dir, size: 0, mode: 0o040755 }
    }

    pub fn symlink() -> Self {
        Node { kind: NodeKind::Symlink, size: 0, mode: 0o120777 }
    }
}

/// A read-only or in-memory backing store addressed by sub-path.
///
/// `path` is always absolute *within the source* (leading `/`), with the mount
/// prefix already stripped by [`MountTable`].
pub trait FileSource: std::fmt::Debug + Send + Sync {
    /// Metadata for `path`, or `None` when it does not exist.
    fn stat(&self, path: &str) -> Option<Node>;
    /// Up to `len` bytes starting at `offset`. `None` when the path is absent
    /// or is not a regular file.
    fn read_at(&self, path: &str, offset: u64, len: usize) -> Option<Vec<u8>>;
    /// Directory children (excluding `.` and `..`).
    fn list(&self, path: &str) -> Vec<(String, NodeKind)>;
    /// Symlink target, when the source can decode one.
    fn readlink(&self, _path: &str) -> Option<String> {
        None
    }
}

/// A mounted source plus the guest prefix it answers for.
///
/// The source is an `Arc` so a `MountTable` can be cheaply cloned when a
/// fork-style child gets an independent address space snapshot: the EROFS
/// image and other read-only sources are shared, while each process keeps its
/// own fd table and guest-memory file writes.
#[derive(Debug, Clone)]
pub struct Mount {
    /// Normalised mount point, `/` or `/name` (no trailing slash).
    pub prefix: String,
    pub source: Arc<dyn FileSource>,
    /// Read-only mounts reject writes with `EROFS`.
    pub readonly: bool,
}

/// Longest-prefix path resolution over a set of mounts.
#[derive(Debug, Default, Clone)]
pub struct MountTable {
    mounts: Vec<Mount>,
}

impl MountTable {
    pub fn new() -> Self {
        Self::default()
    }

    /// Mount `source` at `prefix`. A later mount at the same prefix wins.
    pub fn mount(&mut self, prefix: &str, source: Arc<dyn FileSource>, readonly: bool) {
        let prefix = normalize_prefix(prefix);
        self.mounts.retain(|m| m.prefix != prefix);
        self.mounts.push(Mount { prefix, source, readonly });
        // Longest prefix first so `/system` beats `/`.
        self.mounts.sort_by(|a, b| b.prefix.len().cmp(&a.prefix.len()));
    }

    pub fn is_empty(&self) -> bool {
        self.mounts.is_empty()
    }

    pub fn len(&self) -> usize {
        self.mounts.len()
    }

    /// Find the mount responsible for `path`, returning its index and the
    /// source-relative path.
    fn locate(&self, path: &str) -> Option<(usize, String)> {
        for (idx, m) in self.mounts.iter().enumerate() {
            if m.prefix == "/" {
                return Some((idx, path.to_string()));
            }
            if path == m.prefix {
                return Some((idx, "/".to_string()));
            }
            if let Some(rest) = path.strip_prefix(&m.prefix) {
                if rest.starts_with('/') {
                    return Some((idx, rest.to_string()));
                }
            }
        }
        None
    }

    pub fn stat(&self, path: &str) -> Option<Node> {
        let (idx, sub) = self.locate(path)?;
        self.mounts[idx].source.stat(&sub)
    }

    pub fn read_at(&self, path: &str, offset: u64, len: usize) -> Option<Vec<u8>> {
        let (idx, sub) = self.locate(path)?;
        self.mounts[idx].source.read_at(&sub, offset, len)
    }

    pub fn list(&self, path: &str) -> Vec<(String, NodeKind)> {
        let Some((idx, sub)) = self.locate(path) else {
            return Vec::new();
        };
        self.mounts[idx].source.list(&sub)
    }

    pub fn readlink(&self, path: &str) -> Option<String> {
        let (idx, sub) = self.locate(path)?;
        self.mounts[idx].source.readlink(&sub)
    }

    pub fn readonly(&self, path: &str) -> bool {
        match self.locate(path) {
            Some((idx, _)) => self.mounts[idx].readonly,
            None => true,
        }
    }
}

/// Canonical form for a mount point: `/` or `/a/b` without a trailing slash.
pub fn normalize_prefix(prefix: &str) -> String {
    let path = normalize(prefix);
    if path.len() > 1 {
        path.trim_end_matches('/').to_string()
    } else {
        path
    }
}

/// Lexically resolve `.`/`..` and collapse duplicate slashes.
///
/// This is deliberately *not* symlink-aware: a guest that depends on symlink
/// traversal must have the target present under its real name.
pub fn normalize(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for component in path.split('/') {
        match component {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        "/".to_string()
    } else {
        let mut out = String::new();
        for part in parts {
            out.push('/');
            out.push_str(part);
        }
        out
    }
}

/// EROFS image exposed as a [`FileSource`].
///
/// The image bytes are shared through an `Arc`, so the loader and the VFS can
/// both use them without a second 1 GB copy. The superblock is revalidated per
/// query (a handful of reads), and the most recently read file is cached so a
/// sequence of `read()` calls on one descriptor does not re-walk the image.
#[derive(Debug)]
pub struct ErofsSource {
    data: Arc<[u8]>,
    cache: Mutex<Option<(String, Arc<Vec<u8>>)>>,
}

impl ErofsSource {
    pub fn new(data: Arc<[u8]>) -> Self {
        Self { data, cache: Mutex::new(None) }
    }

    pub fn from_vec(data: Vec<u8>) -> Self {
        Self::new(Arc::from(data))
    }

    pub fn image(&self) -> Arc<[u8]> {
        Arc::clone(&self.data)
    }

    fn with_fs<T>(&self, f: impl FnOnce(&crate::image::Erofs<'_>) -> Option<T>) -> Option<T> {
        let fs = crate::image::Erofs::open(&self.data).ok()?;
        f(&fs)
    }

    fn load(&self, path: &str) -> Option<Arc<Vec<u8>>> {
        if let Ok(guard) = self.cache.lock() {
            if let Some((cached_path, data)) = guard.as_ref() {
                if cached_path == path {
                    return Some(Arc::clone(data));
                }
            }
        }
        let data = Arc::new(self.with_fs(|fs| fs.read_path(path).ok())?);
        if let Ok(mut guard) = self.cache.lock() {
            *guard = Some((path.to_string(), Arc::clone(&data)));
        }
        Some(data)
    }
}

fn kind_from_mode(mode: u16) -> NodeKind {
    match mode & 0o170000 {
        0o100000 => NodeKind::File,
        0o040000 => NodeKind::Dir,
        0o120000 => NodeKind::Symlink,
        _ => NodeKind::Other,
    }
}

impl FileSource for ErofsSource {
    fn stat(&self, path: &str) -> Option<Node> {
        self.with_fs(|fs| {
            let inode = fs.lookup(path).ok()?;
            Some(Node {
                kind: kind_from_mode(inode.mode),
                size: inode.size,
                mode: inode.mode,
            })
        })
    }

    fn read_at(&self, path: &str, offset: u64, len: usize) -> Option<Vec<u8>> {
        let data = self.load(path)?;
        let start = usize::try_from(offset).ok()?;
        if start >= data.len() {
            return Some(Vec::new());
        }
        let end = start.saturating_add(len).min(data.len());
        Some(data[start..end].to_vec())
    }

    fn list(&self, path: &str) -> Vec<(String, NodeKind)> {
        self.with_fs(|fs| {
            let inode = fs.lookup(path).ok()?;
            let entries = fs.read_dir(&inode).ok()?;
            Some(
                entries
                    .into_iter()
                    .map(|e| {
                        let kind = fs
                            .inode(e.nid)
                            .map(|i| kind_from_mode(i.mode))
                            .unwrap_or(NodeKind::Other);
                        (e.name, kind)
                    })
                    .collect(),
            )
        })
        .unwrap_or_default()
    }
}

/// Writable in-memory source, used for `/dev`, `/proc` and `/data` stubs.
#[derive(Debug, Default)]
pub struct MemSource {
    files: Mutex<BTreeMap<String, Vec<u8>>>,
    dirs: Mutex<BTreeMap<String, ()>>,
}

impl MemSource {
    pub fn new() -> Self {
        let src = Self::default();
        src.add_dir("/");
        src
    }

    pub fn add_file(&self, path: &str, data: Vec<u8>) {
        let path = normalize(path);
        if let Ok(mut files) = self.files.lock() {
            files.insert(path, data);
        }
    }

    pub fn add_dir(&self, path: &str) {
        let path = normalize(path);
        if let Ok(mut dirs) = self.dirs.lock() {
            dirs.insert(path, ());
        }
    }
}

impl FileSource for MemSource {
    fn stat(&self, path: &str) -> Option<Node> {
        let path = normalize(path);
        if let Ok(files) = self.files.lock() {
            if let Some(data) = files.get(&path) {
                return Some(Node::file(data.len() as u64));
            }
        }
        if let Ok(dirs) = self.dirs.lock() {
            if dirs.contains_key(&path) {
                return Some(Node::dir());
            }
        }
        None
    }

    fn read_at(&self, path: &str, offset: u64, len: usize) -> Option<Vec<u8>> {
        let path = normalize(path);
        let files = self.files.lock().ok()?;
        let data = files.get(&path)?;
        let start = usize::try_from(offset).ok()?;
        if start >= data.len() {
            return Some(Vec::new());
        }
        let end = start.saturating_add(len).min(data.len());
        Some(data[start..end].to_vec())
    }

    fn list(&self, path: &str) -> Vec<(String, NodeKind)> {
        let base = normalize(path);
        let prefix = if base == "/" { "/".to_string() } else { format!("{base}/") };
        let mut out: BTreeMap<String, NodeKind> = BTreeMap::new();
        if let Ok(files) = self.files.lock() {
            for key in files.keys() {
                if let Some(rest) = key.strip_prefix(&prefix) {
                    if rest.is_empty() {
                        continue;
                    }
                    match rest.find('/') {
                        Some(0) => {}
                        Some(_) => {
                            out.insert(rest[..rest.find('/').unwrap()].to_string(), NodeKind::Dir);
                        }
                        None => {
                            out.insert(rest.to_string(), NodeKind::File);
                        }
                    }
                }
            }
        }
        if let Ok(dirs) = self.dirs.lock() {
            for key in dirs.keys() {
                if let Some(rest) = key.strip_prefix(&prefix) {
                    if rest.is_empty() {
                        continue;
                    }
                    out.insert(rest.to_string(), NodeKind::Dir);
                }
            }
        }
        out.into_iter().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_paths() {
        assert_eq!(normalize("/a//b/"), "/a/b");
        assert_eq!(normalize("/a/./b"), "/a/b");
        assert_eq!(normalize("/a/b/../c"), "/a/c");
        assert_eq!(normalize("/"), "/");
        assert_eq!(normalize(""), "/");
        assert_eq!(normalize("/../.."), "/");
        assert_eq!(normalize_prefix("/system/"), "/system");
        assert_eq!(normalize_prefix("/"), "/");
    }

    #[test]
    fn mem_source_serves_files_and_dirs() {
        let src = MemSource::new();
        src.add_file("/data/a.txt", b"hello".to_vec());
        src.add_file("/data/sub/b.txt", b"x".to_vec());
        let node = src.stat("/data/a.txt").unwrap();
        assert_eq!(node.kind, NodeKind::File);
        assert_eq!(node.size, 5);
        assert_eq!(src.read_at("/data/a.txt", 1, 3).unwrap(), b"ell");
        assert_eq!(src.read_at("/data/a.txt", 9, 3).unwrap(), b"");
        assert!(src.stat("/data").is_none(), "implicit parents are not listed as dirs");
        src.add_dir("/data");
        assert_eq!(src.stat("/data").unwrap().kind, NodeKind::Dir);
        let names: Vec<String> = src.list("/data").into_iter().map(|(n, _)| n).collect();
        assert_eq!(names, vec!["a.txt".to_string(), "sub".to_string()]);
    }

    #[test]
    fn mount_table_prefers_the_longest_prefix() {
        let root = MemSource::new();
        root.add_file("/etc/hosts", b"root".to_vec());
        let system = MemSource::new();
        system.add_file("/etc/hosts", b"system".to_vec());

        let mut table = MountTable::new();
        table.mount("/", Arc::new(root), true);
        table.mount("/system", Arc::new(system), true);
        assert_eq!(table.len(), 2);

        assert_eq!(table.read_at("/etc/hosts", 0, 16).unwrap(), b"root");
        assert_eq!(table.read_at("/system/etc/hosts", 0, 16).unwrap(), b"system");
        assert!(table.stat("/system/etc/hosts").is_some());
        assert!(table.stat("/system/missing").is_none());
        assert!(table.readlink("/system/etc/hosts").is_none());
        assert!(table.readonly("/system/etc/hosts"));
    }

    #[test]
    fn mount_point_itself_maps_to_the_source_root() {
        let src = MemSource::new();
        src.add_file("/init.rc", b"on boot".to_vec());
        let mut table = MountTable::new();
        table.mount("/system", Arc::new(src), true);
        assert_eq!(table.stat("/system").unwrap().kind, NodeKind::Dir);
        assert_eq!(table.read_at("/system/init.rc", 0, 32).unwrap(), b"on boot");
    }

    #[test]
    fn erofs_source_reads_the_real_fixture() {
        let bytes = std::fs::read("tests/fixtures/system-test.erofs").unwrap();
        let src = ErofsSource::from_vec(bytes);
        let node = src.stat("/system/bin/hello").expect("fixture has /system/bin/hello");
        assert_eq!(node.kind, NodeKind::File);
        assert!(node.size > 0);
        let head = src.read_at("/system/bin/hello", 0, 4).unwrap();
        assert_eq!(&head, b"\x7fELF");
        let tail = src.read_at("/system/bin/hello", node.size, 4).unwrap();
        assert!(tail.is_empty());
        let names: Vec<String> = src.list("/system").into_iter().map(|(n, _)| n).collect();
        assert!(names.contains(&"bin".to_string()), "{names:?}");
        assert!(src.stat("/system/nope").is_none());
    }
}
