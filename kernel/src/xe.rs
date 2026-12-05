// Linux v6.18 upstream (MIT) and preserved notices:
//   drivers/gpu/drm/xe/xe_pci.c
//   drivers/gpu/drm/i915/display/intel_display_device.c
// See licenses/Linux-v6.18-notices.txt for the original notice text.

//! Passive Battlemage discovery, based on Linux Xe's early physical-function probe.
use crate::{
    bytes::Result,
    handoff::{
        ArcResources, Display, PciMemoryBar, ARC_LOCAL_MEMORY_BAR, ARC_REGISTERS_BAR, LARGE_PAGE,
    },
    hardware::Device,
    memory,
};
use core::ptr;

const GMD_ID: usize = 0x0d8c;
const DISPLAY_GMD_ID: usize = 0x05_10a0;
const MEDIA_GT_GSI_OFFSET: usize = 0x38_0000;
const REGISTER_WINDOW: usize = 2 * LARGE_PAGE;

pub struct ArcB580 {
    resources: ArcResources,
    display: Display,
}

impl ArcB580 {
    pub fn new(resources: ArcResources, display: Display) -> Self {
        Self { resources, display }
    }

    pub fn diagnose(&self, gpu: &Device) -> Result<()> {
        let [bus, slot, function] = gpu.address();
        println!(
            "Intel Arc B580 at {:02x}:{:02x}.{} (PCI revision {:02x})",
            bus, slot, function, gpu.revision
        );
        let command = gpu.config(4);
        if command == u32::MAX {
            return Err("Arc PCI configuration is unavailable");
        }
        let memory_enabled = command & 2 != 0;
        println!(
            "PCI memory decode: {} | bus mastering: {}",
            if memory_enabled { "on" } else { "off" },
            if command & 4 != 0 { "on" } else { "off" },
        );
        let state = gpu.power_state();
        if let Some(state) = state {
            println!("PCI power state: D{}", state);
        } else {
            println!("PCI power state: unavailable");
        }
        if self.resources.present != 1 || self.resources.address != gpu.address() {
            return Err("UEFI did not report BAR ranges for this Arc B580");
        }
        let registers = checked_bar(gpu, ARC_REGISTERS_BAR, self.resources.registers);
        let local_memory = checked_bar(gpu, ARC_LOCAL_MEMORY_BAR, self.resources.local_memory);
        print_bar("BAR0 registers", registers);
        print_bar("BAR2 CPU-visible VRAM", local_memory);
        if let Some(bar) = local_memory {
            let within = self.display.address >= bar.base
                && self.display.length != 0
                && self
                    .display
                    .address
                    .checked_add(self.display.length)
                    .is_some_and(|end| end <= bar.base + bar.length);
            if within {
                println!(
                    "UEFI framebuffer is inside BAR2 at offset {:#x}",
                    self.display.address - bar.base
                );
            } else {
                println!("UEFI framebuffer is outside BAR2");
            }
        } else {
            println!("UEFI framebuffer placement in BAR2 is unknown");
        }
        if !memory_enabled || state != Some(0) {
            return Err("Arc register reads require active PCI memory decode and D0");
        }
        let bar = registers
            .filter(|bar| bar.length >= REGISTER_WINDOW)
            .ok_or("Arc BAR0 does not cover the identification registers")?;
        let display_end = self
            .display
            .address
            .checked_add(self.display.length)
            .ok_or("invalid UEFI framebuffer range")?;
        // The MMIO mapping uses 2 MiB pages. Check the full span before changing page permissions.
        let display_page = self.display.address & !(LARGE_PAGE - 1);
        if display_page < bar.base + REGISTER_WINDOW && display_end > bar.base {
            return Err("Arc register mapping would overlap the UEFI framebuffer");
        }
        let base = memory::map_mmio_read_only(bar.base, REGISTER_WINDOW)?;
        // These aligned registers lie inside the validated BAR0 mapping. Linux reads the
        // same offsets during early device discovery, before initializing the GTs or display.
        let graphics = unsafe { ptr::read_volatile((base + GMD_ID) as *const u32) };
        let (major, minor, step) = ip_version(graphics);
        if !matches!((major, minor), (20, 1 | 2)) {
            println!("Graphics GMD_ID: {:#010x}", graphics);
            return Err("Arc graphics IP did not report a recognized Xe2 HPG version");
        }
        println!(
            "Graphics IP: Xe2 HPG {}.{:02} step {} (GMD_ID {:#010x})",
            major, minor, step, graphics
        );
        let media =
            unsafe { ptr::read_volatile((base + MEDIA_GT_GSI_OFFSET + GMD_ID) as *const u32) };
        let (major, minor, step) = ip_version(media);
        if (major, minor) == (20, 0) {
            println!(
                "Media IP: Xe2 LPM {}.{:02} step {} (GMD_ID {:#010x})",
                major, minor, step, media
            );
        } else {
            println!("Media IP unavailable (GMD_ID {:#010x})", media);
        }
        let display = unsafe { ptr::read_volatile((base + DISPLAY_GMD_ID) as *const u32) };
        let (major, minor, step) = ip_version(display);
        if (major, minor) == (14, 1) {
            println!(
                "Display IP: Xe2 HPD {}.{:02} step {} (GMD_ID {:#010x})",
                major, minor, step, display
            );
        } else {
            println!("Display IP unavailable (GMD_ID {:#010x})", display);
        }
        println!("Display: UEFI framebuffer");
        Ok(())
    }
}

fn checked_bar(device: &Device, index: u8, bar: PciMemoryBar) -> Option<PciMemoryBar> {
    (matches!(device.config(0x10 + 4 * index) & 7, 0 | 4)
        && device.memory_bar(index) == Some(bar.base)
        && bar.length.is_power_of_two()
        && bar.base % bar.length == 0
        && bar.base.checked_add(bar.length).is_some())
    .then_some(bar)
}

fn print_bar(name: &str, bar: Option<PciMemoryBar>) {
    if let Some(bar) = bar {
        println!("{}: {:#018x}, {} MiB", name, bar.base, bar.length >> 20);
    } else {
        println!("{}: no verified memory range", name);
    }
}

fn ip_version(gmd: u32) -> (u32, u32, u32) {
    (gmd >> 22, (gmd >> 14) & 0xff, gmd & 0x3f)
}
