    .text
    .globl answered
    .p2align 4
answered:
    # Only reachable through the library that forced.s asks for.
    movl $0x55667788, %eax
    ret
