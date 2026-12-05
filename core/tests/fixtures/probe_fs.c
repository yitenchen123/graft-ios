// Freestanding AArch64 guest that validates the VFS layer end to end:
// openat / fstat / read / pread64 / getdents64 against a mounted EROFS image,
// plus an ENOENT check. No libc: every call goes straight through `svc #0`.
typedef unsigned long u64;

static long sc3(long n, long a, long b, long c) {
    register long x8 asm("x8") = n;
    register long x0 asm("x0") = a;
    register long x1 asm("x1") = b;
    register long x2 asm("x2") = c;
    asm volatile("svc #0" : "+r"(x0) : "r"(x8), "r"(x1), "r"(x2) : "memory");
    return x0;
}

static long sc4(long n, long a, long b, long c, long d) {
    register long x8 asm("x8") = n;
    register long x0 asm("x0") = a;
    register long x1 asm("x1") = b;
    register long x2 asm("x2") = c;
    register long x3 asm("x3") = d;
    asm volatile("svc #0" : "+r"(x0) : "r"(x8), "r"(x1), "r"(x2), "r"(x3) : "memory");
    return x0;
}

// asm-generic `struct stat` as the guest kernel would lay it out.
struct stat_ {
    unsigned long st_dev;
    unsigned long st_ino;
    unsigned int st_mode;
    unsigned int st_nlink;
    unsigned int st_uid;
    unsigned int st_gid;
    unsigned long st_rdev;
    unsigned long __pad1;
    long st_size;
    int st_blksize;
    int __pad2;
    long st_blocks;
    long st_atime;
    unsigned long st_atime_nsec;
    long st_mtime;
    unsigned long st_mtime_nsec;
    long st_ctime;
    unsigned long st_ctime_nsec;
    unsigned int __unused4;
    unsigned int __unused5;
};

static long utoa(u64 v, char *out) {
    char tmp[32];
    long i = 0;
    if (v == 0) {
        out[0] = '0';
        return 1;
    }
    while (v) {
        tmp[i++] = (char)('0' + (v % 10));
        v /= 10;
    }
    for (long j = 0; j < i; j++) out[j] = tmp[i - 1 - j];
    return i;
}

static long fail(long code) {
    char buf[32];
    long n = 0;
    const char *p = "fs fail ";
    for (long i = 0; p[i]; i++) buf[n++] = p[i];
    char num[32];
    long m = utoa((u64)code, num);
    for (long i = 0; i < m; i++) buf[n++] = num[i];
    buf[n++] = '\n';
    sc3(64, 1, (long)buf, n);
    return 1;
}

int run(void) {
    const char *path = "/system/bin/hello";
    long fd = sc4(56, -100, (long)path, 0, 0); // openat(AT_FDCWD, path, O_RDONLY)
    if (fd < 0) return fail(1);

    struct stat_ st;
    if (sc3(80, fd, (long)&st, 0) != 0) return fail(2); // fstat
    if (st.st_size <= 0) return fail(3);

    char magic[4];
    if (sc3(63, fd, (long)magic, 4) != 4) return fail(4); // read
    if (magic[0] != 0x7f || magic[1] != 'E' || magic[2] != 'L' || magic[3] != 'F') {
        return fail(5);
    }

    char tail[3];
    if (sc4(67, fd, (long)tail, 3, 1) != 3) return fail(6); // pread64 at offset 1
    if (tail[0] != 'E' || tail[1] != 'L' || tail[2] != 'F') return fail(7);

    if (sc3(57, fd, 0, 0) != 0) return fail(8); // close

    long dir = sc4(56, -100, (long)"/system", 0200000, 0); // O_DIRECTORY
    if (dir < 0) return fail(9);

    char buf[512];
    long n = sc3(61, dir, (long)buf, 512); // getdents64
    if (n <= 0) return fail(10);

    int found = 0;
    for (long off = 0; off + 19 <= n;) {
        unsigned short reclen = *(unsigned short *)(buf + off + 16);
        const char *name = buf + off + 19;
        if (name[0] == 'b' && name[1] == 'i' && name[2] == 'n' && name[3] == 0) found = 1;
        if (reclen == 0) break;
        off += reclen;
    }
    sc3(57, dir, 0, 0);
    if (!found) return fail(11);

    long bad = sc4(56, -100, (long)"/system/nope", 0, 0);
    if (bad != -2) return fail(12); // -ENOENT

    const char *ok = "fs ok\n";
    sc3(64, 1, (long)ok, 6);
    return 0;
}

__asm__(".global _start\n_start:\n bl run\n mov x8,#93\n mov x0,#0\n svc #0\n");
