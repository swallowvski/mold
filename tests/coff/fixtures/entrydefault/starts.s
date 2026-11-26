    # What a C runtime entry looks like from the linker's side: two names, one
    # per subsystem, so an unsaid `/ENTRY:` can be checked against both.

    .text
    .globl mainCRTStartup
    .p2align 4
mainCRTStartup:
    movl $42, %eax
    ret

    .globl WinMainCRTStartup
    .p2align 4
WinMainCRTStartup:
    movl $43, %eax
    ret
