#![no_std]

core::arch::global_asm!(
    r#"
.text
message:
    .ascii "Hello from a Linux ELF process.\n"
message_end:
.set message_size, message_end - message
.global _start
_start:
    mov eax, 1
    mov edi, 1
    lea rsi, [rip + message]
    mov edx, offset message_size
    syscall
    xor edi, edi
    cmp eax, edx
    setne dil
    mov eax, 60
    syscall
"#
);
