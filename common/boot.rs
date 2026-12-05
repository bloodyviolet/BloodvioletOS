pub const MIB: usize = 1024 * 1024;
pub const LARGE_PAGE: usize = 2 * MIB;
pub const DIRECT: usize = 0xffff_8000_0000_0000;
pub const KERNEL_BASE: usize = 0xffff_ffff_8000_0000;
pub const BOOT_MAGIC: u64 = 0x5350_414e_5545_0004;
// The bootstrap has a fixed page-table arena, sized to map this range
// with 2 MiB pages and leave room to map devices.
pub const RAM_LIMIT: usize = 256 * 1024 * MIB;
pub const RAM_RANGES: usize = 224;
pub const DEX_LIMIT: usize = 8 * MIB;
pub const BACK_BUFFER_BYTES: usize = 16 * MIB;
pub const ARC_B580_ID: u32 = 0xe20b_8086;
pub const ARC_REGISTERS_BAR: u8 = 0;
pub const ARC_LOCAL_MEMORY_BAR: u8 = 2;

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct PciMemoryBar {
    pub base: usize,
    pub length: usize,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct ArcResources {
    pub address: [u8; 3],
    pub present: u8,
    pub registers: PciMemoryBar,
    pub local_memory: PciMemoryBar,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Display {
    pub address: usize,
    pub length: usize,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub red: u32,
    pub green: u32,
    pub blue: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct RamRange {
    pub begin: usize,
    pub end: usize,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct BootInfo {
    pub magic: u64,
    pub page_root: usize,
    pub ram_count: usize,
    pub ram: [RamRange; RAM_RANGES],
    pub trap_stack: usize,
    pub tables_begin: usize,
    pub tables_end: usize,
    pub dma_begin: usize,
    pub dma_end: usize,
    pub files: usize,
    pub file_length: usize,
    pub dex_scratch: usize,
    pub back_buffer: usize,
    pub display: Display,
    pub arc: ArcResources,
    pub boot_unix_ns: u64,
}
