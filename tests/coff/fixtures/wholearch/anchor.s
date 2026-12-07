    .text
    .globl entry
    .p2align 4
entry:
    # Links and runs on its own: whatever a whole archive adds has to show up
    # as extra bytes, never as a needed reference.
    movl $42, %eax
    ret
