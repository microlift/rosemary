// A dyld-free guest: write(1, msg, len), then exit(42).
.globl _start
.p2align 2
_start:
    mov x0, #1
    adrp x1, msg@PAGE
    add x1, x1, msg@PAGEOFF
    mov x2, #15
    mov x16, #4
    svc #0x80
    mov x0, #42
    mov x16, #1
    svc #0x80
    brk #1

.data
msg:
    .ascii "hello from EL0\n"
msg_end:
