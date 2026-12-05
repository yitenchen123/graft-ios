//! Linux syscall numbers and userspace file-descriptor emulation.
//!
//! Bionic's read/write/openat trap into the guest with Linux syscall numbers.
//! Graft translates these in userspace: fd 0/1/2 map to synthetic stdio,
//! openat resolves against an in-memory guest filesystem. This is the layer
//! that lets a static toybox `sh` run `echo` without a real kernel.

use std::collections::BTreeMap;

// AArch64 Linux syscall numbers (asm-generic/unistd.h).
pub const SYS_GETPID: u64 = 39;
pub const SYS_FACCESSAT: u64 = 48;
pub const SYS_OPENAT: u64 = 56;
pub const SYS_CLOSE: u64 = 57;
pub const SYS_LSEEK: u64 = 62;
pub const SYS_READ: u64 = 63;
pub const SYS_WRITE: u64 = 64;
pub const SYS_READV: u64 = 65;
pub const SYS_WRITEV: u64 = 66;
pub const SYS_FSTAT: u64 = 80;
pub const SYS_NEWFSTATAT: u64 = 79;
pub const SYS_EXIT: u64 = 93;
pub const SYS_EXIT_GROUP: u64 = 94;
pub const SYS_RT_SIGACTION: u64 = 134;
pub const SYS_RT_SIGPROCMASK: u64 = 135;
pub const SYS_GETTID: u64 = 186;
pub const SYS_BRK: u64 = 214;
pub const SYS_MUNMAP: u64 = 215;
pub const SYS_MMAP: u64 = 222;
pub const SYS_MPROTECT: u64 = 226;
pub const SYS_CLOCK_GETTIME: u64 = 228;
pub const SYS_GETRANDOM: u64 = 278;
pub const SYS_SET_TID_ADDRESS: u64 = 218;

// Startup-critical syscalls bionic/init issue before anything else. Without
// these a dynamically linked Android process dies during libc initialisation.
pub const SYS_IOCTL: u64 = 29;
pub const SYS_SET_ROBUST_LIST: u64 = 99;
pub const SYS_SCHED_GETAFFINITY: u64 = 123;
pub const SYS_READLINKAT: u64 = 78;
pub const SYS_UNAME: u64 = 160;
pub const SYS_PRCTL: u64 = 167;
pub const SYS_GETTIMEOFDAY: u64 = 169;
pub const SYS_MADVISE: u64 = 233;

// Linux errno magnitudes (returned negated to the guest).
pub const ENOENT: i64 = -2;
pub const EBADF: i64 = -9;
pub const ENOMEM: i64 = -12;
pub const EEXIST: i64 = -17;
pub const ENODEV: i64 = -19;
pub const EINVAL: i64 = -22;
pub const ESPIPE: i64 = -29;
pub const ENOSYS: i64 = -38;

/// A guest file descriptor.
#[derive(Debug, Clone)]
pub enum Fd {
    /// Captured stdout/stderr — writes append to the VM output buffer.
    Out,
    /// Synthetic stdin with a fixed byte source and cursor.
    In { data: Vec<u8>, cursor: usize },
    /// Regular in-memory file with a cursor.
    File { data: Vec<u8>, cursor: usize },
}

/// Userspace file-descriptor table and in-memory filesystem.
#[derive(Debug, Clone)]
pub struct GuestFs {
    fds: BTreeMap<u64, Fd>,
    next_fd: u64,
    files: BTreeMap<String, Vec<u8>>,
}

impl Default for GuestFs {
    fn default() -> Self {
        let mut fs = Self {
            fds: BTreeMap::new(),
            next_fd: 3,
            files: BTreeMap::new(),
        };
        fs.fds.insert(0, Fd::In { data: Vec::new(), cursor: 0 });
        fs.fds.insert(1, Fd::Out);
        fs.fds.insert(2, Fd::Out);
        // A few files a static shell/probe commonly touches.
        fs.files.insert("/dev/null".into(), Vec::new());
        fs.files.insert("/proc/version".into(), b"Linux version 6.1.0-graft\n".to_vec());
        fs
    }
}

impl GuestFs {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a guest-visible file with the given content.
    pub fn add_file(&mut self, path: impl Into<String>, data: Vec<u8>) {
        self.files.insert(path.into(), data);
    }

    /// Whether a path exists in the guest filesystem (for faccessat/stat).
    pub fn contains(&self, path: &str) -> bool {
        self.files.contains_key(path)
    }

    /// Size of a guest file, if present.
    pub fn file_size(&self, path: &str) -> Option<usize> {
        self.files.get(path).map(Vec::len)
    }

    /// openat(dirfd, path, flags, mode) — path may be absolute or relative.
    pub fn open(&mut self, path: &str) -> i64 {
        let Some(data) = self.files.get(path) else {
            return ENOENT;
        };
        let fd = self.next_fd;
        self.next_fd += 1;
        self.fds.insert(fd, Fd::File { data: data.clone(), cursor: 0 });
        fd as i64
    }

    pub fn close(&mut self, fd: u64) -> i64 {
        if self.fds.remove(&fd).is_some() { 0 } else { EBADF }
    }

    /// read(fd, buf, count) — returns bytes, appending captured output for Out.
    pub fn read(&mut self, fd: u64, count: usize) -> Result<Vec<u8>, i64> {
        match self.fds.get_mut(&fd) {
            Some(Fd::In { data, cursor }) => {
                if *cursor >= data.len() {
                    return Ok(Vec::new());
                }
                let start = *cursor;
                let end = start.saturating_add(count).min(data.len());
                let out = data[start..end].to_vec();
                *cursor = end;
                Ok(out)
            }
            Some(Fd::File { data, cursor }) => {
                if *cursor >= data.len() {
                    return Ok(Vec::new());
                }
                let start = *cursor;
                let end = start.saturating_add(count).min(data.len());
                let out = data[start..end].to_vec();
                *cursor = end;
                Ok(out)
            }
            Some(Fd::Out) | None => Err(EBADF),
        }
    }

    /// lseek(fd, offset, whence) — only seekable in-memory descriptors.
    pub fn lseek(&mut self, fd: u64, offset: i64, whence: u32) -> i64 {
        let entry = match self.fds.get_mut(&fd) {
            Some(entry) => entry,
            None => return EBADF,
        };
        let (data_len, cursor) = match entry {
            Fd::In { data, cursor } | Fd::File { data, cursor } => (data.len(), cursor),
            Fd::Out => return ESPIPE,
        };
        let base = match whence {
            0 => 0i64,             // SEEK_SET
            1 => *cursor as i64,   // SEEK_CUR
            2 => data_len as i64,  // SEEK_END
            _ => return EINVAL,
        };
        let Some(new_pos) = base.checked_add(offset) else {
            return EINVAL;
        };
        if new_pos < 0 {
            return EINVAL;
        }
        *cursor = new_pos as usize;
        new_pos
    }

    /// write(fd, data) — returns number of bytes accepted; Out appends to
    /// `sink` so the VM captures guest stdout.
    pub fn write(&mut self, fd: u64, data: &[u8], sink: &mut Vec<u8>) -> i64 {
        match self.fds.get_mut(&fd) {
            Some(Fd::Out) => {
                sink.extend_from_slice(data);
                data.len() as i64
            }
            Some(Fd::File { data: file, cursor }) => {
                if data.is_empty() {
                    return 0;
                }
                let start = *cursor;
                let Some(end) = start.checked_add(data.len()) else {
                    return EINVAL;
                };
                if start > file.len() {
                    file.resize(start, 0);
                }
                if file.len() < end {
                    file.resize(end, 0);
                }
                file[start..end].copy_from_slice(data);
                *cursor = end;
                data.len() as i64
            }
            Some(Fd::In { .. }) | None => EBADF,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stdio_roundtrip() {
        let mut fs = GuestFs::new();
        let mut sink = Vec::new();
        assert_eq!(fs.write(1, b"hi", &mut sink), 2);
        assert_eq!(sink, b"hi");
        assert_eq!(fs.write(9, b"x", &mut sink), EBADF);
    }

    #[test]
    fn open_read_close() {
        let mut fs = GuestFs::new();
        fs.add_file("/hello", b"world".to_vec());
        let fd = fs.open("/hello");
        assert!(fd >= 3);
        let data = fs.read(fd as u64, 3).unwrap();
        assert_eq!(data, b"wor");
        let data = fs.read(fd as u64, 10).unwrap();
        assert_eq!(data, b"ld");
        assert_eq!(fs.close(fd as u64), 0);
        assert_eq!(fs.open("/missing"), ENOENT);
    }

    #[test]
    fn writes_regular_files_at_the_cursor() {
        let mut fs = GuestFs::new();
        fs.add_file("/w", b"0123456789".to_vec());
        let fd = fs.open("/w") as u64;
        assert_eq!(fs.lseek(fd, 2, 0), 2);
        let mut sink = Vec::new();
        assert_eq!(fs.write(fd, b"AB", &mut sink), 2);
        assert_eq!(fs.lseek(fd, 0, 0), 0);
        assert_eq!(fs.read(fd, 10).unwrap(), b"01AB456789");
    }

    #[test]
    fn lseek_seeks_regular_files() {
        let mut fs = GuestFs::new();
        fs.add_file("/hello", b"world".to_vec());
        let fd = fs.open("/hello") as u64;
        assert_eq!(fs.lseek(fd, 2, 0), 2); // SEEK_SET
        assert_eq!(fs.read(fd, 2).unwrap(), b"rl");
        assert_eq!(fs.lseek(fd, -1, 1), 3); // SEEK_CUR
        assert_eq!(fs.read(fd, 2).unwrap(), b"ld");
        assert_eq!(fs.lseek(fd, 0, 2), 5); // SEEK_END
        // Seeking past EOF then reading returns empty, not a panic/UB.
        assert_eq!(fs.lseek(fd, 10, 0), 10);
        assert_eq!(fs.read(fd, 3).unwrap(), b"");
        assert_eq!(fs.lseek(fd, -10, 0), EINVAL);
        assert_eq!(fs.lseek(1, 0, 0), ESPIPE);
        assert_eq!(fs.lseek(99, 0, 0), EBADF);
    }
}
