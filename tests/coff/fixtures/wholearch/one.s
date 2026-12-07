    .text
    .globl first_one
    .p2align 4
first_one:
    movl $0xA1A1A1A1, %eax
    ret
