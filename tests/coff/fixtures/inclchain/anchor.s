    .text
    .globl entry
    .p2align 4
entry:
    # Answers for itself: a forced inclusion has to show up in the image
    # without being needed by anything here.
    movl $42, %eax
    ret
