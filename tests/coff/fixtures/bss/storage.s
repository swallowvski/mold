    # Storage the object describes but holds no bytes for: the loader leaves
    # it zero. Two symbols at different offsets, so a wrong placement shows up
    # as a wrong value rather than as a link failure.
    .bss
    .globl counter
    .p2align 3
counter:
    .zero 8

    .globl flags
flags:
    .zero 4

    .globl spare
spare:
    .zero 1
