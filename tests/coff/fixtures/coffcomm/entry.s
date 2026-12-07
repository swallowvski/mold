    .text
    .globl entry
    .p2align 4
entry:
    # Writes through one object and reads back through another: 42 means both
    # names landed on the same block of storage, 0 means they did not.
    call poke
    call peek
    ret
