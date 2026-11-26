    .text
    .globl entry
    .p2align 4
entry:
    subq $40, %rsp
    # Asks only what first.lib and third.lib both answer, so the question
    # itself is what is being tested here. The value the callee returns is
    # not used: which copy was kept is read out of the image.
    call needed_one
    movl $42, %eax
    addq $40, %rsp
    ret
