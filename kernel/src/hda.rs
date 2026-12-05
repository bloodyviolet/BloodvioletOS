// Linux v6.18 upstream (GPL-2.0-only) and preserved notices:
//   sound/hda/core/controller.c
//   sound/hda/core/device.c
//   sound/hda/core/stream.c
// See licenses/Linux-v6.18-notices.txt for the original notice text.

//! HD Audio command rings and PCM stream setup adapted in Rust from Linux's HD Audio core.
//! See DRIVER-PORTS.md for the supported subset and upstream function names.

use core::sync::atomic::{compiler_fence, Ordering};

use crate::{
    bytes::Result,
    cpu,
    dma::{reg, reg16, reg8, wait_ready, write, write16, write8, write_addr, Block, Dma},
    hardware::{Device, Hardware},
    memory,
};

const GLOBAL_CONTROL: usize = 0x08;
const CODEC_STATE: usize = 0x0e;
const INTERRUPT_CONTROL: usize = 0x20;
const CORB_BASE: usize = 0x40;
const CORB_WRITE: usize = 0x48;
const CORB_READ: usize = 0x4a;
const CORB_CONTROL: usize = 0x4c;
const CORB_STATUS: usize = 0x4d;
const CORB_SIZE: usize = 0x4e;
const RIRB_BASE: usize = 0x50;
const RIRB_WRITE: usize = 0x58;
const RIRB_COUNT: usize = 0x5a;
const RIRB_CONTROL: usize = 0x5c;
const RIRB_STATUS: usize = 0x5d;
const RIRB_SIZE: usize = 0x5e;
const PCM_FORMAT: u16 = 0x0011; // 48 kHz, signed 16-bit, two channels.
const PCM_FRAMES: usize = 12_288;
const PCM_BYTES: usize = PCM_FRAMES * 4;
const STREAM_TAG: u8 = 1;
const PCM_SUPPORTED: u32 = (1 << 6) | (1 << 17);

struct Bus {
    base: usize,
    stream: usize,
    corb: Block,
    rirb: Block,
    corb_mask: u16,
    rirb_mask: u16,
    command: u16,
    response: u16,
    healthy: bool,
}

fn ring_size(capability: u8) -> Result<(u8, u16)> {
    for (capability_bit, setting, entries) in [(0x40, 2, 256), (0x20, 1, 16), (0x10, 0, 2)] {
        if capability & capability_bit != 0 {
            return Ok((setting, entries - 1));
        }
    }
    Err("HDA controller has no usable command ring")
}

fn settle() {
    if cpu::timer_ready() {
        cpu::idle();
    } else {
        for _ in 0..40_000 {
            core::hint::spin_loop();
        }
    }
}

impl Bus {
    fn new(device: &Device, dma: &mut Dma) -> Result<Self> {
        let base = memory::map_mmio(
            device.bar0().ok_or("HDA register BAR is unavailable")?,
            0x4000,
        )?;
        device.enable_memory();
        let capabilities = reg16(base);
        if reg8(base + 3) != 1 || capabilities >> 12 == 0 {
            return Err("HDA controller has no native output stream");
        }
        let stream = base + 0x80 + usize::from((capabilities >> 8) & 15) * 0x20;

        write(base + INTERRUPT_CONTROL, 0);
        write(base + GLOBAL_CONTROL, 0);
        if !wait_ready(20, || reg(base + GLOBAL_CONTROL) & 1 == 0) {
            return Err("HDA link did not enter reset");
        }
        settle();
        write(base + GLOBAL_CONTROL, 1);
        if !wait_ready(20, || reg(base + GLOBAL_CONTROL) & 1 != 0) {
            return Err("HDA link did not leave reset");
        }

        let (corb_size, corb_mask) = ring_size(reg8(base + CORB_SIZE))?;
        let (rirb_size, rirb_mask) = ring_size(reg8(base + RIRB_SIZE))?;
        let corb = dma.take((usize::from(corb_mask) + 1) * 4, 128)?;
        let rirb = dma.take((usize::from(rirb_mask) + 1) * 8, 128)?;
        write8(base + CORB_CONTROL, 0);
        write8(base + RIRB_CONTROL, 0);
        write_addr(base + CORB_BASE, corb.physical);
        write_addr(base + RIRB_BASE, rirb.physical);
        write8(base + CORB_SIZE, corb_size);
        write8(base + RIRB_SIZE, rirb_size);
        write16(base + CORB_WRITE, 0);
        write16(base + CORB_READ, 0x8000);
        // Some controllers clear the reset bit themselves. Clearing it also
        // works for controllers that require a write after the reset request.
        let _ = reg16(base + CORB_READ);
        write16(base + CORB_READ, 0);
        if !wait_ready(20, || reg16(base + CORB_READ) == 0) {
            return Err("HDA CORB read pointer reset failed");
        }
        write16(base + RIRB_WRITE, 0x8000);
        write16(base + RIRB_COUNT, 1);
        write8(base + CORB_STATUS, 1);
        write8(base + RIRB_STATUS, 5);
        write8(base + RIRB_CONTROL, 3);
        write8(base + CORB_CONTROL, 2);

        Ok(Self {
            base,
            stream,
            corb,
            rirb,
            corb_mask,
            rirb_mask,
            command: 0,
            response: 0,
            healthy: true,
        })
    }

    fn stop(&self) {
        write8(self.base + CORB_CONTROL, 0);
        write8(self.base + RIRB_CONTROL, 0);
    }

    fn send(&mut self, codec: u8, node: u8, payload: u32) -> Result<u32> {
        if !self.healthy {
            return Err("HDA command rings offline after codec timeout");
        }
        let next = (self.command + 1) & self.corb_mask;
        let ring_read = reg16(self.base + CORB_READ);
        if ring_read & self.corb_mask == next {
            return Err("HDA command ring full");
        }
        self.corb.field(
            usize::from(next),
            u32::from(codec) << 28 | u32::from(node) << 20 | payload,
        );
        compiler_fence(Ordering::Release);
        self.command = next;
        write16(self.base + CORB_WRITE, next);

        let mut response = None;
        let received = wait_ready(25, || {
            let pending = reg16(self.base + RIRB_WRITE) & self.rirb_mask;
            compiler_fence(Ordering::Acquire);
            while self.response != pending {
                self.response = (self.response + 1) & self.rirb_mask;
                let index = usize::from(self.response) * 2;
                let metadata = self.rirb.read(index + 1);
                if metadata & 31 == u32::from(codec) {
                    response = Some(self.rirb.read(index));
                }
            }
            write8(self.base + RIRB_STATUS, reg8(self.base + RIRB_STATUS) & 5);
            response.is_some()
        });
        if !received {
            self.healthy = false;
            self.stop();
            return Err("HDA codec command timed out");
        }
        response.ok_or("HDA response unavailable")
    }

    fn verb(&mut self, codec: u8, node: u8, command: u16, value: u8) -> Result<u32> {
        self.send(codec, node, u32::from(command) << 8 | u32::from(value))
    }

    fn param(&mut self, codec: u8, node: u8, parameter: u8) -> Result<u32> {
        self.verb(codec, node, 0xf00, parameter)
    }

    fn links(&mut self, codec: u8, node: u8, output: &mut [u8; 64]) -> Result<usize> {
        let info = self.param(codec, node, 0x0e)?;
        let long = info & 0x80 != 0;
        let entries = (info & 0x7f) as usize;
        let stride = if long { 2 } else { 4 };
        let bits = if long { 16 } else { 8 };
        let range_bit = 1 << (bits - 1);
        let mut count = 0;
        let mut previous = 0;
        for start in (0..entries).step_by(stride) {
            let response = self.verb(codec, node, 0xf02, start as u8)?;
            for index in 0..stride.min(entries - start) {
                let entry = (response >> (index * bits)) & (range_bit * 2 - 1);
                let end = entry & (range_bit - 1);
                if end == 0 || end > 0xff {
                    return Err("unsupported node in HDA connection list");
                }
                let begin = if entry & range_bit == 0 {
                    end
                } else if previous != 0 && previous < end {
                    previous + 1
                } else {
                    return Err("invalid HDA connection-list range");
                };
                for linked in begin..=end {
                    if count == output.len() {
                        return Ok(count);
                    }
                    output[count] = linked as u8;
                    count += 1;
                }
                previous = end;
            }
        }
        Ok(count)
    }
}

#[derive(Clone, Copy)]
struct Hop {
    node: u8,
    index: u8,
    caps: u32,
}

const EMPTY: Hop = Hop {
    node: 0,
    index: 0,
    caps: 0,
};

#[derive(Clone, Copy)]
struct Route {
    codec: u8,
    vendor: u32,
    group: u8,
    path: [Hop; 8],
    len: usize,
    pin_caps: u32,
    pin_type: u32,
}

#[derive(Clone, Copy)]
struct Widgets {
    codec: u8,
    group: u8,
    first: u16,
    end: u16,
}

fn nodes(value: u32) -> core::ops::Range<u16> {
    let first = ((value >> 16) & 255) as u16;
    first..(first + (value & 255) as u16).min(256)
}

fn find_dac(
    bus: &mut Bus,
    widgets: Widgets,
    node: u8,
    path: &mut [Hop],
    budget: &mut usize,
) -> Result<Option<usize>> {
    if path.is_empty() || *budget == 0 || !(widgets.first..widgets.end).contains(&u16::from(node)) {
        return Ok(None);
    }
    *budget -= 1;
    let codec = widgets.codec;
    let caps = bus.param(codec, node, 9)?;
    let kind = (caps >> 20) & 15;
    path[0] = Hop {
        node,
        index: 0,
        caps,
    };

    if kind == 0 {
        let format_node = if caps & 0x10 != 0 {
            node
        } else {
            widgets.group
        };
        let analog_stereo = caps & (1 | (1 << 9)) == 1;
        if analog_stereo
            && bus.param(codec, format_node, 0x0a)? & PCM_SUPPORTED == PCM_SUPPORTED
            && bus.param(codec, format_node, 0x0b)? & 1 != 0
        {
            return Ok(Some(1));
        }
        return Ok(None);
    }
    if !matches!(kind, 2 | 3 | 4) || caps & (1 << 8) == 0 {
        return Ok(None);
    }

    let mut connected = [0; 64];
    let count = bus.links(codec, node, &mut connected)?;
    for (index, &linked) in connected[..count].iter().enumerate() {
        if linked == node {
            continue;
        }
        if let Some(length) = find_dac(bus, widgets, linked, &mut path[1..], budget)? {
            path[0].index = index as u8;
            return Ok(Some(length + 1));
        }
    }
    Ok(None)
}

fn route(bus: &mut Bus, codec: u8) -> Result<Option<Route>> {
    let vendor = bus.param(codec, 0, 0)?;
    if vendor == 0 || vendor == u32::MAX {
        return Ok(None);
    }
    for group in nodes(bus.param(codec, 0, 4)?).map(|node| node as u8) {
        if bus.param(codec, group, 5)? & 255 != 1 {
            continue;
        }
        bus.verb(codec, group, 0x705, 0)?;
        let range = nodes(bus.param(codec, group, 4)?);
        let widgets = Widgets {
            codec,
            group,
            first: range.start,
            end: range.end,
        };
        let mut best = None;
        let mut best_priority = u32::MAX;
        for node in range.map(|node| node as u8) {
            let caps = bus.param(codec, node, 9)?;
            if (caps >> 20) & 15 != 4 || caps & (1 << 9) != 0 {
                continue;
            }
            let pin_caps = bus.param(codec, node, 0x0c)?;
            if pin_caps & (1 << 4) == 0 {
                continue;
            }
            let config = bus.verb(codec, node, 0xf1c, 0)?;
            let pin_type = (config >> 20) & 15;
            if config >> 30 == 1 || pin_type > 2 || pin_type >= best_priority {
                continue;
            }
            let mut path = [EMPTY; 8];
            if let Some(len) = find_dac(bus, widgets, node, &mut path, &mut 192)? {
                best = Some(Route {
                    codec,
                    vendor,
                    group,
                    path,
                    len,
                    pin_caps,
                    pin_type,
                });
                best_priority = pin_type;
            }
        }
        if best.is_some() {
            return Ok(best);
        }
    }
    Ok(None)
}

struct Output {
    address: [u8; 3],
    bus: Bus,
    route: Route,
    descriptors: Block,
    samples: Block,
}

impl Output {
    fn unmute(&mut self, hop: Hop, output: bool) -> Result<()> {
        let codec = self.route.codec;
        let override_caps = hop.caps & (1 << 3) != 0;
        let amp = if override_caps {
            hop.node
        } else {
            self.route.group
        };
        let caps = self
            .bus
            .param(codec, amp, if output { 0x12 } else { 0x0d })?;
        let index = if output { 0 } else { u32::from(hop.index) };
        if index > 15 {
            return Err("HDA amplifier index out of range");
        }
        let direction = if output { 1 << 15 } else { 1 << 14 };
        self.bus.send(
            codec,
            hop.node,
            0x3_0000 | direction | (3 << 12) | (index << 8) | (caps & 0x7f),
        )?;
        Ok(())
    }

    fn configure_route(&mut self) -> Result<u8> {
        let route = self.route;
        let codec = route.codec;
        let path = &route.path[..route.len];
        let converter = path[route.len - 1].node;
        for (index, &hop) in path.iter().enumerate() {
            if hop.caps & (1 << 10) != 0 {
                self.bus.verb(codec, hop.node, 0x705, 0)?;
            }
            let kind = (hop.caps >> 20) & 15;
            if index + 1 < route.len && kind != 2 {
                self.bus.verb(codec, hop.node, 0x701, hop.index)?;
            }
            if hop.caps & (1 << 1) != 0 && index + 1 < route.len {
                self.unmute(hop, false)?;
            }
            if hop.caps & (1 << 2) != 0 {
                self.unmute(hop, true)?;
            }
        }
        let pin = path[0].node;
        let hp = route.pin_type == 2 && route.pin_caps & (1 << 3) != 0;
        self.bus
            .verb(codec, pin, 0x707, if hp { 0xc0 } else { 0x40 })?;
        if route.pin_caps & (1 << 16) != 0 {
            self.bus.verb(codec, pin, 0x70c, 2)?;
        }

        self.bus
            .send(codec, converter, 0x2_0000 | u32::from(PCM_FORMAT))?;
        self.bus.verb(codec, converter, 0x706, STREAM_TAG << 4)?;
        Ok(converter)
    }

    fn play_test(&mut self) -> Result<()> {
        let stream = self.bus.stream;
        write8(stream, 0);
        if !wait_ready(20, || reg8(stream) & 2 == 0) {
            return Err("HDA stream would not stop");
        }
        write8(stream, 1);
        if !wait_ready(20, || reg8(stream) & 1 != 0) {
            return Err("HDA stream would not enter reset");
        }
        write8(stream, 0);
        if !wait_ready(20, || reg8(stream) & 1 == 0) {
            return Err("HDA stream reset timed out");
        }
        write8(stream + 3, 0x1c);

        for frame in 0..PCM_FRAMES {
            let half = PCM_FRAMES / 2;
            let position = frame % half;
            let frequency = if frame < half { 523 } else { 659 };
            let phase = (position * frequency % 48_000) as i32;
            let triangle = 2000 - (phase - 24_000).abs() / 6;
            let envelope = position.min(half - position - 1).min(600) as i32;
            let sample = (triangle * envelope / 600) as i16 as u16;
            self.samples.field(frame, u32::from(sample) * 0x1_0001);
        }

        let period_bytes = PCM_BYTES / 2;
        self.descriptors.address(0, self.samples.physical);
        self.descriptors.field(2, period_bytes as u32);
        self.descriptors.field(3, 0);
        self.descriptors
            .address(2, self.samples.physical + period_bytes);
        self.descriptors.field(6, period_bytes as u32);
        self.descriptors.field(7, 1); // Completion after the entire test sound.

        write8(stream + 2, STREAM_TAG << 4);
        write(stream + 8, PCM_BYTES as u32);
        write16(stream + 0x0c, 1);
        write16(stream + 0x12, PCM_FORMAT);
        write_addr(stream + 0x18, self.descriptors.physical);
        let converter = self.configure_route()?;
        compiler_fence(Ordering::Release);
        write8(stream, 6);
        let completed = wait_ready(150, || reg8(stream + 3) & 0x1c != 0);
        write8(stream, 0);
        let stopped = wait_ready(20, || reg8(stream) & 2 == 0);
        let state = reg8(stream + 3);
        write8(stream + 3, 0x1c);
        let _ = self.bus.verb(self.route.codec, converter, 0x706, 0);
        if !completed || !stopped || state & 0x18 != 0 {
            return Err("HDA PCM stream timed out or reported a DMA error");
        }
        Ok(())
    }
}

pub struct Audio(Option<Output>);

impl Audio {
    pub fn scan(hardware: &Hardware, mut dma: Dma) -> Self {
        for device in hardware.devices().iter().filter(|device| device.is_hda()) {
            // GPU audio functions need the display driver's power and link setup.
            if hardware.devices().iter().any(|other| {
                other.class == 3 && (other.bus, other.slot) == (device.bus, device.slot)
            }) {
                continue;
            }
            let mut bus = match Bus::new(device, &mut dma) {
                Ok(bus) => bus,
                Err(error) => {
                    println!(
                        "HD Audio {:02x}:{:02x}.{}: {}",
                        device.bus, device.slot, device.function, error
                    );
                    continue;
                }
            };
            let _ = wait_ready(30, || reg16(bus.base + CODEC_STATE) & 0x7fff != 0);
            let codecs = reg16(bus.base + CODEC_STATE) & 0x7fff;
            for codec in 0..15 {
                if codecs & (1 << codec) == 0 {
                    continue;
                }
                match route(&mut bus, codec) {
                    Ok(Some(route)) => {
                        let buffers = dma
                            .take(128, 128)
                            .and_then(|descriptors| Ok((descriptors, dma.take(PCM_BYTES, 128)?)));
                        if let Ok((descriptors, samples)) = buffers {
                            println!(
                                "HD Audio {:02x}:{:02x}.{}: codec {:08x}, analog PCM ready",
                                device.bus, device.slot, device.function, route.vendor
                            );
                            return Self(Some(Output {
                                address: device.address(),
                                bus,
                                route,
                                descriptors,
                                samples,
                            }));
                        }
                    }
                    Ok(None) => {}
                    Err(error) => println!("HD Audio codec {}: {}", codec, error),
                }
            }
            bus.stop();
        }
        Self(None)
    }

    pub fn codec_at(&self, device: &Device) -> Option<u32> {
        self.0
            .as_ref()
            .filter(|output| output.address == device.address())
            .map(|output| output.route.vendor)
    }

    pub fn test(&mut self) -> Result<()> {
        self.0
            .as_mut()
            .ok_or("no supported analog HD Audio output")?
            .play_test()?;
        println!("HD Audio test tone completed.");
        Ok(())
    }
}
