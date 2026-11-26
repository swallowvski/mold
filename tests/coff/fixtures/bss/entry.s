    .text
    .globl entry
    .p2align 4
entry:
    # Every byte of .bss is zero before the program runs, and what is written
    # there stays put. A `.bss` placed at the wrong offset, or not placed at
    # all, changes one of these answers.
    cmpl $0, flags(%rip)
    jne bad
    cmpq $0, counter(%rip)
    jne bad
    movq $42, counter(%rip)
    movb $1, flags(%rip)
    cmpq $42, counter(%rip)
    jne bad
    cmpb $1, flags(%rip)
    jne bad
    movl counter(%rip), %eax
    ret
bad:
    movl $7, %eax
    ret
