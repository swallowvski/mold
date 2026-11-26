    .text
    .globl entry
    .p2align 4
entry:
    movl $42, %eax
    ret

    # The debug info an MSVC-target compile carries: `.debug$S` holds
    # relocations that name sections, which no image needs until something
    # reads the info out of it.
    .section .debug$S,"dr"
    .long 0x2012087d
    .short 0x0101
    .short 0x000d
    .byte 0x01
    .ascii "nodebug\0"

    .section .debug$T,"dr"
    .long 0
    .long 0
