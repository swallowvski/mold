    .text
    # The same name one.s answers, with different bytes: the first library
    # asked is the one that answers, so this body must not appear.
    .globl needed_one
    .p2align 4
needed_one:
    movl $3, %eax
    ret

    # A name nothing in this link asks for, so its member stays out -- unless
    # a second library is asked for a name the first one already answered.
    .globl only_three
    .p2align 4
only_three:
    movabsq $0x1122334455667788, %rax
    ret
