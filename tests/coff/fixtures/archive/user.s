    .text
    .globl entry
    .p2align 4
entry:
    call decoy
    movl $42, %eax
    ret
