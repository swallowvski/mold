    .text
    .globl get
    .comm shared, 4, 2
get:
    movl shared(%rip), %eax
    addl $22, %eax
    ret
