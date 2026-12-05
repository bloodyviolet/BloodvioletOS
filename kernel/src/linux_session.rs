//! Writable files for the current live session. This namespace never writes to disk.
use super::{Syscall, ACCESS, FAULT, INVALID, NO_ENTRY};
use crate::memory::{self, FrameIndex, PAGE};

pub const HOME: &str = "/home/span";
pub(super) const NODES: usize = 128;
const CAPACITY: usize = FrameIndex::CAPACITY * PAGE;
const DIRECTORY: u32 = 0o040000;
const REGULAR: u32 = 0o100000;
const SOCKET: u32 = 0o140000;
const TYPE_MASK: u32 = 0o170000;
const IS_DIRECTORY: u64 = 21;
const NO_SPACE: u64 = 28;

struct Node {
    path: [u8; 256],
    path_len: usize,
    mode: u32,
    opens: usize,
    len: usize,
    data: FrameIndex,
}

impl Node {
    const EMPTY: Self = Self {
        path: [0; 256],
        path_len: 0,
        mode: 0,
        opens: 0,
        len: 0,
        data: FrameIndex::new(),
    };
}

pub struct Session {
    nodes: [Node; NODES],
}

impl Session {
    pub const fn new() -> Self {
        Self {
            nodes: [const { Node::EMPTY }; NODES],
        }
    }

    pub fn contains(path: &str) -> bool {
        path == HOME
            || path
                .strip_prefix(HOME)
                .is_some_and(|suffix| suffix.starts_with('/'))
    }

    fn find(&self, path: &str) -> Result<usize, u64> {
        self.nodes
            .iter()
            .position(|node| node.path_len != 0 && node.path[..node.path_len] == *path.as_bytes())
            .ok_or(NO_ENTRY)
    }

    fn validate_new_path(&self, path: &str) -> Result<(), u64> {
        if path.len() > 256 {
            return Err(36);
        }
        if path
            .split('/')
            .skip(1)
            .any(|component| matches!(component, "" | "." | ".."))
        {
            return Err(INVALID);
        }
        let (parent, _) = path.rsplit_once('/').ok_or(NO_ENTRY)?;
        if parent != HOME && self.nodes[self.find(parent)?].mode & TYPE_MASK != DIRECTORY {
            return Err(20); // ENOTDIR
        }
        Ok(())
    }

    fn create(&mut self, path: &str, mode: u32) -> Result<usize, u64> {
        self.validate_new_path(path)?;
        let index = self
            .nodes
            .iter()
            .position(|node| node.mode == 0)
            .ok_or(28u64)?;
        let node = &mut self.nodes[index];
        node.path[..path.len()].copy_from_slice(path.as_bytes());
        node.path_len = path.len();
        node.mode = mode;
        Ok(index)
    }

    pub fn mkdir(&mut self, path: &str, mode: u32) -> Syscall {
        if path == HOME || self.find(path).is_ok() {
            return Err(17);
        }
        self.create(path, DIRECTORY | (mode & 0o777))?;
        Ok(0)
    }

    pub fn bind_socket(&mut self, path: &str) -> Result<usize, u64> {
        if path == HOME || self.find(path).is_ok() {
            return Err(98); // EADDRINUSE
        }
        let index = self.create(path, SOCKET | 0o755)?;
        self.nodes[index].opens = 1;
        Ok(index)
    }

    pub fn socket_at(&self, path: &str) -> Result<usize, u64> {
        if path == HOME {
            return Err(111); // ECONNREFUSED
        }
        let index = self.find(path)?;
        if self.nodes[index].mode & TYPE_MASK != SOCKET {
            return Err(111);
        }
        Ok(index)
    }

    pub fn open(&mut self, path: &str, flags: u64, mode: u32) -> Result<usize, u64> {
        const CREATE: u64 = 0x40;
        const EXCLUSIVE: u64 = 0x80;
        const TRUNCATE: u64 = 0x200;
        if path == HOME {
            return Err(IS_DIRECTORY);
        }
        let index = match self.find(path) {
            Ok(_) if flags & (CREATE | EXCLUSIVE) == CREATE | EXCLUSIVE => return Err(17),
            Ok(index) => index,
            Err(_) if flags & CREATE != 0 => self.create(path, REGULAR | (mode & 0o777))?,
            Err(error) => return Err(error),
        };
        let node = &mut self.nodes[index];
        if node.mode & TYPE_MASK == DIRECTORY {
            return Err(IS_DIRECTORY);
        }
        if node.mode & TYPE_MASK == SOCKET {
            return Err(6); // ENXIO
        }
        if flags & TRUNCATE != 0 {
            self.resize(index, 0)?;
        }
        self.nodes[index].opens += 1;
        Ok(index)
    }

    pub fn close(&mut self, index: usize) {
        let node = &mut self.nodes[index];
        node.opens -= 1;
        if node.opens == 0 && node.path_len == 0 {
            *node = Node::EMPTY;
        }
    }

    fn detach(&mut self, index: usize) {
        let node = &mut self.nodes[index];
        if node.opens == 0 {
            *node = Node::EMPTY;
        } else {
            node.path_len = 0;
        }
    }

    pub fn unlink(&mut self, path: &str) -> Syscall {
        let index = self.file_at(path)?;
        self.detach(index);
        Ok(0)
    }

    pub fn rename(&mut self, source: &str, destination: &str) -> Syscall {
        let index = self.file_at(source)?;
        if source == destination {
            return Ok(0);
        }
        self.validate_new_path(destination)?;
        match self.file_at(destination) {
            Ok(target) => self.detach(target),
            Err(NO_ENTRY) => {}
            Err(error) => return Err(error),
        }
        let node = &mut self.nodes[index];
        node.path[..destination.len()].copy_from_slice(destination.as_bytes());
        node.path_len = destination.len();
        Ok(0)
    }

    fn file_at(&self, path: &str) -> Result<usize, u64> {
        if path == HOME {
            return Err(IS_DIRECTORY);
        }
        let index = self.find(path)?;
        if self.nodes[index].mode & TYPE_MASK == DIRECTORY {
            return Err(IS_DIRECTORY);
        }
        Ok(index)
    }

    pub fn links(&self, index: usize) -> u64 {
        u64::from(self.nodes[index].path_len != 0)
    }

    pub fn resize(&mut self, index: usize, length: usize) -> Result<(), u64> {
        if length > CAPACITY {
            return Err(27); // EFBIG
        }
        let node = &mut self.nodes[index];
        if length < node.len {
            node.data.discard_from(length.div_ceil(PAGE));
            let offset = length % PAGE;
            if offset != 0 {
                if let Some(frame) = node.data.get(length / PAGE) {
                    frame.write(offset, &[0; PAGE][offset..]);
                }
            }
        }
        node.len = length;
        Ok(())
    }

    pub fn stat_path(&self, path: &str) -> Result<(u64, u64, u32), u64> {
        if path == HOME {
            return Ok((2, 0, DIRECTORY | 0o700));
        }
        Ok(self.stat(self.find(path)?))
    }

    pub fn preview(&self, path: &str, buffer: &mut [u8]) -> Result<usize, u64> {
        if path == HOME {
            return Err(IS_DIRECTORY);
        }
        let node = &self.nodes[self.find(path)?];
        if node.mode & TYPE_MASK != REGULAR {
            return Err(6);
        }
        let length = node.len.min(buffer.len());
        let remaining = &mut buffer[..length];
        for (index, chunk) in remaining.chunks_mut(PAGE).enumerate() {
            if let Some(frame) = node.data.get(index) {
                frame.read(0, chunk);
            } else {
                chunk.fill(0);
            }
        }
        Ok(node.len)
    }

    pub fn stat(&self, index: usize) -> (u64, u64, u32) {
        let node = &self.nodes[index];
        (index as u64 + 3, node.len as u64, node.mode)
    }

    pub fn read(&self, index: usize, offset: usize, address: u64, count: usize) -> Syscall {
        let node = &self.nodes[index];
        let amount = node.len.saturating_sub(offset).min(count);
        memory::check_user(address as usize, amount, true).map_err(|_| FAULT)?;
        node.data.read_user(offset, address as usize, amount).map_err(|_| FAULT)?;
        Ok(amount as u64)
    }

    pub fn write(&mut self, index: usize, offset: usize, address: u64, count: usize) -> Syscall {
        if count == 0 {
            return Ok(0);
        }
        let amount = CAPACITY.saturating_sub(offset).min(count);
        if amount == 0 {
            return Err(27);
        } // EFBIG
        memory::check_user(address as usize, amount, false).map_err(|_| FAULT)?;
        let node = &mut self.nodes[index];
        let mut scratch = [0; PAGE];
        let mut written = 0;
        while written < amount {
            let position = offset + written;
            let within = position % PAGE;
            let length = (PAGE - within).min(amount - written);
            let bytes = &mut scratch[..length];
            memory::user_read(address as usize + written, bytes).map_err(|_| FAULT)?;
            match node.data.ensure(position / PAGE) {
                Ok(frame) => frame.write(within, bytes),
                Err(_) if written == 0 => return Err(NO_SPACE),
                Err(_) => break,
            }
            written += length;
        }
        node.len = node.len.max(offset + written);
        Ok(written as u64)
    }

    pub fn access(&self, path: &str, mode: u64) -> Syscall {
        if mode & !7 != 0 {
            return Err(INVALID);
        }
        let (_, _, permissions) = self.stat_path(path)?;
        if ((permissions >> 6) as u64) & mode != mode {
            return Err(ACCESS);
        }
        Ok(0)
    }
}
