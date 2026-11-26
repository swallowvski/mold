    .text
    .globl entry
    .p2align 4
entry:
    subq $40, %rsp
    # Needs `anchor`, which brings in the member that carries the alias
    # directive, and `wanted`, which only that directive can answer. This is
    # the shape the CRT uses: the member declaring the alias is taken for a
    # reason of its own.
    call anchor
    call wanted
    movl $42, %eax
    addq $40, %rsp
    ret
