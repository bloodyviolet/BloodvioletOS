// SPDX-License-Identifier: MIT
// Copyright (c) 2026 The BitsOS authors.
//
// GPT geometry and CRC validation are adapted from BitsOS crates/block/src/table.rs.
// See licenses/BitsOS-MIT.txt for the original copyright and license.
use crate::{
    block::Reader,
    bytes::{crc32, dword, qword, Result},
    memory::PAGE,
};

const GPT_ENTRIES_MAX_BYTES: u64 = 4 << 20;

#[derive(Clone, Copy)]
pub struct Partition {
    pub first: u64,
    pub blocks: u64,
}

impl Partition {
    pub fn select(disk: &mut Reader<'_>, index: u32) -> Result<Self> {
        if index == 0 {
            return Ok(Self {
                first: 0,
                blocks: disk.info.blocks,
            });
        }
        if disk.info.blocks < 2 {
            return Err("disk contains no partition table");
        }
        let mut buffer = [0; PAGE];
        if disk.read(1, &mut buffer)?.starts_with(b"EFI PART") {
            return Self::gpt(disk, index, &mut buffer);
        }
        if index > 4 {
            return Err("MBR supports primary partitions 1 through 4");
        }
        let mbr = disk.read(0, &mut buffer)?;
        if mbr.get(510..512) != Some(&[0x55, 0xaa]) {
            return Err("missing partition table signature");
        }
        let entry = &mbr[446 + (index - 1) as usize * 16..][..16];
        if !matches!(entry[0], 0 | 0x80) || matches!(entry[4], 0 | 5 | 0xf | 0x85 | 0xee) {
            return Err("MBR slot is unused, extended or protective");
        }
        let first = u64::from(dword(entry, 8)?);
        let blocks = u64::from(dword(entry, 12)?);
        if first == 0 || blocks == 0 || first + blocks > disk.info.blocks {
            return Err("MBR partition is outside the disk");
        }
        Ok(Self { first, blocks })
    }

    fn gpt(disk: &mut Reader<'_>, index: u32, buffer: &mut [u8; PAGE]) -> Result<Self> {
        let sector = u64::from(disk.info.block_bytes);
        let blocks = disk.info.blocks;
        let header = &mut buffer[..sector as usize];
        let header_size = dword(header, 12)? as usize;
        if !(92..=header.len()).contains(&header_size) || qword(header, 24)? != 1 {
            return Err("invalid GPT header");
        }
        let expected = dword(header, 16)?;
        header[16..20].fill(0);
        if crc32(0, &header[..header_size]) != expected {
            return Err("GPT header checksum mismatch");
        }
        let first_usable = qword(header, 40)?;
        let last_usable = qword(header, 48)?;
        if first_usable > last_usable || last_usable >= blocks {
            return Err("invalid GPT usable range");
        }
        let start = qword(header, 72)?;
        let count = dword(header, 80)?;
        let size = u64::from(dword(header, 84)?);
        let expected = dword(header, 88)?;
        let bytes = u64::from(count) * size;
        let sectors = bytes.div_ceil(sector);
        if index > count
            || size < 128
            || size % 128 != 0
            || bytes > GPT_ENTRIES_MAX_BYTES
            || start < 2
            || start
                .checked_add(sectors)
                .is_none_or(|end| end > first_usable)
        {
            return Err("invalid GPT entry range or partition index");
        }
        let offset = u64::from(index - 1) * size;
        let mut chosen = [0; 48];
        let mut checksum = 0;
        for block in 0..sectors {
            let raw = disk.read(start + block, buffer)?;
            let used = (bytes - block * sector).min(sector) as usize;
            checksum = crc32(checksum, &raw[..used]);
            if block == offset / sector {
                let here = (offset % sector) as usize;
                chosen.copy_from_slice(&raw[here..here + 48]);
            }
        }
        if checksum != expected {
            return Err("GPT entries checksum mismatch");
        }
        if chosen[..16] == [0; 16] {
            return Err("GPT partition slot is empty");
        }
        let first = qword(&chosen, 32)?;
        let last = qword(&chosen, 40)?;
        if first < first_usable || last < first || last > last_usable {
            return Err("GPT partition is outside the usable range");
        }
        Ok(Self {
            first,
            blocks: last - first + 1,
        })
    }
}
