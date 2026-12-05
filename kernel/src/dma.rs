use core::ptr;

use crate::{bytes::Result, cpu, memory::DIRECT};

pub fn reg8(address: usize) -> u8 {
    unsafe { ptr::read_volatile(address as *const u8) }
}

pub fn reg16(address: usize) -> u16 {
    unsafe { ptr::read_volatile(address as *const u16) }
}

pub fn reg(address: usize) -> u32 {
    unsafe { ptr::read_volatile(address as *const u32) }
}

pub fn write(address: usize, value: u32) {
    unsafe {
        ptr::write_volatile(address as *mut u32, value);
    }
}

pub fn write8(address: usize, value: u8) {
    unsafe {
        ptr::write_volatile(address as *mut u8, value);
    }
}

pub fn write16(address: usize, value: u16) {
    unsafe {
        ptr::write_volatile(address as *mut u16, value);
    }
}

pub fn write_addr(address: usize, value: usize) {
    write(address, value as u32);
    write(address + 4, (value >> 32) as u32);
}

pub fn wait_ready(ticks: usize, mut check: impl FnMut() -> bool) -> bool {
    if cpu::timer_ready() {
        for _ in 0..ticks {
            if check() {
                return true;
            }
            cpu::idle();
        }
    } else {
        for _ in 0..1_500_000 {
            if check() {
                return true;
            }
            core::hint::spin_loop();
        }
    }
    check()
}

#[derive(Clone, Copy)]
pub struct Block {
    pub physical: usize,
}

impl Block {
    pub fn at(self) -> usize {
        DIRECT + self.physical
    }

    pub fn field(self, dword: usize, value: u32) {
        write(self.at() + dword * 4, value);
    }

    pub fn read(self, dword: usize) -> u32 {
        reg(self.at() + dword * 4)
    }

    pub fn address(self, index: usize, value: usize) {
        write_addr(self.at() + index * 8, value);
    }

    pub fn bytes(self, output: &mut [u8]) {
        for (index, byte) in output.iter_mut().enumerate() {
            *byte = unsafe { ptr::read_volatile((self.at() + index) as *const u8) };
        }
    }

    pub fn store(self, input: &[u8]) {
        unsafe {
            ptr::copy_nonoverlapping(input.as_ptr(), self.at() as *mut u8, input.len());
        }
    }

    pub fn clear(self, size: usize) {
        unsafe {
            ptr::write_bytes(self.at() as *mut u8, 0, size);
        }
    }
}

pub struct Dma {
    next: usize,
    limit: usize,
}

impl Dma {
    pub fn new(begin: usize, end: usize) -> Self {
        Self {
            next: begin,
            limit: end,
        }
    }

    pub fn take(&mut self, size: usize, align: usize) -> Result<Block> {
        let physical = (self.next + align - 1) & !(align - 1);
        let end = physical.checked_add(size).ok_or("DMA address overflow")?;
        if end > self.limit {
            return Err("DMA memory exhausted");
        }
        self.next = end;
        let block = Block { physical };
        block.clear(size);
        Ok(block)
    }
}
