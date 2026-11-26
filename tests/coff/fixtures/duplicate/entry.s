    .text
    .globl entry
    .p2align 4
entry:
    subq $40, %rsp
    call needed_one
    movl %eax, %ecx
    call needed_two
    addl %eax, %ecx
    movl $40, %eax
    addl %ecx, %eax
    addq $40, %rsp
    ret
