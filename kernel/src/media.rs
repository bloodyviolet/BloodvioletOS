use crate::bytes::{offset, part, qword, Result};
#[cfg(not(feature = "desktop"))]
use crate::{
    console::{inb, inw, outb},
    memory::DIRECT,
};
use core::str;

#[path = "../../common/archive.rs"]
#[allow(dead_code)]
mod limits;

#[cfg(not(feature = "desktop"))]
const LIMIT: usize = limits::BIOS_LIMIT;
#[cfg(feature = "desktop")]
const LIMIT: usize = limits::UEFI_LIMIT;
#[cfg(not(feature = "desktop"))]
const FILE_LIMIT: usize = limits::BIOS_FILES;
#[cfg(feature = "desktop")]
const FILE_LIMIT: usize = limits::UEFI_FILES;
#[cfg(not(feature = "desktop"))]
const DISK_LBA: u32 = 1024;
#[cfg(not(feature = "desktop"))]
const SECTOR: usize = 512;
#[cfg(not(feature = "desktop"))]
const ADDRESS: usize = DIRECT + 0x200_0000;
const HEADER: usize = 16;
const RECORD: usize = 80;
const MAGIC: &[u8; 8] = b"SPANFS01";

#[cfg(not(feature = "desktop"))]
fn wait_drq() -> Result<()> {
    for _ in 0..100_000 {
        let status = unsafe { inb(0x1f7) };
        if status == 0 || status == 0xff {
            return Err("primary ATA disk unavailable");
        }
        if status & 0x80 == 0 {
            if status & 0x21 != 0 {
                return Err("ATA read error");
            }
            if status & 8 != 0 {
                return Ok(());
            }
        }
    }
    Err("ATA read timed out")
}

#[cfg(not(feature = "desktop"))]
fn read(lba: u32, dest: &mut [u8]) -> Result<()> {
    unsafe {
        outb(0x3f6, 2);
        outb(0x1f6, 0xe0 | ((lba >> 24) as u8 & 15));
        for _ in 0..4 {
            inb(0x3f6);
        }
        outb(0x1f2, 1);
        outb(0x1f3, lba as u8);
        outb(0x1f4, (lba >> 8) as u8);
        outb(0x1f5, (lba >> 16) as u8);
        outb(0x1f7, 0x20);
        for _ in 0..4 {
            inb(0x3f6);
        }
        wait_drq()?;
        for pair in dest.chunks_exact_mut(2) {
            pair.copy_from_slice(&inw(0x1f0).to_le_bytes());
        }
    }
    Ok(())
}

pub struct Media<'a> {
    data: &'a [u8],
    count: usize,
}

pub struct File<'a> {
    pub name: &'a str,
    pub data: &'a [u8],
}

#[cfg(not(feature = "desktop"))]
pub fn mount() -> Result<Media<'static>> {
    let mut first = [0; SECTOR];
    read(DISK_LBA, &mut first)?;
    let (len, _) = header(&first)?;
    let image = unsafe {
        core::slice::from_raw_parts_mut(ADDRESS as *mut u8, len.div_ceil(SECTOR) * SECTOR)
    };
    image[..SECTOR].copy_from_slice(&first);
    for (index, sector) in image.chunks_exact_mut(SECTOR).enumerate().skip(1) {
        read(DISK_LBA + index as u32, sector)?;
    }
    from_bytes(image)
}

fn header(data: &[u8]) -> Result<(usize, usize)> {
    let len = offset(data, 8)?;
    let count = offset(data, 12)?;
    if part(data, 0, 8)? != MAGIC
        || !(HEADER..=LIMIT).contains(&len)
        || count > FILE_LIMIT
        || HEADER + count * RECORD > len
    {
        return Err("invalid file archive");
    }
    Ok((len, count))
}

pub fn from_bytes(data: &[u8]) -> Result<Media<'_>> {
    let (len, count) = header(data)?;
    let media = Media {
        data: part(data, 0, len)?,
        count,
    };
    for file in media.files() {
        file?;
    }
    Ok(media)
}

fn valid_name(bytes: &[u8]) -> bool {
    !bytes.is_empty()
        && bytes
            .iter()
            .all(|c| c.is_ascii_alphanumeric() || b"._-+ ".contains(c))
}

impl<'a> Media<'a> {
    #[cfg(feature = "desktop")]
    pub fn len(&self) -> usize {
        self.count
    }

    pub fn file(&self, index: usize) -> Result<File<'a>> {
        if index >= self.count {
            return Err("file index out of range");
        }
        let entry = part(self.data, HEADER + index * RECORD, RECORD)?;
        let end = entry[..64]
            .iter()
            .position(|&byte| byte == 0)
            .ok_or("invalid archive name")?;
        let name = str::from_utf8(&entry[..end]).map_err(|_| "invalid archive name")?;
        let valid = if cfg!(feature = "desktop") && name.contains('/') {
            name.split('/').all(|part| {
                valid_name(part.as_bytes()) && part.trim() == part && !matches!(part, "." | "..")
            })
        } else {
            valid_name(name.as_bytes())
        };
        if !valid {
            return Err("invalid archive name");
        }
        let start = qword(entry, 64)? as usize;
        if start < HEADER + self.count * RECORD {
            return Err("invalid archive file offset");
        }
        let data = part(self.data, start, qword(entry, 72)? as usize)?;
        Ok(File { name, data })
    }

    pub fn files(&self) -> impl Iterator<Item = Result<File<'a>>> + '_ {
        (0..self.count).map(|index| self.file(index))
    }

    pub fn find(&self, name: &str) -> Result<File<'a>> {
        self.files()
            .find_map(|file| file.ok().filter(|file| file.name == name))
            .ok_or("file not found")
    }
}
