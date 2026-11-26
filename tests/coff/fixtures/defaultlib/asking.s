    .section .drectve,"dr"
    .ascii "/DEFAULTLIB:\"provider.lib\""

    .text
    .globl entry
    .p2align 4
entry:
    # The same need as entry.s, but this object says for itself which
    # library answers it.
    jmp answer
