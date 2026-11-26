    .section .rdata,"dr"
    .globl pair
    .p2align 2
pair:
    # The pair the format uses to name something inside one section: an
    # offset within it, and the number of the section in the image's table.
    # Unwind info names its language-specific data this way, and the CRT's
    # TLS records do too.
    .secrel32 mark
    .secidx mark

    .text
    .globl entry
    .p2align 4
entry:
    movzwl pair+4(%rip), %eax
    cmpl $1, %eax          # .text is the first entry in the table
    jne bad
    movl pair(%rip), %ecx  # the offset of `mark` inside .text
    cmpl $0, %ecx
    je bad
    cmpl $64, %ecx         # .text here is a handful of bytes
    jae bad
    movl $42, %eax
    ret
bad:
    movl $7, %eax
    ret

    .globl mark
mark:
    nop
