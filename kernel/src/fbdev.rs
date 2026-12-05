//! Foreground framebuffer access through the Linux fbdev write interface.
use crate::{
    linux::{write_user, Syscall, FAULT, INVALID},
    memory,
    screen::Scanout,
};

pub const PATH: &str = "/dev/fb0";
pub const INODE: u64 = u64::MAX - 2;

pub fn write(scanout: Scanout, offset: usize, address: u64, length: u64) -> Syscall {
    if length == 0 {
        return Ok(0);
    }
    if offset % 4 != 0 || length % 4 != 0 {
        return Err(INVALID);
    }
    if offset >= scanout.byte_len() {
        return Err(28); // ENOSPC
    }
    let amount = (length as usize).min(scanout.byte_len() - offset);
    memory::check_user(address as usize, amount, false).map_err(|_| FAULT)?;
    let mut buffer = [0; 1024];
    let mut copied = 0;
    while copied < amount {
        let index = (offset + copied) / 4;
        let x = index % scanout.width;
        let count = (amount - copied).min(buffer.len()).min((scanout.width - x) * 4);
        memory::user_read(address as usize + copied, &mut buffer[..count]).map_err(|_| FAULT)?;
        let pixels = buffer[..count].chunks_exact(4)
            .map(|pixel| u32::from_le_bytes(pixel.try_into().unwrap()) & 0xff_ffff);
        scanout.write_row(x, index / scanout.width, pixels);
        copied += count;
    }
    Ok(amount as u64)
}

pub fn ioctl(scanout: Scanout, request: u64, address: u64) -> Syscall {
    match request {
        0x4600 => { // FBIOGET_VSCREENINFO
            let mut bytes = [0; 160];
            for (offset, word) in [
                (0, scanout.width as u32), (4, scanout.height as u32),
                (8, scanout.width as u32), (12, scanout.height as u32),
                (24, 32), (32, 16), (36, 8), (44, 8), (48, 8), (60, 8),
            ] {
                bytes[offset..offset + 4].copy_from_slice(&word.to_ne_bytes());
            }
            write_user(address, &bytes)
        }
        0x4602 => { // FBIOGET_FSCREENINFO, Linux x86-64
            let mut bytes = [0; 80];
            bytes[..12].copy_from_slice(b"Bloodviolet0");
            for (offset, word) in [
                (24, scanout.byte_len() as u32), (36, 2), // FB_VISUAL_TRUECOLOR
                (48, scanout.width as u32 * 4),
            ] {
                bytes[offset..offset + 4].copy_from_slice(&word.to_ne_bytes());
            }
            write_user(address, &bytes)
        }
        _ => Err(25), // ENOTTY
    }
}
