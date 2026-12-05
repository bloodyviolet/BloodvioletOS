OUTPUT_FORMAT("elf64-x86-64")
ENTRY(boot)
SECTIONS {
    . = 0x7c00;
    .boot : { KEEP(*(.boot)) }
    /DISCARD/ : { *(*) }
}
ASSERT(SIZEOF(.boot) == 512, "boot sector must be 512 bytes");
