    .text
    .globl answer
answer:
    movl $42, slot(%rip)
    movl slot(%rip), %eax
    ret
    .bss
    .align 4
slot:
    .zero 4
