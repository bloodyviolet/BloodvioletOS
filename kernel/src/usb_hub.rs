// Linux v6.18 upstream (GPL-2.0-only) and preserved notices:
//   drivers/usb/core/hub.c
//   drivers/usb/host/xhci.c
// See licenses/Linux-v6.18-notices.txt for the original notice text.

//! USB 2.0 hub control requests and xHCI route and transaction-translator context.
//! The supported subset follows Linux USB core hub handling and xHCI hub slot setup.
use super::{Controller, Device, Dma, Result, Trb, UsbDevice, UsbInventory, PAGE};
use crate::cpu;

#[derive(Clone, Copy)]
pub(super) struct Location {
    pub root: u8,
    pub speed: u8,
    pub route: u32,
    pub translator: u16,
    depth: u8,
}

impl Location {
    pub fn direct(root: u8, speed: u8) -> Self {
        Self {
            root,
            speed,
            route: 0,
            translator: 0,
            depth: 0,
        }
    }

    fn child(self, hub_slot: u8, port: u8, speed: u8) -> Result<Self> {
        if self.depth == 5 || !(1..=15).contains(&port) {
            return Err("USB hub route exceeds xHCI limits");
        }
        let translator = if speed <= 2 {
            if self.speed == 3 {
                u16::from_le_bytes([hub_slot, port])
            } else {
                self.translator
            }
        } else {
            0
        };
        Ok(Self {
            root: self.root,
            speed,
            route: self.route | u32::from(port) << (4 * self.depth),
            translator,
            depth: self.depth + 1,
        })
    }
}

fn delay(ticks: usize) {
    for _ in 0..ticks {
        if cpu::timer_ready() {
            cpu::idle();
        } else {
            for _ in 0..35_000 {
                core::hint::spin_loop();
            }
        }
    }
}

impl Controller {
    pub(super) fn scan_hub(
        &mut self,
        dma: &mut Dma,
        inventory: &mut UsbInventory,
        controller: &Device,
        hub: &mut UsbDevice,
        configuration: u8,
        protocol: u8,
    ) -> Result<()> {
        if hub.location.speed == 4 || protocol > 2 {
            return Err("USB 3 hub enumeration is unavailable");
        }
        self.control(hub, [0, 9, configuration, 0, 0, 0, 0, 0])?;
        self.control(hub, [0xa0, 6, 0, 0x29, 0, 0, 7, 0])?;
        let mut descriptor = [0; 7];
        hub.buffer.bytes(&mut descriptor);
        if descriptor[0] < 7 || descriptor[1] != 0x29 || descriptor[2] == 0 {
            return Err("invalid USB hub descriptor");
        }
        let ports = descriptor[2];
        let power_wait = usize::from(descriptor[5]).div_ceil(5).max(1);
        let characteristics = u16::from_le_bytes([descriptor[3], descriptor[4]]);
        let think_time = u32::from((characteristics >> 5) & 3);
        self.configure_hub_slot(hub, ports, think_time)?;

        for port in 1..=ports.min(15) {
            if let Err(reason) = self.hub_feature(hub, 3, 8, port) {
                println!("USB hub slot {} port {} power: {}", hub.slot, port, reason);
            }
        }
        delay(power_wait);
        for port in 1..=ports.min(15) {
            let status = self.hub_status(hub, port)?;
            if status & 1 == 0 {
                continue;
            }
            let result = self.hub_reset(hub, port).and_then(|speed| {
                let location = hub.location.child(hub.slot, port, speed)?;
                self.scan_device(dma, inventory, controller, location)
            });
            if let Err(reason) = result {
                println!("USB hub slot {} port {}: {}", hub.slot, port, reason);
            }
        }
        Ok(())
    }

    fn configure_hub_slot(&mut self, hub: &UsbDevice, ports: u8, think_time: u32) -> Result<()> {
        let ctx = self.registers.context / 4;
        hub.input.clear(PAGE);
        hub.input.field(1, 1);
        for word in 0..ctx {
            hub.input.field(ctx + word, hub.output.read(word));
        }
        let high_speed = hub.location.speed == 3;
        // The selected configuration uses the default single-TT alternate setting.
        hub.input
            .field(ctx, (hub.input.read(ctx) & !(1 << 25)) | (1 << 26));
        hub.input.field(
            ctx + 1,
            (hub.input.read(ctx + 1) & 0x00ff_ffff) | u32::from(ports) << 24,
        );
        if high_speed {
            hub.input.field(
                ctx + 2,
                (hub.input.read(ctx + 2) & !(3 << 16)) | think_time << 16,
            );
        }
        self.command(Trb::new(
            12,
            hub.input.physical,
            0,
            u32::from(hub.slot) << 24,
        ))?;
        Ok(())
    }

    fn hub_status(&mut self, hub: &mut UsbDevice, port: u8) -> Result<u16> {
        self.control(hub, [0xa3, 0, 0, 0, port, 0, 4, 0])?;
        let mut data = [0; 4];
        hub.buffer.bytes(&mut data);
        Ok(u16::from_le_bytes([data[0], data[1]]))
    }

    fn hub_feature(
        &mut self,
        hub: &mut UsbDevice,
        request: u8,
        feature: u8,
        port: u8,
    ) -> Result<()> {
        self.control(hub, [0x23, request, feature, 0, port, 0, 0, 0])
    }

    fn hub_reset(&mut self, hub: &mut UsbDevice, port: u8) -> Result<u8> {
        self.hub_feature(hub, 3, 4, port)?;
        for _ in 0..25 {
            delay(1);
            let status = self.hub_status(hub, port)?;
            if status & 1 == 0 {
                return Err("USB device disconnected during hub port reset");
            }
            if status & 0x12 == 2 {
                self.hub_feature(hub, 1, 20, port)?;
                let speed = if status & 0x400 != 0 {
                    3
                } else if status & 0x200 != 0 {
                    2
                } else {
                    1
                };
                return Ok(speed);
            }
        }
        Err("USB hub port reset timed out")
    }
}
