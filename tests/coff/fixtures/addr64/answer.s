    .text
    .globl answer
    .p2align 4
answer:
    movl $42, %eax
    ret

    # A whole address, the way the CRT's initializer arrays and C++ vtables
    # hold them: the object leaves a 64-bit field for the linker to fill with
    # where the image will sit plus how far into it `answer` lies.
    .section .rdata,"dr"
    .globl table
    .p2align 3
table:
    .quad answer
