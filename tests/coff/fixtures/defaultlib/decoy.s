    .text
    .globl never_wanted
    .p2align 4
never_wanted:
    # A member nobody asks for, with bytes no test looks for in the output.
    movabsq $0xdeadbeefcafebabe, %rax
    ret
