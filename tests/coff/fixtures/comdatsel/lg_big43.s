    .text
    .linkonce largest
    .globl shared
    .p2align 4
shared:
    # The larger of the pair, so this is the one a "pick largest" link has to
    # keep and run.
    movl $43, %eax
    addl $1, %eax
    subl $1, %eax
    ret
