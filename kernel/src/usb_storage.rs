// Linux v6.18 upstream (GPL-2.0-or-later) and preserved notices:
//   drivers/usb/storage/transport.c
// See licenses/Linux-v6.18-notices.txt for the original notice text.

//! USB Mass Storage Bulk-Only Transport and read-only SCSI disk commands.
//! Uses the same CBW/data/CSW sequence as Linux usb-storage.
use super::{Block, Controller, Device, Dma, Result, Ring, Trb, UsbDevice, PAGE};
use crate::block::{partition_map, Disk};

const CBW: &[u8; 4] = b"USBC";
const CSW: &[u8; 4] = b"USBS";

struct BulkEndpoint {
    index: u8,
    packet: u16,
}

fn bulk_interfaces(mut config: &[u8]) -> Option<(BulkEndpoint, BulkEndpoint)> {
    let mut match_class = false;
    let mut tx = None;
    let mut rx = None;
    while config.len() >= 2 {
        let len = config[0] as usize;
        if len < 2 || len > config.len() {
            break;
        }
        let desc = &config[..len];
        config = &config[len..];
        match desc[1] {
            4 if len >= 9 => {
                match_class = desc[3] == 0 && desc[5..8] == [8, 6, 0x50];
                tx = None;
                rx = None;
            }
            5 if match_class && len >= 7 && desc[3] & 3 == 2 && desc[2] & 15 != 0 => {
                let packet = u16::from_le_bytes([desc[4], desc[5]]) & 0x7ff;
                if !(8..=1024).contains(&packet) {
                    return None;
                }
                let input = desc[2] & 128 != 0;
                let pipe = BulkEndpoint {
                    index: (desc[2] & 15) * 2 + u8::from(input),
                    packet,
                };
                if input {
                    rx = Some(pipe);
                } else {
                    tx = Some(pipe);
                }
                if tx.is_some() && rx.is_some() {
                    return tx.zip(rx);
                }
            }
            _ => {}
        }
    }
    None
}

struct Pipe {
    index: u8,
    ring: Ring,
}

impl Pipe {
    fn setup(
        dma: &mut Dma,
        device: &UsbDevice,
        context: usize,
        endpoint: BulkEndpoint,
    ) -> Result<Self> {
        let ring = Ring::new(dma)?;
        let index = (usize::from(endpoint.index) + 1) * context;
        let kind = if endpoint.index & 1 == 0 { 2 } else { 6 };
        let packet = u32::from(endpoint.packet);
        device
            .input
            .field(index + 1, (3 << 1) | (kind << 3) | (packet << 16));
        device
            .input
            .address(index / 2 + 1, ring.memory.physical | 1);
        device.input.field(index + 4, packet);
        Ok(Self {
            index: endpoint.index,
            ring,
        })
    }

    fn transfer(
        &mut self,
        controller: &mut Controller,
        slot: u8,
        buffer: Block,
        len: usize,
    ) -> Result<usize> {
        let address = self.ring.push(Trb::new(
            1,
            buffer.physical,
            len as u32,
            (1 << 5) | (1 << 2),
        ));
        controller.registers.ring(slot, self.index);
        let event = controller.await_event(|event| {
            event.kind() == 32
                && event.slot() == slot
                && event.endpoint() == self.index
                && event.pointer() == address
        })?;
        if !matches!(event.code(), 1 | 13) {
            println!(
                "USB bulk endpoint {} xHCI completion {}",
                self.index,
                event.code()
            );
            return Err("USB bulk transfer failed");
        }
        let remaining = (event.0[2] & 0x00ff_ffff) as usize;
        len.checked_sub(remaining)
            .ok_or("invalid USB bulk residual")
    }
}

struct Transport {
    slot: u8,
    tx: Pipe,
    rx: Pipe,
    buffer: Block,
    next_tag: u32,
    online: bool,
}

impl Transport {
    fn command(
        &mut self,
        controller: &mut Controller,
        cdb: &[u8],
        data: &mut [u8],
    ) -> Result<usize> {
        if !self.online {
            return Err("USB drive offline after transport failure");
        }
        let reply = self.exchange(controller, cdb, data);
        match reply {
            Ok((0, bytes)) => Ok(bytes),
            Ok((1, _)) => Err("USB drive reported SCSI check condition"),
            _ => {
                self.online = false;
                Err(reply.err().unwrap_or("USB storage phase error"))
            }
        }
    }

    fn exchange(
        &mut self,
        controller: &mut Controller,
        cdb: &[u8],
        data: &mut [u8],
    ) -> Result<(u8, usize)> {
        if cdb.is_empty() || cdb.len() > 16 || data.len() > PAGE {
            return Err("unsupported USB storage request size");
        }
        let tag = self.next_tag;
        self.next_tag = self.next_tag.wrapping_add(1);

        let mut command = [0u8; 31];
        command[..4].copy_from_slice(CBW);
        command[4..8].copy_from_slice(&tag.to_le_bytes());
        command[8..12].copy_from_slice(&(data.len() as u32).to_le_bytes());
        command[12] = if data.is_empty() { 0 } else { 0x80 };
        command[14] = cdb.len() as u8;
        command[15..15 + cdb.len()].copy_from_slice(cdb);
        self.buffer.store(&command);
        if self
            .tx
            .transfer(controller, self.slot, self.buffer, command.len())?
            != command.len()
        {
            return Err("USB storage command wrapper was truncated");
        }

        let bytes = if data.is_empty() {
            0
        } else {
            let received = self
                .rx
                .transfer(controller, self.slot, self.buffer, data.len())?;
            self.buffer.bytes(&mut data[..received]);
            received
        };
        let mut status = [0u8; 13];
        if self
            .rx
            .transfer(controller, self.slot, self.buffer, status.len())?
            != status.len()
        {
            return Err("USB storage status wrapper was truncated");
        }
        self.buffer.bytes(&mut status);
        let residue = u32::from_le_bytes(status[8..12].try_into().unwrap()) as usize;
        if &status[..4] != CSW || status[4..8] != tag.to_le_bytes() || residue != data.len() - bytes
        {
            return Err("invalid USB storage status wrapper");
        }
        Ok((status[12], bytes))
    }

    fn capacity(&mut self, controller: &mut Controller) -> Result<(u64, u32)> {
        let mut ready = [];
        if self.command(controller, &[0; 6], &mut ready).is_err() && self.online {
            let mut sense = [0u8; 18];
            let _ = self.command(controller, &[3, 0, 0, 0, 18, 0], &mut sense);
        }

        let mut cap = [0u8; 8];
        if self.command(controller, &[0x25, 0, 0, 0, 0, 0, 0, 0, 0, 0], &mut cap)? != cap.len() {
            return Err("USB drive returned incomplete capacity");
        }
        let last = u32::from_be_bytes(cap[..4].try_into().unwrap());
        let (last, size) = if last == u32::MAX {
            let mut command = [0; 16];
            command[0] = 0x9e;
            command[1] = 0x10;
            command[13] = 32;
            let mut cap = [0u8; 32];
            if self.command(controller, &command, &mut cap)? < 12 {
                return Err("USB drive returned incomplete extended capacity");
            }
            (
                u64::from_be_bytes(cap[..8].try_into().unwrap()),
                u32::from_be_bytes(cap[8..12].try_into().unwrap()),
            )
        } else {
            (
                u64::from(last),
                u32::from_be_bytes(cap[4..8].try_into().unwrap()),
            )
        };
        let blocks = last.checked_add(1).ok_or("USB capacity overflow")?;
        if blocks < 2 || !matches!(size, 512 | 1024 | 2048 | 4096) {
            return Err("unsupported USB logical block size or capacity");
        }
        Ok((blocks, size))
    }

    fn read_lba(&mut self, controller: &mut Controller, lba: u64, data: &mut [u8]) -> Result<()> {
        let mut cdb = [0; 16];
        let cdb = if let Ok(lba) = u32::try_from(lba) {
            cdb[0] = 0x28;
            cdb[2..6].copy_from_slice(&lba.to_be_bytes());
            cdb[8] = 1;
            &cdb[..10]
        } else {
            cdb[0] = 0x88;
            cdb[2..10].copy_from_slice(&lba.to_be_bytes());
            cdb[13] = 1;
            &cdb[..]
        };
        if self.command(controller, cdb, data)? != data.len() {
            return Err("USB drive returned an incomplete sector");
        }
        Ok(())
    }
}

pub(super) struct Drive {
    pub info: Disk,
    link: Transport,
}

impl Drive {
    pub(super) fn read_sector<'a>(
        &mut self,
        controller: &mut Controller,
        lba: u64,
        dest: &'a mut [u8; PAGE],
    ) -> Result<&'a [u8]> {
        if lba >= self.info.blocks {
            return Err("USB sector is outside the drive");
        }
        let data = &mut dest[..self.info.block_bytes as usize];
        self.link.read_lba(controller, lba, data)?;
        Ok(data)
    }
}

impl Controller {
    pub(super) fn attach_storage(
        &mut self,
        dma: &mut Dma,
        controller: &Device,
        device: &mut UsbDevice,
        configuration: &[u8],
    ) -> Result<bool> {
        let Some((tx, rx)) = bulk_interfaces(configuration) else {
            return Ok(false);
        };
        let slot = self
            .disks
            .iter()
            .position(Option::is_none)
            .ok_or("USB drive table is full")?;

        device.input.clear(PAGE);
        let context = self.registers.context / 4;
        let tx = Pipe::setup(dma, device, context, tx)?;
        let rx = Pipe::setup(dma, device, context, rx)?;
        let add = (1 << tx.index) | (1 << rx.index);
        self.configure_endpoints(device, add, tx.index.max(rx.index), configuration[5])?;
        let mut link = Transport {
            slot: device.slot,
            tx,
            rx,
            buffer: dma.take(PAGE, PAGE)?,
            next_tag: 1,
            online: true,
        };

        let mut inquiry = [0; 36];
        if link.command(self, &[0x12, 0, 0, 0, 36, 0], &mut inquiry)? < 32 || inquiry[0] & 31 != 0 {
            return Err("USB storage is not a direct-access disk");
        }
        let mut model = [b' '; 40];
        model[..24].copy_from_slice(&inquiry[8..32]);
        let (blocks, size) = link.capacity(self)?;
        let mut sector = [0u8; PAGE];
        let sector = &mut sector[..size as usize];
        link.read_lba(self, 0, sector)?;
        let mbr = sector[510..512] == [0x55, 0xaa];
        link.read_lba(self, 1, sector)?;
        let info = Disk::new(
            controller,
            &model,
            b"USB storage",
            blocks,
            size,
            partition_map(mbr, sector),
        );
        println!(
            "USB storage port {} route {:#07x}: {}, {} blocks x {} bytes, {}",
            device.location.root,
            device.location.route,
            info.name(),
            blocks,
            size,
            info.partition_map
        );
        self.disks[slot] = Some(Drive { info, link });
        Ok(true)
    }
}
