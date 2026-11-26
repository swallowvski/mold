    # The copy the group rules keep: this object is first on the command line,
    # so its `dup_fn` owns the group. `entry` calls it and reaches 42.

    .section .text,"xr",discard,dup_fn
    .globl dup_fn
    .p2align 4
dup_fn:
    movl $42, %eax
    ret

    .text
    .globl entry
    .p2align 4
entry:
    call dup_fn
    ret
