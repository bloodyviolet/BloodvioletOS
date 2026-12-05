//! Read-only FAT32 directory lookup and file reads over Span block devices.
use crate::{
    block::Reader,
    bytes::{dword, word, Result},
    fat_geometry::{self, Geometry},
    memory::PAGE,
    partition::Partition,
};

const SLOT: usize = 32;
const LONG_PARTS: usize = 20;
const MAX_NAME: usize = 255;
const DIRECTORY_SECTORS: usize = 8192;

#[derive(Clone, Copy)]
pub struct Entry {
    first: u32,
    pub size: u32,
    pub directory: bool,
}

struct Chain {
    cluster: u32,
    checkpoint: u32,
    distance: u32,
    interval: u32,
}

impl Chain {
    fn new(cluster: u32) -> Self {
        Self {
            cluster,
            checkpoint: cluster,
            distance: 0,
            interval: 1,
        }
    }

    fn step(&mut self, next: u32) -> Result<()> {
        if next == self.checkpoint {
            return Err("cyclic FAT cluster chain");
        }
        self.cluster = next;
        self.distance += 1;
        if self.distance == self.interval {
            self.checkpoint = next;
            self.interval = self.interval.saturating_mul(2);
            self.distance = 0;
        }
        Ok(())
    }
}

struct LongName {
    units: [u16; LONG_PARTS * 13],
    parts: usize,
    next: usize,
    checksum: u8,
}

impl LongName {
    fn new() -> Self {
        Self {
            units: [0; LONG_PARTS * 13],
            parts: 0,
            next: 0,
            checksum: 0,
        }
    }

    fn clear(&mut self) {
        self.parts = 0;
    }

    fn push(&mut self, entry: &[u8]) {
        let ordinal = usize::from(entry[0] & 0x1f);
        if entry[0] & 0xa0 != 0
            || entry[12] != 0
            || entry[26..28] != [0; 2]
            || !(1..=LONG_PARTS).contains(&ordinal)
        {
            self.clear();
            return;
        }
        if entry[0] & 0x40 != 0 {
            self.parts = ordinal;
            self.next = ordinal;
            self.checksum = entry[13];
        }
        if self.parts == 0 || self.next != ordinal || self.checksum != entry[13] {
            self.clear();
            return;
        }
        let positions = [1, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30];
        let base = (ordinal - 1) * 13;
        for (unit, offset) in self.units[base..base + 13].iter_mut().zip(positions) {
            *unit = u16::from_le_bytes([entry[offset], entry[offset + 1]]);
        }
        self.next -= 1;
    }

    fn finish<'a>(&self, short: &[u8], output: &'a mut [u8]) -> Option<&'a str> {
        let checksum = short[..11]
            .iter()
            .fold(0u8, |sum, &byte| sum.rotate_right(1).wrapping_add(byte));
        if self.parts == 0 || self.next != 0 || checksum != self.checksum {
            return None;
        }
        let units = &self.units[..self.parts * 13];
        let length = units
            .iter()
            .position(|&unit| unit == 0)
            .unwrap_or(units.len());
        if !(1..=MAX_NAME).contains(&length)
            || units[..length].contains(&0xffff)
            || units
                .get(length + 1..)
                .is_some_and(|pad| pad.iter().any(|&unit| unit != 0xffff))
        {
            return None;
        }
        let mut used = 0;
        for character in char::decode_utf16(units[..length].iter().copied()) {
            let ch = character.ok()?;
            if ch.is_control() || matches!(ch, '/' | '\\') {
                return None;
            }
            let end = used + ch.len_utf8();
            ch.encode_utf8(output.get_mut(used..end)?);
            used = end;
        }
        let name = core::str::from_utf8(&output[..used]).ok()?;
        (!matches!(name, "." | "..")).then_some(name)
    }
}

fn short_name<'a>(raw: &[u8], output: &'a mut [u8; 12]) -> Option<&'a str> {
    let mut length = 0;
    for (field, flags) in [(0..8, 8), (8..11, 16)] {
        let bytes = &raw[field];
        let used = bytes
            .iter()
            .rposition(|&byte| byte != b' ')
            .map_or(0, |index| index + 1);
        if used == 0 {
            if flags == 8 {
                return None;
            }
            continue;
        }
        if flags == 16 {
            output[length] = b'.';
            length += 1;
        }
        for &byte in &bytes[..used] {
            if !(b' '..=b'~').contains(&byte) || matches!(byte, b'/' | b'\\') {
                return None;
            }
            let mut byte = byte;
            if raw[12] & flags != 0 {
                byte = byte.to_ascii_lowercase();
            }
            output[length] = byte;
            length += 1;
        }
    }
    core::str::from_utf8(&output[..length]).ok()
}

pub struct Volume<'a, 'disk> {
    disk: &'a mut Reader<'disk>,
    partition: Partition,
    geometry: Geometry,
}

impl<'a, 'disk> Volume<'a, 'disk> {
    pub fn open(disk: &'a mut Reader<'disk>, partition: u32) -> Result<Self> {
        let partition = Partition::select(disk, partition)?;
        let sector_size = disk.info.block_bytes as usize;
        let mut sector = [0; PAGE];
        let boot = disk.read(partition.first, &mut sector)?;
        let geometry = fat_geometry::parse(boot, sector_size, partition.blocks)?;
        Ok(Self {
            disk,
            partition,
            geometry,
        })
    }

    fn read<'b>(&mut self, sector: u64, data: &'b mut [u8; PAGE]) -> Result<&'b [u8]> {
        if sector >= self.geometry.total {
            return Err("FAT sector outside the volume");
        }
        self.disk.read(self.partition.first + sector, data)
    }

    fn next(&mut self, chain: &mut Chain, sector: &mut [u8; PAGE]) -> Result<bool> {
        let offset = u64::from(chain.cluster) * 4;
        let bytes = self.geometry.bps as u64;
        let base =
            self.geometry.reserved + u64::from(self.geometry.active_fat) * self.geometry.fat_size;
        let raw = self.read(base + offset / bytes, sector)?;
        let next = dword(raw, (offset % bytes) as usize)? & 0x0fff_ffff;
        if next >= 0x0fff_fff8 {
            return Ok(false);
        }
        if !self.geometry.valid_cluster(next) {
            return Err("invalid FAT cluster link");
        }
        chain.step(next)?;
        Ok(true)
    }

    pub fn entries(
        &mut self,
        directory: Entry,
        mut visit: impl FnMut(&str, &str, Entry) -> bool,
    ) -> Result<()> {
        if !directory.directory || !self.geometry.valid_cluster(directory.first) {
            return Err("invalid FAT directory");
        }
        let mut pending = LongName::new();
        let mut chain = Chain::new(directory.first);
        let mut sector = [0; PAGE];
        let mut remaining = DIRECTORY_SECTORS;
        loop {
            let first = self.geometry.cluster_sector(chain.cluster);
            for lba in first..first + u64::from(self.geometry.spc) {
                if remaining == 0 {
                    return Err("FAT directory exceeds the scan limit");
                }
                remaining -= 1;
                let raw = self.read(lba, &mut sector)?;
                for record in raw.chunks_exact(SLOT) {
                    if record[0] == 0 {
                        return Ok(());
                    }
                    if record[0] == 0xe5 {
                        pending.clear();
                        continue;
                    }
                    if record[11] == 0x0f {
                        pending.push(record);
                        continue;
                    }
                    let mut short = [0; 12];
                    let alias = short_name(record, &mut short);
                    let mut long = [0; MAX_NAME * 3];
                    let name = pending.finish(record, &mut long).or(alias);
                    pending.clear();
                    let Some(name) = name else {
                        continue;
                    };
                    if record[11] & 8 != 0 || matches!(name, "." | "..") {
                        continue;
                    }
                    let entry = Entry {
                        first: (u32::from(word(record, 20)?) << 16 | u32::from(word(record, 26)?))
                            & 0x0fff_ffff,
                        size: dword(record, 28)?,
                        directory: record[11] & 0x10 != 0,
                    };
                    if visit(name, alias.unwrap_or(name), entry) {
                        return Ok(());
                    }
                }
            }
            if !self.next(&mut chain, &mut sector)? {
                return Ok(());
            }
        }
    }

    pub fn lookup(&mut self, path: &str) -> Result<Entry> {
        let mut entry = Entry {
            first: self.geometry.root,
            size: 0,
            directory: true,
        };
        for part in path.split('/').filter(|part| !part.is_empty()) {
            if matches!(part, "." | "..") || part.len() > MAX_NAME * 3 {
                return Err("invalid FAT path component");
            }
            let mut found = None;
            self.entries(entry, |name, alias, record| {
                if name.eq_ignore_ascii_case(part) || alias.eq_ignore_ascii_case(part) {
                    found = Some(record);
                }
                found.is_some()
            })?;
            entry = found.ok_or("FAT path not found")?;
        }
        Ok(entry)
    }

    pub fn read_prefix(&mut self, file: Entry, data: &mut [u8]) -> Result<usize> {
        if file.directory {
            return Err("FAT path is a directory");
        }
        let length = data.len().min(file.size as usize);
        if length == 0 {
            return Ok(0);
        }
        if !self.geometry.valid_cluster(file.first) {
            return Err("file starts outside the FAT data clusters");
        }
        if u64::from(file.size)
            > u64::from(self.geometry.clusters) * self.geometry.cluster_bytes() as u64
        {
            return Err("FAT file exceeds the volume's cluster capacity");
        }
        let mut chain = Chain::new(file.first);
        let mut written = 0;
        let mut sector = [0; PAGE];
        loop {
            let first = self.geometry.cluster_sector(chain.cluster);
            for lba in first..first + u64::from(self.geometry.spc) {
                let block = self.read(lba, &mut sector)?;
                let count = block.len().min(length - written);
                data[written..written + count].copy_from_slice(&block[..count]);
                written += count;
                if written == length {
                    return Ok(written);
                }
            }
            if !self.next(&mut chain, &mut sector)? {
                return Err("FAT file chain ended before its data");
            }
        }
    }
}
