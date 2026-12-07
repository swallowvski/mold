        .text
        .globl answer
answer:
        movl $42, %eax
        ret

        .data
        .globl datum
datum:
        .long 7
