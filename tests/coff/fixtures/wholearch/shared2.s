    .text
    .globl shared_name
    .p2align 4
shared_name:
    # The second of the pair. Neither archive is asked for anything, so without
    # whole-archive taking, nothing here would ever clash.
    movl $0xB2B2B2B2, %eax
    ret
