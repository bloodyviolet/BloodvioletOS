//! Linux eventfd counters for the current process.
use super::{memory, net, write_user, Syscall, AGAIN, CLOEXEC, FAULT, INVALID, NONBLOCK};

#[derive(Clone, Copy)]
pub struct Event {
    counter: u64,
    semaphore: bool,
    pub nonblocking: bool,
}

impl Event {
    const MAX: u64 = u64::MAX - 1;

    pub fn new(value: u64, flags: u64) -> Result<Self, u64> {
        if flags & !(1 | NONBLOCK | CLOEXEC) != 0 {
            return Err(INVALID);
        }
        Ok(Self {
            counter: u64::from(value as u32),
            semaphore: flags & 1 != 0,
            nonblocking: flags & NONBLOCK != 0,
        })
    }

    pub fn read(&mut self, address: u64, size: u64) -> Syscall {
        if size < 8 {
            return Err(INVALID);
        }
        if self.counter == 0 {
            return Err(AGAIN);
        }
        let value = if self.semaphore { 1 } else { self.counter };
        write_user(address, &value.to_ne_bytes())?;
        self.counter -= value;
        Ok(8)
    }

    pub fn write(&mut self, address: u64, size: u64) -> Syscall {
        if size < 8 {
            return Err(INVALID);
        }
        let mut value = [0; 8];
        memory::user_read(address as usize, &mut value).map_err(|_| FAULT)?;
        let value = u64::from_ne_bytes(value);
        if value == u64::MAX {
            return Err(INVALID);
        }
        if value > Self::MAX - self.counter {
            return Err(AGAIN);
        }
        self.counter += value;
        Ok(8)
    }

    pub fn readiness(&self, events: u16) -> u16 {
        let input = if self.counter > 0 { net::IN } else { 0 };
        let output = if self.counter < Self::MAX {
            net::OUT
        } else {
            0
        };
        events & (input | output)
    }
}
