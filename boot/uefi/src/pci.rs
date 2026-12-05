use core::{ffi::c_void, ptr, ptr::NonNull};
use uefi::{boot, proto::unsafe_protocol, Status};

use crate::handoff::{
    ArcResources, PciMemoryBar, ARC_B580_ID, ARC_LOCAL_MEMORY_BAR, ARC_REGISTERS_BAR,
};

// UEFI EFI_PCI_IO_PROTOCOL. Only the entries used for resource discovery are callable here.
#[unsafe_protocol("4cf5b200-68b8-4ca5-9eec-b23e3f50029a")]
#[repr(C)]
struct PciIo {
    _poll_mem_and_io: [usize; 2],
    _mem_and_io_access: [usize; 4],
    config_read: unsafe extern "efiapi" fn(*mut Self, u32, u32, usize, *mut c_void) -> Status,
    _config_write_through_flush: [usize; 7],
    get_location: unsafe extern "efiapi" fn(
        *mut Self,
        *mut usize,
        *mut usize,
        *mut usize,
        *mut usize,
    ) -> Status,
    _attributes: usize,
    get_bar_attributes: unsafe extern "efiapi" fn(*mut Self, u8, *mut u64, *mut *mut u8) -> Status,
}

impl PciIo {
    fn read_config(&mut self, offset: u32) -> Option<u32> {
        const WIDTH_UINT32: u32 = 2;
        let mut value = 0u32;
        let status = unsafe {
            (self.config_read)(
                self,
                WIDTH_UINT32,
                offset,
                1,
                ptr::from_mut(&mut value).cast(),
            )
        };
        (status == Status::SUCCESS).then_some(value)
    }

    fn address(&mut self) -> Option<[u8; 3]> {
        let (mut segment, mut bus, mut slot, mut function) = (0, 0, 0, 0);
        let status =
            unsafe { (self.get_location)(self, &mut segment, &mut bus, &mut slot, &mut function) };
        // The kernel's legacy PCI configuration access is limited to segment zero.
        (status == Status::SUCCESS && segment == 0 && bus < 256 && slot < 32 && function < 8)
            .then_some([bus as u8, slot as u8, function as u8])
    }

    fn memory_bar(&mut self, index: u8) -> PciMemoryBar {
        let mut resources = ptr::null_mut();
        let status =
            unsafe { (self.get_bar_attributes)(self, index, ptr::null_mut(), &mut resources) };
        if status != Status::SUCCESS {
            return PciMemoryBar::default();
        }
        let Some(resources) = NonNull::new(resources) else {
            return PciMemoryBar::default();
        };
        let bar = unsafe {
            let start = resources.as_ptr();
            // GetBarAttributes returns an ACPI QWORD address descriptor for a memory BAR.
            // Check the descriptor type and length before reading its packed fields.
            if start.read() == 0x8a
                && start.add(1).cast::<u16>().read_unaligned() == 43
                && start.add(3).read() == 0
            {
                let base = start.add(14).cast::<usize>().read_unaligned();
                let translation = start.add(30).cast::<usize>().read_unaligned();
                let length = start.add(38).cast::<usize>().read_unaligned();
                if translation == 0
                    && base != 0
                    && length != 0
                    && base.checked_add(length).is_some()
                {
                    PciMemoryBar { base, length }
                } else {
                    PciMemoryBar::default()
                }
            } else {
                PciMemoryBar::default()
            }
        };
        let _ = unsafe { boot::free_pool(resources) };
        bar
    }
}

pub fn arc_resources() -> ArcResources {
    let Ok(handles) = boot::locate_handle_buffer(boot::SearchType::from_proto::<PciIo>()) else {
        return ArcResources::default();
    };
    for &handle in handles.iter() {
        // GetProtocol borrows this interface without disconnecting a firmware graphics driver.
        let Ok(mut pci) = (unsafe {
            boot::open_protocol::<PciIo>(
                boot::OpenProtocolParams {
                    handle,
                    agent: boot::image_handle(),
                    controller: None,
                },
                boot::OpenProtocolAttributes::GetProtocol,
            )
        }) else {
            continue;
        };
        if pci.read_config(0) != Some(ARC_B580_ID)
            || !pci.read_config(8).is_some_and(|class| class >> 24 == 3)
        {
            continue;
        }
        if let Some(address) = pci.address() {
            return ArcResources {
                address,
                present: 1,
                registers: pci.memory_bar(ARC_REGISTERS_BAR),
                local_memory: pci.memory_bar(ARC_LOCAL_MEMORY_BAR),
            };
        }
    }
    ArcResources::default()
}
