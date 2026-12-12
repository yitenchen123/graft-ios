//! Linux syscall numbers and userspace file-descriptor emulation.
//!
//! Bionic's read/write/openat trap into the guest with Linux syscall numbers.
//! Graft translates these in userspace: fd 0/1/2 map to synthetic stdio, and
//! `openat` resolves against the [`crate::vfs::MountTable`] so a path such as
//! `/system/lib64/libc.so` is served straight out of the EROFS image. This is
//! the layer that lets a static toybox `sh` run `echo` without a real kernel,
//! and that later lets `init` read `/init.rc` from a real Android image.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, Mutex};

/// One-shot counter for GRAFT_EPOLL_DIAG (prints the first few epoll waits).
static EPOLL_DIAG_COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

use crate::vfs::{self, FileSource, MountTable, NodeKind};

// AArch64 Linux syscall numbers (asm-generic/unistd.h).
pub const SYS_EVENTFD2: u64 = 19;
pub const SYS_EPOLL_CREATE1: u64 = 20;
pub const SYS_EPOLL_CTL: u64 = 21;
pub const SYS_EPOLL_PWAIT: u64 = 22;
pub const SYS_DUP: u64 = 23;
pub const SYS_DUP3: u64 = 24;
pub const SYS_FCNTL: u64 = 25;
pub const SYS_GETPID: u64 = 172;
pub const SYS_STATFS: u64 = 43;
pub const SYS_FACCESSAT: u64 = 48;
pub const SYS_OPENAT: u64 = 56;
pub const SYS_CLOSE: u64 = 57;
pub const SYS_PIPE2: u64 = 59;
pub const SYS_GETDENTS64: u64 = 61;
pub const SYS_LSEEK: u64 = 62;
pub const SYS_READ: u64 = 63;
pub const SYS_WRITE: u64 = 64;
pub const SYS_READV: u64 = 65;
pub const SYS_WRITEV: u64 = 66;
pub const SYS_PREAD64: u64 = 67;
pub const SYS_PWRITE64: u64 = 68;
pub const SYS_NEWFSTATAT: u64 = 79;
pub const SYS_FSTAT: u64 = 80;
pub const SYS_EXIT: u64 = 93;
pub const SYS_EXIT_GROUP: u64 = 94;
pub const SYS_FUTEX: u64 = 98;
pub const SYS_RT_SIGACTION: u64 = 134;
pub const SYS_RT_SIGPROCMASK: u64 = 135;
pub const SYS_GETTID: u64 = 178;
// AArch64 uses asm-generic unistd.h: there is no bare `poll`; bionic's poll()
// is implemented via ppoll(73). init's SELinux subcontext setup polls a
// socket; ENOSYS there produced "poll() of subcontext socket failed:
// Function not implemented" and a fatal abort.
pub const SYS_PPOLL: u64 = 73;
pub const SYS_SOCKET: u64 = 198;
pub const SYS_CONNECT: u64 = 203;
pub const SYS_SOCKETPAIR: u64 = 199;
// AF_UNIX server side: init's property_service calls socket(AF_UNIX) then
// bind("/dev/socket/property_service") and listen(). Missing bind made bionic
// report "Failed to bind socket ...: Function not implemented" and abort.
// Linux aarch64 syscall numbers from asm-generic/unistd.h (200-210, not the
// x86 numbers 43-55). Note 52=fchmod and 55=fchown are already defined above.
pub const SYS_BIND: u64 = 200;
pub const SYS_LISTEN: u64 = 201;
pub const SYS_ACCEPT: u64 = 202;
pub const SYS_GETSOCKNAME: u64 = 204;
pub const SYS_GETPEERNAME: u64 = 205;
pub const SYS_SETSOCKOPT: u64 = 208;
pub const SYS_GETSOCKOPT: u64 = 209;
pub const SYS_SHUTDOWN: u64 = 210;
pub const SYS_ACCEPT4: u64 = 288;
pub const SYS_SENDTO: u64 = 206;
pub const SYS_RECVFROM: u64 = 207;
pub const SYS_BRK: u64 = 214;
pub const SYS_MUNMAP: u64 = 215;
pub const SYS_SET_TID_ADDRESS: u64 = 96;
pub const SYS_CLONE: u64 = 220;
pub const SYS_EXECVE: u64 = 221;
pub const SYS_MMAP: u64 = 222;
pub const SYS_MPROTECT: u64 = 226;
pub const SYS_CLOCK_GETTIME: u64 = 113;
pub const SYS_GETRANDOM: u64 = 278;
// Additional syscalls init/libunwindstack issue on the boot path. Leaving
// these at ENOSYS makes bionic take fatal branches and the unwinder fail.
pub const SYS_MKDIRAT: u64 = 34;
pub const SYS_UNSHARE: u64 = 97;
pub const SYS_SETNS: u64 = 268;
pub const SYS_CHROOT: u64 = 51;
pub const SYS_PIVOT_ROOT: u64 = 41;
pub const SYS_FCHMOD: u64 = 52;
pub const SYS_FCHMODAT: u64 = 53;
pub const SYS_FCHOWNAT: u64 = 54;
pub const SYS_GETRLIMIT: u64 = 163;
/// setrlimit(resource, rlim*) — init's early-init sets nice/nofile/memlock.
/// Leaving it ENOSYS makes init log "setrlimit failed: Function not
/// implemented" for each. We accept it (limits are not enforced in this VM).
pub const SYS_SETRLIMIT: u64 = 164;
/// symlinkat(oldpath, dirfd, newpath) — bionic's symlink() wraps this.
/// init creates /dev/net/tun via `symlink ../tun /dev/net/tun` in early-init.
pub const SYS_SYMLINKAT: u64 = 36;
pub const SYS_SETPRIORITY: u64 = 140;
pub const SYS_REBOOT: u64 = 142;
pub const SYS_GETUID: u64 = 174;
pub const SYS_GETEUID: u64 = 175;
pub const SYS_GETGID: u64 = 176;
pub const SYS_GETEGID: u64 = 177;
pub const SYS_PROCESS_VM_READV: u64 = 270;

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
pub const SYS_CAPGET: u64 = 90;
pub const SYS_CAPSET: u64 = 91;
pub const SYS_FTRUNCATE: u64 = 46;
pub const SYS_UNLINKAT: u64 = 35;
pub const SYS_MOUNT: u64 = 40;
pub const SYS_UMOUNT2: u64 = 39;
pub const SYS_SIGNALFD4: u64 = 74;
// Extended attributes — bionic sets security.context on property-area files.
pub const SYS_SETXATTR: u64 = 5;
pub const SYS_LSETXATTR: u64 = 6;
pub const SYS_FSETXATTR: u64 = 7;
pub const SYS_GETXATTR: u64 = 8;
pub const SYS_LGETXATTR: u64 = 9;
pub const SYS_FGETXATTR: u64 = 10;
pub const SYS_LISTXATTR: u64 = 11;
pub const SYS_LLISTXATTR: u64 = 12;
pub const SYS_FLISTXATTR: u64 = 13;
pub const SYS_REMOVEXATTR: u64 = 14;
pub const SYS_FREMOVEXATTR: u64 = 16;

// Signal / process-management syscalls the guest init & zygote call. All
// numbers are from asm-generic/unistd.h (AArch64) — never the x86 table.
pub const SYS_GETCWD: u64 = 17;
pub const SYS_CHDIR: u64 = 49;
pub const SYS_FCHDIR: u64 = 50;
pub const SYS_NANOSLEEP: u64 = 101;
pub const SYS_GETITIMER: u64 = 102;
pub const SYS_SETITIMER: u64 = 103;
pub const SYS_CLOCK_NANOSLEEP: u64 = 115;
pub const SYS_SCHED_YIELD: u64 = 124;
pub const SYS_KILL: u64 = 129;
pub const SYS_TKILL: u64 = 130;
pub const SYS_TGKILL: u64 = 131;
pub const SYS_SIGALTSTACK: u64 = 132;
pub const SYS_RT_SIGRETURN: u64 = 139;
pub const SYS_GETPRIORITY: u64 = 141;
pub const SYS_TIMES: u64 = 153;
pub const SYS_GETRUSAGE: u64 = 165;
pub const SYS_UMASK: u64 = 166;
pub const SYS_SYSINFO: u64 = 179;
pub const SYS_WAIT4: u64 = 260;
/// `waitid(idtype, id, siginfo*, flags)` — init's `Service::Start()` uses this
/// to reap a oneshot exec service. Returning ENOSYS makes init log
/// "waitid failed: Function not implemented" and treat the service as broken.
/// NOTE: on asm-generic / aarch64 `__NR_waitid == 95` (NOT 258 — 258 is an
/// unassigned hole). bionic's waitid() emits syscall 95; wiring this at 258
/// left the real call unimplemented and stalled init's post-service loop.
pub const SYS_WAITID: u64 = 95;
pub const SYS_PRLIMIT64: u64 = 261;
pub const SYS_STATX: u64 = 291;
/// Process-group / session syscalls. Android init calls `setpgid(0, 0)` in
/// `Service::Start()` before exec'ing each service so the service gets its own
/// process group (used by `kill(-pgid)` for service teardown). Returning
/// ENOSYS makes init abort the whole boot with
/// "cannot set attribute for <svc>: setpgid failed: Function not implemented".
/// asm-generic/unistd.h: setpgid=154, getpgid=155, getsid=156, setsid=157.
pub const SYS_SETPGID: u64 = 154;
pub const SYS_GETPGID: u64 = 155;
pub const SYS_GETSID: u64 = 156;
pub const SYS_SETSID: u64 = 157;
/// Credential-setting syscalls. init's `Service::Start()` drops each service
/// to its declared uid/gid/groups before exec (setgroups -> setgid -> setuid).
/// Any of these returning ENOSYS aborts boot with "cannot set attribute for
/// <svc>: setgroups/setuid failed: Function not implemented".
/// asm-generic/unistd.h: setregid=143 setgid=144 setreuid=145 setuid=146
/// setresuid=147 setresgid=149 getgroups=158 setgroups=159.
pub const SYS_SETREGID: u64 = 143;
pub const SYS_SETGID: u64 = 144;
pub const SYS_SETREUID: u64 = 145;
pub const SYS_SETUID: u64 = 146;
pub const SYS_SETRESUID: u64 = 147;
pub const SYS_SETRESGID: u64 = 149;
pub const SYS_GETGROUPS: u64 = 158;
pub const SYS_SETGROUPS: u64 = 159;

// Linux errno magnitudes (returned negated to the guest).
pub const ENOENT: i64 = -2;
pub const ECHILD: i64 = -10;
pub const EBADF: i64 = -9;
pub const EAGAIN: i64 = -11;
pub const ENOMEM: i64 = -12;
pub const EEXIST: i64 = -17;
pub const ENODEV: i64 = -19;
pub const ENOTDIR: i64 = -20;
pub const EISDIR: i64 = -21;
pub const EINVAL: i64 = -22;
pub const ESPIPE: i64 = -29;
pub const EROFS: i64 = -30;
pub const ENOSYS: i64 = -38;
pub const ENOTCONN: i64 = -107;
pub const ECONNREFUSED: i64 = -111;
pub const ENODATA: i64 = -61;
pub const ENOTSUP: i64 = -95;

/// `AT_FDCWD` — the pseudo dirfd meaning "resolve against the cwd".
pub const AT_FDCWD: i64 = -100;

// open(2) flag bits used by the guest.
pub const O_ACCMODE: u64 = 0o3;
pub const O_RDONLY: u64 = 0o0;
pub const O_WRONLY: u64 = 0o1;
pub const O_RDWR: u64 = 0o2;
pub const O_CREAT: u64 = 0o100;
pub const O_TRUNC: u64 = 0o1000;
pub const O_APPEND: u64 = 0o2000;
pub const O_DIRECTORY: u64 = 0o200000;

/// epoll event bits.
pub const EPOLLIN: u32 = 0x001;
pub const EPOLLOUT: u32 = 0x004;
pub const EPOLLERR: u32 = 0x008;
pub const EPOLLHUP: u32 = 0x010;

/// epoll_ctl operations.
pub const EPOLL_CTL_ADD: u64 = 1;
pub const EPOLL_CTL_DEL: u64 = 2;
pub const EPOLL_CTL_MOD: u64 = 3;

/// Directory entry types reported by `getdents64`.
pub const DT_REG: u8 = 8;
pub const DT_DIR: u8 = 4;
pub const DT_LNK: u8 = 10;

/// A shared byte queue backing pipes, socketpairs and eventfds.
#[derive(Debug, Default)]
pub struct Channel {
    buf: Mutex<VecDeque<u8>>,
}

impl Channel {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn push(&self, data: &[u8]) {
        if let Ok(mut buf) = self.buf.lock() {
            buf.extend(data);
        }
    }

    pub fn take(&self, n: usize) -> Vec<u8> {
        let mut out = Vec::new();
        if let Ok(mut buf) = self.buf.lock() {
            for _ in 0..n {
                match buf.pop_front() {
                    Some(b) => out.push(b),
                    None => break,
                }
            }
        }
        out
    }

    pub fn len(&self) -> usize {
        self.buf.lock().map(|b| b.len()).unwrap_or(0)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// One `struct stat` as the guest sees it (asm-generic 128-byte layout).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stat {
    pub mode: u32,
    pub size: u64,
    pub ino: u64,
    pub nlink: u32,
    pub blksize: u32,
    pub blocks: u64,
}

impl Stat {
    /// Encode into the AArch64 asm-generic `struct stat`.
    ///
    /// Offsets: dev 0, ino 8, mode 16, nlink 20, uid 24, gid 28, rdev 32,
    /// pad 40, size 48, blksize 56, pad 60, blocks 64, atime 72, mtime 88,
    /// ctime 104, unused 120.
    pub fn encode(&self) -> [u8; 128] {
        let mut out = [0u8; 128];
        out[8..16].copy_from_slice(&self.ino.to_le_bytes());
        out[16..20].copy_from_slice(&self.mode.to_le_bytes());
        out[20..24].copy_from_slice(&self.nlink.to_le_bytes());
        out[48..56].copy_from_slice(&self.size.to_le_bytes());
        out[56..60].copy_from_slice(&self.blksize.to_le_bytes());
        out[64..72].copy_from_slice(&self.blocks.to_le_bytes());
        // A fixed timestamp keeps reproducible builds; the guest only uses
        // mtime for cache invalidation, never for correctness here.
        let mtime: i64 = 1_700_000_000;
        out[88..96].copy_from_slice(&mtime.to_le_bytes());
        out[104..112].copy_from_slice(&mtime.to_le_bytes());
        out
    }
}

/// A guest file descriptor.
#[derive(Debug, Clone)]
pub enum Fd {
    /// Captured stdout/stderr — writes append to the VM output buffer.
    Out,
    /// Synthetic stdin with a fixed byte source and cursor.
    In { data: Vec<u8>, cursor: usize },
    /// Regular in-memory file with a cursor. `path` is written back into the
    /// in-memory table so `stat`/`getdents` observe guest writes.
    File { path: String, data: Vec<u8>, cursor: usize },
    /// Read-only file served from a mounted source (typically EROFS).
    Mounted { path: String, cursor: u64, size: u64 },
    /// Open directory with a snapshot of its children.
    Dir { path: String, entries: Vec<(String, u8)>, cursor: usize },
    /// Read end of a pipe.
    PipeRead(Arc<Channel>),
    /// Write end of a pipe.
    PipeWrite(Arc<Channel>),
    /// One end of a `socketpair(AF_UNIX, SOCK_STREAM)`.
    Socket { rx: Arc<Channel>, tx: Arc<Channel> },
    /// A `socket(AF_UNIX)` that was connected to `/dev/socket/logdw`.
    /// Writes carry `struct logger_entry` frames; `GuestFs::write` decodes
    /// them so the guest's own log lines reach the host terminal. Without
    /// this, every `LOG(FATAL)` reads as a silent `exit(127)`.
    LogSocket,
    /// A `socket(AF_UNIX)` connected to `/dev/socket/property_service`.
    ///
    /// bionic's `__system_property_set` does `send(fd, prop_msg)` then
    /// `recv(fd, prop_msg)` — the real property_service echoes the message
    /// back as an ACK. Returning EBADF on the read makes every setprop log
    /// "recv failed: Bad file descriptor" and, critically, makes init's
    /// `apexd.status=ready` write fail to complete. The channel echoes each
    /// written `prop_msg` so the ACK round-trip succeeds; the value itself
    /// already lives in the shared prop_area mmap.
    PropertySocket(Arc<Channel>),
    /// A `socket(AF_UNIX)` that has not been connected to anywhere yet.
    Unconnected,
    /// `eventfd2` counter.
    Event(Arc<Channel>),
    /// `epoll` instance index into `GuestFs::epolls`.
    Epoll(usize),
    /// Android Binder driver (`/dev/binder`). The service registry and
    /// transaction state live in `Vm::binder`; the BINDER_WRITE_READ ioctl
    /// routes BC/BR commands through it. Marker only — no per-fd data.
    Binder,
}

/// One epoll instance: registered fd -> (event mask, opaque user data).
#[derive(Debug, Default, Clone)]
pub struct Epoll {
    entries: BTreeMap<u64, (u32, u64)>,
}

/// Userspace file-descriptor table, in-memory filesystem and mount table.
#[derive(Debug, Clone)]
pub struct GuestFs {
    fds: BTreeMap<u64, Fd>,
    next_fd: u64,
    /// Descriptors opened with O_CLOEXEC / SOCK_CLOEXEC / EPOLL_CLOEXEC.
    /// A successful execve() must close these; keeping them alive makes a
    /// re-exec'd init poll stale sockets whose peers were killed with the old
    /// address space (observed: second-stage init busy-polls fd 802 forever).
    cloexec: BTreeSet<u64>,
    files: BTreeMap<String, Vec<u8>>,
    /// Synthetic directories (e.g. /proc/self/task) with a fixed child list.
    dirs: BTreeMap<String, Vec<(String, u8)>>,
    mounts: MountTable,
    epolls: Vec<Epoll>,
}

impl Default for GuestFs {
    fn default() -> Self {
        let mut fs = Self {
            fds: BTreeMap::new(),
            next_fd: 3,
            cloexec: BTreeSet::new(),
            files: BTreeMap::new(),
            dirs: BTreeMap::new(),
            mounts: MountTable::new(),
            epolls: Vec::new(),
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

/// Decode one `struct logger_entry` frame written to `/dev/socket/logdw`.
///
/// Layout: `uint16 len, uint16 hdr_size, int32 pid, uint32 tid, uint32 sec,
/// uint32 nsec, uint32 lid, uint32 uid`, then `pri(1) tag NUL msg`.
fn emit_android_log(data: &[u8]) {
    if data.len() >= 4 {
        let hdr = u16::from_le_bytes([data[2], data[3]]) as usize;
        if hdr >= 4 && hdr < data.len() {
            let body = &data[hdr..];
            if !body.is_empty() {
                let pri = body[0] & 7;
                let rest = &body[1..];
                if let Some(nul) = rest.iter().position(|&b| b == 0) {
                    let tag = String::from_utf8_lossy(&rest[..nul]);
                    let msg = String::from_utf8_lossy(&rest[nul + 1..]);
                    let level = match pri {
                        2 => "V",
                        3 => "D",
                        4 => "I",
                        5 => "W",
                        6 => "E",
                        7 => "F",
                        _ => "?",
                    };
                    eprintln!("[{level}] {tag}: {msg}");
                    return;
                }
            }
        }
    }
    eprintln!("[log] {}", String::from_utf8_lossy(data));
}

fn kind_to_dtype(kind: NodeKind) -> u8 {
    match kind {
        NodeKind::File => DT_REG,
        NodeKind::Dir => DT_DIR,
        NodeKind::Symlink => DT_LNK,
        NodeKind::Other => 0,
    }
}

impl GuestFs {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a guest-visible file with the given content.
    pub fn add_file(&mut self, path: impl Into<String>, data: Vec<u8>) {
        self.files.insert(vfs::normalize(&path.into()), data);
    }

    /// Register a synthetic directory with a fixed set of children.
    /// `kind` is a DT_* value (DT_DIR=4, DT_REG=8).
    pub fn add_dir(&mut self, path: impl Into<String>, children: Vec<(String, u8)>) {
        self.dirs.insert(vfs::normalize(&path.into()), children);
    }

    /// `unlinkat(dirfd, path, flags)` — init unlinks stale socket files before
    /// binding /dev/socket/*. Report success even when absent: unlinking a
    /// non-existent socket is a normal, expected case at boot.
    pub fn unlink_at(&mut self, dirfd: i64, path: &str, flags: u64) -> i64 {
        const AT_REMOVEDIR: u64 = 0x200;
        let Some(full) = self.resolve(dirfd, path) else {
            return EBADF;
        };
        if flags & AT_REMOVEDIR != 0 {
            self.dirs.remove(&full);
        } else {
            self.files.remove(&full);
            self.dirs.remove(&full);
        }
        0
    }

    /// Mount a source (usually the EROFS image) at a guest prefix.
    pub fn mount(&mut self, prefix: &str, source: Arc<dyn FileSource>, readonly: bool) {
        self.mounts.mount(prefix, source, readonly);
    }

    /// Number of mounted sources.
    pub fn mount_count(&self) -> usize {
        self.mounts.len()
    }

    /// Whether a path exists in the guest filesystem (for faccessat/stat).
    pub fn contains(&self, path: &str) -> bool {
        let path = vfs::normalize(path);
        self.files.contains_key(&path)
            || self.dirs.contains_key(&path)
            || self.mounts.stat(&path).is_some()
    }

    /// Size of a guest file, if present.
    /// Read a whole regular file by path from the in-memory files or the
    /// mounted filesystems. Used by `execve` to load the target ELF image.
    pub fn read_path(&self, path: &str) -> Option<Vec<u8>> {
        let p = crate::vfs::normalize(path);
        if let Some(data) = self.files.get(&p) {
            return Some(data.clone());
        }
        // Guard against files we cannot stat, then read to EOF. Sources clamp
        // the length themselves, so usize::MAX is the safe "read it all".
        self.mounts.stat(&p)?;
        self.mounts.read_at(&p, 0, usize::MAX)
    }

    pub fn file_size(&self, path: &str) -> Option<usize> {
        let path = vfs::normalize(path);
        if let Some(data) = self.files.get(&path) {
            return Some(data.len());
        }
        self.mounts
            .stat(&path)
            .filter(|n| n.kind == NodeKind::File)
            .map(|n| n.size as usize)
    }

    /// `open(path)` — read-only convenience wrapper kept for tests and callers
    /// that do not care about flags.
    pub fn open(&mut self, path: &str) -> i64 {
        self.open_at(AT_FDCWD, path, O_RDONLY)
    }

    /// `openat(dirfd, path, flags)` — resolves against the mount table first,
    /// then the in-memory files.
    pub fn open_at(&mut self, dirfd: i64, path: &str, flags: u64) -> i64 {
        let Some(full) = self.resolve(dirfd, path) else {
            return EBADF;
        };

        // /dev/binder is the Binder IPC device. Android's servicemanager,
        // zygote and system_server open it during boot; expose it as a marker
        // fd whose ioctl() is handled by Vm (BINDER_WRITE_READ).
        if full == "/dev/binder" || full == "/dev/binder/" {
            return self.insert(Fd::Binder);
        }

        // In-memory files are a writable overlay on top of the mounted image:
        // a synthetic file injected at a path that also exists in the mount
        // (e.g. an overridden /system/etc/init/apexd.rc) must win. This keeps
        // open_at consistent with read_path/file_size, which already prefer
        // the in-memory layer.
        if flags & O_DIRECTORY == 0 {
            if let Some(data) = self.files.get(&full) {
                if flags & O_ACCMODE != O_RDONLY && flags & O_TRUNC != 0 {
                    self.files.insert(full.clone(), Vec::new());
                    return self.insert(Fd::File { path: full, data: Vec::new(), cursor: 0 });
                }
                let data = data.clone();
                return self.insert(Fd::File { path: full, data, cursor: 0 });
            }
        }

        let node = self.mounts.stat(&full);
        match node {
            Some(n) if n.kind == NodeKind::Dir => {
                if flags & O_ACCMODE != O_RDONLY {
                    return EISDIR;
                }
                let mut entries: Vec<(String, u8)> =
                    vec![(".".into(), DT_DIR), ("..".into(), DT_DIR)];
                for (name, kind) in self.mounts.list(&full) {
                    entries.push((name, kind_to_dtype(kind)));
                }
                return self.insert(Fd::Dir { path: full, entries, cursor: 0 });
            }
            Some(n) if n.kind == NodeKind::File => {
                if flags & O_ACCMODE != O_RDONLY && self.mounts.readonly(&full) {
                    return EROFS;
                }
                return self.insert(Fd::Mounted { path: full, cursor: 0, size: n.size });
            }
            Some(_) => return EINVAL,
            None => {}
        }

        // Synthetic directories (procfs stand-ins such as /proc/self/task).
        if let Some(children) = self.dirs.get(&full) {
            if flags & O_ACCMODE != O_RDONLY {
                return EISDIR;
            }
            let mut entries = vec![(".".into(), DT_DIR), ("..".into(), DT_DIR)];
            entries.extend(children.iter().cloned());
            return self.insert(Fd::Dir { path: full, entries, cursor: 0 });
        }

        // In-memory layer: the only writable one.
        if let Some(data) = self.files.get(&full) {
            if flags & O_DIRECTORY != 0 {
                return ENOTDIR;
            }
            if flags & O_ACCMODE != O_RDONLY && flags & O_TRUNC != 0 {
                self.files.insert(full.clone(), Vec::new());
                return self.insert(Fd::File { path: full, data: Vec::new(), cursor: 0 });
            }
            let data = data.clone();
            return self.insert(Fd::File { path: full, data, cursor: 0 });
        }
        if flags & O_CREAT != 0 {
            self.files.insert(full.clone(), Vec::new());
            return self.insert(Fd::File { path: full, data: Vec::new(), cursor: 0 });
        }
        ENOENT
    }

    fn insert(&mut self, fd: Fd) -> i64 {
        let n = self.next_fd;
        self.next_fd += 1;
        self.fds.insert(n, fd);
        n as i64
    }

    /// Resolve a possibly relative path against `dirfd`.
    fn resolve(&self, dirfd: i64, path: &str) -> Option<String> {
        if path.starts_with('/') {
            return Some(vfs::normalize(path));
        }
        if dirfd == AT_FDCWD {
            return Some(vfs::normalize(&format!("/{path}")));
        }
        let base = match self.fds.get(&(dirfd as u64)) {
            Some(Fd::Dir { path, .. }) => path.clone(),
            Some(_) => return None,
            None => return None,
        };
        Some(vfs::normalize(&format!("{base}/{path}")))
    }

    pub fn close(&mut self, fd: u64) -> i64 {
        let existed = self.fds.remove(&fd).is_some();
        self.cloexec.remove(&fd);
        if existed { 0 } else { EBADF }
    }

    /// Mark a descriptor close-on-exec (O_CLOEXEC / SOCK_CLOEXEC).
    pub fn mark_cloexec(&mut self, fd: i64) {
        if fd >= 0 {
            self.cloexec.insert(fd as u64);
        }
    }

    /// dup() clears the close-on-exec flag on the new descriptor (POSIX).
    pub fn clear_cloexec(&mut self, fd: i64) {
        if fd >= 0 {
            self.cloexec.remove(&(fd as u64));
        }
    }

    /// Close every close-on-exec descriptor, as a successful execve() must.
    /// Returns the number closed (for diagnostics).
    pub fn close_cloexec(&mut self) -> usize {
        let doomed: Vec<u64> = self.cloexec.iter().copied().collect();
        let count = doomed.len();
        for fd in doomed {
            self.fds.remove(&fd);
        }
        self.cloexec.clear();
        count
    }

    /// `dup(fd)` — share the underlying descriptor state.
    pub fn dup(&mut self, fd: u64) -> i64 {
        let Some(existing) = self.fds.get(&fd) else {
            return EBADF;
        };
        let cloned = match existing {
            Fd::Out => Fd::Out,
            Fd::In { data, cursor } => Fd::In { data: data.clone(), cursor: *cursor },
            Fd::File { path, data, cursor } => {
                Fd::File { path: path.clone(), data: data.clone(), cursor: *cursor }
            }
            Fd::Mounted { path, cursor, size } => {
                Fd::Mounted { path: path.clone(), cursor: *cursor, size: *size }
            }
            Fd::Dir { path, entries, cursor } => {
                Fd::Dir { path: path.clone(), entries: entries.clone(), cursor: *cursor }
            }
            Fd::PipeRead(c) => Fd::PipeRead(Arc::clone(c)),
            Fd::PipeWrite(c) => Fd::PipeWrite(Arc::clone(c)),
            Fd::Socket { rx, tx } => Fd::Socket { rx: Arc::clone(rx), tx: Arc::clone(tx) },
            Fd::LogSocket => Fd::LogSocket,
            Fd::PropertySocket(c) => Fd::PropertySocket(Arc::clone(c)),
            Fd::Unconnected => Fd::Unconnected,
            Fd::Event(c) => Fd::Event(Arc::clone(c)),
            Fd::Epoll(i) => Fd::Epoll(*i),
            Fd::Binder => Fd::Binder,
        };
        self.insert(cloned)
    }

    /// Whether `fd` is logd's write socket. `writev` has to know: a log
    /// entry is spread across several iovecs, and decoding each fragment on
    /// its own loses the header that says where the payload starts.
    pub fn is_log_socket(&self, fd: u64) -> bool {
        matches!(self.fds.get(&fd), Some(Fd::LogSocket))
    }

    /// `socket(AF_UNIX, ...)` — the descriptor is inert until `connect`.
    pub fn socket(&mut self) -> i64 {
        self.insert(Fd::Unconnected)
    }

    /// `connect(fd, sockaddr_un*)` — the only address that means anything to
    /// us is logd's write socket, which becomes a host-side log printer.
    pub fn connect(&mut self, fd: u64, path: &str) -> i64 {
        match self.fds.get_mut(&fd) {
            Some(slot) => {
                if path == "/dev/socket/logdw" || path.ends_with("/logdw") {
                    *slot = Fd::LogSocket;
                    0
                } else if path.contains("property_service") || path.contains("/socket/") {
                    // bionic's __system_property_set commits the value into the
                    // shared prop_area first, then does send()+recv() on this
                    // socket. The real service echoes the prop_msg back as an
                    // ACK; our channel does the same so setprop completes.
                    *slot = Fd::PropertySocket(Channel::new());
                    0
                } else {
                    // No peer for other local sockets (netd, zygote, ...).
                    ECONNREFUSED
                }
            }
            None => EBADF,
        }
    }

    /// `pipe2(flags)` — returns `[read_fd, write_fd]`.
    pub fn pipe2(&mut self) -> (i64, i64) {
        let ch = Channel::new();
        let r = self.insert(Fd::PipeRead(Arc::clone(&ch)));
        let w = self.insert(Fd::PipeWrite(ch));
        (r, w)
    }

    /// `socketpair(AF_UNIX, SOCK_STREAM)` — two connected descriptors.
    pub fn socketpair(&mut self) -> (i64, i64) {
        let a = Channel::new();
        let b = Channel::new();
        let fd_a = self.insert(Fd::Socket { rx: Arc::clone(&a), tx: Arc::clone(&b) });
        let fd_b = self.insert(Fd::Socket { rx: b, tx: a });
        (fd_a, fd_b)
    }

    /// `eventfd2(initval, flags)` — a counter backed by a byte channel.
    pub fn eventfd2(&mut self) -> i64 {
        let ch = Channel::new();
        ch.push(&1u64.to_le_bytes());
        self.insert(Fd::Event(ch))
    }

    /// `signalfd4(fd, mask, flags, siginfo)` — init creates a signalfd and adds
    /// it to its epoll set at startup. We hand back a valid descriptor backed
    /// by an empty channel: it registers cleanly with epoll, and (since no
    /// real signals are delivered) simply never becomes readable.
    pub fn signalfd4(&mut self) -> i64 {
        self.insert(Fd::Event(Channel::new()))
    }

    /// signalfd4 backed by a caller-supplied channel. The VM keeps one shared
    /// SIGCHLD channel so that a forked child's exit() can wake PID 1's
    /// signalfd even after address spaces have been swapped; the Arc survives
    /// GuestFs deep-clones (fork) and execve (fd table kept).
    pub fn signalfd4_with(&mut self, ch: Arc<Channel>) -> i64 {
        self.insert(Fd::Event(ch))
    }

    /// `epoll_create1(flags)`.
    pub fn epoll_create1(&mut self) -> i64 {
        self.epolls.push(Epoll::default());
        let idx = self.epolls.len() - 1;
        self.insert(Fd::Epoll(idx))
    }

    /// `epoll_ctl(epfd, op, fd, events, data)`.
    pub fn epoll_ctl(&mut self, epfd: u64, op: u64, fd: u64, events: u32, data: u64) -> i64 {
        let Some(Fd::Epoll(idx)) = self.fds.get(&epfd) else {
            return EBADF;
        };
        let idx = *idx;
        if !self.fds.contains_key(&fd) {
            return EBADF;
        }
        let Some(epoll) = self.epolls.get_mut(idx) else {
            return EBADF;
        };
        match op {
            EPOLL_CTL_ADD => {
                if epoll.entries.contains_key(&fd) {
                    return EEXIST;
                }
                epoll.entries.insert(fd, (events, data));
                0
            }
            EPOLL_CTL_MOD => {
                if !epoll.entries.contains_key(&fd) {
                    return ENOENT;
                }
                epoll.entries.insert(fd, (events, data));
                0
            }
            EPOLL_CTL_DEL => {
                if epoll.entries.remove(&fd).is_none() {
                    return ENOENT;
                }
                0
            }
            _ => EINVAL,
        }
    }

    /// Collect up to `max` ready `(events, data)` pairs for an epoll instance.
    pub fn epoll_ready(&self, epfd: u64, max: usize) -> Result<Vec<(u32, u64)>, i64> {
        let Some(Fd::Epoll(idx)) = self.fds.get(&epfd) else {
            return Err(EBADF);
        };
        let Some(epoll) = self.epolls.get(*idx) else {
            return Err(EBADF);
        };
        if std::env::var_os("GRAFT_EPOLL_DIAG").is_some()
            && EPOLL_DIAG_COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 3
        {
            eprintln!("[EPOLL-DIAG] epfd={epfd} idx={idx} entries={}", epoll.entries.len());
            for (fd, (mask, data)) in &epoll.entries {
                let (r, w) = self.readiness(*fd);
                eprintln!("[EPOLL-DIAG]   fd={} kind={} mask={:#x} data={:#x} readable={} writable={}",
                    fd, self.fd_kind(*fd), mask, data, r, w);
            }
        }
        let mut out = Vec::new();
        for (fd, (mask, data)) in &epoll.entries {
            if out.len() >= max {
                break;
            }
            let (readable, writable) = self.readiness(*fd);
            let mut ready = 0u32;
            if readable && mask & EPOLLIN != 0 {
                ready |= EPOLLIN;
            }
            if writable && mask & EPOLLOUT != 0 {
                ready |= EPOLLOUT;
            }
            if ready != 0 {
                out.push((ready, *data));
            }
        }
        Ok(out)
    }

    /// Number of live descriptors (diagnostics only).
    pub fn live_count(&self) -> usize {
        self.fds.len()
    }

    /// Whether `fd` is a live descriptor in this table.
    /// Human-readable fd kind for diagnostics (e.g. which fd a busy poll waits on).
    pub fn fd_kind(&self, fd: u64) -> &'static str {
        match self.fds.get(&fd) {
            Some(Fd::Out) => "Out",
            Some(Fd::In { .. }) => "In",
            Some(Fd::File { .. }) => "File",
            Some(Fd::Mounted { .. }) => "Mounted",
            Some(Fd::Dir { .. }) => "Dir",
            Some(Fd::PipeRead(_)) => "PipeRead",
            Some(Fd::PipeWrite(_)) => "PipeWrite",
            Some(Fd::Socket { .. }) => "Socket",
            Some(Fd::LogSocket) => "LogSocket",
            Some(Fd::PropertySocket(_)) => "PropertySocket",
            Some(Fd::Unconnected) => "Unconnected",
            Some(Fd::Event(_)) => "Event",
            Some(Fd::Epoll(_)) => "Epoll",
            Some(Fd::Binder) => "Binder",
            None => "none",
        }
    }

    pub fn fd_exists(&self, fd: u64) -> bool {
        self.fds.contains_key(&fd)
    }

    /// Whether `fd` is the Binder device (`/dev/binder`).
    pub fn is_binder(&self, fd: u64) -> bool {
        matches!(self.fds.get(&fd), Some(Fd::Binder))
    }

    /// Whether a descriptor currently has data / can accept writes.
    pub fn readiness(&self, fd: u64) -> (bool, bool) {
        match self.fds.get(&fd) {
            Some(Fd::In { data, cursor }) | Some(Fd::File { data, cursor, .. }) => {
                (*cursor < data.len(), true)
            }
            Some(Fd::Mounted { cursor, size, .. }) => (*cursor < *size, false),
            Some(Fd::Dir { .. }) => (true, false),
            Some(Fd::PipeRead(c)) => (!c.is_empty(), false),
            Some(Fd::PipeWrite(_)) => (false, true),
            Some(Fd::Socket { rx, .. }) => (!rx.is_empty(), true),
            Some(Fd::Event(c)) => (!c.is_empty(), false),
            Some(Fd::Epoll(_)) => (false, false),
            Some(Fd::Out) => (false, true),
            Some(Fd::LogSocket) => (false, true),
            Some(Fd::PropertySocket(c)) => (!c.is_empty(), true),
            Some(Fd::Unconnected) => (false, false),
            // Binder replies are produced synchronously by ioctl(), so the
            // device is always "ready": a looper polling it will immediately
            // drain the BR replies we queued rather than busy-waiting.
            Some(Fd::Binder) => (true, true),
            None => (false, false),
        }
    }

    /// `read(fd, buf, count)` — returns bytes, appending captured output for Out.
    pub fn read(&mut self, fd: u64, count: usize) -> Result<Vec<u8>, i64> {
        self.pread(fd, count, None)
    }

    /// `pread64(fd, count, offset)` — `offset` `None` means "use the cursor".
    pub fn pread(&mut self, fd: u64, count: usize, offset: Option<u64>) -> Result<Vec<u8>, i64> {
        let mounts = &self.mounts;
        match self.fds.get_mut(&fd) {
            Some(Fd::In { data, cursor }) => {
                let start = match offset {
                    Some(o) => usize::try_from(o).map_err(|_| EINVAL)?,
                    None => *cursor,
                };
                if start >= data.len() {
                    if offset.is_none() {
                        *cursor = data.len();
                    }
                    return Ok(Vec::new());
                }
                let end = start.saturating_add(count).min(data.len());
                let out = data[start..end].to_vec();
                if offset.is_none() {
                    *cursor = end;
                }
                Ok(out)
            }
            Some(Fd::File { data, cursor, .. }) => {
                let start = match offset {
                    Some(o) => usize::try_from(o).map_err(|_| EINVAL)?,
                    None => *cursor,
                };
                if start >= data.len() {
                    if offset.is_none() {
                        *cursor = data.len();
                    }
                    return Ok(Vec::new());
                }
                let end = start.saturating_add(count).min(data.len());
                let out = data[start..end].to_vec();
                if offset.is_none() {
                    *cursor = end;
                }
                Ok(out)
            }
            Some(Fd::Mounted { path, cursor, size }) => {
                let start = offset.unwrap_or(*cursor);
                let data = mounts
                    .read_at(path, start, count)
                    .ok_or(ENOENT)?;
                if offset.is_none() {
                    *cursor = start.saturating_add(data.len() as u64);
                    if *cursor > *size {
                        *cursor = *size;
                    }
                }
                Ok(data)
            }
            Some(Fd::PipeRead(ch)) | Some(Fd::Event(ch)) => {
                if ch.is_empty() {
                    return Err(EAGAIN);
                }
                Ok(ch.take(count))
            }
            Some(Fd::Socket { rx, .. }) => {
                if rx.is_empty() {
                    return Err(EAGAIN);
                }
                Ok(rx.take(count))
            }
            // property_service ACK: the message bionic just sent is echoed
            // back. If nothing has been sent yet, behave like a blocking
            // stream socket with no data (EAGAIN) rather than a bad fd.
            Some(Fd::PropertySocket(c)) => {
                if c.is_empty() {
                    return Err(EAGAIN);
                }
                Ok(c.take(count))
            }
            Some(Fd::Dir { .. }) => Err(EISDIR),
            Some(Fd::Out)
            | Some(Fd::PipeWrite(_))
            | Some(Fd::Epoll(_))
            | Some(Fd::LogSocket)
            | Some(Fd::Binder)
            | Some(Fd::Unconnected)
            | None => Err(EBADF),
        }
    }

    /// `lseek(fd, offset, whence)` — only seekable in-memory descriptors.
    pub fn lseek(&mut self, fd: u64, offset: i64, whence: u32) -> i64 {
        let entry = match self.fds.get_mut(&fd) {
            Some(entry) => entry,
            None => return EBADF,
        };
        let (data_len, cursor): (u64, u64) = match entry {
            Fd::In { data, cursor } => (data.len() as u64, *cursor as u64),
            Fd::File { data, cursor, .. } => (data.len() as u64, *cursor as u64),
            Fd::Mounted { size, cursor, .. } => (*size, *cursor),
            Fd::Out
            | Fd::PipeRead(_)
            | Fd::PipeWrite(_)
            | Fd::Socket { .. }
            | Fd::Event(_)
            | Fd::LogSocket
            | Fd::PropertySocket(_)
            | Fd::Binder
            | Fd::Unconnected => return ESPIPE,
            Fd::Dir { .. } | Fd::Epoll(_) => return EINVAL,
        };
        let base = match whence {
            0 => 0i64,             // SEEK_SET
            1 => cursor as i64,    // SEEK_CUR
            2 => data_len as i64,  // SEEK_END
            _ => return EINVAL,
        };
        let Some(new_pos) = base.checked_add(offset) else {
            return EINVAL;
        };
        if new_pos < 0 {
            return EINVAL;
        }
        match entry {
            Fd::In { cursor, .. } | Fd::File { cursor, .. } => *cursor = new_pos as usize,
            Fd::Mounted { cursor, .. } => *cursor = new_pos as u64,
            _ => {}
        }
        new_pos
    }

    /// `write(fd, data)` — returns number of bytes accepted; Out appends to
    /// `sink` so the VM captures guest stdout.
    pub fn write(&mut self, fd: u64, data: &[u8], sink: &mut Vec<u8>) -> i64 {
        match self.fds.get_mut(&fd) {
            Some(Fd::Out) => {
                sink.extend_from_slice(data);
                data.len() as i64
            }
            Some(Fd::File { path, data: file, cursor }) => {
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
                // Keep the in-memory table in sync so stat()/getdents() see it.
                let snapshot = file.clone();
                let path = path.clone();
                self.files.insert(path, snapshot);
                data.len() as i64
            }
            Some(Fd::PipeWrite(ch)) | Some(Fd::Event(ch)) => {
                ch.push(data);
                data.len() as i64
            }
            Some(Fd::Socket { tx, .. }) => {
                tx.push(data);
                data.len() as i64
            }
            Some(Fd::LogSocket) => {
                emit_android_log(data);
                data.len() as i64
            }
            Some(Fd::PropertySocket(c)) => {
                // The value already lives in the prop_area mmap. The real
                // property_service echoes the prop_msg back with `cmd` set to
                // the result code (0 = success). bionic sends SETPROP2 with
                // cmd=0x20001; echoing it verbatim makes setprop report the
                // bogus error "<unknown> (0x20001)". Clear the leading u32 so
                // the ACK reads as PROP_SUCCESS.
                let mut ack = data.to_vec();
                if ack.len() >= 4 {
                    ack[0..4].fill(0);
                }
                c.push(&ack);
                data.len() as i64
            }
            Some(Fd::Unconnected) => ENOTCONN,
            Some(Fd::Mounted { .. }) => EROFS,
            Some(Fd::Dir { .. }) => EBADF,
            Some(Fd::In { .. })
            | Some(Fd::PipeRead(_))
            | Some(Fd::Epoll(_))
            | Some(Fd::Binder)
            | None => EBADF,
        }
    }

    /// `pwrite64(fd, data, offset)`.
    pub fn pwrite(&mut self, fd: u64, data: &[u8], offset: u64) -> i64 {
        let Some(Fd::File { path, data: file, cursor }) = self.fds.get_mut(&fd) else {
            return match self.fds.get(&fd) {
                Some(Fd::Mounted { .. }) => EROFS,
                Some(_) => ESPIPE,
                None => EBADF,
            };
        };
        let Ok(start) = usize::try_from(offset) else {
            return EINVAL;
        };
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
        let snapshot = file.clone();
        let path = path.clone();
        self.files.insert(path, snapshot);
        data.len() as i64
    }

    /// `fstat(fd)`.
    pub fn fstat(&self, fd: u64) -> Result<Stat, i64> {
        match self.fds.get(&fd) {
            Some(Fd::Out) | Some(Fd::PipeWrite(_)) | Some(Fd::LogSocket) | Some(Fd::PropertySocket(_)) | Some(Fd::Unconnected) | Some(Fd::Binder) => Ok(Stat {
                mode: 0o020666,
                size: 0,
                ino: fd,
                nlink: 1,
                blksize: 4096,
                blocks: 0,
            }),
            Some(Fd::In { data, .. }) => Ok(Stat {
                mode: 0o100644,
                size: data.len() as u64,
                ino: fd,
                nlink: 1,
                blksize: 4096,
                blocks: (data.len() as u64).div_ceil(512),
            }),
            Some(Fd::File { data, path, .. }) => Ok(Stat {
                mode: 0o100644,
                size: data.len() as u64,
                ino: fnv1a(path.as_bytes()),
                nlink: 1,
                blksize: 4096,
                blocks: (data.len() as u64).div_ceil(512),
            }),
            Some(Fd::Mounted { path, size, .. }) => Ok(Stat {
                mode: 0o100644,
                size: *size,
                ino: fnv1a(path.as_bytes()),
                nlink: 1,
                blksize: 4096,
                blocks: size.div_ceil(512),
            }),
            Some(Fd::Dir { path, .. }) => Ok(Stat {
                mode: 0o040755,
                size: 4096,
                ino: fnv1a(path.as_bytes()),
                nlink: 2,
                blksize: 4096,
                blocks: 8,
            }),
            Some(Fd::PipeRead(_))
            | Some(Fd::Socket { .. })
            | Some(Fd::Event(_))
            | Some(Fd::Epoll(_)) => Ok(Stat {
                mode: 0o010600,
                size: 0,
                ino: fd,
                nlink: 1,
                blksize: 4096,
                blocks: 0,
            }),
            None => Err(EBADF),
        }
    }

    /// `ftruncate(fd, length)` — bionic uses this to size freshly created
    /// property-area files under /dev/__properties__. Grow with zeros and
    /// shrink by dropping bytes. Returns EBADF for non-regular descriptors.
    pub fn ftruncate(&mut self, fd: u64, length: u64) -> i64 {
        let len = match usize::try_from(length) {
            Ok(v) => v,
            Err(_) => return EINVAL,
        };
        match self.fds.get_mut(&fd) {
            Some(Fd::File { data, path, .. }) => {
                data.resize(len, 0);
                // Persist the new size into the in-memory file table so a
                // later open/stat observes it.
                self.files.insert(path.clone(), data.clone());
                0
            }
            Some(Fd::In { .. })
            | Some(Fd::Mounted { .. })
            | Some(Fd::Out)
            | Some(Fd::Dir { .. })
            | Some(Fd::PipeRead(_))
            | Some(Fd::PipeWrite(_))
            | Some(Fd::Socket { .. })
            | Some(Fd::LogSocket)
            | Some(Fd::PropertySocket(_))
            | Some(Fd::Unconnected)
            | Some(Fd::Event(_))
            | Some(Fd::Epoll(_))
            | Some(Fd::Binder)
            | None => EBADF,
        }
    }

    /// `stat`/`newfstatat` by path.
    pub fn stat_path(&self, path: &str) -> Result<Stat, i64> {
        let path = vfs::normalize(path);
        if let Some(children) = self.dirs.get(&path) {
            return Ok(Stat {
                mode: 0o040755,
                size: 4096,
                ino: fnv1a(path.as_bytes()),
                nlink: 2 + children.len() as u32,
                blksize: 4096,
                blocks: 8,
            });
        }
        if let Some(data) = self.files.get(&path) {
            return Ok(Stat {
                mode: 0o100644,
                size: data.len() as u64,
                ino: fnv1a(path.as_bytes()),
                nlink: 1,
                blksize: 4096,
                blocks: (data.len() as u64).div_ceil(512),
            });
        }
        let Some(node) = self.mounts.stat(&path) else {
            return Err(ENOENT);
        };
        Ok(Stat {
            mode: node.mode as u32,
            size: node.size,
            ino: fnv1a(path.as_bytes()),
            nlink: if node.kind == NodeKind::Dir { 2 } else { 1 },
            blksize: 4096,
            blocks: node.size.div_ceil(512),
        })
    }

    /// `getdents64(fd, max_bytes)` — emits `linux_dirent64` records.
    pub fn getdents64(&mut self, fd: u64, max_bytes: usize) -> Result<Vec<u8>, i64> {
        let Some(Fd::Dir { entries, cursor, .. }) = self.fds.get_mut(&fd) else {
            return Err(ENOTDIR);
        };
        let mut out = Vec::new();
        while *cursor < entries.len() {
            let (name, dtype) = &entries[*cursor];
            let name_len = name.len() + 1;
            // d_ino 8 + d_off 8 + d_reclen 2 + d_type 1 + name + NUL, 8-aligned.
            let reclen = (19 + name_len).div_ceil(8) * 8;
            if out.len() + reclen > max_bytes {
                break;
            }
            let mut rec = vec![0u8; reclen];
            let ino = fnv1a(name.as_bytes());
            rec[0..8].copy_from_slice(&ino.to_le_bytes());
            rec[8..16].copy_from_slice(&((*cursor as i64) + 1).to_le_bytes());
            rec[16..18].copy_from_slice(&(reclen as u16).to_le_bytes());
            rec[18] = *dtype;
            rec[19..19 + name.len()].copy_from_slice(name.as_bytes());
            out.extend_from_slice(&rec);
            *cursor += 1;
        }
        Ok(out)
    }

    /// Symlink target for `readlinkat`, if any source can decode one.
    pub fn readlink(&self, path: &str) -> Option<String> {
        self.mounts.readlink(&vfs::normalize(path))
    }
}

/// Stable 64-bit hash used as a synthetic inode number.
fn fnv1a(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        hash ^= *b as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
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

    #[test]
    fn openat_creates_and_truncates() {
        let mut fs = GuestFs::new();
        let fd = fs.open_at(AT_FDCWD, "/new.txt", O_CREAT | O_RDWR);
        assert!(fd >= 3);
        let mut sink = Vec::new();
        assert_eq!(fs.write(fd as u64, b"abc", &mut sink), 3);
        assert_eq!(fs.stat_path("/new.txt").unwrap().size, 3);

        let fd2 = fs.open_at(AT_FDCWD, "/new.txt", O_RDWR | O_TRUNC);
        assert_eq!(fs.stat_path("/new.txt").unwrap().size, 0);
        assert_eq!(fs.close(fd2 as u64), 0);
        assert_eq!(fs.open_at(AT_FDCWD, "/nope", O_RDONLY), ENOENT);
    }

    #[test]
    fn relative_paths_resolve_against_a_dirfd() {
        let mut fs = GuestFs::new();
        fs.add_file("/base/file", b"data".to_vec());
        let dir = fs.open_at(AT_FDCWD, "/base", O_RDONLY | O_DIRECTORY);
        assert!(dir < 0, "a memory-only /base is not a directory: {dir}");
        // Without a real directory fd a relative path resolves against the cwd.
        let fd = fs.open_at(AT_FDCWD, "base/file", O_RDONLY);
        assert!(fd >= 3);
        assert_eq!(fs.read(fd as u64, 4).unwrap(), b"data");
    }

    #[test]
    fn pread_and_pwrite_do_not_move_the_cursor() {
        let mut fs = GuestFs::new();
        fs.add_file("/p", b"0123456789".to_vec());
        let fd = fs.open("/p") as u64;
        assert_eq!(fs.pread(fd, 3, Some(5)).unwrap(), b"567");
        assert_eq!(fs.pread(fd, 3, None).unwrap(), b"012");
        assert_eq!(fs.pwrite(fd, b"XY", 8), 2);
        assert_eq!(fs.pread(fd, 10, Some(0)).unwrap(), b"01234567XY");
        assert_eq!(fs.pwrite(1, b"x", 0), ESPIPE);
    }

    #[test]
    fn fstat_reports_size_and_mode() {
        let mut fs = GuestFs::new();
        fs.add_file("/f", b"12345".to_vec());
        let fd = fs.open("/f") as u64;
        let st = fs.fstat(fd).unwrap();
        assert_eq!(st.size, 5);
        assert_eq!(st.mode, 0o100644);
        let bytes = st.encode();
        assert_eq!(u64::from_le_bytes(bytes[48..56].try_into().unwrap()), 5);
        assert_eq!(u32::from_le_bytes(bytes[16..20].try_into().unwrap()), 0o100644);
        assert_eq!(fs.fstat(99), Err(EBADF));
        assert_eq!(fs.stat_path("/f").unwrap().size, 5);
        assert_eq!(fs.stat_path("/zzz"), Err(ENOENT));
    }

    #[test]
    fn pipes_and_socketpairs_move_bytes() {
        let mut fs = GuestFs::new();
        let (r, w) = fs.pipe2();
        let mut sink = Vec::new();
        assert_eq!(fs.write(w as u64, b"ping", &mut sink), 4);
        assert_eq!(fs.read(r as u64, 4).unwrap(), b"ping");
        assert_eq!(fs.read(r as u64, 4), Err(EAGAIN));

        let (a, b) = fs.socketpair();
        assert_eq!(fs.write(a as u64, b"hi", &mut sink), 2);
        assert_eq!(fs.read(b as u64, 2).unwrap(), b"hi");
        assert_eq!(fs.write(b as u64, b"yo", &mut sink), 2);
        assert_eq!(fs.read(a as u64, 2).unwrap(), b"yo");
    }

    #[test]
    fn eventfd_counts_writes() {
        let mut fs = GuestFs::new();
        let fd = fs.eventfd2();
        assert_eq!(fs.read(fd as u64, 8).unwrap().len(), 8);
        assert_eq!(fs.read(fd as u64, 8), Err(EAGAIN));
        let mut sink = Vec::new();
        assert_eq!(fs.write(fd as u64, &7u64.to_le_bytes(), &mut sink), 8);
        assert_eq!(fs.read(fd as u64, 8).unwrap(), 7u64.to_le_bytes());
    }

    #[test]
    fn epoll_reports_readable_descriptors() {
        let mut fs = GuestFs::new();
        fs.add_file("/e", b"abc".to_vec());
        let file = fs.open("/e") as u64;
        let ep = fs.epoll_create1();
        assert!(ep >= 3);
        assert_eq!(fs.epoll_ctl(ep as u64, EPOLL_CTL_ADD, file, EPOLLIN, 0xdead), 0);
        assert_eq!(fs.epoll_ctl(ep as u64, EPOLL_CTL_ADD, file, EPOLLIN, 0xdead), EEXIST);
        let ready = fs.epoll_ready(ep as u64, 8).unwrap();
        assert_eq!(ready, vec![(EPOLLIN, 0xdead)]);
        // Drain the file: it is no longer readable.
        assert_eq!(fs.read(file, 8).unwrap().len(), 3);
        assert!(fs.epoll_ready(ep as u64, 8).unwrap().is_empty());
        assert_eq!(fs.epoll_ctl(ep as u64, EPOLL_CTL_DEL, file, 0, 0), 0);
        assert_eq!(fs.epoll_ctl(ep as u64, EPOLL_CTL_DEL, file, 0, 0), ENOENT);
        assert_eq!(fs.epoll_ready(99, 1), Err(EBADF));
    }

    #[test]
    fn dup_shares_pipe_channels() {
        let mut fs = GuestFs::new();
        let (r, w) = fs.pipe2();
        let w2 = fs.dup(w as u64);
        assert!(w2 >= 3);
        let mut sink = Vec::new();
        assert_eq!(fs.write(w2 as u64, b"z", &mut sink), 1);
        assert_eq!(fs.read(r as u64, 1).unwrap(), b"z");
        assert_eq!(fs.dup(999), EBADF);
    }

    #[test]
    fn getdents_lists_a_mounted_directory() {
        // Paths inside a source are relative to its mount point.
        let src = crate::vfs::MemSource::new();
        src.add_file("/a.so", b"x".to_vec());
        src.add_file("/b.so", b"y".to_vec());
        let mut fs = GuestFs::new();
        fs.mount("/system", Arc::new(src), true);
        let dir = fs.open_at(AT_FDCWD, "/system", O_RDONLY | O_DIRECTORY);
        assert!(dir >= 3, "dir open failed: {dir}");
        let buf = fs.getdents64(dir as u64, 4096).unwrap();
        let text = String::from_utf8_lossy(&buf).to_string();
        assert!(text.contains("a.so"), "{text}");
        assert!(text.contains("b.so"), "{text}");
        assert!(text.contains("."), "{text}");
        // Second call reaches the end.
        assert!(fs.getdents64(dir as u64, 4096).unwrap().is_empty());
        assert_eq!(fs.getdents64(1, 4096), Err(ENOTDIR));
    }

    #[test]
    fn property_socket_echoes_prop_msg_ack() {
        // bionic's __system_property_set sends a 128-byte prop_msg then blocks
        // in recv() waiting for property_service to echo it back. A read that
        // returns EBADF makes every setprop log "recv failed" — including
        // init's apexd.status=ready, which stalls the whole boot.
        let mut fs = GuestFs::new();
        let fd = fs.socket();
        assert_eq!(fs.connect(fd as u64, "/dev/socket/property_service"), 0);
        // Before any send, a read behaves like a stream with no data.
        assert_eq!(fs.read(fd as u64, 128), Err(EAGAIN));
        // A setprop sends a prop_msg: leading u32 is the command (SETPROP2).
        let mut msg = *b"prop_msg:apexd.status=ready\0\0\0\0\0\0\0\0\0\0\0\0";
        msg[0..4].copy_from_slice(&0x0002_0001u32.to_le_bytes());
        let mut sink = Vec::new();
        assert_eq!(fs.write(fd as u64, &msg, &mut sink), msg.len() as i64);
        // The ACK echoes the message but with cmd cleared to PROP_SUCCESS.
        let ack = fs.read(fd as u64, 128).unwrap();
        assert_eq!(&ack[0..4], &0u32.to_le_bytes());
        assert_eq!(&ack[4..], &msg[4..]);
        // Second read drains the channel.
        assert_eq!(fs.read(fd as u64, 128), Err(EAGAIN));
    }

    #[test]
    fn mounted_files_are_read_only() {
        let src = crate::vfs::MemSource::new();
        src.add_file("/lib.so", b"ELF".to_vec());
        let mut fs = GuestFs::new();
        fs.mount("/system", Arc::new(src), true);
        let fd = fs.open("/system/lib.so") as u64;
        assert_eq!(fs.read(fd, 3).unwrap(), b"ELF");
        let mut sink = Vec::new();
        assert_eq!(fs.write(fd, b"x", &mut sink), EROFS);
        assert_eq!(fs.open_at(AT_FDCWD, "/system/lib.so", O_WRONLY), EROFS);
        assert_eq!(fs.file_size("/system/lib.so"), Some(3));
        assert!(fs.contains("/system/lib.so"));
        assert_eq!(fs.open("/system/missing.so"), ENOENT);
    }
}
