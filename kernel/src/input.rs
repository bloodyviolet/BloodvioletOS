use crate::console::{inb, outb};

#[path = "../../common/desktop_input.rs"]
pub mod device;
pub use device::InputEvent;

const STATUS: u16 = 0x64;
const DATA: u16 = 0x60;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Key {
    Text(u8),
    Enter,
    Backspace,
    Escape,
    Tab,
    Up,
    Down,
    Left,
    Right,
    Function(u8),
}

#[derive(Clone, Copy)]
pub enum Event {
    Key(Key),
    Pointer { dx: i32, dy: i32, left: bool },
}

pub struct Input {
    pub available: bool,
    pub pointer: bool,
    packet: [u8; 3],
    next: usize,
    shifts: u8,
    caps: bool,
    extended: bool,
    pause_tail: u8,
}

fn port_write(port: u16, value: u8) -> bool {
    for _ in 0..65_536 {
        if unsafe { inb(STATUS) } & 2 == 0 {
            unsafe {
                outb(port, value);
            }
            return true;
        }
    }
    false
}

fn read_response() -> Option<u8> {
    for _ in 0..65_536 {
        let status = unsafe { inb(STATUS) };
        if status != 0xff && status & 1 != 0 {
            return Some(unsafe { inb(DATA) });
        }
    }
    None
}

fn mouse_command(command: u8) -> bool {
    port_write(STATUS, 0xd4) && port_write(DATA, command) && read_response() == Some(0xfa)
}

impl Input {
    pub fn new() -> Self {
        let mut input = Self {
            available: false,
            pointer: false,
            packet: [0; 3],
            next: 0,
            shifts: 0,
            caps: false,
            extended: false,
            pause_tail: 0,
        };
        if unsafe { inb(STATUS) } == 0xff || !port_write(STATUS, 0xad) {
            return input;
        }
        port_write(STATUS, 0xa7);
        for _ in 0..64 {
            if unsafe { inb(STATUS) } & 1 == 0 {
                break;
            }
            unsafe {
                inb(DATA);
            }
        }
        if !port_write(STATUS, 0x20) {
            return input;
        }
        let Some(config) = read_response() else {
            return input;
        };
        if !port_write(STATUS, 0x60) || !port_write(DATA, (config & !3) | 0x40) {
            return input;
        }
        input.pointer = port_write(STATUS, 0xa8) && mouse_command(0xf6) && mouse_command(0xf4);
        input.available = port_write(STATUS, 0xae);
        input
    }

    pub fn poll(&mut self) -> Option<InputEvent> {
        if !self.available {
            return None;
        }
        for _ in 0..32 {
            let status = unsafe { inb(STATUS) };
            if status == 0xff || status & 1 == 0 {
                break;
            }
            let byte = unsafe { inb(DATA) };
            if status & 0x20 != 0 {
                if self.next == 0 && byte & 8 == 0 {
                    continue;
                }
                self.packet[self.next] = byte;
                self.next = (self.next + 1) % 3;
                if self.next != 0 {
                    continue;
                }
                let [flags, x, y] = self.packet;
                let delta = |value: u8, sign: u8| {
                    i32::from(value) - if flags & sign != 0 { 256 } else { 0 }
                };
                let (dx, dy) = if flags & 0xc0 == 0 {
                    (delta(x, 0x10), -delta(y, 0x20))
                } else {
                    (0, 0)
                };
                return Some(InputEvent::Pointer {
                    dx,
                    dy,
                    buttons: flags & 7,
                });
            }
            if let Some(event) = self.scan_key(byte) {
                return Some(event);
            }
        }
        None
    }

    fn scan_key(&mut self, byte: u8) -> Option<InputEvent> {
        if self.pause_tail != 0 {
            self.pause_tail -= 1;
            return None;
        }
        match byte {
            0xe0 => { self.extended = true; return None; }
            0xe1 => { self.extended = false; self.pause_tail = 5; return None; }
            _ => {}
        }
        let scan = byte & 0x7f;
        let code = if core::mem::take(&mut self.extended) {
            match scan {
                0x1c => 96, 0x1d => 97, 0x35 => 98, 0x37 => 99, 0x38 => 100,
                0x47 => 102, 0x48 => 103, 0x49 => 104, 0x4b => 105, 0x4d => 106,
                0x4f => 107, 0x50 => 108, 0x51 => 109, 0x52 => 110, 0x53 => 111,
                0x5b => 125, 0x5c => 126, 0x5d => 127,
                _ => return None,
            }
        } else if matches!(scan, 1..=83 | 86..=88) {
            u16::from(scan)
        } else {
            return None;
        };
        Some(InputEvent::Key { code, pressed: byte & 0x80 == 0 })
    }

    pub fn for_shell(&mut self, event: InputEvent) -> Option<Event> {
        match event {
            InputEvent::Key { code, pressed } => self.key(code, !pressed).map(Event::Key),
            InputEvent::Pointer { dx, dy, buttons } => Some(Event::Pointer {
                dx, dy, left: buttons & 1 != 0,
            }),
        }
    }

    fn key(&mut self, scan: u16, released: bool) -> Option<Key> {
        if matches!(scan, 0x2a | 0x36) {
            let mask = if scan == 0x2a { 1 } else { 2 };
            if released {
                self.shifts &= !mask;
            } else {
                self.shifts |= mask;
            }
            return None;
        }
        if released {
            return None;
        }
        if scan == 0x3a {
            self.caps = !self.caps;
            return None;
        }
        let modifier = self.shifts != 0;
        Some(match scan {
            0x01 => Key::Escape,
            0x0e => Key::Backspace,
            0x0f => Key::Tab,
            0x1c | 96 => Key::Enter,
            103 => Key::Up,
            105 => Key::Left,
            106 => Key::Right,
            108 => Key::Down,
            0x3b..=0x44 => Key::Function(scan as u8 - 0x3a),
            0x57..=0x58 => Key::Function(scan as u8 - 0x4c),
            scan => {
                let ascii = match scan {
                    0x02..=0x0d => {
                        let row = if modifier {
                            b"!@#$%^&*()_+"
                        } else {
                            b"1234567890-="
                        };
                        row[(scan - 2) as usize]
                    }
                    0x10..=0x1b => b"qwertyuiop[]"[(scan - 0x10) as usize],
                    0x1e..=0x29 => b"asdfghjkl;'\x60"[(scan - 0x1e) as usize],
                    0x2b => b'\\',
                    0x2c..=0x35 => b"zxcvbnm,./"[(scan - 0x2c) as usize],
                    0x39 => b' ',
                    _ => return None,
                };
                let ascii = if ascii.is_ascii_alphabetic() && (self.caps ^ modifier) {
                    ascii.to_ascii_uppercase()
                } else if modifier {
                    match ascii {
                        b'[' => b'{',
                        b']' => b'}',
                        b';' => b':',
                        b'\'' => b'"',
                        b'`' => b'~',
                        b'\\' => b'|',
                        b',' => b'<',
                        b'.' => b'>',
                        b'/' => b'?',
                        _ => ascii,
                    }
                } else {
                    ascii
                };
                Key::Text(ascii)
            }
        })
    }
}

pub struct Foreground<'a> {
    pub scanout: crate::screen::Scanout,
    input: &'a mut Input,
    usb: &'a mut crate::usb::Usb,
    pending: Option<InputEvent>,
}

impl<'a> Foreground<'a> {
    pub fn new(scanout: crate::screen::Scanout, input: &'a mut Input, usb: &'a mut crate::usb::Usb) -> Self {
        Self { scanout, input, usb, pending: None }
    }

    pub fn capabilities(&self) -> u32 {
        let keyboard = self.input.available || self.usb.keyboards != 0;
        let pointer = self.input.pointer || self.usb.pointers != 0;
        u32::from(keyboard) * device::KEYBOARD | u32::from(pointer) * device::POINTER
    }

    pub fn ready(&mut self) -> bool {
        if self.pending.is_none() {
            self.pending = self.input.poll().or_else(|| self.usb.poll());
        }
        self.pending.is_some()
    }

    pub fn read(&mut self, address: u64, length: u64) -> crate::linux::Syscall {
        use device::EVENT_BYTES;
        if length == 0 {
            return Ok(0);
        }
        if length < EVENT_BYTES as u64 {
            return Err(22); // EINVAL
        }
        if !self.ready() {
            return Err(11); // EAGAIN
        }
        let event = self.pending.unwrap();
        let bytes = event.encode();
        crate::linux::write_user(address, &bytes)?;
        self.pending = None;
        // Keep the shell's modifiers in step while the compositor owns input.
        self.input.for_shell(event);
        Ok(EVENT_BYTES as u64)
    }
}
