/* Real Android bionic startup probe.
 *
 * Statically linked against the NDK's bionic so it exercises the real
 * __libc_init / TLS setup / linker-relocated startup path, not a toy libc.
 * Prints through bionic's printf (which drags in the formatted-output and
 * SIMD memcpy helpers we need to support).
 */
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>

int main(int argc, char **argv) {
    char buf[64];
    memset(buf, 0, sizeof buf);
    memcpy(buf, "hello from bionic", 17);
    long page = sysconf(_SC_PAGESIZE);
    printf("%s argc=%d pagesz=%ld\n", buf, argc, page);
    return 0;
}
