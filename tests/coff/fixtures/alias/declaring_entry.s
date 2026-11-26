    .section .drectve,"dr"
    .ascii "/alternatename:wanted=real"

    .text
    .globl entry
    .p2align 4
entry:
    subq $40, %rsp
    # The alias is declared by this very object: `wanted` is asked for, and
    # the promise points at `real`, which another file defines.
    call wanted
    movl $42, %eax
    addq $40, %rsp
    ret
