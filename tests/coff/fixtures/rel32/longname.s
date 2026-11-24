    .text
    .globl a_very_long_symbol_name_that_does_not_fit_eight_bytes
    .p2align 4
a_very_long_symbol_name_that_does_not_fit_eight_bytes:
    movl $42, %eax
    ret
