    # The program: a plain `.text` that belongs to no group, so it is in the
    # image whatever the discard pass decides, and it reaches nothing else.

    .text
    .globl entry
    .p2align 4
entry:
    movl $42, %eax
    ret
