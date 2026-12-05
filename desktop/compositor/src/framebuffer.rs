//! Write the active surface to the shell's foreground framebuffer.
use std::{fs::File, io, os::fd::AsRawFd, os::unix::fs::FileExt};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Rectangle {
    pub x: usize,
    pub y: usize,
    pub width: usize,
    pub height: usize,
}

pub(crate) struct Framebuffer {
    file: File,
    pub width: usize,
    pub height: usize,
    stride: usize,
}

impl Framebuffer {
    pub fn open() -> io::Result<Self> {
        let file = File::options().write(true).open("/dev/fb0")?;
        let mut variable = [0; 160];
        let mut fixed = [0; 80];
        for (request, bytes) in [(0x4600, &mut variable[..]), (0x4602, &mut fixed[..])] {
            if unsafe { libc::ioctl(file.as_raw_fd(), request, bytes.as_mut_ptr()) } < 0 {
                return Err(io::Error::last_os_error());
            }
        }
        let word = |bytes: &[u8], start: usize| {
            u32::from_ne_bytes(bytes[start..start + 4].try_into().unwrap()) as usize
        };
        let width = word(&variable, 0);
        let height = word(&variable, 4);
        let stride = word(&fixed, 48);
        if width == 0
            || height == 0
            || word(&variable, 24) != 32
            || word(&variable, 32) != 16
            || word(&variable, 44) != 8
            || word(&variable, 56) != 0
            || stride < width.saturating_mul(4)
            || stride
                .checked_mul(height)
                .is_none_or(|size| size > word(&fixed, 24))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unsupported framebuffer mode",
            ));
        }
        Ok(Self {
            file,
            width,
            height,
            stride,
        })
    }

    pub fn placement(&self, width: usize, height: usize) -> Rectangle {
        let width = width.min(self.width);
        let height = height.min(self.height);
        Rectangle {
            x: (self.width - width) / 2,
            y: (self.height - height) / 2,
            width,
            height,
        }
    }

    pub fn write(&self, region: Rectangle, pixels: &[u8]) -> io::Result<()> {
        let row_bytes = region.width * 4;
        for (row, bytes) in pixels
            .chunks_exact(row_bytes)
            .take(region.height)
            .enumerate()
        {
            let position = (region.y + row) * self.stride + region.x * 4;
            self.file.write_all_at(bytes, position as u64)?;
        }
        Ok(())
    }

    pub fn clear(&self, region: Rectangle) -> io::Result<()> {
        let row = vec![0; region.width * 4];
        for y in region.y..region.y + region.height {
            self.file
                .write_all_at(&row, (y * self.stride + region.x * 4) as u64)?;
        }
        Ok(())
    }
}
