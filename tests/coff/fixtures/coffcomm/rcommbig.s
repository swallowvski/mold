    .text
    .globl peek
    .comm buf, 65536, 2
    .p2align 4
peek:
    # The larger of a pair whose sizes disagree, far enough past four bytes that
    # a link keeping the smaller block cannot hold this.
    movl buf+4096(%rip), %eax
    ret
