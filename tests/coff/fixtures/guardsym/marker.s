    # The member the directive above forces into the link. Its bytes carry a
    # pattern so the image can be searched for it.

    .text
    .globl guardfn
    .p2align 4
guardfn:
    .ascii "GUARD-FN"
    ret
