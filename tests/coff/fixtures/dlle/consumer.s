    .text
    .globl start
start:
    call answer
    movq __imp_datum(%rip), %rbx
    cmpl $7, (%rbx)
    jne bad
    movl $42, %eax
    ret
bad:
    movl $3, %eax
    ret
