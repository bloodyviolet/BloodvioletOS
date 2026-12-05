//! Native foreground input device shared by the kernel and desktop compositor.
pub const PATH: &str = "/dev/bv-input";
pub const GET_CAPABILITIES: u64 = 0x8004_4200;
pub const KEYBOARD: u32 = 1;
pub const POINTER: u32 = 2;
pub const EVENT_BYTES: usize = 16;

#[derive(Clone, Copy)]
pub enum InputEvent {
    Key { code: u16, pressed: bool },
    Pointer { dx: i32, dy: i32, buttons: u8 },
}

impl InputEvent {
    #[allow(dead_code)]
    pub fn encode(self) -> [u8; EVENT_BYTES] {
        let mut bytes = [0; EVENT_BYTES];
        match self {
            Self::Key { code, pressed } => {
                bytes[0] = 1;
                bytes[1] = u8::from(pressed);
                bytes[2..4].copy_from_slice(&code.to_le_bytes());
            }
            Self::Pointer { dx, dy, buttons } => {
                bytes[0] = 2;
                bytes[1] = buttons;
                bytes[4..8].copy_from_slice(&dx.to_le_bytes());
                bytes[8..12].copy_from_slice(&dy.to_le_bytes());
            }
        }
        bytes
    }

    #[allow(dead_code)]
    pub fn decode(bytes: [u8; EVENT_BYTES]) -> Option<Self> {
        match bytes[0] {
            1 => Some(Self::Key {
                code: u16::from_le_bytes([bytes[2], bytes[3]]),
                pressed: bytes[1] != 0,
            }),
            2 => Some(Self::Pointer {
                dx: i32::from_le_bytes(bytes[4..8].try_into().unwrap()),
                dy: i32::from_le_bytes(bytes[8..12].try_into().unwrap()),
                buttons: bytes[1],
            }),
            _ => None,
        }
    }
}
