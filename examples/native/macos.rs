#![no_std]

core::arch::global_asm!(
    r#"
.text
message:
    .ascii "Hello from a macOS Mach-O process.\n"
message_end:
.set message_size, message_end - message
.global _start
_start:
    cmp edi, 1
    jne failure
    cmp qword ptr [rsi], 0
    je failure
    mov eax, 0x02000004
    mov edi, 1
    lea rsi, [rip + message]
    mov edx, offset message_size
    syscall
    jc failure
    cmp eax, edx
    jne failure
    xor eax, eax
    ret
failure:
    mov eax, 1
    ret
"#
);
