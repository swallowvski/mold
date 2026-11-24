    .text
    .globl entry
    .p2align 4
entry:
    subq $40, %rsp
    xorl %ecx, %ecx
    # The `__imp_` spelling, which is what a compiler emits for a call to an
    # imported function: an indirect call through the pointer the loader
    # fills in. No thunk in front of it.
    call *__imp_Sleep(%rip)
    movl $42, %eax
    addq $40, %rsp
    ret
