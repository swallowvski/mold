    .text
    .globl entry
    .p2align 4
entry:
    subq $40, %rsp
    call early_piece
    call late_piece
    movl $42, %eax
    addq $40, %rsp
    ret
