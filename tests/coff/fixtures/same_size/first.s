.section .text$entry,"xr",same_size,entry
.globl entry
entry:
    movl $42, %eax
    ret
