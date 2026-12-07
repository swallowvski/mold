    .text
    .linkonce same_size
    .globl shared
    .p2align 4
shared:
    # Same length as ss_a42.s, different body.
    movl $43, %eax
    ret
