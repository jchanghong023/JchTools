/* 保留工具链的标准启动代码，仅把启动符号绑定到 CentOS 7 提供的版本。 */
    .text
    .globl __wrap___libc_start_main
    .type __wrap___libc_start_main,@function
    .symver jchsend_libc_start,__libc_start_main@GLIBC_2.2.5
__wrap___libc_start_main:
    jmp jchsend_libc_start@PLT
    .size __wrap___libc_start_main, .-__wrap___libc_start_main
    .section .note.GNU-stack,"",@progbits
