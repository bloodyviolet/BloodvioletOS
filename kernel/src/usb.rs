//! Polling xHCI host driver and USB device enumeration.
#[path = "usb_hub.rs"]
mod hub;
#[path = "usb_storage.rs"]
mod storage;

use core::sync::atomic::{compiler_fence, Ordering};

use crate::{
    bytes::Result,
    dma::{reg, wait_ready, write, write_addr, Block, Dma},
    hardware::{Device, Hardware},
    input::InputEvent,
    memory,
};
use hub::Location;

const RING_COUNT: usize = 128;
const TRB_SIZE: usize = 16;
const PAGE: usize = 4096;
const MAX_WAIT: usize = 1_500_000;
const USBSTS_HALTED: u32 = 1;
const USBSTS_NOT_READY: u32 = 1 << 11;
const PORT_CONNECTED: u32 = 1;
const PORT_ENABLED: u32 = 2;
const PORT_POWER: u32 = 1 << 9;
const PORT_CHANGES: u32 = 0x00fe_0000;

fn wait(mut ready: impl FnMut() -> bool) -> bool {
    for _ in 0..MAX_WAIT {
        if ready() {
            return true;
        }
        core::hint::spin_loop();
    }
    false
}

#[derive(Clone, Copy)]
struct Trb([u32; 4]);

impl Trb {
    fn new(kind: u32, pointer: usize, status: u32, flags: u32) -> Self {
        Self([
            pointer as u32,
            (pointer >> 32) as u32,
            status,
            kind << 10 | flags,
        ])
    }
    fn kind(self) -> u32 {
        (self.0[3] >> 10) & 63
    }
    fn slot(self) -> u8 {
        (self.0[3] >> 24) as u8
    }
    fn endpoint(self) -> u8 {
        ((self.0[3] >> 16) & 31) as u8
    }
    fn code(self) -> u32 {
        self.0[2] >> 24
    }
    fn pointer(self) -> usize {
        (self.0[0] as usize) | ((self.0[1] as usize) << 32)
    }
}

struct Ring {
    memory: Block,
    index: usize,
    cycle: bool,
}

impl Ring {
    fn new(dma: &mut Dma) -> Result<Self> {
        Ok(Self {
            memory: dma.take(RING_COUNT * TRB_SIZE, PAGE)?,
            index: 0,
            cycle: true,
        })
    }

    fn emit(&self, mut entry: Trb) -> usize {
        let index = self.index * 4;
        entry.0[3] |= u32::from(self.cycle);
        for i in 0..3 {
            self.memory.field(index + i, entry.0[i]);
        }
        compiler_fence(Ordering::Release);
        self.memory.field(index + 3, entry.0[3]);
        self.memory.physical + self.index * TRB_SIZE
    }

    fn push(&mut self, entry: Trb) -> usize {
        let address = self.emit(entry);
        self.index += 1;
        if self.index == RING_COUNT - 1 {
            self.emit(Trb::new(6, self.memory.physical, 0, 2));
            self.index = 0;
            self.cycle = !self.cycle;
        }
        address
    }

    fn pop(&mut self) -> Option<Trb> {
        let index = self.index * 4;
        let control = self.memory.read(index + 3);
        if control & 1 != u32::from(self.cycle) {
            return None;
        }
        compiler_fence(Ordering::Acquire);
        let entry = Trb([
            self.memory.read(index),
            self.memory.read(index + 1),
            self.memory.read(index + 2),
            control,
        ]);
        self.index += 1;
        if self.index == RING_COUNT {
            self.index = 0;
            self.cycle = !self.cycle;
        }
        Some(entry)
    }

    fn dequeue(&self) -> usize {
        self.memory.physical + self.index * TRB_SIZE
    }
}

struct Registers {
    op: usize,
    doorbell: usize,
    interrupter: usize,
    context: usize,
    ports: u8,
    slots: u8,
    scratchpads: usize,
}

fn release_firmware(base: usize, params: u32) -> Result<()> {
    let mut offset = (params >> 16) as usize * 4;
    for _ in 0..64 {
        if offset == 0 {
            break;
        }
        if !(0x20..0x1_0000).contains(&offset) {
            return Err("invalid xHCI capability offset");
        }
        let address = base + offset;
        let capability = reg(address);
        if capability & 255 == 1 {
            write(address, capability | (1 << 24));
            if !wait(|| reg(address) & (1 << 16) == 0) {
                return Err("firmware did not release xHCI");
            }
            write(address + 4, 0);
        }
        let next = ((capability >> 8) & 255) as usize * 4;
        if next == 0 {
            break;
        }
        offset += next;
    }
    Ok(())
}

impl Registers {
    fn new(device: &Device) -> Result<Self> {
        let physical = device.bar0().ok_or("xHCI BAR missing")?;
        let base = memory::map_mmio(physical, 128 * 1024)?;
        device.enable_memory();
        let cap = reg(base);
        let length = (cap & 255) as usize;
        let hcs = reg(base + 4);
        let hcs2 = reg(base + 8);
        let hcc = reg(base + 0x10);
        let db = (reg(base + 0x14) & !3) as usize;
        let rt = (reg(base + 0x18) & !31) as usize;
        if cap >> 16 < 0x0096
            || length < 0x20
            || !(0x20..0x1_0000).contains(&db)
            || !(0x20..0x1_0000).contains(&rt)
            || hcs & 255 == 0
        {
            return Err("invalid xHCI capability registers");
        }
        release_firmware(base, hcc)?;
        Ok(Self {
            op: base + length,
            doorbell: base + db,
            interrupter: base + rt + 0x20,
            context: if hcc & 4 != 0 { 64 } else { 32 },
            ports: (hcs >> 24) as u8,
            slots: (hcs as u8).min(32),
            scratchpads: ((((hcs2 >> 21) & 31) << 5) | ((hcs2 >> 27) & 31)) as usize,
        })
    }

    fn reset(&self) -> Result<()> {
        write(self.op, reg(self.op) & !1);
        if !wait(|| reg(self.op + 4) & USBSTS_HALTED != 0) {
            return Err("xHCI failed to halt");
        }
        write(self.op, 2);
        if !wait(|| reg(self.op) & 2 == 0 && reg(self.op + 4) & USBSTS_NOT_READY == 0) {
            return Err("xHCI reset timed out");
        }
        if reg(self.op + 8) & 1 == 0 {
            return Err("xHCI does not support 4 KiB pages");
        }
        Ok(())
    }

    fn port(&self, port: u8) -> usize {
        self.op + 0x400 + usize::from(port - 1) * 16
    }

    fn ring(&self, slot: u8, endpoint: u8) {
        compiler_fence(Ordering::Release);
        write(self.doorbell + usize::from(slot) * 4, u32::from(endpoint));
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Keyboard,
    Mouse,
}

#[derive(Clone, Copy)]
struct Interface {
    kind: Kind,
    number: u8,
    endpoint: u8,
    packet: u16,
    interval: u8,
}

struct Endpoint {
    interface: Interface,
    slot: u8,
    ring: Ring,
    report: Block,
    outstanding: usize,
    held: [u8; 6],
    modifiers: u8,
}

impl Endpoint {
    fn arm(&mut self, registers: &Registers) {
        let size = self.interface.packet.min(8);
        self.outstanding = self.ring.push(Trb::new(
            1,
            self.report.physical,
            u32::from(size),
            (1 << 5) | (1 << 2),
        ));
        registers.ring(self.slot, self.interface.endpoint);
    }

    fn report(&mut self, residual: usize, queue: &mut Queue) {
        let count = (self.interface.packet.min(8) as usize).saturating_sub(residual);
        let mut bytes = [0; 8];
        self.report.bytes(&mut bytes[..count]);
        match self.interface.kind {
            Kind::Mouse if count >= 3 => queue.push(InputEvent::Pointer {
                dx: i32::from(bytes[1] as i8),
                dy: i32::from(bytes[2] as i8),
                buttons: bytes[0] & 7,
            }),
            Kind::Keyboard if count == 8 && !bytes[2..].iter().any(|&key| (1..=3).contains(&key)) => {
                for &usage in &self.held {
                    if !bytes[2..].contains(&usage) {
                        if let Some(code) = hid_key(usage) {
                            queue.push(InputEvent::Key { code, pressed: false });
                        }
                    }
                }
                const MODIFIERS: [u16; 8] = [29, 42, 56, 125, 97, 54, 100, 126];
                for (bit, code) in MODIFIERS.into_iter().enumerate() {
                    let mask = 1 << bit;
                    if (self.modifiers ^ bytes[0]) & mask != 0 {
                        queue.push(InputEvent::Key { code, pressed: bytes[0] & mask != 0 });
                    }
                }
                for &usage in &bytes[2..] {
                    if !self.held.contains(&usage) {
                        if let Some(code) = hid_key(usage) {
                            queue.push(InputEvent::Key { code, pressed: true });
                        }
                    }
                }
                self.modifiers = bytes[0];
                self.held.copy_from_slice(&bytes[2..]);
            }
            _ => {}
        }
    }
}

fn hid_key(usage: u8) -> Option<u16> {
    Some(match usage {
        4..=29 => [30, 48, 46, 32, 18, 33, 34, 35, 23, 36, 37, 38, 50,
                   49, 24, 25, 16, 19, 31, 20, 22, 47, 17, 45, 21, 44][usize::from(usage - 4)],
        30..=39 => u16::from(usage - 28),
        40..=57 => [28, 1, 14, 15, 57, 12, 13, 26, 27, 43, 86, 39, 40, 41, 51, 52, 53, 58][usize::from(usage - 40)],
        58..=67 => u16::from(usage + 1),
        68..=69 => u16::from(usage - 68 + 87),
        70 => 99,
        71 => 70,
        73..=82 => [110, 102, 104, 111, 107, 109, 106, 105, 108, 103][usize::from(usage - 73)],
        83..=99 => [69, 98, 55, 74, 78, 96, 79, 80, 81, 75, 76, 77, 71, 72, 73, 82, 83][usize::from(usage - 83)],
        100 => 86,
        101 => 127,
        _ => return None,
    })
}

struct Queue {
    events: [Option<InputEvent>; 64],
    tail: usize,
    len: usize,
}

impl Queue {
    fn new() -> Self {
        Self {
            events: [None; 64],
            tail: 0,
            len: 0,
        }
    }
    fn push(&mut self, event: InputEvent) {
        if self.len < self.events.len() {
            self.events[(self.tail + self.len) % self.events.len()] = Some(event);
            self.len += 1;
        }
    }
    fn pop(&mut self) -> Option<InputEvent> {
        if self.len == 0 {
            return None;
        }
        let result = self.events[self.tail].take();
        self.tail = (self.tail + 1) % self.events.len();
        self.len -= 1;
        result
    }
}

struct Controller {
    registers: Registers,
    contexts: Block,
    command: Ring,
    events: Ring,
    endpoints: [Option<Endpoint>; 12],
    disks: [Option<storage::Drive>; 4],
    pending: Queue,
}

struct UsbDevice {
    slot: u8,
    location: Location,
    configured: bool,
    input: Block,
    output: Block,
    transfer: Ring,
    buffer: Block,
}

#[derive(Clone, Copy)]
pub struct UsbDeviceInfo {
    pub vendor: u16,
    pub product: u16,
    pub port: u8,
    pub route: u32,
    pub controller: [u8; 3],
    pub keyboard: bool,
    pub pointer: bool,
    pub hub: bool,
    pub storage: bool,
}

impl UsbDeviceInfo {
    pub fn name(self) -> &'static str {
        if self.hub {
            return "USB hub";
        }
        if self.storage {
            return "USB mass storage";
        }
        match (self.vendor, self.product, self.keyboard, self.pointer) {
            (0x0bda, 0xb82c, _, _) => "Realtek 8822BU Wi-Fi and Bluetooth",
            (0x046d, 0xc52b, _, _) => "Logitech Unifying Receiver",
            (_, _, true, true) => "USB keyboard and pointer",
            (_, _, true, false) => "USB keyboard",
            (_, _, false, true) => "USB pointer",
            _ => "USB device",
        }
    }
}

#[derive(Clone, Copy)]
pub struct UsbInventory {
    entries: [Option<UsbDeviceInfo>; 32],
    count: usize,
}

impl UsbInventory {
    fn new() -> Self {
        Self {
            entries: [None; 32],
            count: 0,
        }
    }

    fn add(&mut self, info: UsbDeviceInfo) {
        if let Some(entry) = self.entries.get_mut(self.count) {
            *entry = Some(info);
            self.count += 1;
        }
    }

    pub fn len(&self) -> usize {
        self.count
    }

    pub fn devices(&self) -> impl Iterator<Item = &UsbDeviceInfo> {
        self.entries[..self.count].iter().flatten()
    }
}

impl Controller {
    fn new(device: &Device, dma: &mut Dma) -> Result<Self> {
        let registers = Registers::new(device)?;
        registers.reset()?;
        let contexts = dma.take(2048, 64)?;
        if registers.scratchpads != 0 {
            let buffers = dma.take(registers.scratchpads * 8, 64)?;
            for index in 0..registers.scratchpads {
                buffers.address(index, dma.take(PAGE, PAGE)?.physical);
            }
            contexts.address(0, buffers.physical);
        }
        let command = Ring::new(dma)?;
        let events = Ring::new(dma)?;
        let segments = dma.take(16, 64)?;
        segments.address(0, events.memory.physical);
        segments.field(2, RING_COUNT as u32);

        write(registers.op + 0x38, u32::from(registers.slots));
        write_addr(registers.op + 0x30, contexts.physical);
        write_addr(registers.op + 0x18, command.memory.physical | 1);
        write(registers.interrupter + 8, 1);
        write_addr(registers.interrupter + 0x18, events.memory.physical);
        write_addr(registers.interrupter + 0x10, segments.physical);
        write(registers.op, 1);
        if !wait(|| reg(registers.op + 4) & USBSTS_HALTED == 0) {
            return Err("xHCI failed to start");
        }
        Ok(Self {
            registers,
            contexts,
            command,
            events,
            endpoints: core::array::from_fn(|_| None),
            disks: core::array::from_fn(|_| None),
            pending: Queue::new(),
        })
    }

    fn event(&mut self) -> Option<Trb> {
        let entry = self.events.pop()?;
        write_addr(self.registers.interrupter + 0x18, self.events.dequeue() | 8);
        Some(entry)
    }

    fn await_event(&mut self, mut accepts: impl FnMut(Trb) -> bool) -> Result<Trb> {
        let mut found = None;
        if !wait_ready(300, || {
            for _ in 0..16 {
                let Some(event) = self.event() else {
                    break;
                };
                if accepts(event) {
                    found = Some(event);
                    return true;
                }
                self.handle_hid(event);
            }
            false
        }) {
            return Err("xHCI event timed out");
        }
        found.ok_or("missing xHCI event")
    }

    fn command(&mut self, command: Trb) -> Result<Trb> {
        let pointer = self.command.push(command);
        self.registers.ring(0, 0);
        let event = self.await_event(|event| event.kind() == 33 && event.pointer() == pointer)?;
        if event.code() != 1 {
            println!(
                "USB command {} returned xHCI code {}",
                command.kind(),
                event.code()
            );
            return Err("xHCI command failed");
        }
        Ok(event)
    }

    fn control(&mut self, device: &mut UsbDevice, request: [u8; 8]) -> Result<()> {
        let length = u16::from_le_bytes([request[6], request[7]]);
        let input = request[0] & 0x80 != 0;
        if length as usize > PAGE || (length != 0 && !input) {
            return Err("unsupported USB control length or direction");
        }
        device.buffer.clear(usize::from(length));
        let transfer = if length == 0 { 0 } else { 3 };
        device.transfer.push(Trb::new(
            2,
            u64::from_le_bytes(request) as usize,
            8,
            64 | (transfer << 16),
        ));
        if length != 0 {
            device.transfer.push(Trb::new(
                3,
                device.buffer.physical,
                u32::from(length),
                1 << 16,
            ));
        }
        device.transfer.push(Trb::new(
            4,
            0,
            0,
            (u32::from(!input || length == 0) << 16) | (1 << 5),
        ));
        self.registers.ring(device.slot, 1);
        let event = self.await_event(|event| {
            event.kind() == 32 && event.slot() == device.slot && event.endpoint() == 1
        })?;
        if !matches!(event.code(), 1 | 13) {
            println!(
                "USB request {:#04x} returned xHCI code {}",
                request[1],
                event.code()
            );
            return Err("USB control request failed");
        }
        Ok(())
    }

    fn descriptor(&mut self, device: &mut UsbDevice, kind: u8, length: u16) -> Result<()> {
        let [lo, hi] = length.to_le_bytes();
        self.control(device, [0x80, 6, 0, kind, 0, 0, lo, hi])
    }

    fn port_ready(&self, port: u8) -> Result<u8> {
        let address = self.registers.port(port);
        let status = reg(address);
        let preserve = status & 0x0e00_c000;
        write(address, preserve | PORT_POWER | PORT_CHANGES);
        if status & PORT_ENABLED == 0 {
            write(address, preserve | PORT_POWER | (1 << 4));
            if !wait(|| reg(address) & (PORT_ENABLED | (1 << 4)) == PORT_ENABLED) {
                return Err("USB port reset timed out");
            }
        }
        let status = reg(address);
        write(address, preserve | PORT_POWER | PORT_CHANGES);
        let speed = ((status >> 10) & 15) as u8;
        if (1..=4).contains(&speed) {
            Ok(speed)
        } else {
            Err("unsupported USB port speed")
        }
    }

    fn new_device(&mut self, dma: &mut Dma, location: Location) -> Result<UsbDevice> {
        let slot = self.command(Trb::new(9, 0, 0, 0))?.slot();
        if slot == 0 || slot > self.registers.slots {
            return Err("invalid xHCI slot");
        }
        let input = dma.take(PAGE, PAGE)?;
        let output = dma.take(PAGE, PAGE)?;
        let transfer = Ring::new(dma)?;
        let buffer = dma.take(PAGE, PAGE)?;
        self.contexts.address(slot as usize, output.physical);
        let ctx = self.registers.context / 4;
        input.field(1, 3);
        let speed = location.speed;
        input.field(ctx, location.route | u32::from(speed) << 20 | 1 << 27);
        input.field(ctx + 1, u32::from(location.root) << 16);
        input.field(ctx + 2, u32::from(location.translator));
        let packet = match speed {
            3 => 64,
            4 => 512,
            _ => 8,
        };
        input.field(2 * ctx + 1, (3 << 1) | (4 << 3) | (packet << 16));
        input.address(ctx + 1, transfer.memory.physical | 1);
        input.field(2 * ctx + 4, 8);
        self.command(Trb::new(11, input.physical, 0, u32::from(slot) << 24))?;
        let mut device = UsbDevice {
            slot,
            location,
            configured: false,
            input,
            output,
            transfer,
            buffer,
        };

        if speed == 1 {
            self.descriptor(&mut device, 1, 8)?;
            let mut header = [0; 8];
            device.buffer.bytes(&mut header);
            let actual = header[7];
            if !matches!(actual, 8 | 16 | 32 | 64) {
                return Err("invalid USB endpoint zero packet size");
            }
            if actual != 8 {
                input.clear(PAGE);
                input.field(1, 2);
                for i in 0..ctx {
                    input.field(2 * ctx + i, output.read(ctx + i));
                }
                let word = input.read(2 * ctx + 1);
                input.field(2 * ctx + 1, (word & 0xffff) | (u32::from(actual) << 16));
                self.command(Trb::new(13, input.physical, 0, u32::from(slot) << 24))?;
            }
        }
        Ok(device)
    }

    fn configuration(&mut self, device: &mut UsbDevice) -> Result<([u8; 1024], usize)> {
        let mut configuration = [0; 1024];
        self.descriptor(device, 2, 9)?;
        device.buffer.bytes(&mut configuration[..9]);
        let count = u16::from_le_bytes([configuration[2], configuration[3]]) as usize;
        if !(9..=configuration.len()).contains(&count) {
            return Err("unsupported USB configuration size");
        }
        self.descriptor(device, 2, count as u16)?;
        device.buffer.bytes(&mut configuration[..count]);
        if configuration[0] < 9 || configuration[1] != 2 || configuration[5] == 0 {
            return Err("invalid USB configuration descriptor");
        }
        Ok((configuration, count))
    }

    fn install_endpoints(
        &mut self,
        dma: &mut Dma,
        device: &mut UsbDevice,
        configuration: &[u8],
    ) -> Result<usize> {
        let speed = device.location.speed;
        let list = interfaces(configuration);
        let free = self
            .endpoints
            .iter()
            .filter(|endpoint| endpoint.is_none())
            .count();
        let mut endpoints: [Option<Endpoint>; 2] = [None, None];
        let mut max = 1;
        let mut add = 1u32;
        let ctx = self.registers.context / 4;
        device.input.clear(PAGE);
        for (target, iface) in endpoints
            .iter_mut()
            .zip(list.into_iter().flatten().take(free))
        {
            let ring = Ring::new(dma)?;
            let packet = u32::from(iface.packet);
            let index = (usize::from(iface.endpoint) + 1) * ctx;
            let interval = if speed <= 2 {
                u32::from(iface.interval.max(1)).ilog2() + 3
            } else {
                u32::from(iface.interval.clamp(1, 16) - 1)
            };
            device.input.field(index, interval << 16);
            device
                .input
                .field(index + 1, 3 << 1 | 7 << 3 | packet << 16);
            device
                .input
                .address(index / 2 + 1, ring.memory.physical | 1);
            device.input.field(index + 4, packet << 16 | packet);
            add |= 1 << iface.endpoint;
            max = max.max(iface.endpoint);
            *target = Some(Endpoint {
                interface: iface,
                slot: device.slot,
                ring,
                report: dma.take(64, 64)?,
                outstanding: 0,
                held: [0; 6],
                modifiers: 0,
            });
        }
        if max == 1 {
            return Ok(0);
        }
        self.configure_endpoints(device, add, max, configuration[5])?;
        let mut active = 0;
        for endpoint in endpoints.into_iter().flatten() {
            let number = endpoint.interface.number;
            if self
                .control(device, [0x21, 0x0b, 0, 0, number, 0, 0, 0])
                .is_ok()
            {
                let target = self
                    .endpoints
                    .iter_mut()
                    .find(|entry| entry.is_none())
                    .unwrap();
                *target = Some(endpoint);
                active += 1;
            }
        }
        Ok(active)
    }

    fn configure_endpoints(
        &mut self,
        device: &mut UsbDevice,
        add: u32,
        max: u8,
        config: u8,
    ) -> Result<()> {
        let context = self.registers.context / 4;
        device.input.field(1, add | 1);
        for word in 0..context {
            device.input.field(context + word, device.output.read(word));
        }
        let slot = device.input.read(context);
        let count = (slot >> 27).max(u32::from(max));
        device
            .input
            .field(context, (slot & 0x07ff_ffff) | (count << 27));
        self.command(Trb::new(
            12,
            device.input.physical,
            0,
            u32::from(device.slot) << 24,
        ))?;
        if !device.configured {
            self.control(device, [0, 9, config, 0, 0, 0, 0, 0])?;
            device.configured = true;
        }
        Ok(())
    }

    fn scan(&mut self, dma: &mut Dma, inventory: &mut UsbInventory, controller: &Device) {
        for port in 1..=self.registers.ports {
            if reg(self.registers.port(port)) & PORT_CONNECTED == 0 {
                continue;
            }
            let result = self.port_ready(port).and_then(|speed| {
                self.scan_device(dma, inventory, controller, Location::direct(port, speed))
            });
            if let Err(reason) = result {
                println!("USB port {}: {}", port, reason);
            }
        }
        for endpoint in self.endpoints.iter_mut().flatten() {
            endpoint.arm(&self.registers);
        }
    }

    fn scan_device(
        &mut self,
        dma: &mut Dma,
        inventory: &mut UsbInventory,
        controller: &Device,
        location: Location,
    ) -> Result<()> {
        if inventory.count == inventory.entries.len() {
            return Err("USB inventory is full");
        }
        let mut device = self.new_device(dma, location)?;
        self.descriptor(&mut device, 1, 18)?;
        let mut descriptor = [0u8; 18];
        device.buffer.bytes(&mut descriptor);
        if descriptor[..2] != [18, 1] {
            return Err("invalid USB device descriptor");
        }
        let (configuration, len) = self.configuration(&mut device)?;
        let hub = descriptor[4] == 9;
        let result = if hub {
            Ok(0)
        } else {
            self.install_endpoints(dma, &mut device, &configuration[..len])
        };
        let storage = if !hub && result.is_ok() {
            match self.attach_storage(dma, controller, &mut device, &configuration[..len]) {
                Ok(active) => active,
                Err(reason) => {
                    println!(
                        "USB storage port {} route {:#07x}: {}",
                        location.root, location.route, reason
                    );
                    false
                }
            }
        } else {
            false
        };
        let attached = |kind| {
            self.endpoints
                .iter()
                .flatten()
                .any(|ep| ep.slot == device.slot && ep.interface.kind == kind)
        };
        let info = UsbDeviceInfo {
            vendor: u16::from_le_bytes([descriptor[8], descriptor[9]]),
            product: u16::from_le_bytes([descriptor[10], descriptor[11]]),
            port: location.root,
            route: location.route,
            controller: controller.address(),
            keyboard: attached(Kind::Keyboard),
            pointer: attached(Kind::Mouse),
            hub,
            storage,
        };
        println!(
            "USB port {} route {:#07x}: {:04x}:{:04x} {}",
            location.root,
            location.route,
            info.vendor,
            info.product,
            info.name()
        );
        inventory.add(info);
        result?;
        if hub {
            self.scan_hub(
                dma,
                inventory,
                controller,
                &mut device,
                configuration[5],
                descriptor[6],
            )?;
        }
        Ok(())
    }

    fn poll(&mut self, queue: &mut Queue) {
        for _ in 0..RING_COUNT {
            let Some(event) = self.event() else {
                break;
            };
            self.handle_hid(event);
        }
        while queue.len < queue.events.len() {
            let Some(event) = self.pending.pop() else {
                break;
            };
            queue.push(event);
        }
    }

    fn handle_hid(&mut self, event: Trb) {
        if event.kind() != 32 {
            return;
        }
        let endpoint = self.endpoints.iter_mut().flatten().find(|endpoint| {
            endpoint.slot == event.slot()
                && endpoint.interface.endpoint == event.endpoint()
                && endpoint.outstanding == event.pointer()
        });
        if let Some(endpoint) = endpoint {
            if matches!(event.code(), 1 | 13) {
                endpoint.report((event.0[2] & 0x00ff_ffff) as usize, &mut self.pending);
                endpoint.arm(&self.registers);
            } else {
                endpoint.outstanding = 0;
            }
        }
    }
}

fn interfaces(bytes: &[u8]) -> [Option<Interface>; 2] {
    let mut result = [None; 2];
    let mut found = 0;
    let mut current = None;
    let mut rest = bytes;
    while rest.len() >= 2 && found < result.len() {
        let length = rest[0] as usize;
        if length < 2 || length > rest.len() {
            break;
        }
        let desc = &rest[..length];
        rest = &rest[length..];
        match desc[1] {
            4 if length >= 9 => {
                current = if desc[3] == 0 && desc[5] == 3 && desc[6] == 1 {
                    match desc[7] {
                        1 => Some((Kind::Keyboard, desc[2])),
                        2 => Some((Kind::Mouse, desc[2])),
                        _ => None,
                    }
                } else {
                    None
                };
            }
            5 if length >= 7 && desc[2] & 0x80 != 0 && desc[2] & 15 != 0 && desc[3] & 3 == 3 => {
                if let Some((kind, number)) = current.take() {
                    let packet = u16::from_le_bytes([desc[4], desc[5]]) & 0x7ff;
                    if (3..=1024).contains(&packet) {
                        result[found] = Some(Interface {
                            kind,
                            number,
                            endpoint: 2 * (desc[2] & 15) + 1,
                            packet,
                            interval: desc[6],
                        });
                        found += 1;
                    }
                }
            }
            _ => {}
        }
    }
    result
}

pub struct Usb {
    controllers: [Option<Controller>; 3],
    queue: Queue,
    pub keyboards: usize,
    pub pointers: usize,
    pub inventory: UsbInventory,
}

impl Usb {
    pub fn new(hardware: &Hardware, begin: usize, end: usize) -> Self {
        let mut dma = Dma::new(begin, end);
        let mut bus = Self {
            controllers: core::array::from_fn(|_| None),
            queue: Queue::new(),
            keyboards: 0,
            pointers: 0,
            inventory: UsbInventory::new(),
        };
        for (target, device) in bus
            .controllers
            .iter_mut()
            .zip(hardware.devices().iter().filter(|device| device.is_xhci()))
        {
            match Controller::new(device, &mut dma) {
                Ok(mut controller) => {
                    controller.scan(&mut dma, &mut bus.inventory, device);
                    for endpoint in controller.endpoints.iter().flatten() {
                        match endpoint.interface.kind {
                            Kind::Keyboard => bus.keyboards += 1,
                            Kind::Mouse => bus.pointers += 1,
                        }
                    }
                    *target = Some(controller);
                }
                Err(reason) => println!(
                    "USB controller {:02x}:{:02x}.{}: {}",
                    device.bus, device.slot, device.function, reason
                ),
            }
        }
        bus
    }

    pub fn poll(&mut self) -> Option<InputEvent> {
        if self.queue.len == 0 {
            for controller in self.controllers.iter_mut().flatten() {
                controller.poll(&mut self.queue);
            }
        }
        self.queue.pop()
    }

    pub fn disks(&self) -> impl Iterator<Item = &crate::block::Disk> {
        self.controllers
            .iter()
            .flatten()
            .flat_map(|controller| controller.disks.iter().flatten().map(|drive| &drive.info))
    }

    pub fn read_sector<'a>(
        &mut self,
        mut index: usize,
        lba: u64,
        dest: &'a mut [u8; PAGE],
    ) -> Result<&'a [u8]> {
        for controller in self.controllers.iter_mut().flatten() {
            let count = controller.disks.iter().flatten().count();
            if index >= count {
                index -= count;
                continue;
            }
            let slot = controller
                .disks
                .iter()
                .enumerate()
                .filter(|(_, entry)| entry.is_some())
                .nth(index)
                .unwrap()
                .0;
            let mut drive = controller.disks[slot].take().unwrap();
            let result = drive.read_sector(controller, lba, dest);
            controller.disks[slot] = Some(drive);
            return result;
        }
        Err("USB disk number not found")
    }
}
