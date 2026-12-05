// Freestanding AArch64 guest that validates real in-process threads:
// clone(CLONE_VM|CLONE_THREAD) on a freshly mmapped stack, a pipe hand-off
// between the two threads, and a futex wait/wake pair. No libc — raw `svc #0`.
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

static long sc6(long n, long a, long b, long c, long d, long e, long f) {
    register long x8 asm("x8") = n;
    register long x0 asm("x0") = a;
    register long x1 asm("x1") = b;
    register long x2 asm("x2") = c;
    register long x3 asm("x3") = d;
    register long x4 asm("x4") = e;
    register long x5 asm("x5") = f;
    asm volatile("svc #0"
                 : "+r"(x0)
                 : "r"(x8), "r"(x1), "r"(x2), "r"(x3), "r"(x4), "r"(x5)
                 : "memory");
    return x0;
}

static volatile int flag = 0;
// Kept in .bss, not on the stack: after clone() the child runs with a fresh
// stack pointer, so anything it touches must be addressed absolutely.
// `int`, not `long`: the kernel's pipe2 writes `int pipefd[2]`.
static int sv[2];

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
    const char *p = "thread fail ";
    for (long i = 0; p[i]; i++) buf[n++] = p[i];
    char num[32];
    long m = utoa((u64)code, num);
    for (long i = 0; i < m; i++) buf[n++] = num[i];
    buf[n++] = '\n';
    sc3(64, 1, (long)buf, n);
    return 1;
}

int run(void) {
    if (sc4(59, (long)sv, 0, 0, 0) != 0) return fail(1); // pipe2

    // mmap(NULL, 64 KiB, PROT_READ|PROT_WRITE, MAP_PRIVATE|MAP_ANONYMOUS, -1, 0)
    long mem = sc6(222, 0, 65536, 3, 0x22, -1, 0);
    if (mem < 0) return fail(2);
    // Leave headroom above the child stack pointer: it inherits a frame layout
    // whose slots sit at positive offsets from sp.
    long stack = (mem + 65536 - 8192) & ~0xf;

    // CLONE_VM|CLONE_FS|CLONE_FILES|CLONE_SIGHAND|CLONE_THREAD
    long flags = 0x100 | 0x200 | 0x400 | 0x800 | 0x10000;
    long tid = sc4(220, flags, stack, 0, 0); // clone
    if (tid == 0) {
        // Child: hand a message to the parent, publish the futex word, exit.
        sc3(64, sv[1], (long)"child\n", 6);
        flag = 1;
        sc4(98, (long)&flag, 1 /*FUTEX_WAKE*/, 1, 0);
        sc3(93, 0, 0, 0); // exit (thread only)
        return 0;
    }
    if (tid < 0) return fail(3);

    char buf[8];
    long n = sc3(63, sv[0], (long)buf, 6); // blocks until the child writes
    if (n != 6) return fail(4);
    if (buf[0] != 'c' || buf[1] != 'h' || buf[2] != 'i' || buf[3] != 'l' || buf[4] != 'd') {
        return fail(5);
    }

    long fr = sc4(98, (long)&flag, 0 /*FUTEX_WAIT*/, 0, 0);
    if (fr != 0 && fr != -11) return fail(6); // 0 or -EAGAIN both acceptable

    sc3(57, sv[0], 0, 0);
    sc3(57, sv[1], 0, 0);

    const char *ok = "thread ok\n";
    sc3(64, 1, (long)ok, 10);
    return 0;
}

__asm__(".global _start\n_start:\n bl run\n mov x8,#93\n mov x0,#0\n svc #0\n");
