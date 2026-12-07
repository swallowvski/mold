    .text
    .linkonce same_contents
    .globl shared
    .p2align 4
shared:
    # Same length as sc_a42.s, different body, under the strictest selection
    # kind: the two copies are not interchangeable.
    movl $43, %eax
    ret
