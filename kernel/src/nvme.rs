// Linux v6.18 upstream (GPL-2.0-only) and preserved notices:
//   drivers/nvme/host/pci.c
// See licenses/Linux-v6.18-notices.txt for the original notice text.

//! Read-only NVMe commands for the controller's first active namespace.
use core::sync::atomic::{compiler_fence, Ordering};

use crate::{
    block::{partition_map, Disk},
    bytes::{dword, qword, Result},
    dma::{reg, wait_ready, write, write_addr, Block, Dma},
    hardware::{Device, Hardware},
    memory,
};

const PAGE: usize = 4096;
const READY: u32 = 1;
const FAILED: u32 = 1 << 1;

pub struct Storage {
    disks: [Option<Drive>; 4],
}

impl Storage {
    pub fn scan(hardware: &Hardware, mut dma: Dma) -> Self {
        let mut result = Self {
            disks: core::array::from_fn(|_| None),
        };
        for (item, device) in result
            .disks
            .iter_mut()
            .zip(hardware.devices().iter().filter(|device| device.is_nvme()))
        {
            let status = Controller::new(device, &mut dma).and_then(|mut controller| {
                match controller.attach(device, &mut dma) {
                    Ok((info, namespace, io, buffer)) => Ok(Drive {
                        controller,
                        info,
                        namespace,
                        io,
                        buffer,
                        online: true,
                    }),
                    Err(reason) => {
                        controller.stop();
                        Err(reason)
                    }
                }
            });
            match status {
                Ok(disk) => {
                    println!(
                        "NVMe {:02x}:{:02x}.{}: {}, {} blocks x {} bytes, {}",
                        device.bus,
                        device.slot,
                        device.function,
                        disk.info.name(),
                        disk.info.blocks,
                        disk.info.block_bytes,
                        disk.info.partition_map
                    );
                    *item = Some(disk);
                }
                Err(error) => println!(
                    "NVMe {:02x}:{:02x}.{}: {}",
                    device.bus, device.slot, device.function, error
                ),
            }
        }
        result
    }

    pub fn at(&self, device: &Device) -> Option<&Disk> {
        self.disks().find(|disk| disk.address == device.address())
    }

    pub fn disks(&self) -> impl Iterator<Item = &Disk> {
        self.disks.iter().flatten().map(|drive| &drive.info)
    }

    pub fn count(&self) -> usize {
        self.disks().count()
    }

    pub fn disk(&mut self, index: usize) -> Option<&mut Drive> {
        self.disks.iter_mut().flatten().nth(index)
    }
}

pub struct Drive {
    controller: Controller,
    info: Disk,
    namespace: u32,
    io: Queue,
    buffer: Block,
    online: bool,
}

impl Drive {
    pub fn read_sector<'a>(&mut self, lba: u64, dest: &'a mut [u8; PAGE]) -> Result<&'a [u8]> {
        if lba >= self.info.blocks {
            return Err("NVMe sector is outside the drive");
        }
        if !self.online {
            return Err("NVMe drive offline after command failure");
        }
        let data = &mut dest[..self.info.block_bytes as usize];
        if let Err(reason) = self.io.read_lba(
            self.namespace,
            lba,
            self.buffer,
            self.controller.timeout,
            data,
        ) {
            self.online = false;
            self.controller.stop();
            return Err(reason);
        }
        Ok(data)
    }
}

struct Command {
    opcode: u8,
    namespace: u32,
    data: usize,
    cdw: [u32; 3],
}

impl Command {
    fn admin(opcode: u8, data: Block, cdw10: u32, cdw11: u32) -> Self {
        Self {
            opcode,
            namespace: 0,
            data: data.physical,
            cdw: [cdw10, cdw11, 0],
        }
    }
}

struct Queue {
    sq: Block,
    cq: Block,
    sq_doorbell: usize,
    cq_doorbell: usize,
    size: usize,
    tail: usize,
    head: usize,
    phase: u32,
    next_command: u16,
}

impl Queue {
    fn read_lba(
        &mut self,
        namespace: u32,
        lba: u64,
        buffer: Block,
        timeout: usize,
        dest: &mut [u8],
    ) -> Result<()> {
        self.submit(
            Command {
                opcode: 2,
                namespace,
                data: buffer.physical,
                cdw: [lba as u32, (lba >> 32) as u32, 0],
            },
            timeout,
        )?;
        buffer.bytes(dest);
        Ok(())
    }

    fn new(dma: &mut Dma, base: usize, stride: usize, id: usize, size: usize) -> Result<Self> {
        let sq = dma.take(PAGE, PAGE)?;
        let cq = dma.take(PAGE, PAGE)?;
        let sq_doorbell = base + 0x1000 + 2 * id * stride;
        Ok(Self {
            sq,
            cq,
            sq_doorbell,
            cq_doorbell: sq_doorbell + stride,
            size,
            tail: 0,
            head: 0,
            phase: 1,
            next_command: 0,
        })
    }

    fn submit(&mut self, command: Command, timeout: usize) -> Result<()> {
        let cid = self.next_command;
        self.next_command = self.next_command.wrapping_add(1);
        let offset = self.tail * 16;
        for index in 0..16 {
            self.sq.field(offset + index, 0);
        }
        self.sq
            .field(offset, u32::from(command.opcode) | (u32::from(cid) << 16));
        self.sq.field(offset + 1, command.namespace);
        self.sq.address(offset / 2 + 3, command.data);
        for (index, value) in command.cdw.into_iter().enumerate() {
            self.sq.field(offset + 10 + index, value);
        }
        self.tail = (self.tail + 1) % self.size;
        compiler_fence(Ordering::Release);
        write(self.sq_doorbell, self.tail as u32);
        let completion = self.head * 4 + 3;
        if !wait_ready(timeout, || {
            (self.cq.read(completion) >> 16) & 1 == self.phase
        }) {
            return Err("NVMe command timed out");
        }
        compiler_fence(Ordering::Acquire);
        let done = self.cq.read(completion);
        self.head = (self.head + 1) % self.size;
        if self.head == 0 {
            self.phase ^= 1;
        }
        write(self.cq_doorbell, self.head as u32);
        if done as u16 != cid || (done >> 17) & 0x7ff != 0 {
            return Err("NVMe command failed");
        }
        Ok(())
    }
}

struct Controller {
    base: usize,
    stride: usize,
    timeout: usize,
    admin: Queue,
}

impl Controller {
    fn new(device: &Device, dma: &mut Dma) -> Result<Self> {
        let physical = device.bar0().ok_or("NVMe BAR missing")?;
        let base = memory::map_mmio(physical, 256 * 1024)?;
        device.enable_memory();
        let cap = u64::from(reg(base)) | (u64::from(reg(base + 4)) << 32);
        let version = reg(base + 8);
        let entries = (((cap & 0xffff) as usize) + 1).min(32);
        let stride = 4 << ((cap >> 32) & 15);
        if version < 0x1_0000
            || entries < 2
            || cap & (1 << 37) == 0
            || (cap >> 48) & 15 != 0
            || stride > 16_384
        {
            return Err("unsupported NVMe controller capabilities");
        }
        let timeout = (((cap >> 24) & 255) as usize * 50).clamp(50, 500);
        write(base + 0x14, reg(base + 0x14) & !1);
        if !wait_ready(timeout, || reg(base + 0x1c) & READY == 0) {
            return Err("NVMe did not leave firmware mode");
        }
        let admin = Queue::new(dma, base, stride, 0, entries)?;
        write(base + 0x0c, u32::MAX);
        let size = (entries as u32) - 1;
        write(base + 0x24, size << 16 | size);
        write_addr(base + 0x28, admin.sq.physical);
        write_addr(base + 0x30, admin.cq.physical);
        write(base + 0x14, (6 << 16) | (4 << 20) | 1);
        let controller = Self {
            base,
            stride,
            timeout,
            admin,
        };
        if !wait_ready(timeout, || reg(base + 0x1c) & (READY | FAILED) != 0)
            || reg(base + 0x1c) & FAILED != 0
        {
            controller.stop();
            return Err("NVMe admin queue did not become ready");
        }
        Ok(controller)
    }

    fn stop(&self) {
        write(self.base + 0x14, reg(self.base + 0x14) & !1);
        wait_ready(self.timeout, || reg(self.base + 0x1c) & READY == 0);
    }

    fn identify(&mut self, scratch: Block, namespace: u32, selector: u32) -> Result<()> {
        scratch.clear(PAGE);
        let mut command = Command::admin(6, scratch, selector, 0);
        command.namespace = namespace;
        self.admin.submit(command, self.timeout)
    }

    fn attach(&mut self, device: &Device, dma: &mut Dma) -> Result<(Disk, u32, Queue, Block)> {
        let buffer = dma.take(PAGE, PAGE)?;
        self.identify(buffer, 0, 1)?;
        let mut identify = [0u8; 192];
        buffer.bytes(&mut identify);
        let model: [u8; 40] = identify[24..64].try_into().unwrap();
        self.identify(buffer, 0, 2)?;
        let namespace = buffer.read(0);
        if namespace == 0 {
            return Err("NVMe has no active namespace");
        }
        self.identify(buffer, namespace, 0)?;
        buffer.bytes(&mut identify);
        let blocks = qword(&identify, 0)?;
        let formats = usize::from(identify[25] & 15);
        let format = usize::from(identify[26] & 15);
        if blocks < 2 || format > formats || identify[26] & 0x60 != 0 {
            return Err("unsupported NVMe namespace format");
        }
        let layout = dword(&identify, 128 + format * 4)?;
        let exponent = (layout >> 16) & 255;
        if !(9..=12).contains(&exponent) || layout & 0xffff != 0 {
            return Err("unsupported NVMe logical block size or metadata");
        }
        let block_bytes = 1u32 << exponent;
        let mut io = Queue::new(dma, self.base, self.stride, 1, self.admin.size)?;
        let size = ((io.size - 1) as u32) << 16 | 1;
        self.admin
            .submit(Command::admin(5, io.cq, size, 1), self.timeout)?;
        self.admin
            .submit(Command::admin(1, io.sq, size, (1 << 16) | 1), self.timeout)?;

        let mut read = |lba| -> Result<[u8; 512]> {
            let mut signature = [0; 512];
            io.read_lba(namespace, lba, buffer, self.timeout, &mut signature)?;
            Ok(signature)
        };
        let mbr = read(0)?[510..] == [0x55, 0xaa];
        let layout = partition_map(mbr, &read(1)?);
        let info = Disk::new(device, &model, b"NVMe drive", blocks, block_bytes, layout);
        Ok((info, namespace, io, buffer))
    }
}
