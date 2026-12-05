//! Process-owned POSIX advisory ranges for files in the live session.
use super::{AGAIN, BAD_FD, FAULT, INVALID, Syscall, memory};

const READ: i16 = 0;
const WRITE: i16 = 1;
const UNLOCK: i16 = 2;
const TO_EOF: u64 = i64::MAX as u64 + 1;
const LIMIT: usize = 128;
const NO_LOCKS: u64 = 37;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum File {
    Archive(u64),
    Session(usize),
}

#[derive(Clone, Copy)]
pub(super) struct OpenFile {
    pub file: File,
    pub mode: u64,
    pub offset: usize,
    pub length: usize,
}

#[derive(Clone, Copy)]
struct Lock {
    file: File,
    owner: u32,
    kind: i16,
    start: u64,
    end: u64,
}

impl Lock {
    fn overlaps(self, other: Self) -> bool {
        self.start < other.end && other.start < self.end
    }
}

pub(super) struct Table([Option<Lock>; LIMIT]);

impl Table {
    pub const fn new() -> Self {
        Self([None; LIMIT])
    }

    pub fn close(&mut self, owner: u32, file: File) {
        for entry in &mut self.0 {
            if entry.is_some_and(|lock| lock.owner == owner && lock.file == file) {
                *entry = None;
            }
        }
    }

    pub fn exit(&mut self, owner: u32) {
        for entry in &mut self.0 {
            if entry.is_some_and(|lock| lock.owner == owner) {
                *entry = None;
            }
        }
    }

    pub fn fcntl(&mut self, open: OpenFile, owner: u32, operation: u64, address: u64) -> Syscall {
        let mut bytes = [0; 32];
        memory::user_read(address as usize, &mut bytes).map_err(|_| FAULT)?;
        let kind = i16::from_ne_bytes(bytes[..2].try_into().unwrap());
        if !matches!(kind, READ | WRITE | UNLOCK) {
            return Err(INVALID);
        }
        let origin = match i16::from_ne_bytes(bytes[2..4].try_into().unwrap()) {
            0 => 0,
            1 => open.offset as i64,
            2 => open.length as i64,
            _ => return Err(INVALID),
        };
        let start = i64::from_ne_bytes(bytes[8..16].try_into().unwrap());
        let start = origin
            .checked_add(start)
            .filter(|&start| start >= 0)
            .ok_or(INVALID)? as u64;
        let length = i64::from_ne_bytes(bytes[16..24].try_into().unwrap());
        let (start, end) = if length == 0 {
            (start, TO_EOF)
        } else if length < 0 {
            (start.checked_add_signed(length).ok_or(INVALID)?, start)
        } else {
            let end = start + length as u64;
            if end > TO_EOF {
                return Err(INVALID);
            }
            (start, end)
        };
        let lock = Lock {
            file: open.file,
            owner,
            kind,
            start,
            end,
        };
        let conflict = self
            .0
            .iter()
            .flatten()
            .copied()
            .filter(|other| {
                other.file == lock.file
                    && other.owner != owner
                    && other.overlaps(lock)
                    && (kind == WRITE || other.kind == WRITE)
            })
            .min_by_key(|other| other.start);
        if operation == 5 {
            // F_GETLK
            if kind == UNLOCK {
                return Err(INVALID);
            }
            if let Some(other) = conflict {
                bytes[..2].copy_from_slice(&other.kind.to_ne_bytes());
                bytes[2..4].copy_from_slice(&0i16.to_ne_bytes()); // SEEK_SET
                bytes[8..16].copy_from_slice(&other.start.to_ne_bytes());
                let length = if other.end == TO_EOF {
                    0
                } else {
                    other.end - other.start
                };
                bytes[16..24].copy_from_slice(&length.to_ne_bytes());
                bytes[24..28].copy_from_slice(&other.owner.to_ne_bytes());
                memory::user_write(address as usize, &bytes, true).map_err(|_| FAULT)?;
            } else {
                memory::user_write(address as usize, &UNLOCK.to_ne_bytes(), true)
                    .map_err(|_| FAULT)?;
            }
            return Ok(0);
        }
        if (kind == READ && open.mode == 1) || (kind == WRITE && open.mode == 0) {
            return Err(BAD_FD);
        }
        if kind != UNLOCK && conflict.is_some() {
            return Err(AGAIN);
        }

        // Stage the edit so table exhaustion cannot leave an owner with half a lock.
        let mut next = Self(self.0);
        let (mut left, mut right) = (None, None);
        for entry in &mut next.0 {
            let Some(previous) = *entry else { continue };
            if previous.owner != owner || previous.file != lock.file || !previous.overlaps(lock) {
                continue;
            }
            if previous.start < start {
                left = Some(Lock {
                    end: start,
                    ..previous
                });
            }
            if end < previous.end {
                right = Some(Lock {
                    start: end,
                    ..previous
                });
            }
            *entry = None;
        }
        for item in core::iter::once((kind != UNLOCK).then_some(lock))
            .chain([left, right])
            .flatten()
        {
            next.insert(item)?;
        }
        self.0 = next.0;
        Ok(0)
    }

    fn insert(&mut self, mut lock: Lock) -> Result<(), u64> {
        for entry in &mut self.0 {
            let Some(other) = *entry else { continue };
            if other.owner == lock.owner
                && other.file == lock.file
                && other.kind == lock.kind
                && other.start <= lock.end
                && lock.start <= other.end
            {
                lock.start = lock.start.min(other.start);
                lock.end = lock.end.max(other.end);
                *entry = None;
            }
        }
        *self
            .0
            .iter_mut()
            .find(|entry| entry.is_none())
            .ok_or(NO_LOCKS)? = Some(lock);
        Ok(())
    }
}
