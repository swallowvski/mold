    # An object whose linker directives ask for a control-flow guard entry:
    # `/GUARDSYM:guardfn,S`. Nothing in this object refers to `guardfn`, so the
    # only reason for a member defining it to be pulled is the directive --
    # which is how `libvcruntime.lib` and `libucrt.lib` get `lld-link` to take
    # `__CxxFrameHandler3` and friends into an image (measured in 4-A-xxi).

    .section .drectve,"dr"
    .ascii " /GUARDSYM:guardfn,S"

    .text
    .globl entry
    .p2align 4
entry:
    movl $42, %eax
    ret
