    .text
    .globl shared_name
    .p2align 4
shared_name:
    # The first of a pair that only clashes when both archives are taken whole.
    movl $0xB1B1B1B1, %eax
    ret
