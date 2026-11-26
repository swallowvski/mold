    .text
    .globl needed_one
    .p2align 4
needed_one:
    movl $1, %eax
    ret

    # A name that is not asked for here, but that the second library's
    # member defines too: ordinary code, not a COMDAT group.
    .globl shared_dup
    .p2align 4
shared_dup:
    movl $1, %eax
    ret
