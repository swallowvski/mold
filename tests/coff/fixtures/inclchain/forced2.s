    .text
    .globl wanted2
    .p2align 4
wanted2:
    # A second forced name, with bytes of its own, and no request of any
    # library attached.
    movl $0x66778899, %eax
    ret
