    .text
    .globl entry
    .p2align 4
entry:
    subq $40, %rsp
    xorl %ecx, %ecx
    call Sleep
    movl $42, %eax
    addq $40, %rsp
    ret

    .section .rdata,"dr"
    .globl slots
    .p2align 2
slots:
    # A field that holds an address without the image base in it: the linker
    # writes the target's RVA, and the loader's base relocation (a later
    # stage) is what keeps such a field right when the image is moved.
    .rva Sleep
    .rva __imp_Sleep
