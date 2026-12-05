//! Pathname Unix stream listeners in the writable live session.
use super::{local, memory, session, Access, Descriptor, Object, Syscall, AGAIN, CLOEXEC, FAULT,
    INVALID, NONBLOCK, NO_ENTRY};

const ADDRESS_BYTES: usize = 110;
const BACKLOG: usize = 16;

#[derive(Clone, Copy)]
pub(super) struct Socket {
    pub nonblocking: bool,
    pub node: Option<usize>,
    backlog: usize,
    listening_pid: u32,
}

impl Socket {
    pub fn open(kind: u64, protocol: u64) -> Result<Self, u64> {
        if kind & !(NONBLOCK | CLOEXEC) != local::STREAM || protocol != 0 {
            return Err(93); // EPROTONOSUPPORT
        }
        Ok(Self { nonblocking: kind & NONBLOCK != 0, node: None, backlog: 0, listening_pid: 0 })
    }

    pub fn pending<'a>(&self, queues: &'a Queues) -> &'a [u16] {
        match self.node {
            Some(node) => queues.entries[node].objects(),
            None => &[],
        }
    }

    pub fn queued_bytes(&self) -> Result<i32, u64> {
        if self.backlog != 0 {
            return Err(INVALID);
        }
        Ok(0)
    }
}

struct Pending {
    objects: [u16; BACKLOG],
    count: usize,
}

impl Pending {
    const EMPTY: Self = Self { objects: [0; BACKLOG], count: 0 };

    fn objects(&self) -> &[u16] {
        &self.objects[..self.count]
    }

    fn push(&mut self, object: usize) {
        self.objects[self.count] = object.try_into().unwrap();
        self.count += 1;
    }

    fn pop(&mut self) -> Option<usize> {
        let first = usize::from(*self.objects().first()?);
        self.objects.copy_within(1..self.count, 0);
        self.count -= 1;
        Some(first)
    }
}

pub(super) struct Queues {
    entries: [Pending; session::NODES],
}

impl Queues {
    pub const fn new() -> Self {
        Self { entries: [const { Pending::EMPTY }; session::NODES] }
    }

    pub fn pop(&mut self, node: usize) -> Option<usize> {
        self.entries[node].pop()
    }
}

impl Access<'_, '_, '_, '_> {
    fn unix_socket(&mut self, fd: u64) -> Result<&mut Socket, u64> {
        let descriptor = self.descriptor(fd)?;
        let Object::Unix(socket) = &mut self.io.objects[descriptor.object].as_mut().unwrap().object else {
            unreachable!()
        };
        Ok(socket)
    }

    pub(super) fn unix_bind(&mut self, fd: u64, address: u64, length: u64) -> Syscall {
        if self.unix_socket(fd)?.node.is_some() {
            return Err(INVALID);
        }
        let mut buffer = [0; ADDRESS_BYTES];
        let path = read_address(address, length, &mut buffer)?;
        if !session::Session::contains(path) {
            return Err(30); // EROFS
        }
        let node = self.io.session.bind_socket(path)?;
        self.unix_socket(fd)?.node = Some(node);
        Ok(0)
    }

    pub(super) fn unix_listen(&mut self, fd: u64, backlog: i32) -> Syscall {
        let socket = self.unix_socket(fd)?;
        if socket.node.is_none() {
            return Err(INVALID);
        }
        // Even a zero backlog allows one waiting connection on Linux.
        socket.backlog = (backlog as u32 as usize).saturating_add(1).min(BACKLOG);
        socket.listening_pid = super::pid();
        Ok(0)
    }

    pub(super) fn unix_connect(&mut self, fd: u64, address: u64, length: u64) -> Syscall {
        let socket = *self.unix_socket(fd)?;
        if socket.node.is_some() {
            return Err(INVALID); // This path supports unbound clients.
        }
        let mut buffer = [0; ADDRESS_BYTES];
        let path = read_address(address, length, &mut buffer)?;
        if !session::Session::contains(path) {
            return Err(NO_ENTRY);
        }
        let node = self.io.session.socket_at(path)?;
        let listener = self.io.objects.iter().flatten().find_map(|entry| match entry.object {
            Object::Unix(socket) if socket.node == Some(node) && socket.backlog != 0 => Some(socket),
            _ => None,
        }).ok_or(111u64)?; // ECONNREFUSED
        if self.io.unix.entries[node].count >= listener.backlog {
            return Err(AGAIN);
        }
        let client = self.descriptor(fd)?;
        self.io.require_open_slots(1)?;
        let [left, right] = self.io.local.connect_pair(
            local::STREAM, [socket.nonblocking, false], [listener.listening_pid, super::pid()],
        )?;
        let server = self.io.open_object(Object::Local(right), false);
        self.io.objects[server.object].as_mut().unwrap().descriptors = 0;
        self.io.unix.entries[node].push(server.object);
        self.io.objects[client.object].as_mut().unwrap().object = Object::Local(left);
        Ok(0)
    }

    pub(super) fn unix_getsockopt(
        &mut self, fd: u64, level: u64, option: u64, address: u64, length: u64,
    ) -> Syscall {
        let socket = self.unix_socket(fd)?;
        let value: i32 = match (level, option) {
            (1, 3) => local::STREAM as i32, // SO_TYPE
            (1, 30) => i32::from(socket.backlog != 0), // SO_ACCEPTCONN
            (1, 39) => 1, // SO_DOMAIN
            (1, 4 | 38) => 0, // SO_ERROR, SO_PROTOCOL
            _ => return Err(92),
        };
        local::write_option(address, length, &value.to_ne_bytes())
    }

    pub(super) fn unix_accept(&mut self, fd: u64, address: u64, length: u64, flags: u64) -> Syscall {
        if flags & !(CLOEXEC | NONBLOCK) != 0 {
            return Err(INVALID);
        }
        let socket = *self.unix_socket(fd)?;
        let node = socket.node.filter(|_| socket.backlog != 0).ok_or(INVALID)?;
        if self.io.unix.entries[node].count == 0 {
            return Err(AGAIN);
        }
        let index = self.next_descriptor_slot()?;
        if address != 0 {
            write_unnamed_peer(address, length)?;
        }
        let object = self.io.unix.pop(node).unwrap();
        let entry = self.io.objects[object].as_mut().unwrap();
        let Object::Local(endpoint) = entry.object else { unreachable!() };
        *self.io.local.nonblocking(endpoint) = flags & NONBLOCK != 0;
        // The descriptor takes ownership of the pending reference.
        entry.descriptors += 1;
        self.process.descriptors[index] = Some(Descriptor { object, cloexec: flags & CLOEXEC != 0 });
        Ok(index as u64)
    }
}

fn read_address(address: u64, length: u64, buffer: &mut [u8; ADDRESS_BYTES]) -> Result<&str, u64> {
    if !(3..=ADDRESS_BYTES as u64).contains(&length) {
        return Err(INVALID);
    }
    memory::user_read(address as usize, &mut buffer[..length as usize]).map_err(|_| FAULT)?;
    if u16::from_ne_bytes([buffer[0], buffer[1]]) != 1 {
        return Err(97); // EAFNOSUPPORT
    }
    let path = &buffer[2..length as usize];
    let end = path.iter().position(|&byte| byte == 0).unwrap_or(path.len());
    let path = core::str::from_utf8(&path[..end]).map_err(|_| INVALID)?;
    if !path.starts_with('/') {
        return Err(95); // Relative and abstract addresses are outside this namespace.
    }
    Ok(path)
}

fn write_unnamed_peer(address: u64, length: u64) -> Result<(), u64> {
    let mut capacity = [0; 4];
    memory::user_read(length as usize, &mut capacity).map_err(|_| FAULT)?;
    let count = u32::from_ne_bytes(capacity).min(2) as usize;
    memory::check_user(length as usize, capacity.len(), true).map_err(|_| FAULT)?;
    memory::user_write(address as usize, &1u16.to_ne_bytes()[..count], true).map_err(|_| FAULT)?;
    memory::user_write(length as usize, &2u32.to_ne_bytes(), true).map_err(|_| FAULT)?;
    Ok(())
}
