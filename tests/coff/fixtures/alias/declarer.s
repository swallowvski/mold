    .section .drectve,"dr"
    .ascii "/alternatename:wanted=real"

    .text
    .globl anchor
    .p2align 4
anchor:
    movl $1, %eax
    ret
