    .text
    .globl entry
    .p2align 4
entry:
    subq $40, %rsp
    movl $21, %ecx
    call twice
    # `twice` answers 42, which is also the exit code.
    addq $40, %rsp
    ret
