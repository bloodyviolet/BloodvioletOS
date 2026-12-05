OUTPUT_FORMAT("elf64-x86-64")
ENTRY(_start)
SECTIONS {
    . = DEFINED(UEFI_KERNEL) ? 0xffffffff80000000 : 0x10000;
    .text : { KEEP(*(.text.entry)) *(.text .text.*) }
    .rodata : { *(.rodata .rodata.*) }
    .data : { *(.data .data.*) *(.got .got.*) }
    . = ALIGN(16);
    __bss_start = .;
    .bss : { *(.bss .bss.* COMMON) }
    __bss_end = .;
    /DISCARD/ : { *(.eh_frame*) *(.comment*) *(.note*) }
}
ASSERT(DEFINED(UEFI_KERNEL) ? __bss_end < 0xffffffff80400000 : __bss_end < 0x80000,
       "kernel overlaps reserved memory");
