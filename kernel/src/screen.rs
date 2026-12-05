use crate::{
    handoff::{BootInfo, BACK_BUFFER_BYTES},
    memory::DIRECT,
};
use core::{fmt, ptr, slice};

pub const CAPTION: Font = Font(include_bytes!("../assets/caption.font"));
pub const BODY: Font = Font(include_bytes!("../assets/body.font"));
pub const BUTTON: Font = Font(include_bytes!("../assets/button.font"));
pub const TITLE: Font = Font(include_bytes!("../assets/title.font"));
pub const HEADING: Font = Font(include_bytes!("../assets/heading.font"));
pub const HERO: Font = Font(include_bytes!("../assets/hero.font"));
pub const MONO: Font = Font(include_bytes!("../assets/mono.font"));
const ART: &[u8; 640 * 360 * 2] = include_bytes!("../assets/bloodviolet.rgb565");
const FLOWER: &[u8; 32 * 32 * 4] = include_bytes!("../assets/violet-flower.rgba");

#[derive(Clone, Copy)]
pub struct Font(&'static [u8]);

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub const fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x, y, w, h }
    }
    pub fn right(self) -> i32 {
        self.x + self.w
    }
    pub fn bottom(self) -> i32 {
        self.y + self.h
    }
    pub fn inset(self, size: i32) -> Self {
        Self::new(
            self.x + size,
            self.y + size,
            self.w - 2 * size,
            self.h - 2 * size,
        )
    }
    pub fn contains(self, x: i32, y: i32) -> bool {
        x >= self.x && x < self.right() && y >= self.y && y < self.bottom()
    }
}

pub struct Text<const N: usize> {
    data: [u8; N],
    len: usize,
}

impl<const N: usize> Text<N> {
    pub fn new() -> Self {
        Self {
            data: [0; N],
            len: 0,
        }
    }
    pub fn bytes(&self) -> &[u8] {
        &self.data[..self.len]
    }
}

impl<const N: usize> fmt::Write for Text<N> {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        let count = text.len().min(N - self.len);
        self.data[self.len..self.len + count].copy_from_slice(&text.as_bytes()[..count]);
        self.len += count;
        Ok(())
    }
}

// Only the bootstrap CPU writes the validated firmware framebuffer. The shell
// suspends its drawing while a foreground application holds this handle.
#[derive(Clone, Copy)]
pub(crate) struct Scanout {
    pub width: usize,
    pub height: usize,
    front: *mut u32,
    stride: usize,
    masks: [u32; 3],
}

impl Scanout {
    pub fn byte_len(self) -> usize {
        self.width * self.height * 4
    }

    pub fn write_row(self, x: usize, y: usize, pixels: impl ExactSizeIterator<Item = u32>) {
        assert!(y < self.height && x <= self.width && pixels.len() <= self.width - x);
        let start = y * self.stride + x;
        for (offset, rgb) in pixels.enumerate() {
            unsafe { ptr::write_volatile(self.front.add(start + offset), encode(rgb, self.masks)) };
        }
    }
}

pub struct Screen<'a> {
    pub width: i32,
    pub height: i32,
    pixels: &'a mut [u32],
    front: *mut u32,
    stride: usize,
    masks: [u32; 3],
}

impl<'a> Screen<'a> {
    pub fn new(info: &'a BootInfo) -> Option<Self> {
        let display = info.display;
        let width = display.width as usize;
        let height = display.height as usize;
        let stride = display.stride as usize;
        let area = width.checked_mul(height)?;
        if width < 800
            || height < 600
            || area > BACK_BUFFER_BYTES / 4
            || stride < width
            || stride.checked_mul(height)?.checked_mul(4)? > display.length
            || display.address % 4 != 0
        {
            return None;
        }
        let front = DIRECT.checked_add(display.address)? as *mut u32;
        let pixels = unsafe { slice::from_raw_parts_mut(info.back_buffer as *mut u32, area) };
        Some(Self {
            width: width as i32,
            height: height as i32,
            pixels,
            front,
            stride,
            masks: [display.red, display.green, display.blue],
        })
    }

    pub(crate) fn scanout(&self) -> Scanout {
        Scanout {
            width: self.width as usize,
            height: self.height as usize,
            front: self.front,
            stride: self.stride,
            masks: self.masks,
        }
    }

    fn span(&mut self, x: i32, end: i32, y: i32, color: u32) {
        if y < 0 || y >= self.height {
            return;
        }
        let x = x.max(0);
        let end = end.min(self.width);
        if x < end {
            let row = y as usize * self.width as usize;
            self.pixels[row + x as usize..row + end as usize].fill(color);
        }
    }

    pub fn fill(&mut self, rect: Rect, color: u32) {
        for y in rect.y.max(0)..rect.bottom().min(self.height) {
            self.span(rect.x, rect.right(), y, color);
        }
    }

    pub fn rounded(&mut self, rect: Rect, radius: i32, color: u32) {
        let radius = radius.min(rect.h / 2).min(rect.w / 2).max(0);
        for y in rect.y.max(0)..rect.bottom().min(self.height) {
            let edge = (y - rect.y).min(rect.bottom() - 1 - y);
            let mut inset = 0;
            if edge < radius {
                let dy = radius - 1 - edge;
                while (radius - 1 - inset) * (radius - 1 - inset) + dy * dy > radius * radius {
                    inset += 1;
                }
            }
            self.span(rect.x + inset, rect.right() - inset, y, color);
        }
    }

    pub fn card(&mut self, rect: Rect, radius: i32, color: u32, stroke: u32) {
        self.rounded(rect, radius, stroke);
        self.rounded(rect.inset(1), (radius - 1).max(0), color);
    }

    fn pixel(&mut self, x: i32, y: i32, color: u32, alpha: u32) {
        if (0..self.width).contains(&x) && (0..self.height).contains(&y) && alpha != 0 {
            let destination = &mut self.pixels[y as usize * self.width as usize + x as usize];
            *destination = if alpha == 255 {
                color
            } else {
                blend(color, *destination, alpha)
            };
        }
    }

    pub fn line(&mut self, mut x: i32, mut y: i32, a: i32, b: i32, color: u32) {
        let dx = (a - x).abs();
        let dy = -(b - y).abs();
        let sx = if x < a { 1 } else { -1 };
        let sy = if y < b { 1 } else { -1 };
        let mut err = dx + dy;
        loop {
            self.pixel(x, y, color, 255);
            if x == a && y == b {
                break;
            }
            let test = 2 * err;
            if test >= dy {
                err += dy;
                x += sx;
            }
            if test <= dx {
                err += dx;
                y += sy;
            }
        }
    }

    pub fn text(&mut self, x: i32, y: i32, right: i32, font: Font, color: u32, data: &[u8]) {
        let asset = font.0;
        let mut pen = x * 16;
        let baseline = y + i32::from(asset[0]);
        for &byte in data {
            let byte = if (32..=126).contains(&byte) {
                byte
            } else {
                b'?'
            };
            let at = 2 + (byte - 32) as usize * 10;
            let width = i32::from(asset[at]);
            let height = i32::from(asset[at + 1]);
            let left = pen / 16 + i32::from(asset[at + 2] as i8);
            let top = baseline + i32::from(asset[at + 3] as i8);
            let advance = u16::from_le_bytes([asset[at + 4], asset[at + 5]]);
            if left >= right {
                break;
            }
            let offset =
                u32::from_le_bytes(asset[at + 6..at + 10].try_into().unwrap()) as usize + 952;
            for gy in 0..height {
                for gx in 0..width.min(right - left) {
                    let alpha = asset[offset + (gy * width + gx) as usize];
                    self.pixel(left + gx, top + gy, color, u32::from(alpha));
                }
            }
            pen += i32::from(advance);
        }
    }

    pub fn art(&mut self, rect: Rect, scrim: bool) {
        if rect.w <= 0 || rect.h <= 0 {
            return;
        }
        let width = self.width as usize;
        let sample_w = (rect.w * 360 / rect.h).clamp(1, 640);
        let sample_h = (rect.h * 640 / rect.w).clamp(1, 360);
        for y in rect.y.max(0)..rect.bottom().min(self.height) {
            let ay = (360 - sample_h) / 2 + (y - rect.y) * sample_h / rect.h;
            for x in rect.x.max(0)..rect.right().min(self.width) {
                let ax = (640 - sample_w) / 2 + (x - rect.x) * sample_w / rect.w;
                let at = (ay * 640 + ax) as usize * 2;
                let pixel = u16::from_le_bytes([ART[at], ART[at + 1]]);
                let pixel = u32::from(pixel);
                let color = (pixel & 0xf800) << 8 | (pixel & 0x07e0) << 5 | (pixel & 31) << 3;
                let value = if scrim {
                    let opacity = ((x - rect.x) * 360 / rect.w - 98).clamp(48, 255) as u32;
                    blend(color, 0x1c0b26, opacity)
                } else {
                    color
                };
                self.pixels[y as usize * width + x as usize] = value;
            }
        }
    }

    pub fn flower(&mut self, x: i32, y: i32, size: i32) {
        for dy in 0..size {
            for dx in 0..size {
                let at = ((dy * 32 / size * 32 + dx * 32 / size) * 4) as usize;
                let [r, g, b, alpha] = FLOWER[at..at + 4].try_into().unwrap();
                let color = u32::from(r) << 16 | u32::from(g) << 8 | u32::from(b);
                self.pixel(x + dx, y + dy, color, u32::from(alpha));
            }
        }
    }

    pub fn present(&self) {
        for y in 0..self.height as usize {
            let row = &self.pixels[y * self.width as usize..][..self.width as usize];
            let output = unsafe { self.front.add(y * self.stride) };
            if self.masks == [0xff0000, 0xff00, 0xff] {
                unsafe {
                    ptr::copy_nonoverlapping(row.as_ptr(), output, row.len());
                }
            } else {
                for (x, &rgb) in row.iter().enumerate() {
                    unsafe {
                        ptr::write_volatile(output.add(x), encode(rgb, self.masks));
                    }
                }
            }
        }
    }

    pub fn cursor(&self, x: i32, y: i32, erase: bool) {
        const SHAPE: [&[u8]; 18] = [
            b"1",
            b"11",
            b"121",
            b"1221",
            b"12221",
            b"122221",
            b"1222221",
            b"12222221",
            b"122222221",
            b"1222222221",
            b"1222221111",
            b"122121",
            b"121 121",
            b"11  121",
            b"1    121",
            b"     121",
            b"      11",
            b"      1",
        ];
        for (dy, row) in SHAPE.iter().enumerate() {
            let sy = y + dy as i32;
            if !(0..self.height).contains(&sy) {
                continue;
            }
            for (dx, &value) in row.iter().enumerate() {
                let sx = x + dx as i32;
                if value == b' ' || !(0..self.width).contains(&sx) {
                    continue;
                }
                let rgb = if erase {
                    self.pixels[sy as usize * self.width as usize + sx as usize]
                } else if value == b'1' {
                    0x19091f
                } else {
                    0xffeaff
                };
                unsafe {
                    ptr::write_volatile(
                        self.front.add(sy as usize * self.stride + sx as usize),
                        encode(rgb, self.masks),
                    );
                }
            }
        }
    }
}

fn blend(fore: u32, back: u32, alpha: u32) -> u32 {
    let inverse = 255 - alpha;
    let rb = ((fore & 0xff00ff) * alpha + (back & 0xff00ff) * inverse) >> 8;
    let g = ((fore & 0x00ff00) * alpha + (back & 0x00ff00) * inverse) >> 8;
    rb & 0xff00ff | g & 0x00ff00
}

fn encode(pixel: u32, masks: [u32; 3]) -> u32 {
    if masks == [0xff0000, 0xff00, 0xff] {
        return pixel;
    }
    if masks == [0xff, 0xff00, 0xff0000] {
        return ((pixel & 255) << 16) | (pixel & 0xff00) | (pixel >> 16);
    }
    let channel = |value: u32, mask: u32| {
        if mask == 0 {
            return 0;
        }
        let shift = mask.trailing_zeros();
        ((((u64::from(value & 255) * u64::from(mask >> shift) + 127) / 255) as u32) << shift) & mask
    };
    channel(pixel >> 16, masks[0]) | channel(pixel >> 8, masks[1]) | channel(pixel, masks[2])
}
