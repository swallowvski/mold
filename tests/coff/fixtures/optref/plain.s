    # A piece that is not in a COMDAT group: nothing reaches it. Measured
    # against `lld-link`, `/OPT:REF` discards unreferenced *group* pieces and
    # leaves sections that belong to no group where they are, so this object is
    # the counterpart to `unused.s`.

    .section .rdata,"dr"
    .ascii "PLAIN-UNREFERENCED"

    .text
    .globl plain_fn
    .p2align 4
plain_fn:
    ret
