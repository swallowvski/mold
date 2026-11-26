    # A COMDAT function in its own object, reached by nothing. `lld-link` with
    # `/OPT:REF` throws this away (measured), so the pattern below has to be
    # gone from our image too -- and present again with `/OPT:NOREF`.

    .section .text,"xr",discard,group_fn
    .globl group_fn
    .p2align 4
group_fn:
    .ascii "GROUP-CODE"
    ret
