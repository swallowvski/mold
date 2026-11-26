    .text
    .globl entry
    .p2align 4
entry:
    # No object defines `__ImageBase`: the linker promises it, and it names
    # the first byte of the image -- before the first section, so it cannot
    # live in one. The two bytes there are `MZ`, the DOS header that every
    # image starts with.
    movl __ImageBase(%rip), %eax
    movzwl %ax, %eax
    cmpl $0x5a4d, %eax
    jne bad
    # A field that holds an address without the image base in it names the
    # same place, and the number written is zero.
    cmpl $0, header_rva(%rip)
    jne bad
    movl $42, %eax
    ret
bad:
    movl $7, %eax
    ret

    .section .rdata,"dr"
    .globl header_rva
    .p2align 2
header_rva:
    .rva __ImageBase
