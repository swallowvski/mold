    # The member the directive above might be expected to force. Its bytes
    # carry a pattern so the image can be searched for it.

    .text
    .globl opnew
    .p2align 4
opnew:
    .ascii "THROW-NEW"
    ret
