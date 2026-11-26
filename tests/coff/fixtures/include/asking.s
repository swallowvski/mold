    .section .drectve,"dr"
    .ascii "/INCLUDE:anchor"

    .text
    .globl entry
    .p2align 4
entry:
    movl $42, %eax
    ret
