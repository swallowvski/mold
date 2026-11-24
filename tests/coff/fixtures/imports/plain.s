    .text
    .globl entry
    .p2align 4
entry:
    subq $40, %rsp
    xorl %ecx, %ecx
    # The plain spelling. A program asks for this name and the linker answers
    # it with a jump through the import address table.
    call Sleep
    movl $42, %eax
    addq $40, %rsp
    ret
