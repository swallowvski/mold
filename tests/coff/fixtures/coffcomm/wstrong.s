    .data
    .globl buf
    .p2align 2
buf:
    .long 43

    .text
    .globl poke
    .p2align 4
poke:
    # Writes into a real definition rather than a common block, so a link that
    # keeps the common separate cannot answer the read in rcomm.s.
    movl $42, buf(%rip)
    ret
