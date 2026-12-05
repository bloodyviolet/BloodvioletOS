pub const BIOS_LIMIT: usize = 16 * 1024 * 1024;
pub const BIOS_FILES: usize = 128;
// The archive header and FAT32 file size both use a 32-bit byte count.
pub const UEFI_LIMIT: usize = u32::MAX as usize;
pub const UEFI_FILES: usize = 4096;
