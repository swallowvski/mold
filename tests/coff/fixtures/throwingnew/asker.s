    # An object carrying `/throwingnew` in its linker directives, the way
    # `libcmt.lib(new_scalar.obj)` does. Nothing here refers to `opnew`, so the
    # only reason a member defining it could enter the image is the directive --
    # which 4-A-xxiii measured not to be one: `lld-link` writes the same image
    # with and without it.

    .section .drectve,"dr"
    .ascii " /throwingnew"

    .text
    .globl entry
    .p2align 4
entry:
    movl $42, %eax
    ret
