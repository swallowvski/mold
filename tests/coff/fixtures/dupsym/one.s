    .text
    .globl entry
    .globl dup
entry:
    jmp dup
dup:
    movl $42, %eax
    ret
