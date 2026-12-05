use core::str;

use crate::{
    ahci::{Ahci, SataDisk},
    bytes::Result,
    hardware::Device,
    memory::PAGE,
    nvme::{Drive, Storage},
    usb::Usb,
};

#[derive(Clone, Copy)]
pub struct Disk {
    pub address: [u8; 3],
    model: [u8; 40],
    pub blocks: u64,
    pub block_bytes: u32,
    pub partition_map: &'static str,
}

impl Disk {
    pub fn new(
        device: &Device,
        model: &[u8; 40],
        fallback: &[u8],
        blocks: u64,
        block_bytes: u32,
        partition_map: &'static str,
    ) -> Self {
        let mut clean = [b' '; 40];
        for (dst, &src) in clean.iter_mut().zip(model) {
            if src.is_ascii_graphic() {
                *dst = src;
            }
        }
        if clean.iter().all(|&byte| byte == b' ') {
            clean[..fallback.len()].copy_from_slice(fallback);
        }
        Self {
            address: device.address(),
            model: clean,
            blocks,
            block_bytes,
            partition_map,
        }
    }

    pub fn name(&self) -> &str {
        str::from_utf8(&self.model).unwrap_or("").trim()
    }

    pub fn capacity(&self) -> u64 {
        self.blocks.saturating_mul(u64::from(self.block_bytes))
    }
}

pub fn partition_map(has_mbr_signature: bool, lba_one: &[u8]) -> &'static str {
    if lba_one.starts_with(b"EFI PART") {
        "GPT recognized"
    } else if has_mbr_signature {
        "MBR recognized"
    } else {
        "partition layout unidentified"
    }
}

enum Source<'a> {
    Sata(&'a mut SataDisk),
    Nvme(&'a mut Drive),
    Usb(&'a mut Usb, usize),
}

pub struct Reader<'a> {
    pub info: Disk,
    source: Source<'a>,
}

impl<'a> Reader<'a> {
    pub fn open(
        kind: &str,
        index: usize,
        sata: &'a mut Ahci,
        nvme: &'a mut Storage,
        usb: &'a mut Usb,
    ) -> Result<Self> {
        let (info, source) = match kind {
            "sata" => {
                let disk = sata.disk(index).ok_or("SATA disk number not found")?;
                (disk.info, Source::Sata(disk))
            }
            "nvme" => {
                let info = nvme
                    .disks()
                    .nth(index)
                    .copied()
                    .ok_or("NVMe disk number not found")?;
                let disk = nvme.disk(index).ok_or("NVMe disk number not found")?;
                (info, Source::Nvme(disk))
            }
            "usb" => {
                let info = usb
                    .disks()
                    .nth(index)
                    .copied()
                    .ok_or("USB disk number not found")?;
                (info, Source::Usb(usb, index))
            }
            _ => return Err("disk type must be sata, nvme or usb"),
        };
        Ok(Self { info, source })
    }

    pub fn read<'b>(&mut self, lba: u64, buffer: &'b mut [u8; PAGE]) -> Result<&'b [u8]> {
        match &mut self.source {
            Source::Sata(disk) => disk.read_sector(lba, buffer),
            Source::Nvme(disk) => disk.read_sector(lba, buffer),
            Source::Usb(usb, index) => usb.read_sector(*index, lba, buffer),
        }
    }
}
