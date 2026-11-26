    .text
    .globl put
    .comm shared, 4, 2
put:
    movl $20, shared(%rip)
    movl shared(%rip), %eax
    ret
