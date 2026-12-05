//! Linux epoll sets keyed by descriptor number and open-object identity.
use super::{BAD_FD, FAULT, INVALID, TOO_MANY_OPEN_OBJECTS};
use crate::memory;

const SETS: usize = 24;
const WATCHES: usize = 64;
pub const EVENT_BYTES: usize = 12; // Packed Linux x86-64 epoll_event.
const ALWAYS: u16 = 0x018; // EPOLLERR and EPOLLHUP.
const READINESS: u32 = 0x201f; // IN, PRI, OUT, ERR, HUP and RDHUP.
const ONESHOT: u32 = 1 << 30;
const EDGE: u32 = 1 << 31;

pub struct Sets {
    entries: [Option<Set>; SETS],
    next_generation: u64,
}

#[derive(Clone, Copy)]
pub struct Handle {
    slot: usize,
    generation: u64,
}

impl Sets {
    pub const fn new() -> Self {
        Self {
            entries: [const { None }; SETS],
            next_generation: 1,
        }
    }

    pub fn create(&mut self) -> Result<Handle, u64> {
        let index = self.entries.iter().position(Option::is_none).ok_or(TOO_MANY_OPEN_OBJECTS)?;
        let generation = self.next_generation;
        self.next_generation = generation.checked_add(1).ok_or(TOO_MANY_OPEN_OBJECTS)?;
        self.entries[index] = Some(Set { watches: [None; WATCHES], cursor: 0, generation });
        Ok(Handle { slot: index, generation })
    }

    pub fn close(&mut self, handle: Handle) {
        self.entries[handle.slot] = None;
    }

    pub fn remove_object(&mut self, object: usize) {
        for set in self.entries.iter_mut().flatten() {
            for watch in &mut set.watches {
                if watch.is_some_and(|entry| entry.object == object) {
                    *watch = None;
                }
            }
        }
    }

    pub fn control(
        &mut self,
        handle: Handle,
        op: u64,
        fd: u64,
        object: usize,
        address: u64,
    ) -> Result<(), u64> {
        let set = self.entries[handle.slot].as_mut().ok_or(BAD_FD)?;
        let existing = set.watches.iter().position(|watch| {
            watch.is_some_and(|watch| watch.fd == fd && watch.object == object)
        });
        let slot = match op {
            1 if existing.is_some() => return Err(17), // EEXIST
            1 => set.watches.iter().position(Option::is_none).ok_or(28u64)?, // ENOSPC
            2 | 3 => existing.ok_or(2u64)?, // ENOENT
            _ => return Err(INVALID),
        };
        if op == 2 {
            set.watches[slot] = None;
        } else {
            let mut bytes = [0; EVENT_BYTES];
            memory::user_read(address as usize, &mut bytes).map_err(|_| FAULT)?;
            let events = u32::from_ne_bytes(bytes[..4].try_into().unwrap());
            if events & !(READINESS | ONESHOT | EDGE) != 0 {
                return Err(INVALID);
            }
            set.watches[slot] = Some(Watch {
                fd,
                object,
                mask: events,
                data: u64::from_ne_bytes(bytes[4..].try_into().unwrap()),
                sampled: 0,
                pending: 0,
                armed: true,
            });
        }
        Ok(())
    }

    pub fn refresh(&mut self, mut readiness: impl FnMut(usize, u16) -> u16) {
        for set in self.entries.iter_mut().flatten() {
            for watch in set.watches.iter_mut().flatten().filter(|watch| watch.armed) {
                let ready = readiness(watch.object, watch.mask as u16) & (watch.mask as u16 | ALWAYS);
                if watch.mask & EDGE != 0 {
                    // A queued edge is rechecked before delivery, as with level events.
                    watch.pending = (watch.pending | (ready & !watch.sampled)) & ready;
                } else {
                    watch.pending = ready;
                }
                watch.sampled = ready;
            }
        }
    }

    pub fn readable(&self, handle: Handle) -> bool {
        self.entries[handle.slot].as_ref().unwrap().watches.iter().flatten().any(|watch| watch.pending != 0)
    }

    pub fn collect(&mut self, handle: Handle, address: usize, max: usize) -> Result<u64, u64> {
        let set = self.entries[handle.slot].as_mut()
            .filter(|set| set.generation == handle.generation).ok_or(BAD_FD)?;
        let mut output = [0; EVENT_BYTES * WATCHES];
        let mut selected = [0; WATCHES];
        let mut count = 0;
        for offset in 0..WATCHES {
            let slot = (set.cursor + offset) % WATCHES;
            if let Some(watch) = set.watches[slot].filter(|watch| watch.pending != 0) {
                let start = count * EVENT_BYTES;
                output[start..start + 4].copy_from_slice(&u32::from(watch.pending).to_ne_bytes());
                output[start + 4..start + EVENT_BYTES].copy_from_slice(&watch.data.to_ne_bytes());
                selected[count] = slot;
                count += 1;
                if count == max {
                    break;
                }
            }
        }
        if count == 0 {
            return Ok(0);
        }
        memory::user_write(address, &output[..count * EVENT_BYTES], true).map_err(|_| FAULT)?;
        for &slot in &selected[..count] {
            let watch = set.watches[slot].as_mut().unwrap();
            if watch.mask & ONESHOT != 0 {
                watch.armed = false;
            }
            watch.pending = 0;
        }
        set.cursor = (selected[count - 1] + 1) % WATCHES;
        Ok(count as u64)
    }
}

struct Set {
    watches: [Option<Watch>; WATCHES],
    cursor: usize,
    generation: u64,
}

#[derive(Clone, Copy)]
struct Watch {
    fd: u64,
    object: usize,
    mask: u32,
    data: u64,
    sampled: u16,
    pending: u16,
    armed: bool,
}
