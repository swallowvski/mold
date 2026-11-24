    .text
    .globl decoy
    .p2align 4
decoy:
    # Executed, not just present: a test's entry calls this function, so the
    # pattern lives in an immediate rather than as loose bytes. The bytes to
    # look for in the image are its little-endian encoding:
    # be ba fe ca ef be ad de.
    movabsq $0xdeadbeefcafebabe, %rax
    ret
