    .text
    .globl entry
    .p2align 4
entry:
    # Jumps into whichever copy of the COMDAT survived, so the exit code says
    # which body the linker kept: 42 for the first, 43 for the second.
    jmp shared
