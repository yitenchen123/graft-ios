// M2 syscall-chain fixture: openat/read/write/close/brk then exit.
// Opens "/hello" (preloaded with "M2-OK\n"), reads 6 bytes, writes to stdout.
    .section .rodata
path:
    .asciz "/hello"

    // The read() destination must live in a writable segment. Keeping it in
    // .rodata (inside the RX PT_LOAD) made the fixture pass only because the
    // old memory model ignored page permissions.
    .section .bss
    .align 4
buf:
    .space 16

    .section .text
    .global _start
_start:
    // brk(0) query — must return a valid heap base
    mov     x0, #0
    mov     x8, #214
    svc     #0

    // openat(AT_FDCWD=-100, path, O_RDONLY=0, 0)
    mov     x0, #-100
    adr     x1, path
    mov     x2, #0
    mov     x3, #0
    mov     x8, #56
    svc     #0
    mov     x19, x0              // save fd

    // read(fd, buf, 6)
    mov     x0, x19
    adr     x1, buf
    mov     x2, #6
    mov     x8, #63
    svc     #0
    mov     x20, x0              // save count

    // write(1, buf, count)
    mov     x0, #1
    adr     x1, buf
    mov     x2, x20
    mov     x8, #64
    svc     #0

    // exit(0)
    mov     x0, #0
    mov     x8, #93
    svc     #0
