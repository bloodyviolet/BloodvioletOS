#![no_std]

core::arch::global_asm!(
    r#"
.text
message:
    .ascii "Hello from a Windows PE process.\n"
message_end:
.set message_size, message_end - message
.global start
start:
    sub rsp, 56
    mov ecx, -11
    call qword ptr [rip + __imp_GetStdHandle]
    mov rcx, rax
    lea rdx, [rip + message]
    mov r8d, offset message_size
    lea r9, [rsp + 40]
    mov qword ptr [rsp + 32], 0
    call qword ptr [rip + __imp_WriteFile]
    xor ecx, ecx
    cmp eax, 1
    jne failed
    cmp dword ptr [rsp + 40], offset message_size
    je done
failed:
    inc ecx
done:
    call qword ptr [rip + __imp_ExitProcess]
"#
);
