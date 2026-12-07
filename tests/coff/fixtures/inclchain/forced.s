    .section .drectve,"dr"
    .ascii "/DEFAULTLIB:\"chain.lib\""

    .text
    .globl wanted
    .p2align 4
wanted:
    # Pulled in only because the command line forced the name. It needs a
    # name that only the library above answers, so a link that takes this
    # member without searching that library cannot finish.
    movl $0x11223344, %eax
    jmp answered
