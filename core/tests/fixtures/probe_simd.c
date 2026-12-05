typedef unsigned long u64;
static long sc3(long n, long a, long b, long c) {
    register long x8 asm("x8") = n;
    register long x0 asm("x0") = a;
    register long x1 asm("x1") = b;
    register long x2 asm("x2") = c;
    asm volatile("svc #0" : "+r"(x0) : "r"(x8), "r"(x1), "r"(x2) : "memory");
    return x0;
}
static char *itoa(long v, char *out) {
    char tmp[24]; int i = 0, neg = v < 0; unsigned long u = neg ? (unsigned long)(-v) : (unsigned long)v;
    if (!u) tmp[i++] = '0';
    while (u) { tmp[i++] = '0' + (u % 10); u /= 10; }
    if (neg) *out++ = '-';
    while (i) *out++ = tmp[--i];
    return out;
}
volatile int seed = 3;
int run(void) {
    int a[32], b[32], c[32];
    for (int i = 0; i < 32; i++) { a[i] = i; b[i] = 3 * i + seed; }
    for (int i = 0; i < 32; i++) c[i] = a[i] + 2 * b[i];
    long sum = 0;
    for (int i = 0; i < 32; i++) sum += c[i];
    char src[64], dst[64];
    for (int i = 0; i < 64; i++) src[i] = (char)(i * 7 + seed);
    for (int i = 0; i < 64; i++) dst[i] = src[i];
    long bytes = 0;
    for (int i = 0; i < 64; i++) bytes += (unsigned char)dst[i];
    double d = 1.5 + 2.25 + 0.5;
    float f = (float)sum * 0.25f;
    int q = (int)((double)f * d);
    long total = sum + bytes + q;
    char buf[64]; long n = 0;
    const char *p = "simd ";
    while (*p) buf[n++] = *p++;
    char *e = itoa(total, buf + n); n = e - buf; buf[n++] = '\n';
    sc3(64, 1, (long)buf, n);
    return 0;
}
__asm__(".global _start\n_start:\n bl run\n mov x8,#93\n mov x0,#0\n svc #0\n");
