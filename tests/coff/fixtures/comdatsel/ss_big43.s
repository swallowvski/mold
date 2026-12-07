    .text
    .linkonce same_size
    .globl shared
    .p2align 4
shared:
    # Same selection kind as ss_a42.s but a longer body, so the two copies
    # disagree about size as well as content.
    movl $43, %eax
    addl $0, %eax
    ret
