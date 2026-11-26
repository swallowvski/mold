    .text
    .globl anchor
    .p2align 4
anchor:
    movl $1, %eax
    ret

    # The assembler's spelling of a request that can fall back: a weak
    # external. LLVM points its auxiliary record at a marker with no section
    # (`link.exe` and `lld-link` both leave such a name unresolved when
    # nothing else defines it), while the request itself is a reference like
    # any other.
    .weak wanted
