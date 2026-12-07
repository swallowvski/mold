    .text
    .globl peek
    .p2align 4
peek:
    # A plain reference with no common block of its own: the other object's
    # common block has to answer it.
    movl buf(%rip), %eax
    ret
