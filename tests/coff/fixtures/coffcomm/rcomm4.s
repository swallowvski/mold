    .text
    .globl peek
    .comm buf, 4, 2
    .p2align 4
peek:
    # The smaller of a pair of common blocks whose sizes disagree.
    movl buf(%rip), %eax
    ret
