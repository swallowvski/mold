    .text
    .globl entry
    .p2align 4
entry:
    subq $40, %rsp
    # Both translation units are used, so both copies of add7's COMDAT are
    # asked for; the link keeps one. The mangled names are quoted because
    # they are not assembler identifiers.
    movl $35, %ecx
    call "?use_a@@YAHH@Z"
    movl %eax, 32(%rsp)
    xorl %ecx, %ecx
    call "?use_b@@YAHH@Z"
    movl 32(%rsp), %eax
    addq $40, %rsp
    ret
