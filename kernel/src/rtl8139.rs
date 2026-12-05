// Linux v6.18 upstream (GPL notice without an SPDX identifier) and preserved notices:
//   drivers/net/ethernet/realtek/8139cp.c
// See licenses/Linux-v6.18-notices.txt for the original notice text.

//! RTL8139 C+ descriptor rings, adapted from the hardware path in Linux 8139cp.
use core::sync::atomic::{compiler_fence, Ordering};

use crate::{
    bytes::Result,
    dma::{reg16, reg8, wait_ready, write, write16, write8, write_addr, Block, Dma},
    hardware::Device,
    memory,
};

const DESCRIPTORS: usize = 16;
const BUFFER: usize = 2048;
const OWN: u32 = 1 << 31;
const END: u32 = 1 << 30;
const WHOLE_FRAME: u32 = (1 << 29) | (1 << 28);
const RX_ERRORS: u32 = (1 << 20) | (1 << 22);
pub const MAX_FRAME: usize = 1514;

pub struct Adapter {
    base: usize,
    pub address: [u8; 3],
    pub mac: [u8; 6],
    rx: Block,
    tx: Block,
    rx_data: Block,
    tx_data: Block,
    rx_index: usize,
    tx_index: usize,
}

fn buffer(bank: Block, index: usize) -> Block {
    Block {
        physical: bank.physical + index * BUFFER,
    }
}

fn wrap(index: usize) -> u32 {
    if index + 1 == DESCRIPTORS {
        END
    } else {
        0
    }
}

impl Adapter {
    pub fn supported(device: &Device) -> bool {
        (device.vendor, device.device) == (0x10ec, 0x8139) && device.revision >= 0x20
    }

    pub fn attach(device: &Device, dma: &mut Dma) -> Result<Self> {
        let physical = device.memory_bar(1).ok_or("RTL8139 MMIO BAR unavailable")?;
        let base = memory::map_mmio(physical, 256)?;
        device.enable_memory();

        write16(base + 0x3c, 0);
        let mac = core::array::from_fn(|index| reg8(base + index));
        if mac == [0; 6] || mac[0] & 1 != 0 {
            return Err("RTL8139 returned an invalid MAC address");
        }
        write8(base + 0x37, 0x10);
        if !wait_ready(50, || reg8(base + 0x37) & 0x10 == 0) {
            return Err("RTL8139 reset timed out");
        }

        let rx = dma.take(DESCRIPTORS * 16, 256)?;
        let tx = dma.take(DESCRIPTORS * 16, 256)?;
        let rx_data = dma.take(DESCRIPTORS * BUFFER, 256)?;
        let tx_data = dma.take(DESCRIPTORS * BUFFER, 256)?;
        for index in 0..DESCRIPTORS {
            rx.address(index * 2 + 1, buffer(rx_data, index).physical);
            rx.field(index * 4, OWN | wrap(index) | BUFFER as u32);
            tx.address(index * 2 + 1, buffer(tx_data, index).physical);
            tx.field(index * 4, wrap(index));
        }

        write8(base + 0x50, 0xc0);
        write(base, u32::from_le_bytes(mac[..4].try_into().unwrap()));
        write(base + 4, u32::from(u16::from_le_bytes([mac[4], mac[5]])));
        // C+ mode must be enabled before installing the DMA ring addresses.
        write16(base + 0xe0, (1 << 3) | 3);
        write_addr(base + 0x28, 0);
        write_addr(base + 0xe4, rx.physical);
        write_addr(base + 0x20, tx.physical);
        compiler_fence(Ordering::Release);
        write8(base + 0x37, 0x0c);
        write8(base + 0xec, 6);
        // Accept unicast to this MAC and broadcast. Offload and VLAN stripping stay disabled.
        write(base + 0x44, (7 << 13) | (6 << 8) | 0x0a);
        write(base + 0x40, (3 << 24) | (6 << 8));
        write16(base + 0x3e, 0xffff);
        write8(base + 0x50, 0);

        if reg16(base + 0xe0) & 3 != 3 || reg8(base + 0x37) & 0x0c != 0x0c {
            write8(base + 0x37, 0);
            write16(base + 0xe0, 0);
            return Err("RTL8139 C+ DMA mode unavailable");
        }
        Ok(Self {
            base,
            address: device.address(),
            mac,
            rx,
            tx,
            rx_data,
            tx_data,
            rx_index: 0,
            tx_index: 0,
        })
    }

    pub fn link(&self) -> bool {
        let _ = reg16(self.base + 0x64);
        reg16(self.base + 0x64) & 4 != 0
    }

    pub fn can_transmit(&self) -> bool {
        self.tx.read(self.tx_index * 4) & OWN == 0
    }

    pub fn transmit(&mut self, frame: &[u8]) -> Result<()> {
        if !(14..=MAX_FRAME).contains(&frame.len()) {
            return Err("invalid Ethernet frame length");
        }
        let index = self.tx_index;
        if !self.can_transmit() {
            return Err("Ethernet transmit ring is busy");
        }
        let block = buffer(self.tx_data, index);
        let bytes = frame.len().max(60);
        block.clear(bytes);
        block.store(frame);
        self.tx.field(index * 4 + 1, 0);
        compiler_fence(Ordering::Release);
        self.tx
            .field(index * 4, OWN | wrap(index) | WHOLE_FRAME | bytes as u32);
        self.tx_index = (index + 1) % DESCRIPTORS;
        write8(self.base + 0xd9, 0x40);
        Ok(())
    }

    pub fn receive(&mut self, frame: &mut [u8; MAX_FRAME]) -> Option<usize> {
        for _ in 0..DESCRIPTORS {
            let index = self.rx_index;
            let status = self.rx.read(index * 4);
            if status & OWN != 0 {
                return None;
            }

            compiler_fence(Ordering::Acquire);
            let bytes = (status as usize & 0x1fff).saturating_sub(4);
            let valid = (status & (WHOLE_FRAME | RX_ERRORS)) == WHOLE_FRAME
                && (14..=MAX_FRAME).contains(&bytes);
            if valid {
                buffer(self.rx_data, index).bytes(&mut frame[..bytes]);
            }
            self.rx.field(index * 4 + 1, 0);
            compiler_fence(Ordering::Release);
            self.rx.field(index * 4, OWN | wrap(index) | BUFFER as u32);
            self.rx_index = (index + 1) % DESCRIPTORS;
            write16(self.base + 0x3e, reg16(self.base + 0x3e));
            if valid {
                return Some(bytes);
            }
        }
        None
    }
}
