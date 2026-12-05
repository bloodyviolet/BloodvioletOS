#![no_std]

// SeaBIOS enters this boot sector in real mode. The packer fills in the
// kernel's sector count at byte 3 before creating the image.
core::arch::global_asm!(
    r#"
.section .boot,"ax"
.code16
.global boot
boot:
    jmp start
    nop
kernel_sectors:
    .word 0
start:
    cli
    xor ax, ax
    mov ds, ax
    mov es, ax
    mov ss, ax
    mov sp, 0x7c00
    cld
    mov [drive], dl
    sti

load_sector:
    cmp word ptr [kernel_sectors], 0
    je loaded
    mov word ptr [dap + 2], 1
    mov si, offset dap
    mov dl, [drive]
    mov ah, 0x42
    int 0x13
    jc boot_error
    add word ptr [dap + 6], 0x20
    add dword ptr [dap + 8], 1
    dec word ptr [kernel_sectors]
    jmp load_sector

boot_error:
    mov ax, 0x0e45
    mov bx, 7
    int 0x10
1:  hlt
    jmp 1b

loaded:
    cli
    in al, 0x92
    or al, 2
    and al, 0xfe
    out 0x92, al
    lgdt [gdtr]
    mov eax, cr0
    or eax, 1
    mov cr0, eax
    .byte 0x66, 0xea
    .long protected
    .word 0x28

.code32
protected:
    mov ax, 0x10
    mov ds, ax
    mov es, ax
    mov ss, ax
    xor eax, eax
    mov edi, 0x1000
    mov ecx, 5 * 4096 / 4
    rep stosd

    mov dword ptr [0x1000], 0x2003
    mov dword ptr [0x2000], 0x3003
    mov dword ptr [0x3000], 0x0083
    mov dword ptr [0x1800], 0x4003
    mov dword ptr [0x4000], 0x5003
    mov edi, 0x5000
    mov eax, 0x83
    mov ecx, 32
1:  mov [edi], eax
    add eax, 0x200000
    add edi, 8
    loop 1b

    mov eax, cr4
    or eax, 0x620
    mov cr4, eax
    mov eax, 0x1000
    mov cr3, eax
    mov ecx, 0xc0000080
    rdmsr
    or eax, 0x901
    wrmsr
    mov eax, cr0
    and eax, 0xfffffff3
    or eax, 0x80010002
    mov cr0, eax
    .byte 0xea
    .long long_mode
    .word 8

.code64
long_mode:
    mov ax, 0x10
    mov ds, ax
    mov es, ax
    mov ss, ax
    mov esp, 0x9e000
    fninit
    mov eax, 0x10000
    jmp rax

.balign 8
gdt:
    .quad 0
    .quad 0x00af9a000000ffff
    .quad 0x00cf92000000ffff
    .quad 0x00cff2000000ffff
    .quad 0x00affa000000ffff
    .quad 0x00cf9a000000ffff
gdtr:
    .word . - gdt - 1
    .long gdt
drive:
    .byte 0
.balign 4
dap:
    .byte 16, 0
    .word 1, 0, 0x1000
    .quad 1
.org 510
.word 0xaa55
"#
);
