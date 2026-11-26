    .text
    .globl entry
    .p2align 4
entry:
    movl $42, %eax
    ret

    # The load configuration the header can name: a structure whose first
    # field says how long the structure is. The linker reads that number
    # rather than guessing a version, and the name COFF carries is
    # `_load_config_used` with one underscore -- what `libcmt.lib(loadcfg.obj)`
    # defines too.
    .section .00cfg,"dr"
    .globl _load_config_used
    .p2align 3
_load_config_used:
    .long 24
    .long 0
    .quad 0
    .long 0
    .long 0
