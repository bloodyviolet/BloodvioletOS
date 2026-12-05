use core::{
    arch::asm,
    fmt::{self, Write},
};

pub unsafe fn outb(port: u16, value: u8) {
    asm!("out dx, al", in("dx") port, in("al") value, options(nomem, nostack, preserves_flags));
}

pub unsafe fn inb(port: u16) -> u8 {
    let value;
    asm!("in al, dx", in("dx") port, out("al") value, options(nomem, nostack, preserves_flags));
    value
}

#[cfg(not(feature = "desktop"))]
pub unsafe fn inw(port: u16) -> u16 {
    let value;
    asm!("in ax, dx", in("dx") port, out("ax") value, options(nomem, nostack, preserves_flags));
    value
}

const COM: u16 = 0x3f8;
static mut SERIAL_PRESENT: bool = false;

pub fn init() {
    unsafe {
        outb(COM + 1, 0);
        outb(COM + 3, 0x80);
        outb(COM, 1);
        outb(COM + 1, 0);
        outb(COM + 3, 3);
        outb(COM + 2, 0xc7);
        outb(COM + 4, 0x0b);
        outb(COM + 7, 0x5a);
        SERIAL_PRESENT = inb(COM + 7) == 0x5a;
    }
}

fn send(byte: u8) {
    unsafe {
        if !SERIAL_PRESENT {
            return;
        }
        for _ in 0..65_536 {
            if inb(COM + 5) & 0x20 != 0 {
                outb(COM, byte);
                break;
            }
        }
    }
}

pub fn byte(byte: u8) {
    #[cfg(feature = "desktop")]
    log_byte(byte);
    if byte == b'\n' {
        send(b'\r');
    }
    send(byte);
}

pub fn read_byte() -> Option<u8> {
    unsafe {
        if SERIAL_PRESENT && inb(COM + 5) & 1 != 0 {
            return Some(inb(COM));
        }
    }
    None
}

#[cfg(not(feature = "desktop"))]
pub fn get() -> u8 {
    loop {
        if let Some(byte) = read_byte() {
            return byte;
        }
        core::hint::spin_loop();
    }
}

#[cfg(feature = "desktop")]
const LOG_ROWS: usize = 96;
#[cfg(feature = "desktop")]
const LOG_WIDTH: usize = 96;
#[cfg(feature = "desktop")]
struct Log {
    lines: [[u8; LOG_WIDTH]; LOG_ROWS],
    sizes: [usize; LOG_ROWS],
    line: usize,
    count: usize,
}
#[cfg(feature = "desktop")]
static mut LOG: Log = Log {
    lines: [[0; LOG_WIDTH]; LOG_ROWS],
    sizes: [0; LOG_ROWS],
    line: 0,
    count: 1,
};

#[cfg(feature = "desktop")]
fn log_byte(value: u8) {
    // Console runs on the bootstrap CPU with interrupts masked while it writes.
    let log = unsafe { &mut *(&raw mut LOG) };
    if value == b'\r' {
        return;
    }
    let is_space = value == b'\t';
    if value == b'\n' || log.sizes[log.line] == LOG_WIDTH {
        log.line = (log.line + 1) % LOG_ROWS;
        log.sizes[log.line] = 0;
        log.count = (log.count + 1).min(LOG_ROWS);
    }
    if value != b'\n' {
        let data = if is_space {
            b' '
        } else if value.is_ascii_graphic() || value == b' ' {
            value
        } else {
            b'.'
        };
        log.lines[log.line][log.sizes[log.line]] = data;
        log.sizes[log.line] += 1;
    }
}

#[cfg(feature = "desktop")]
pub fn recent_lines(visible: usize, scroll: usize, mut visit: impl FnMut(usize, &[u8])) {
    let log = unsafe { &*(&raw const LOG) };
    let usable = log
        .count
        .saturating_sub(usize::from(log.sizes[log.line] == 0));
    let end = usable.saturating_sub(scroll.min(usable.saturating_sub(1)));
    let start = (log.line + LOG_ROWS + 1 - log.count) % LOG_ROWS;
    for (row, index) in (end.saturating_sub(visible)..end).enumerate() {
        let index = (start + index) % LOG_ROWS;
        visit(row, &log.lines[index][..log.sizes[index]]);
    }
}

pub fn safe_byte(value: u8) {
    match value {
        b'\n' | b'\t' | b' '..=b'~' => byte(value),
        b'\r' => {}
        _ => byte(b'.'),
    }
}

pub fn safe_text(text: &[u8]) {
    for &value in text {
        safe_byte(value);
    }
}

struct Serial;
impl Write for Serial {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        for value in text.bytes() {
            byte(value);
        }
        Ok(())
    }
}

pub fn print(args: fmt::Arguments<'_>) {
    let _ = Serial.write_fmt(args);
}

macro_rules! print {
    ($($arg:tt)*) => { $crate::console::print(format_args!($($arg)*)) };
}
macro_rules! println {
    () => { print!("\n") };
    ($($arg:tt)*) => { $crate::console::print(format_args!("{}\n", format_args!($($arg)*))) };
}
