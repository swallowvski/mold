    # What a discard pass may not touch: a `.text` that belongs to no group and
    # a `.rdata` that belongs to no group (the data half was measured to survive
    # `/OPT:REF` in 4-A-i; the code half is the question 4-A-x answers). `entry`
    # reaches 42 without referencing either, and each pattern can only come from
    # this object, so a byte search in the image says whether it survived.

    .section .rdata,"dr"
    .p2align 2
plain_data:
    .ascii "PLAIN-DATA"

    .text
    .p2align 4
plain_code:
    .ascii "PLAIN-CODE"
    ret

    .globl entry
    .p2align 4
entry:
    movl $42, %eax
    ret
