#![no_std]
#![no_main]

#[macro_use]
mod console;
#[cfg(feature = "desktop")]
mod ahci;
mod android;
#[cfg(feature = "desktop")]
mod block;
mod bytes;
#[cfg(feature = "desktop")]
mod clock;
mod cpu;
#[cfg(feature = "desktop")]
mod dma;
#[cfg(feature = "desktop")]
mod fat;
#[cfg(feature = "desktop")]
mod fat_geometry;
#[cfg(feature = "desktop")]
mod fbdev;
#[cfg(feature = "desktop")]
mod gui;
#[cfg(feature = "desktop")]
#[path = "../../common/boot.rs"]
#[allow(dead_code)]
mod handoff;
#[cfg(feature = "desktop")]
mod hardware;
#[cfg(feature = "desktop")]
mod hda;
#[cfg(feature = "desktop")]
mod http;
#[cfg(feature = "desktop")]
mod input;
#[cfg(feature = "desktop")]
mod linux;
mod media;
mod memory;
mod native;
#[cfg(feature = "desktop")]
mod network;
#[cfg(feature = "desktop")]
mod nvme;
#[cfg(feature = "desktop")]
mod partition;
#[cfg(feature = "desktop")]
mod rtl8139;
#[cfg(feature = "desktop")]
mod screen;
#[cfg(feature = "desktop")]
mod usb;
#[cfg(feature = "desktop")]
mod xe;

use bytes::Result;
use core::{
    arch::{asm, global_asm},
    panic::PanicInfo,
    str,
};
use cpu::Abi;
use media::{File, Media};

#[cfg(feature = "desktop")]
const LIVE_VERSION: &str = "BloodvioletOS 0.7-dev";

const DEMOS: [&str; 4] = [
    "hello-linux",
    "hello-windows.exe",
    "hello-macos",
    "hello-android.apk",
];

global_asm!(
    r#"
.section .text.entry,"ax"
.global _start
_start:
    mov r12, rdi
    lea rdi, [rip + __bss_start]
    lea rcx, [rip + __bss_end]
    sub rcx, rdi
    xor eax, eax
    cld
    rep stosb
    mov rdi, r12
    call kernel_main
1:  hlt
    jmp 1b
"#
);

#[no_mangle]
extern "C" fn kernel_main(_info: *const core::ffi::c_void) -> ! {
    console::init();
    #[cfg(feature = "desktop")]
    {
        let info = unsafe { &*_info.cast::<handoff::BootInfo>() };
        if info.magic != handoff::BOOT_MAGIC {
            println!("Invalid UEFI handoff");
            halt();
        }
        memory::configure(info);
        println!(
            "Application memory pool: {} MiB",
            memory::pool_bytes().0 / handoff::MIB
        );
        clock::init(info.boot_unix_ns);
        cpu::init(info.trap_stack as u64);
        println!("{} | Rust kernel | UEFI live", LIVE_VERSION);
        let archive =
            unsafe { core::slice::from_raw_parts(info.files as *const u8, info.file_length) };
        let media = match media::from_bytes(archive) {
            Ok(archive) => Some(archive),
            Err(error) => {
                println!("Disk: {}", error);
                None
            }
        };
        gui::run(info, media);
    }
    #[cfg(not(feature = "desktop"))]
    {
        cpu::init(0x8f000);
        serial_shell();
    }
}

#[cfg(not(feature = "desktop"))]
fn serial_shell() -> ! {
    println!();
    println!("BloodvioletOS 0.1");
    println!("x86-64 Rust kernel | COM1 shell");
    let media = match media::mount() {
        Ok(media) => Some(media),
        Err(error) => {
            println!("Disk: {}", error);
            None
        }
    };
    println!("Type help for commands or demo to run the included programs.");
    let mut line = [0; 128];
    let mut length = 0;
    let mut overflow = 0usize;
    let mut last_cr = false;
    print!("bv> ");
    loop {
        let byte = console::get();
        if byte == b'\n' && last_cr {
            last_cr = false;
            continue;
        }
        last_cr = byte == b'\r';
        match byte {
            b'\r' | b'\n' => {
                println!();
                if overflow == 0 {
                    if let Ok(command) = str::from_utf8(&line[..length]) {
                        if let Err(error) = execute(media.as_ref(), command.trim()) {
                            println!("Error: {}", error);
                        }
                    }
                } else {
                    println!("Error: command line too long");
                }
                length = 0;
                overflow = 0;
                print!("bv> ");
            }
            8 | 127 if overflow > 0 => overflow -= 1,
            8 | 127 if length > 0 => {
                length -= 1;
                print!("\x08 \x08");
            }
            b' '..=b'~' if length < line.len() => {
                line[length] = byte;
                length += 1;
                console::byte(byte);
            }
            b' '..=b'~' => overflow = overflow.saturating_add(1),
            _ => {}
        }
    }
}

fn mime(data: &[u8]) -> &'static str {
    match data.get(..4) {
        Some(b"\x7fELF") => "ELF",
        Some(b"\xcf\xfa\xed\xfe") => "Mach-O 64-bit",
        Some(b"\xca\xfe\xba\xbe" | b"\xca\xfe\xba\xbf") => "Mach-O universal or Java class",
        Some(b"dex\n") => "Android DEX",
        Some(b"PK\x03\x04" | b"PK\x05\x06") => "ZIP container",
        Some(b"\x89PNG") => "PNG image",
        Some(b"%PDF") => "PDF document",
        _ if data.starts_with(b"MZ") => "PE or DOS executable",
        _ if data.starts_with(b"\xff\xd8\xff") => "JPEG image",
        _ if data
            .iter()
            .take(4096)
            .all(|value| matches!(value, b'\r' | b'\n' | b'\t' | b' '..=b'~')) =>
        {
            "ASCII text"
        }
        _ => "binary data",
    }
}

fn native_abi(data: &[u8]) -> Option<Abi> {
    match data.get(..4) {
        Some(b"\x7fELF") => Some(Abi::Linux),
        Some(b"\xcf\xfa\xed\xfe") => Some(Abi::Darwin),
        _ if data.starts_with(b"MZ") => Some(Abi::Windows),
        _ => None,
    }
}

fn run(
    file: File<'_>,
    arguments: &str,
    media: Option<&Media<'_>>,
    #[cfg(feature = "desktop")] network: Option<&mut network::Network<'_>>,
) -> Result<()> {
    run_app(
        file, arguments, media,
        #[cfg(feature = "desktop")]
        network,
        #[cfg(feature = "desktop")]
        None,
    )
}

fn run_app(
    file: File<'_>,
    arguments: &str,
    media: Option<&Media<'_>>,
    #[cfg(feature = "desktop")] network: Option<&mut network::Network<'_>>,
    #[cfg(feature = "desktop")] foreground: Option<input::Foreground<'_>>,
) -> Result<()> {
    let abi = native_abi(file.data);
    if !arguments.is_empty() && !matches!(abi, Some(Abi::Linux)) {
        return Err("launch arguments currently require a Linux executable");
    }
    if abi.is_none() && !matches!(file.data.get(..4), Some(b"PK\x03\x04" | b"dex\n")) {
        return Err("unsupported executable format");
    }
    println!("Running {}", file.name);
    let exit = match abi {
        Some(abi) => native::run(
            file.data,
            abi,
            file.name,
            arguments,
            media,
            #[cfg(feature = "desktop")]
            network,
            #[cfg(feature = "desktop")]
            foreground,
        )?,
        None => android::run(file.data)?,
    };
    println!("{} exited with {}", file.name, exit);
    Ok(())
}

fn dump_hex(data: &[u8]) {
    for (index, chunk) in data[..data.len().min(128)].chunks(16).enumerate() {
        print!("{:04x} ", index * 16);
        for byte in chunk {
            print!(" {:02x}", byte);
        }
        println!();
    }
}

fn execute(
    media: Option<&Media<'_>>,
    line: &str,
    #[cfg(feature = "desktop")] mut network: Option<&mut network::Network<'_>>,
) -> Result<()> {
    let (cmd, args) = line
        .split_once(' ')
        .map_or((line, ""), |(cmd, args)| (cmd, args.trim()));
    match cmd {
        "" => Ok(()),
        "help" => {
            println!("ls              List files on disk");
            println!("file NAME       Identify a file");
            println!("cat NAME        Display a printable text preview");
            println!("hex NAME        Display the first 128 bytes");
            println!("run NAME [ -- ARG ... ]  Execute a program");
            println!("demo            Run the four example programs");
            println!("halt            Stop the virtual machine");
            Ok(())
        }
        "halt" => {
            println!("System halted.");
            unsafe {
                console::outb(0xf4, 0x10);
            }
            halt()
        }
        #[cfg(feature = "desktop")]
        "file" | "cat" | "hex" if linux::session::Session::contains(args) => {
            let mut buffer = [0; 4096];
            let length = linux::session_preview(args, &mut buffer)?;
            let bytes = &buffer[..length.min(buffer.len())];
            match cmd {
                "file" => println!("{}: {} ({} bytes)", args, mime(bytes), length),
                "cat" => print_preview(bytes, length),
                _ => dump_hex(bytes),
            }
            Ok(())
        }
        "ls" | "demo" | "file" | "cat" | "hex" | "run" => {
            let media = media.ok_or("file archive unavailable")?;
            match cmd {
                "ls" => {
                    for file in media.files() {
                        let file = file?;
                        println!("{:>9}  {}", file.data.len(), file.name);
                    }
                }
                "demo" => {
                    for name in DEMOS {
                        if let Err(error) = media.find(name).and_then(|file| {
                            run(
                                file,
                                "",
                                Some(media),
                                #[cfg(feature = "desktop")]
                                network.as_deref_mut(),
                            )
                        }) {
                            println!("{}: {}", name, error);
                        }
                    }
                }
                _ => {
                    if args.is_empty() {
                        return Err("specify a filename");
                    }
                    let (name, arguments) = if cmd == "run" {
                        args.split_once(" -- ").unwrap_or((args, ""))
                    } else {
                        (args, "")
                    };
                    let file = media.find(name.trim_end())?;
                    match cmd {
                        "file" => println!(
                            "{}: {} ({} bytes)",
                            file.name,
                            mime(file.data),
                            file.data.len()
                        ),
                        "cat" => print_preview(&file.data[..file.data.len().min(4096)], file.data.len()),
                        "hex" => dump_hex(file.data),
                        "run" => run(
                            file,
                            arguments,
                            Some(media),
                            #[cfg(feature = "desktop")]
                            network,
                        )?,
                        _ => unreachable!(),
                    }
                }
            }
            Ok(())
        }
        _ => Err("unknown command, type help"),
    }
}

fn print_preview(bytes: &[u8], length: usize) {
    console::safe_text(bytes);
    if !bytes.ends_with(b"\n") || bytes.len() < length {
        println!();
    }
    if bytes.len() < length {
        println!("[first 4096 bytes]");
    }
}

pub fn halt() -> ! {
    loop {
        unsafe {
            asm!("cli", "hlt", options(nomem, nostack));
        }
    }
}

#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    println!("Kernel panic: {}", info);
    halt()
}
