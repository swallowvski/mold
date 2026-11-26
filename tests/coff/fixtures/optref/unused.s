    # Two COMDAT pieces nothing in the program reaches. Each carries a pattern
    # a test can look for in the finished image: a code piece and a data piece.
    # The syntax is the one clang itself writes for COFF COMDATs: the section
    # name, its flags, the selection kind, and the symbol that names the group.

    .section .text,"xr",discard,unused_fn
    .globl unused_fn
    .p2align 4
unused_fn:
    .byte 0xa5
    .byte 0x5a
    .byte 0xa5
    .byte 0x5a
    ret

    .section .data,"dr",discard,unused_var
    .globl unused_var
    .p2align 4
unused_var:
    .ascii "UNUSED-PIECE"
