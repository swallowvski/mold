    .text
    .globl entry
    .p2align 4
entry:
    subq $40, %rsp
    # The name is asked for here and answered by whatever the weak-external
    # records say, in another object.
    call wanted
    movl $42, %eax
    addq $40, %rsp
    ret
