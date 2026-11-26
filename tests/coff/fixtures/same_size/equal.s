.section .text$entry,"xr",same_size,entry
.globl entry
entry:
    movl $7, %eax
    ret
