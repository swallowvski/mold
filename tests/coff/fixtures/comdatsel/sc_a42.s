    .text
    .linkonce same_contents
    .globl shared
    .p2align 4
shared:
    movl $42, %eax
    ret
