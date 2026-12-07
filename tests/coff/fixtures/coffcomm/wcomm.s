    .text
    .globl poke
    .comm buf, 8, 2
    .p2align 4
poke:
    movl $42, buf(%rip)
    ret
