//! Anonymous, nonexecutable Linux memory files backed by refcounted frames.
use super::{ACCESS, FAULT, INVALID, NO_MEMORY, TOO_MANY_OPEN_OBJECTS};
use crate::memory::{self, Memory, Protection, SharedFrame, SharedFrames, PAGE};

const MFD_CLOEXEC: u64 = 1;
const MFD_ALLOW_SEALING: u64 = 2;
const MFD_NOEXEC_SEAL: u64 = 8;
const MFD_FLAGS: u64 = MFD_CLOEXEC | MFD_ALLOW_SEALING | MFD_NOEXEC_SEAL;
const SEAL: u64 = 1;
const SHRINK: u64 = 2;
const GROW: u64 = 4;
const WRITE: u64 = 8;
const FUTURE_WRITE: u64 = 16;
const EXEC: u64 = 32;
const SEALS: u64 = SEAL | SHRINK | GROW | WRITE | FUTURE_WRITE | EXEC;
const BUSY: u64 = 16;
const PERMISSION: u64 = 1;
const FILE_TOO_LARGE: u64 = 27;
const FILES: usize = 128;
const PAGES: usize = SharedFrames::CAPACITY;

pub struct Files {
    slots: [Option<File>; FILES],
}

impl Files {
    pub const fn new() -> Self {
        Self {
            slots: [const { None }; FILES],
        }
    }

    pub fn open(&mut self, flags: u64) -> Result<(usize, bool), u64> {
        if flags & !MFD_FLAGS != 0 {
            return Err(INVALID);
        }
        let slot = self.slots.iter().position(Option::is_none).ok_or(TOO_MANY_OPEN_OBJECTS)?;
        let seals = if flags & MFD_NOEXEC_SEAL != 0 {
            EXEC
        } else if flags & MFD_ALLOW_SEALING != 0 {
            0
        } else {
            SEAL
        };
        self.slots[slot] = Some(File {
            pages: SharedFrames::new(),
            size: 0,
            seals,
            opens: 1,
        });
        Ok((slot, flags & MFD_CLOEXEC != 0))
    }

    pub fn close(&mut self, slot: usize) {
        let file = self.file_mut(slot);
        file.opens -= 1;
        if file.opens == 0 {
            self.slots[slot] = None;
        }
    }

    pub fn retain(&mut self, slot: usize) {
        self.file_mut(slot).opens += 1;
    }

    pub fn file(&self, slot: usize) -> &File {
        self.slots[slot].as_ref().unwrap()
    }

    pub fn file_mut(&mut self, slot: usize) -> &mut File {
        self.slots[slot].as_mut().unwrap()
    }
}

pub struct File {
    pages: SharedFrames,
    pub size: usize,
    pub seals: u64,
    opens: usize,
}

impl File {
    pub fn resize(&mut self, size: usize) -> Result<(), u64> {
        if size > PAGES * PAGE {
            return Err(FILE_TOO_LARGE);
        }
        let old = self.size;
        let old_pages = old.div_ceil(PAGE);
        let new_pages = size.div_ceil(PAGE);
        if size < old {
            if self.seals & SHRINK != 0 {
                return Err(PERMISSION);
            }
            if self.pages.range(size / PAGE, old_pages).any(SharedFrame::mapped) {
                return Err(BUSY);
            }
            self.pages.resize(new_pages).map_err(|_| NO_MEMORY)?;
            if size % PAGE != 0 {
                self.pages.frame(size / PAGE).write(size % PAGE, &[0; PAGE][size % PAGE..]);
            }
        } else if size > old {
            if self.seals & GROW != 0 {
                return Err(PERMISSION);
            }
            self.pages.resize(new_pages).map_err(|_| NO_MEMORY)?;
            if old % PAGE != 0 {
                let count = (size - old).min(PAGE - old % PAGE);
                self.pages.frame(old / PAGE).write(old % PAGE, &[0; PAGE][..count]);
            }
        }
        self.size = size;
        Ok(())
    }

    pub fn seal(&mut self, flags: u64) -> Result<(), u64> {
        if flags & !SEALS != 0 {
            return Err(INVALID);
        }
        if self.seals & SEAL != 0 {
            return Err(PERMISSION);
        }
        if flags & WRITE != 0
            && self.seals & WRITE == 0
            && self.pages.range(0, self.size.div_ceil(PAGE)).any(SharedFrame::mapped)
        {
            return Err(BUSY);
        }
        self.seals |= flags;
        Ok(())
    }

    pub fn map(
        &self,
        memory: &mut Memory,
        address: usize,
        length: usize,
        offset: usize,
        protection: Protection,
        writable_fd: bool,
    ) -> Result<(), u64> {
        let end = offset.checked_add(length).ok_or(INVALID)?;
        if end / PAGE > self.size.div_ceil(PAGE) {
            return Err(INVALID);
        }
        let may_write = writable_fd && self.seals & (WRITE | FUTURE_WRITE) == 0;
        if protection.executable() || (protection.writable() && !writable_fd) {
            return Err(ACCESS);
        }
        if protection.writable() && !may_write {
            return Err(PERMISSION);
        }
        memory
            .map_shared(address, self.pages.range(offset / PAGE, end / PAGE), protection, may_write)
            .map_err(|_| NO_MEMORY)
    }

    pub fn read(&self, offset: usize, address: usize, length: usize) -> Result<usize, u64> {
        let count = length.min(self.size.saturating_sub(offset));
        memory::check_user(address, count, true).map_err(|_| FAULT)?;
        self.pages.read_user(offset, address, count).map_err(|_| FAULT)?;
        Ok(count)
    }

    pub fn write(&mut self, offset: usize, address: usize, length: usize) -> Result<usize, u64> {
        if length == 0 {
            return Ok(0);
        }
        if self.seals & (WRITE | FUTURE_WRITE) != 0 {
            return Err(PERMISSION);
        }
        let end = offset.checked_add(length).ok_or(FILE_TOO_LARGE)?;
        if end > PAGES * PAGE {
            return Err(FILE_TOO_LARGE);
        }
        memory::check_user(address, length, false).map_err(|_| FAULT)?;
        if end > self.size {
            self.resize(end)?;
        }
        self.pages.write_user(offset, address, length).map_err(|_| FAULT)?;
        Ok(length)
    }
}
