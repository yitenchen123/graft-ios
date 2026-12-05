// AArch64 Linux static ELF with a 32 KiB compressible read-only blob.
//
// The point of this fixture is that mkfs.erofs stores it as a *z_erofs
// compressed inode*: booting it proves the runtime can decompress an LZ4
// physical cluster, load the ELF out of the image and execute it.
//
// It verifies its own blob before printing, so a decompression bug that
// silently returns wrong bytes cannot pass.
    .section .rodata
msg:
    .ascii  "hello\n"
badmsg:
    .ascii  "bad\n"

blob:
    .set i, 0
    .rept 512
    .fill 64, 1, ((i >> 6) % 251) & 0xFF
    .set i, i + 64
    .endr
    .equ BLOB_SIZE, 32768

    .section .text
    .global _start
_start:
    adr     x1, blob
    mov     x2, #BLOB_SIZE
    mov     x3, #0                  // i
1:
    ldrb    w4, [x1, x3]
    mov     x5, x3
    lsr     x5, x5, #6
    mov     x6, #251
    udiv    x7, x5, x6
    msub    x5, x7, x6, x5          // x5 = (i >> 6) % 251
    and     x5, x5, #0xFF
    cmp     w4, w5
    b.ne    bad
    add     x3, x3, #1
    cmp     x3, x2
    b.lo    1b

    mov     x0, #1                  // fd = stdout
    adr     x1, msg
    mov     x2, #6
    mov     x8, #64                 // __NR_write
    svc     #0
    mov     x0, #0
    mov     x8, #93                 // __NR_exit
    svc     #0

bad:
    mov     x0, #1
    adr     x1, badmsg
    mov     x2, #4
    mov     x8, #64
    svc     #0
    mov     x0, #1
    mov     x8, #93
    svc     #0
