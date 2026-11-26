    # The root of the link: `entry` calls `used` and touches `used_data`. The
    # unreferenced pieces live in other objects, so a linker that drops what
    # nothing reaches can throw them away.

    .section .drectve,"dr"
    .ascii " /INCLUDE:anchor"

    .text
    .globl entry
    .p2align 4
entry:
    # Reaching 42 proves both live pieces survived: the code group ran (42),
    # the data group `used_data` was read (+21), and the 21 added back was
    # taken off again.
    call used
    addl used_data(%rip), %eax
    subl $21, %eax
    ret

    .globl used
    .p2align 4
used:
    movl $42, %eax
    ret

    .data
    .globl used_data
    .p2align 2
used_data:
    .long 21
