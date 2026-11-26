    .text
    .globl entry
    .p2align 4
entry:
    # The address is read out of the other object's data and called through.
    # If the link wrote anything but where `answer` really lies, this does not
    # return 42.
    movq table(%rip), %rax
    call *%rax
    ret
