#![no_std]
#![no_main]

#[path = "../../../common/archive.rs"]
mod archive;
#[path = "../../../common/boot.rs"]
#[allow(dead_code)]
mod handoff;
mod menu;
mod pci;

use core::{arch::asm, panic::PanicInfo, ptr, slice};
use handoff::{
    BootInfo, Display, RamRange, BACK_BUFFER_BYTES, BOOT_MAGIC, DIRECT, KERNEL_BASE, LARGE_PAGE,
    MIB, RAM_LIMIT, RAM_RANGES,
};
use uefi::{
    boot::{self, AllocateType, MemoryType},
    cstr16, entry, mem::memory_map::MemoryMap,
    proto::{
        console::gop::{GraphicsOutput, PixelFormat},
        loaded_image::LoadedImage,
        media::file::{Directory, File, FileAttribute, FileInfo, FileMode, RegularFile},
    },
    CStr16, Status,
};

const PAGE: usize = 4096;
const ARENA_SIZE: usize = 52 * MIB;
const PRESENT_WRITE: u64 = 3;
const LARGE: u64 = 1 << 7;
const NX: u64 = 1 << 63;
const UNCACHED: u64 = (1 << 3) | (1 << 4);
const ADDRESS: u64 = 0x000f_ffff_ffff_f000;
const _: () = assert!(core::mem::size_of::<BootInfo>() <= PAGE);

#[derive(Debug)]
enum Failure {
    Firmware(Status),
    Display,
    EmptyFile,
    FileTooLarge,
    FileSizeChanged,
    Pages,
    Address,
}

impl<E: core::fmt::Debug> From<uefi::Error<E>> for Failure {
    fn from(error: uefi::Error<E>) -> Self {
        Self::Firmware(error.status())
    }
}

struct Pages {
    root: usize,
    next: usize,
    end: usize,
}

impl Pages {
    unsafe fn new(arena: usize) -> Self {
        ptr::write_bytes(arena as *mut u8, 0, LARGE_PAGE);
        Self {
            root: arena,
            next: arena + PAGE,
            end: arena + LARGE_PAGE,
        }
    }

    fn table(&mut self, table: usize, index: usize) -> Result<usize, Failure> {
        let entry = unsafe { &mut *(table as *mut u64).add(index) };
        if *entry == 0 {
            if self.next == self.end {
                return Err(Failure::Pages);
            }
            *entry = self.next as u64 | PRESENT_WRITE;
            self.next += PAGE;
        }
        Ok((*entry & ADDRESS) as usize)
    }

    fn map(&mut self, address: usize, physical: usize, flags: u64) -> Result<(), Failure> {
        let upper = self.table(self.root, (address >> 39) & 511)?;
        let directory = self.table(upper, (address >> 30) & 511)?;
        unsafe {
            *(directory as *mut u64).add((address >> 21) & 511) =
                physical as u64 | PRESENT_WRITE | LARGE | flags;
        }
        Ok(())
    }

    fn range(&mut self, alias: usize, start: usize, len: usize, flags: u64) -> Result<(), Failure> {
        let end = start.checked_add(len).ok_or(Failure::Address)?;
        let first = start & !(LARGE_PAGE - 1);
        for physical in (first..end).step_by(LARGE_PAGE) {
            self.map(
                alias.checked_add(physical).ok_or(Failure::Address)?,
                physical,
                flags,
            )?;
        }
        Ok(())
    }
}

fn open_file(dir: &mut Directory, name: &CStr16) -> Result<RegularFile, Failure> {
    dir.open(name, FileMode::Read, FileAttribute::empty())?
        .into_regular_file()
        .ok_or(Failure::EmptyFile)
}

fn read_file(mut file: RegularFile, address: usize, capacity: usize) -> Result<usize, Failure> {
    let dest = unsafe { slice::from_raw_parts_mut(address as *mut u8, capacity) };
    let mut total = 0;
    while total < dest.len() {
        let end = (total + MIB).min(dest.len());
        let read = file.read(&mut dest[total..end])?;
        if read == 0 {
            break;
        }
        total += read;
    }
    let mut extra = [0];
    if file.read(&mut extra)? != 0 {
        return Err(Failure::FileTooLarge);
    }
    if total == 0 {
        return Err(Failure::EmptyFile);
    }
    Ok(total)
}

fn allocate_at_most(size: usize, last_address: usize) -> Result<usize, Failure> {
    Ok(boot::allocate_pages(
        AllocateType::MaxAddress(last_address as u64),
        MemoryType::LOADER_DATA,
        size.div_ceil(PAGE),
    )?
    .as_ptr() as usize)
}

fn display() -> Result<Display, Failure> {
    let handle = boot::get_handle_for_protocol::<GraphicsOutput>()?;
    let mut output = boot::open_protocol_exclusive::<GraphicsOutput>(handle)?;
    let preferred = output
        .modes()
        .filter(|mode| {
            let (width, height) = mode.info().resolution();
            mode.info().pixel_format() != PixelFormat::BltOnly
                && width >= 800
                && height >= 600
                && width <= 2560
                && height <= 1600
                && width * height <= BACK_BUFFER_BYTES / 4
        })
        .min_by_key(|mode| {
            let (width, height) = mode.info().resolution();
            (width.abs_diff(1280) + height.abs_diff(800), width * height)
        })
        .ok_or(Failure::Display)?;
    output.set_mode(&preferred)?;
    let info = output.current_mode_info();
    let (width, height) = info.resolution();
    let (red, green, blue) = match info.pixel_format() {
        PixelFormat::Rgb => (0x0000ff, 0x00ff00, 0xff0000),
        PixelFormat::Bgr => (0xff0000, 0x00ff00, 0x0000ff),
        PixelFormat::Bitmask => {
            let mask = info.pixel_bitmask().ok_or(Failure::Display)?;
            (mask.red, mask.green, mask.blue)
        }
        PixelFormat::BltOnly => return Err(Failure::Display),
    };
    let mut fb = output.frame_buffer();
    if info.stride() < width || fb.size() < info.stride() * height * 4 {
        return Err(Failure::Display);
    }
    Ok(Display {
        address: fb.as_mut_ptr() as usize,
        length: fb.size(),
        width: width as u32,
        height: height as u32,
        stride: info.stride() as u32,
        red,
        green,
        blue,
    })
}

fn boot_unix_time() -> Option<u64> {
    let time = uefi::runtime::get_time().ok()?;
    time.is_valid().ok()?;
    let year = i64::from(time.year());
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let months = [
        31,
        if leap { 29 } else { 28 },
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    let month = usize::from(time.month() - 1);
    let day = i64::from(time.day());
    if day > months[month] {
        return None;
    }
    let leap_days = |last_year: i64| last_year / 4 - last_year / 100 + last_year / 400;
    let days = (year - 1970) * 365 + leap_days(year - 1) - leap_days(1969)
        + months[..month].iter().sum::<i64>()
        + day
        - 1;
    // UEFI specifies local time as UTC minus TimeZone. If the firmware leaves
    // TimeZone unspecified, interpret its clock as UTC for the live session.
    let seconds = days * 86_400
        + i64::from(time.hour()) * 3600
        + i64::from(time.minute()) * 60
        + i64::from(time.second())
        + i64::from(time.time_zone().unwrap_or(0)) * 60;
    u64::try_from(seconds)
        .ok()?
        .checked_mul(1_000_000_000)?
        .checked_add(u64::from(time.nanosecond()))
}

fn load() -> Result<core::convert::Infallible, Failure> {
    let allocation = allocate_at_most(ARENA_SIZE + LARGE_PAGE, 0xffff_ffff)?;
    let arena = (allocation + LARGE_PAGE - 1) & !(LARGE_PAGE - 1);
    let kernel = arena + 2 * MIB;
    let info_page = arena + 48 * MIB;

    let loaded = boot::open_protocol_exclusive::<LoadedImage>(boot::image_handle())?;
    let (image, image_len) = loaded.info();
    drop(loaded);
    let (archive, file_length) = {
        let mut filesystem = boot::get_image_file_system(boot::image_handle())?;
        let mut root = filesystem.open_volume()?;
        read_file(
            open_file(&mut root, cstr16!("\\SPAN\\KERNEL.BIN"))?,
            kernel,
            4 * MIB,
        )?;
        let mut file = open_file(&mut root, cstr16!("\\SPAN\\APPS.BIN"))?;
        #[repr(align(8))]
        struct InfoBuffer([u8; 512]);
        let mut buffer = InfoBuffer([0; 512]);
        let size = file.get_info::<FileInfo>(&mut buffer.0)?.file_size() as usize;
        if size == 0 {
            return Err(Failure::EmptyFile);
        }
        if size > archive::UEFI_LIMIT {
            return Err(Failure::FileTooLarge);
        }
        let address = if size <= archive::BIOS_LIMIT {
            arena + 8 * MIB
        } else {
            allocate_at_most(size, RAM_LIMIT - 1)?
        };
        if read_file(file, address, size)? != size {
            return Err(Failure::FileSizeChanged);
        }
        (address, size)
    };
    let display = display()?;
    let mut pages = unsafe { Pages::new(arena) };
    pages.range(0, image as usize, image_len as usize, 0)?;
    pages.range(DIRECT, 0, 4096 * MIB, NX)?;
    if archive + file_length > 4096 * MIB {
        let high = archive.max(4096 * MIB);
        pages.range(DIRECT, high, archive + file_length - high, NX)?;
    }
    pages.range(DIRECT, display.address, display.length, NX | UNCACHED)?;
    pages.range(DIRECT, 0xfee0_0000, PAGE, NX | UNCACHED)?;
    for offset in [0, LARGE_PAGE] {
        pages.map(KERNEL_BASE + offset, kernel + offset, 0)?;
    }

    let mut info = BootInfo {
        magic: BOOT_MAGIC,
        page_root: pages.root,
        ram_count: 0,
        ram: [RamRange::default(); RAM_RANGES],
        trap_stack: DIRECT + arena + 50 * MIB,
        tables_begin: pages.next,
        tables_end: pages.end,
        dma_begin: arena + 6 * MIB,
        dma_end: arena + 8 * MIB,
        files: DIRECT + archive,
        file_length,
        dex_scratch: DIRECT + arena + 24 * MIB,
        back_buffer: DIRECT + arena + 32 * MIB,
        display,
        arc: pci::arc_resources(),
        boot_unix_ns: boot_unix_time().unwrap_or(0),
    };
    unsafe {
        let map = boot::exit_boot_services(None);
        // Firmware still uses its original page tables here. Keep its final
        // memory-map buffer, loader, and all reserved regions out of the pool.
        for descriptor in map.entries() {
            if descriptor.ty != MemoryType::CONVENTIONAL {
                continue;
            }
            let begin = (descriptor.phys_start as usize).max(MIB);
            let end = (descriptor.phys_start as usize + descriptor.page_count as usize * PAGE)
                .min(RAM_LIMIT);
            if begin >= end {
                continue;
            }
            let high = begin.max(4096 * MIB);
            if high < end {
                pages.range(DIRECT, high, end - high, NX)
                    .expect("direct map fits in the bootstrap page tables");
            }
            info.ram[info.ram_count] = RamRange { begin, end };
            info.ram_count += 1;
        }
        info.ram[..info.ram_count].sort_unstable_by_key(|range| range.begin);
        info.tables_begin = pages.next;
        ptr::write(info_page as *mut BootInfo, info);
        // Preserve long mode and enable SYSCALL, execute-disable and supervisor write protection.
        asm!(
            "cli", "rdmsr", "or eax, 0x801", "wrmsr",
            "mov rax, cr0", "or rax, 0x10000", "mov cr0, rax",
            in("ecx") 0xc000_0080u32, out("eax") _, out("edx") _, options(nostack),
        );
        asm!(
            "mov cr3, r8", "mov rsp, r9", "mov rdi, r10", "jmp r11",
            in("r8") pages.root,
            in("r9") DIRECT + arena + 49 * MIB,
            in("r10") DIRECT + info_page,
            in("r11") KERNEL_BASE,
            options(noreturn),
        );
    }
}

#[entry]
fn main() -> Status {
    match menu::choose() {
        menu::Choice::Try => uefi::println!("Starting BloodvioletOS Live."),
        menu::Choice::Automatic => uefi::println!("Starting BloodvioletOS Live automatically."),
        menu::Choice::Exit => {
            uefi::println!("Returning to firmware.");
            return Status::ABORTED;
        }
    }
    match load() {
        Ok(never) => match never {},
        Err(Failure::Firmware(status)) => {
            uefi::println!("BloodvioletOS loader: firmware returned {:?}", status);
            status
        }
        Err(error) => {
            uefi::println!("BloodvioletOS loader: {:?}", error);
            Status::LOAD_ERROR
        }
    }
}

#[panic_handler]
fn panic(_: &PanicInfo<'_>) -> ! {
    loop {
        unsafe {
            asm!("cli", "hlt", options(nomem, nostack));
        }
    }
}
