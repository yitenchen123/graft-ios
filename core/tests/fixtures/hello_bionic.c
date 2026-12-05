/* A *real* statically linked Android/bionic executable.
 *
 * The other guest fixtures are freestanding and issue raw syscalls, so they
 * only prove the syscall layer. This one is linked against the NDK's static
 * bionic (libc.a + libm.a + crtbegin_static.o), which means the runtime has to
 * survive bionic's own startup: auxv parsing, TLS self-initialisation
 * (pthread_internal_t + static TLS block), malloc, stdio, and the syscalls
 * bionic issues on the way to `main`.
 */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <sys/auxv.h>

int main(int argc, char **argv) {
    char *buf = malloc(64);
    if (buf == NULL) {
        return 2;
    }
    strcpy(buf, "bionic");
    if (strlen(buf) != 6) {
        return 3;
    }
    printf("hello from %s argc=%d pagesz=%lu\n", buf, argc,
           (unsigned long)getauxval(AT_PAGESZ));
    fflush(stdout);
    free(buf);
    return 0;
}
