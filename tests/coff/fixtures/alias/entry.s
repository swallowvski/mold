    .text
    .globl entry
    .p2align 4
entry:
    subq $40, %rsp
    # Asks for a name no object defines. A directive says what to answer it
    # with; nothing here mentions that name.
    call wanted
    movl $42, %eax
    addq $40, %rsp
    ret
