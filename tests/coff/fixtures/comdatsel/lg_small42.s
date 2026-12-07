    .text
    .linkonce largest
    .globl shared
    .p2align 4
shared:
    # The smaller of the pair under the "pick largest" kind.
    movl $42, %eax
    ret
