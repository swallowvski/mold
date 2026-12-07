    .text
    .linkonce same_size
    .globl shared
    .p2align 4
shared:
    movl $42, %eax
    ret
