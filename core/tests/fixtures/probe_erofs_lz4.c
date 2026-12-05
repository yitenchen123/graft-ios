// Freestanding AArch64 guest that reads *z_erofs compressed* files out of a
// mounted EROFS image through the normal syscall path (openat / fstat / read /
// pread64 / lseek) and verifies every byte.
//
// No libc: each call goes straight through `svc #0`, so this validates the
// runtime's syscall + VFS + decompression chain rather than a libc port.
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

static char buf[8192];
static u64 bad_idx;
static u64 bad_got;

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

static long fail_at(long code, u64 idx) {
    char out[64];
    long n = 0;
    const char *p = "lz4 fail ";
    for (long i = 0; p[i]; i++) out[n++] = p[i];
    char num[32];
    long m = utoa((u64)code, num);
    for (long i = 0; i < m; i++) out[n++] = num[i];
    out[n++] = '@';
    m = utoa(idx, num);
    for (long i = 0; i < m; i++) out[n++] = num[i];
    out[n++] = '=';
    m = utoa(bad_got, num);
    for (long i = 0; i < m; i++) out[n++] = num[i];
    out[n++] = '\n';
    sc3(64, 1, (long)out, n);
    return 1;
}

static long fail(long code) { return fail_at(code, 0); }

static long utoa_dec(u64 v, char *out) { return utoa(v, out); }

static unsigned char big_byte(u64 i) { return (unsigned char)(((i >> 6) % 251) & 0xFF); }

static u64 xorshift_next(u64 *state) {
    u64 s = *state;
    s ^= s << 13;
    s ^= s >> 7;
    s ^= s << 17;
    *state = s;
    return (s >> 24) & 0xFF;
}

// Read a whole file with read() and hand each chunk to `check`.
static long slurp(const char *path, long expect_size, int kind) {
    long fd = sc4(56, -100, (long)path, 0, 0); // openat(AT_FDCWD, path, O_RDONLY)
    if (fd < 0) return -1;

    struct stat_ st;
    if (sc3(80, fd, (long)&st, 0) != 0) return -2;
    if (st.st_size != expect_size) return -3;

    u64 state = (kind == 1) ? 0x243F6A8885A308D3UL : 0x9E3779B97F4A7C15UL;
    u64 pos = 0;
    while (pos < (u64)expect_size) {
        long want = (long)((u64)expect_size - pos);
        if (want > (long)sizeof(buf)) want = (long)sizeof(buf);
        long got = sc3(63, fd, (long)buf, want); // read
        if (got <= 0) { bad_got = (u64)got; return -4; }
        for (long i = 0; i < got; i++) {
            u64 idx = pos + (u64)i;
            unsigned char want_byte;
            if (kind == 0) {
                want_byte = big_byte(idx);
            } else if (kind == 1) {
                want_byte = (unsigned char)xorshift_next(&state);
            } else {
                want_byte = (idx < 32768UL) ? big_byte(idx)
                                            : (unsigned char)xorshift_next(&state);
            }
            if ((unsigned char)buf[i] != want_byte) {
                bad_idx = idx;
                bad_got = (unsigned char)buf[i];
                return -5;
            }
        }
        pos += (u64)got;
    }
    if (sc3(57, fd, 0, 0) != 0) return -6; // close
    return 0;
}

int run(void) {
    long r = slurp("/lib/big.bin", 40000, 0);
    if (r != 0) return fail(100 + -r);

    r = slurp("/lib/rand.bin", 20000, 1);
    if (r != 0) return fail(200 + -r);

    r = slurp("/lib/mix.bin", 65536, 2);
    if (r != 0) return fail_at(300 + -r, bad_idx);

    // pread64 across a physical-cluster boundary inside mix.bin: the 9th
    // cluster starts at logical 63013, so a 3-byte read at 63012 straddles it.
    long fd = sc4(56, -100, (long)"/lib/mix.bin", 0, 0);
    if (fd < 0) return fail(400);
    char probe[3];
    if (sc4(67, fd, (long)probe, 3, 63012) != 3) return fail(401);
    {
        u64 state = 0x9E3779B97F4A7C15UL;
        for (u64 i = 32768; i < 63012; i++) xorshift_next(&state);
        u64 a = xorshift_next(&state);
        u64 b = xorshift_next(&state);
        if ((unsigned char)probe[0] != (unsigned char)(a & 0xFF)) return fail(402);
        if ((unsigned char)probe[1] != (unsigned char)(b & 0xFF)) return fail(403);
    }
    // lseek to the end must report the real size.
    if (sc3(62, fd, 0, 2) != 65536) return fail(404); // lseek(fd, 0, SEEK_END)
    sc3(57, fd, 0, 0);

    const char *ok = "lz4 ok\n";
    sc3(64, 1, (long)ok, 7);
    return 0;
}

__asm__(".global _start\n_start:\n bl run\n mov x8,#93\n mov x0,#0\n svc #0\n");
