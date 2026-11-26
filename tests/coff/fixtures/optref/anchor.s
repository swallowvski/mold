    # A member only a forced reference asks for. Its bytes say whether a linker
    # keeps what `/INCLUDE:` pulled in even though nothing calls it.

    .text
    .globl anchor
    .p2align 4
anchor:
    .ascii "ANCHOR-PULLED"
    ret
