    .text
    .globl peek
    .comm buf, 8, 2
    .p2align 4
peek:
    movl buf(%rip), %eax
    ret
