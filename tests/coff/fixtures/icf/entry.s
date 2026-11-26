    # Both users are live, so every copy of the body the image holds was kept
    # or folded by the linker, not by reachability. 42 + 42 = 84 answers the
    # test no matter how many bodies stand in the image.

    .text
    .globl entry
entry:
    call use_a
    push %rax
    call use_b
    pop %rcx
    add %ecx, %eax
    andl $0xff, %eax
    ret
