// SPDX-License-Identifier: MIT
// Copyright (c) 2026 The BitsOS authors.
//
// Adapted from crates/fs-fat/src/bpb.rs at BitsOS commit
// d0fcec197384c8b00c5a820e9950cad144fa89cd. Span keeps the read-only geometry
// checks, adds boot signature and active FAT validation, and uses no allocator.

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Geometry {
    /// Bytes per sector (512, 1024, 2048 or 4096).
    pub bps: usize,
    /// Sectors per cluster (a power of two).
    pub spc: u32,
    pub reserved: u64,
    /// Sectors per FAT.
    pub fat_size: u64,
    pub active_fat: u8,
    pub total: u64,
    pub data_start: u64,
    /// Data clusters: valid cluster numbers are 2 ..= clusters + 1.
    pub clusters: u32,
    pub root: u32,
}

impl Geometry {
    pub fn cluster_bytes(&self) -> usize {
        self.bps * self.spc as usize
    }
    /// First sector of a data cluster (callers checked the cluster is valid).
    pub fn cluster_sector(&self, c: u32) -> u64 {
        self.data_start + (c as u64 - 2) * self.spc as u64
    }
    pub fn valid_cluster(&self, c: u32) -> bool {
        c >= 2 && c <= self.clusters + 1
    }
}

fn u16_at(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}
fn u32_at(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}

/// Parses sector 0 of a volume of `dev_sectors` sectors of `dev_bs` bytes.
pub fn parse(b: &[u8], dev_bs: usize, dev_sectors: u64) -> Result<Geometry, &'static str> {
    if b.len() < 512 || b[510..512] != [0x55, 0xaa] {
        return Err("invalid FAT boot sector signature");
    }
    let bps = u16_at(b, 11) as usize;
    if !matches!(bps, 512 | 1024 | 2048 | 4096) {
        return Err("bytes per sector not 512, 1024, 2048 or 4096");
    }
    if bps != dev_bs {
        return Err("sector size differs from the disk's block size");
    }
    let spc = b[13] as u32;
    if spc == 0 || !spc.is_power_of_two() || bps * spc as usize > 65536 {
        return Err("sectors per cluster not a power of two or clusters above 64 KiB");
    }
    let reserved = u16_at(b, 14) as u64;
    let fats = b[16];
    if reserved == 0 || fats == 0 {
        return Err("no reserved sectors or no FAT");
    }
    if u16_at(b, 17) != 0 || u16_at(b, 22) != 0 {
        return Err("not FAT32 (fixed root directory or 16-bit FAT size)");
    }
    let fat_size = u32_at(b, 36) as u64;
    if fat_size == 0 {
        return Err("not FAT32 (no 32-bit FAT size)");
    }
    let total = match u16_at(b, 19) {
        0 => u32_at(b, 32) as u64,
        n => n as u64,
    };
    if total > dev_sectors {
        return Err("volume larger than its disk or partition");
    }
    let data_start = reserved + fats as u64 * fat_size;
    if data_start >= total {
        return Err("no data area");
    }
    let clusters64 = (total - data_start) / spc as u64;
    if clusters64 < 65525 {
        return Err("not FAT32 (fewer than 65525 clusters)");
    }
    if clusters64 > 0x0FFF_FFF5 {
        return Err("more clusters than FAT32 can address");
    }
    let clusters = clusters64 as u32;
    if fat_size * bps as u64 / 4 < clusters as u64 + 2 {
        return Err("FAT too small for the clusters");
    }
    if u16_at(b, 42) != 0 {
        return Err("unknown FAT32 version");
    }
    let ext = u16_at(b, 40);
    let root = u32_at(b, 44) & 0x0FFF_FFFF;
    let geo_root_ok = root >= 2 && root <= clusters + 1;
    if !geo_root_ok {
        return Err("root cluster outside the volume");
    }
    let active_fat = if ext & 0x80 == 0 {
        0
    } else {
        (ext & 0x0f) as u8
    };
    if active_fat >= fats {
        return Err("active FAT is outside the FAT copies");
    }
    Ok(Geometry {
        bps,
        spc,
        reserved,
        fat_size,
        active_fat,
        total,
        data_start,
        clusters,
        root,
    })
}
