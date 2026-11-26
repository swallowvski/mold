    # A second copy of the same group, which the link discards because the
    # first object already owns it. The point of the fixture is the plain
    # `.rdata` below: it belongs to no group, so it is always in the image, and
    # it names `dup_fn` in its own object -- the copy that was just discarded.
    # A linker that resolves that reference against the object's own section
    # table finds nothing to place and stops; the answer is the copy that
    # survived, in the other object.

    .section .text,"xr",discard,dup_fn
    .globl dup_fn
    .p2align 4
dup_fn:
    movl $7, %eax
    ret

    .section .rdata,"dr"
    .p2align 2
where:
    .secrel32 dup_fn
    .long 0
