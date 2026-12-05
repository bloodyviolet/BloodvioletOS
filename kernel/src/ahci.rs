// Linux v6.18 upstream (GPL-2.0-or-later) and preserved notices:
//   drivers/ata/libahci.c
//   drivers/ata/libata-sata.c
// See licenses/Linux-v6.18-notices.txt for the original notice text.

//! AHCI command/FIS and DMA paths adapted in Rust from Linux libahci and libata.
//! See DRIVER-PORTS.md for the upstream functions and the supported subset.

use core::sync::atomic::{compiler_fence, Ordering};

use crate::{
    block::{partition_map, Disk},
    bytes::{dword, qword, word, Result},
    dma::{reg, wait_ready, write, Block, Dma},
    hardware::{Device, Hardware},
    memory,
};

const PORTS_BASE: usize = 0x100;
const PORT_STRIDE: usize = 0x80;
const P_CLB: usize = 0;
const P_FB: usize = 8;
const P_IS: usize = 0x10;
const P_IE: usize = 0x14;
const P_CMD: usize = 0x18;
const P_TFD: usize = 0x20;
const P_SIG: usize = 0x24;
const P_SSTS: usize = 0x28;
const P_SERR: usize = 0x30;
const P_SACT: usize = 0x34;
const P_CI: usize = 0x38;
const RUN: u32 = 1;
const RECEIVE: u32 = 1 << 4;
const RECEIVING: u32 = 1 << 14;
const RUNNING: u32 = 1 << 15;
const ERRORS: u32 = 0x7d00_0000;
const SECTOR_LIMIT: usize = 4096;

enum Request {
    Identify,
    Read { lba: u64, bytes: u32 },
}

impl Request {
    fn fields(self) -> ([u32; 5], usize) {
        match self {
            Self::Identify => ([0x00ec_8027, 0, 0, 0, 0], 512),
            Self::Read { lba, bytes } => (
                [
                    0x0025_8027,
                    (lba as u32 & 0x00ff_ffff) | 0x4000_0000,
                    (lba >> 24) as u32 & 0x00ff_ffff,
                    1,
                    0,
                ],
                bytes as usize,
            ),
        }
    }
}

struct Port {
    base: usize,
    commands: Block,
    table: Block,
    data: Block,
    healthy: bool,
}

impl Port {
    fn new(base: usize, address64: bool, dma: &mut Dma) -> Result<Self> {
        if reg(base + P_CI) != 0 || reg(base + P_SACT) != 0 {
            return Err("AHCI port has an active firmware command");
        }

        // Stop command fetching before turning off FIS reception or replacing DMA addresses.
        Self::stop(base)?;
        let commands = dma.take(1024, 1024)?;
        let fis = dma.take(256, 256)?;
        let table = dma.take(256, 128)?;
        let data = dma.take(SECTOR_LIMIT, SECTOR_LIMIT)?;

        write(base + P_IE, 0);
        write(base + P_SERR, reg(base + P_SERR));
        write(base + P_IS, reg(base + P_IS));
        if address64 {
            write(base + P_CLB + 4, 0);
            write(base + P_FB + 4, 0);
        }
        write(base + P_CLB, commands.physical as u32);
        write(base + P_FB, fis.physical as u32);
        write(base + P_CMD, reg(base + P_CMD) | RECEIVE);
        write(base + P_CMD, reg(base + P_CMD) | RUN);

        Ok(Self {
            base,
            commands,
            table,
            data,
            healthy: true,
        })
    }

    fn stop(base: usize) -> Result<()> {
        write(base + P_CMD, reg(base + P_CMD) & !RUN);
        if !wait_ready(50, || reg(base + P_CMD) & RUNNING == 0) {
            return Err("AHCI command engine did not stop");
        }
        write(base + P_CMD, reg(base + P_CMD) & !RECEIVE);
        if !wait_ready(50, || reg(base + P_CMD) & RECEIVING == 0) {
            return Err("AHCI FIS reception did not stop");
        }
        Ok(())
    }

    fn issue(&mut self, request: Request) -> Result<()> {
        if !self.healthy {
            return Err("AHCI port offline after command failure");
        }
        if !wait_ready(100, || reg(self.base + P_TFD) & 0x88 == 0) {
            return self.fail("SATA device did not become ready");
        }

        let (fis, bytes) = request.fields();
        write(self.base + P_IS, reg(self.base + P_IS));
        write(self.base + P_SERR, reg(self.base + P_SERR));
        for (index, value) in fis.into_iter().enumerate() {
            self.table.field(index, value);
        }
        // The command table contains one PRD starting at byte 128.
        self.table.address(16, self.data.physical);
        self.table.field(34, 0);
        self.table.field(35, (bytes - 1) as u32);

        self.commands.field(0, 5 | (1 << 16));
        self.commands.field(1, 0);
        self.commands.address(1, self.table.physical);
        compiler_fence(Ordering::Release);
        write(self.base + P_CI, 1);
        let done = wait_ready(300, || {
            reg(self.base + P_CI) & 1 == 0 || reg(self.base + P_IS) & ERRORS != 0
        });
        compiler_fence(Ordering::Acquire);
        if !done {
            return self.fail("AHCI command timed out");
        }
        if reg(self.base + P_IS) & ERRORS != 0
            || reg(self.base + P_TFD) & 0x21 != 0
            || self.commands.read(1) != bytes as u32
        {
            return self.fail("SATA command failed or transferred incomplete data");
        }
        Ok(())
    }

    fn fail(&mut self, message: &'static str) -> Result<()> {
        self.healthy = false;
        let _ = Self::stop(self.base);
        Err(message)
    }

    fn read(&mut self, lba: u64, block_bytes: u32, dest: &mut [u8]) -> Result<()> {
        self.issue(Request::Read {
            lba,
            bytes: block_bytes,
        })?;
        self.data.bytes(dest);
        Ok(())
    }
}

pub struct SataDisk {
    pub info: Disk,
    pub port: u8,
    engine: Port,
}

impl SataDisk {
    fn inspect(
        device: &Device,
        port: u8,
        base: usize,
        address64: bool,
        dma: &mut Dma,
    ) -> Result<Self> {
        let mut engine = Port::new(base, address64, dma)?;
        let result = (|| {
            engine.issue(Request::Identify)?;
            let mut identity = [0u8; 512];
            engine.data.bytes(&mut identity);
            let lba48 = word(&identity, 83 * 2)?;
            if lba48 & 0xc400 != 0x4400 {
                return Err("SATA device does not advertise 48-bit addressing");
            }

            let blocks = qword(&identity, 100 * 2)?;
            let sector_info = word(&identity, 106 * 2)?;
            let block_bytes = if sector_info & 0xd000 == 0x5000 {
                dword(&identity, 117 * 2)?
                    .checked_mul(2)
                    .ok_or("invalid SATA sector size")?
            } else {
                512
            };
            if !(2..=1 << 48).contains(&blocks) || !matches!(block_bytes, 512 | 1024 | 2048 | 4096)
            {
                return Err("unsupported SATA geometry");
            }

            let mut model = [0; 40];
            for (dest, source) in model
                .chunks_exact_mut(2)
                .zip(identity[54..94].chunks_exact(2))
            {
                dest.copy_from_slice(&[source[1], source[0]]);
            }
            let mut header = [0; 512];
            engine.read(0, block_bytes, &mut header)?;
            let mbr = header[510..] == [0x55, 0xaa];
            engine.read(1, block_bytes, &mut header)?;
            let map = partition_map(mbr, &header);
            Ok(Disk::new(
                device,
                &model,
                b"SATA drive",
                blocks,
                block_bytes,
                map,
            ))
        })();
        match result {
            Ok(info) => Ok(Self { info, port, engine }),
            Err(error) => {
                let _ = Port::stop(base);
                Err(error)
            }
        }
    }

    pub fn read_sector<'a>(
        &mut self,
        lba: u64,
        buffer: &'a mut [u8; SECTOR_LIMIT],
    ) -> Result<&'a [u8]> {
        if lba >= self.info.blocks {
            return Err("SATA sector is outside the drive");
        }
        let data = &mut buffer[..self.info.block_bytes as usize];
        self.engine.read(lba, self.info.block_bytes, data)?;
        Ok(data)
    }
}

fn claim(device: &Device) -> Result<(usize, u32, bool)> {
    let physical = device
        .memory_bar(5)
        .ok_or("AHCI register BAR is unavailable")?;
    let base = memory::map_mmio(physical, 0x2000)?;
    device.enable_memory();
    let version = reg(base + 0x10);
    if version >> 16 != 1 {
        return Err("unsupported AHCI version");
    }

    if version >= 0x0001_0200 && reg(base + 0x24) & 1 != 0 {
        let handoff = base + 0x28;
        // Request OS ownership. Preserve BIOS-owned and busy bits and leave the
        // ownership-change status bit clear when writing this register.
        write(handoff, (reg(handoff) & !(1 << 3)) | (1 << 1));
        if !wait_ready(200, || reg(handoff) & 0x11 == 0) {
            return Err("firmware retained AHCI ownership");
        }
    }

    let control = base + 4;
    write(control, (reg(control) & !3) | (1 << 31));
    if reg(control) & (1 << 31) == 0 {
        return Err("AHCI mode did not enable");
    }
    let address64 = reg(base) & (1 << 31) != 0;
    Ok((base, reg(base + 0x0c), address64))
}

pub struct Ahci {
    disks: [Option<SataDisk>; 8],
    count: usize,
}

impl Ahci {
    pub fn scan(hardware: &Hardware, mut dma: Dma) -> Self {
        let mut drives = Self {
            disks: core::array::from_fn(|_| None),
            count: 0,
        };
        for device in hardware.devices().iter().filter(|device| device.is_ahci()) {
            let (base, implemented, address64) = match claim(device) {
                Ok(result) => result,
                Err(error) => {
                    println!(
                        "AHCI {:02x}:{:02x}.{}: {}",
                        device.bus, device.slot, device.function, error
                    );
                    continue;
                }
            };
            for port in 0..32 {
                if implemented & (1 << port) == 0 {
                    continue;
                }
                if drives.count == drives.disks.len() {
                    return drives;
                }
                let address = base + PORTS_BASE + port * PORT_STRIDE;
                // The port must have an established SATA link and a regular ATA disk signature.
                if reg(address + P_SSTS) & 15 != 3 || reg(address + P_SIG) != 0x0000_0101 {
                    continue;
                }
                match SataDisk::inspect(device, port as u8, address, address64, &mut dma) {
                    Ok(disk) => {
                        println!(
                            "AHCI {:02x}:{:02x}.{} port {}: {}, {} blocks x {} bytes, {}",
                            device.bus,
                            device.slot,
                            device.function,
                            port,
                            disk.info.name(),
                            disk.info.blocks,
                            disk.info.block_bytes,
                            disk.info.partition_map
                        );
                        drives.disks[drives.count] = Some(disk);
                        drives.count += 1;
                    }
                    Err(error) => println!("AHCI port {}: {}", port, error),
                }
            }
        }
        drives
    }

    pub fn disks(&self) -> impl Iterator<Item = &SataDisk> {
        self.disks[..self.count].iter().flatten()
    }

    pub fn disk(&mut self, index: usize) -> Option<&mut SataDisk> {
        self.disks.get_mut(index)?.as_mut()
    }
}
