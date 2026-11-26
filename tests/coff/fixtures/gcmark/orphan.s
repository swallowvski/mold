    # A group nobody calls. Its unwind half names the head the way a
    # compiler-written `.xdata` does -- a `SECREL` for the function -- and that
    # self-reference is what a discard pass must not read as a demand. Treating
    # a half as a root of its own kept this head alive through its own unwind
    # info, and in the real CRT it dragged a chain of members in behind it;
    # `lld-link` throws the group away, and so must we (measured in 4-A-xiii).
    #
    # Measured in 4-A-xiv: clang writes this `.xdata` with `chars 0x40301040`
    # but no auxiliary record on the section symbol, so it is not an
    # associative half -- the MSVC shape (selection 5 with a parent) that the
    # bug turned into a root cannot be assembled here. The regression is
    # therefore pinned on a real CRT input, where the same decision is visible
    # as the presence or absence of a member's code.

    .section .text,"xr",discard,orphan_fn
    .globl orphan_fn
    .p2align 4
orphan_fn:
    .ascii "ORPHAN-CODE"
    ret

    .section .xdata,"dr",associative,.text
    .p2align 2
orphan_unwind:
    .byte 1
    .byte 0
    .byte 0
    .byte 0
    .secrel32 orphan_fn
    .long 0
