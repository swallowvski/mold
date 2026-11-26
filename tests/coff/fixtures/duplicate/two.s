    .text
    .globl needed_two
    .p2align 4
needed_two:
    movl $2, %eax
    ret

    # The same name as in one.s, with different bytes: whichever link rule
    # applies, this is the one that says what the linker chose.
    .globl shared_dup
    .p2align 4
shared_dup:
    movl $2, %eax
    ret
