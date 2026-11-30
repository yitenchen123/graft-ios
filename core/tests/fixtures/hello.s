// Minimal AArch64 Linux static ELF used as M1 execution-chain fixture.
// Calls write(1, "hello\n", 6) then exit(0) via raw syscalls.
    .section .rodata
msg:
    .ascii  "hello\n"

    .section .text
    .global _start
_start:
    mov     x0, #1              // fd = stdout
    adr     x1, msg             // buffer
    mov     x2, #6              // len
    mov     x8, #64             // __NR_write
    svc     #0
    mov     x0, #0              // status
    mov     x8, #93             // __NR_exit
    svc     #0
