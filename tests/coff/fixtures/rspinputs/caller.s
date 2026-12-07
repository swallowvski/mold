    .text
    .globl entry
entry:
    call first
    movl %eax, %ecx
    call second
    addl %ecx, %eax
    ret
