    # The other half of the same two image sections: named `.text$a` and
    # `.mydata$one`, so the name puts this before b_first.s' pieces.
    .section .text$a,"xr"
    .globl early_piece
    .p2align 4
early_piece:
    movabsq $0x1111222233334444, %rax
    ret

    .section .mydata$one,"dr"
    .globl first_half
first_half:
    .quad 0x1111111111111111
