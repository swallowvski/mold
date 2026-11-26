.section .text$entry,"xr",discard,entry
.globl entry
entry:
    movl $42, %eax
    ret
