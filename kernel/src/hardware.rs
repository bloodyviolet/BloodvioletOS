use core::arch::asm;

#[derive(Clone, Copy)]
pub struct Device {
    pub vendor: u16,
    pub device: u16,
    pub class: u8,
    pub subclass: u8,
    pub interface: u8,
    pub revision: u8,
    pub bus: u8,
    pub slot: u8,
    pub function: u8,
}

const EMPTY: Device = Device {
    vendor: 0,
    device: 0,
    class: 0,
    subclass: 0,
    interface: 0,
    revision: 0,
    bus: 0,
    slot: 0,
    function: 0,
};

fn config_address(bus: u8, slot: u8, function: u8, register: u8) -> u32 {
    0x8000_0000
        | (u32::from(bus) << 16)
        | (u32::from(slot) << 11)
        | (u32::from(function) << 8)
        | u32::from(register & 0xfc)
}

fn config(bus: u8, slot: u8, function: u8, register: u8) -> u32 {
    let address = config_address(bus, slot, function, register);
    unsafe {
        asm!("out dx, eax", in("dx") 0xcf8u16, in("eax") address, options(nostack, nomem, preserves_flags));
        let value;
        asm!("in eax, dx", in("dx") 0xcfcu16, out("eax") value, options(nostack, nomem, preserves_flags));
        value
    }
}

pub struct Hardware {
    devices: [Device; 96],
    count: usize,
}

impl Hardware {
    pub fn scan() -> Self {
        let mut result = Self {
            devices: [EMPTY; 96],
            count: 0,
        };
        for bus in 0..=255 {
            for slot in 0..32 {
                if config(bus, slot, 0, 0) & 0xffff == 0xffff {
                    continue;
                }
                let functions = if config(bus, slot, 0, 0x0c) & 0x0080_0000 == 0 {
                    1
                } else {
                    8
                };
                for function in 0..functions {
                    let id = config(bus, slot, function, 0);
                    if id & 0xffff == 0xffff {
                        continue;
                    }
                    let code = config(bus, slot, function, 8);
                    let class = (code >> 24) as u8;
                    let subclass = (code >> 16) as u8;
                    if !matches!(class, 1 | 2 | 3 | 4 | 0x0c) {
                        continue;
                    }
                    let Some(device) = result.devices.get_mut(result.count) else {
                        return result;
                    };
                    *device = Device {
                        vendor: id as u16,
                        device: (id >> 16) as u16,
                        class,
                        subclass,
                        interface: (code >> 8) as u8,
                        revision: code as u8,
                        bus,
                        slot,
                        function,
                    };
                    result.count += 1;
                }
            }
        }
        result
    }

    pub fn devices(&self) -> &[Device] {
        &self.devices[..self.count]
    }

    pub fn graphics(&self) -> Option<&Device> {
        let devices = self.devices();
        devices
            .iter()
            .find(|d| d.is_arc_b580())
            .or_else(|| devices.iter().find(|d| d.class == 3))
    }
}

impl Device {
    pub fn is_arc_b580(&self) -> bool {
        u32::from(self.device) << 16 | u32::from(self.vendor) == crate::handoff::ARC_B580_ID
            && self.class == 3
    }

    pub fn config(&self, register: u8) -> u32 {
        config(self.bus, self.slot, self.function, register)
    }

    pub fn power_state(&self) -> Option<u8> {
        if self.config(4) & (1 << 20) == 0 {
            return None;
        }
        let mut next = self.config(0x34) as u8;
        let mut visited = 0u64;
        while next >= 0x40 && next % 4 == 0 {
            let bit = 1 << (next / 4);
            if visited & bit != 0 {
                break;
            }
            visited |= bit;
            let header = self.config(next);
            if header as u8 == 1 && next <= 0xf8 && header != u32::MAX {
                let control = self.config(next + 4);
                return (control != u32::MAX).then_some((control & 3) as u8);
            }
            next = (header >> 8) as u8;
        }
        None
    }

    pub fn address(&self) -> [u8; 3] {
        [self.bus, self.slot, self.function]
    }

    pub fn is_nvme(&self) -> bool {
        (self.class, self.subclass, self.interface) == (1, 8, 2)
    }

    pub fn is_xhci(&self) -> bool {
        (self.class, self.subclass, self.interface) == (0x0c, 3, 0x30)
    }

    pub fn is_ahci(&self) -> bool {
        (self.class, self.subclass, self.interface) == (1, 6, 1)
    }

    pub fn is_hda(&self) -> bool {
        (self.class, self.subclass) == (4, 3)
    }

    pub fn bar0(&self) -> Option<usize> {
        self.memory_bar(0)
    }

    pub fn memory_bar(&self, index: u8) -> Option<usize> {
        if index >= 6 {
            return None;
        }
        let register = 0x10 + index * 4;
        let lo = config(self.bus, self.slot, self.function, register);
        if lo & 1 != 0 || lo == 0xffff_ffff {
            return None;
        }
        let hi = if lo & 6 == 4 {
            if index == 5 {
                return None;
            }
            config(self.bus, self.slot, self.function, register + 4)
        } else {
            0
        };
        let base = (u64::from(hi) << 32) | u64::from(lo & !15);
        (base != 0).then_some(base as usize)
    }

    pub fn enable_memory(&self) {
        let address = config_address(self.bus, self.slot, self.function, 4);
        let command = config(self.bus, self.slot, self.function, 4) as u16 | 6;
        unsafe {
            asm!("out dx, eax", in("dx") 0xcf8u16, in("eax") address, options(nostack, nomem, preserves_flags));
            asm!("out dx, ax", in("dx") 0xcfcu16, in("ax") command, options(nostack, nomem, preserves_flags));
        }
    }

    pub fn name(&self) -> &'static str {
        match (self.vendor, self.device) {
            (0x8086, 0xe20b) => "Intel Arc B580",
            (0x10ec, 0x8168) => "Realtek PCIe Gigabit Ethernet",
            (0x10ec, 0x8139) => "Realtek RTL8139 Ethernet",
            (0x1022, 0x43eb) => "AMD SATA AHCI",
            (0x1022, 0x149c | 0x43ee) => "AMD USB xHCI",
            (0x1b36, 0x0100) => "QEMU QXL graphics",
            (0x1234, 0x1111) => "QEMU standard VGA",
            (0x1af4, 0x1050) => "Virtio graphics",
            _ => match (self.class, self.subclass) {
                (1, 6) => "SATA controller",
                (1, 8) => "NVMe controller",
                (1, _) => "Storage controller",
                (2, 0) => "Ethernet controller",
                (2, _) => "Network controller",
                (3, _) => "Graphics controller",
                (4, _) => "Audio controller",
                (0x0c, 3) => "USB controller",
                _ => "Serial bus controller",
            },
        }
    }
}
