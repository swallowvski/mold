    # Two functions share one `.text`, in the order written here, while their
    # unwind records live in separate `.pdata` pieces. A linker that orders the
    # group by name puts `aaa` first, yet `aaa` is the higher address: the
    # loader binary-searches this table by address, so name order is a wrong
    # image. The record naming `zzz` has to come first.

    .text
    .globl zzz_fn
    .p2align 4
zzz_fn:
    ret
zzz_fn_end:

    .globl aaa_fn
    .p2align 4
aaa_fn:
    ret
aaa_fn_end:

    .globl entry
    .p2align 4
entry:
    movl $42, %eax
    ret

    .section .xdata,"dr"
    .p2align 2
unwind_for_zzz:
    .byte 1
    .byte 0
    .byte 0
    .byte 0
    .long 0
    .p2align 2
unwind_for_aaa:
    .byte 1
    .byte 0
    .byte 0
    .byte 0
    .long 0

    # The pieces are named so that a name sort puts them the wrong way round.
    .section .pdata$aaa,"dr"
    .p2align 2
    .secrel32 aaa_fn
    .secrel32 aaa_fn_end
    .secrel32 unwind_for_aaa

    .section .pdata$zzz,"dr"
    .p2align 2
    .secrel32 zzz_fn
    .secrel32 zzz_fn_end
    .secrel32 unwind_for_zzz
