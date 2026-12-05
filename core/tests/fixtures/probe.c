// Freestanding AArch64 guest used to validate the interpreter against real
// compiler output. No libc: output and exit go straight through `svc #0`.
typedef unsigned long u64;

static long sc3(long n, long a, long b, long c) {
    register long x8 asm("x8") = n;
    register long x0 asm("x0") = a;
    register long x1 asm("x1") = b;
    register long x2 asm("x2") = c;
    asm volatile("svc #0" : "+r"(x0) : "r"(x8), "r"(x1), "r"(x2) : "memory");
    return x0;
}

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

static int fib(int n) { return n < 2 ? n : fib(n - 1) + fib(n - 2); }

static u64 mix(u64 a, u64 b) {
    u64 s = (a << 3) ^ (b >> 2);
    u64 p = a * b;
    u64 d = b ? a / b : 0;
    return s + p - d;
}

int run(void) {
    char buf[64];
    long n = 0;
    const char *p = "probe ";
    for (long i = 0; p[i]; i++) buf[n++] = p[i];
    char num[32];
    long m = utoa(mix((u64)fib(10) + 7, 13), num);
    for (long i = 0; i < m; i++) buf[n++] = num[i];
    buf[n++] = '\n';
    sc3(64, 1, (long)buf, n);
    return 0;
}

__asm__(".global _start\n_start:\n bl run\n mov x8,#93\n mov x0,#0\n svc #0\n");
