    .text
    .globl entry
    .p2align 4
entry:
    # Needs a name no input on the command line defines: the library that
    # answers it arrives by way of a directive rather than an argument.
    jmp answer
