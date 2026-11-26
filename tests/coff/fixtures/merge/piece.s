    .data
    .globl value
value:
    .long 21

    .text
    .globl entry
    .p2align 4
entry:
    movl value(%rip), %eax
    addl %eax, %eax
    ret
