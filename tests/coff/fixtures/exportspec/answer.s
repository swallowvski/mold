    .text
    .globl answer
answer:
    movl $42, %eax
    ret
    .globl other
other:
    movl $7, %eax
    ret
    .globl dllentry
dllentry:
    movl $1, %eax
    ret
