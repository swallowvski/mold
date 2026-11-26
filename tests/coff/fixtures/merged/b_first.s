    # A piece whose name says it belongs in `.text`, and says it comes
    # after `.text$a` -- even though this object is given first.
    .section .text$b,"xr"
    .globl late_piece
    .p2align 4
late_piece:
    movabsq $0xdeadbeefcafebabe, %rax
    ret

    .section .mydata$two,"dr"
    .globl second_half
second_half:
    .quad 0x2222222222222222
