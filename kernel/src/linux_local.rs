//! Unix-domain stream and sequenced-packet pairs for the Linux ABI.
use crate::memory::{self, SharedFrame, SharedFrames, PAGE};

use super::{net, write_user, Syscall, AGAIN, CLOEXEC, FAULT, INVALID, NONBLOCK, TOO_MANY_FILES};

// Each pair has at least one open object until its slot can be reused.
const PAIRS: usize = super::OPEN_OBJECTS;
const PIPE_BYTES: usize = PAGE;
const PACKET_BYTES: usize = 16 * PAGE;
const PACKETS: usize = 32;
pub(super) const STREAM: u64 = 1;
const SEQPACKET: u64 = 5;
const MSG_CTRUNC: u32 = 8;
const MSG_TRUNC: u64 = 0x20;
const MSG_PEEK: u64 = 2;
const MSG_DONTWAIT: u64 = 0x40;
const MSG_NOSIGNAL: u64 = 0x4000;
const IOV_MAX: usize = 32;
pub const MAX_RIGHTS: usize = 16;
pub const MSG_CMSG_CLOEXEC: u64 = 0x40000000;

#[derive(Clone, Copy)]
pub struct Rights {
    ids: [u16; MAX_RIGHTS],
    pub len: usize,
}

impl Rights {
    const EMPTY: Self = Self { ids: [0; MAX_RIGHTS], len: 0 };

    fn push(&mut self, object: usize) -> Result<(), u64> {
        let slot = self.ids.get_mut(self.len).ok_or(90u64)?; // EMSGSIZE
        *slot = object.try_into().map_err(|_| INVALID)?;
        self.len += 1;
        Ok(())
    }

    pub fn iter(self) -> impl Iterator<Item = usize> {
        self.ids.into_iter().take(self.len).map(usize::from)
    }
}

pub struct Received {
    pub amount: u64,
    pub rights: Rights,
    pub delivered: usize,
    pub consumed: bool,
}

struct Message {
    spans: [(usize, usize); IOV_MAX],
    length: usize,
    count: usize,
    control: usize,
    control_len: usize,
}

impl Message {
    fn load(address: usize, sending: bool) -> Result<Self, u64> {
        // Offsets from the Linux x86-64 msghdr ABI.
        let mut header = [0; 56];
        memory::user_read(address, &mut header).map_err(|_| FAULT)?;
        let field = |at| u64::from_ne_bytes(header[at..at + 8].try_into().unwrap()) as usize;
        if sending && field(0) != 0 && header[8..12] != [0; 4] {
            return Err(106); // EISCONN
        }
        Self::from_iovec(field(16), field(24), field(32), field(40))
    }

    fn rights(&self, mut resolve: impl FnMut(i32) -> Result<usize, u64>) -> Result<Rights, u64> {
        let mut rights = Rights::EMPTY;
        let mut control = [0; 256];
        if self.control_len > control.len() {
            return Err(90);
        }
        memory::user_read(self.control, &mut control[..self.control_len]).map_err(|_| FAULT)?;
        let mut offset = 0;
        while self.control_len - offset >= 16 {
            let header = &control[offset..self.control_len];
            let len = usize::from_ne_bytes(header[..8].try_into().unwrap());
            if !(16..=header.len()).contains(&len) {
                return Err(INVALID);
            }
            let level = i32::from_ne_bytes(header[8..12].try_into().unwrap());
            let kind = i32::from_ne_bytes(header[12..16].try_into().unwrap());
            match (level, kind) {
                (1, 1) if len % 4 == 0 => {
                    for bytes in header[16..len].chunks_exact(4) {
                        rights.push(resolve(i32::from_ne_bytes(bytes.try_into().unwrap()))?)?;
                    }
                }
                (1, 2) if len == 28 => {
                    let word = |index: usize| {
                        u32::from_ne_bytes(header[index..index + 4].try_into().unwrap())
                    };
                    if word(16) != super::pid() || word(20) != super::SESSION_UID || word(24) != super::SESSION_UID {
                        return Err(1);
                    }
                }
                _ => return Err(95),
            }
            offset += len.next_multiple_of(8).min(header.len());
        }
        if self.control_len != 0 && offset == 0 {
            return Err(INVALID);
        }
        Ok(rights)
    }

    fn from_iovec(
        address: usize,
        count: usize,
        control: usize,
        control_len: usize,
    ) -> Result<Self, u64> {
        if count > IOV_MAX {
            return Err(90); // EMSGSIZE
        }
        let mut entries = [0; IOV_MAX * 16];
        memory::user_read(address, &mut entries[..count * 16]).map_err(|_| FAULT)?;
        let mut spans = [(0, 0); IOV_MAX];
        let mut length = 0usize;
        for (span, bytes) in spans.iter_mut().zip(entries[..count * 16].chunks_exact(16)) {
            let pointer = usize::from_ne_bytes(bytes[..8].try_into().unwrap());
            let size = usize::from_ne_bytes(bytes[8..].try_into().unwrap());
            length = length
                .checked_add(size)
                .filter(|&total| total <= isize::MAX as usize)
                .ok_or(INVALID)?;
            *span = (pointer, size);
        }
        Ok(Self {
            spans,
            length,
            count,
            control,
            control_len,
        })
    }

    fn visit(
        &self,
        count: usize,
        mut visit: impl FnMut(usize, core::ops::Range<usize>) -> Result<(), u64>,
    ) -> Result<(), u64> {
        let mut offset = 0;
        for &(address, length) in &self.spans[..self.count] {
            let size = length.min(count - offset);
            if size != 0 {
                visit(address, offset..offset + size)?;
                offset += size;
            }
            if offset == count {
                break;
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub struct Endpoint {
    pair: usize,
    side: usize,
}

#[derive(Clone, Copy)]
struct Segment {
    length: usize,
    sender: u32,
    rights: Rights,
}

struct Queue {
    buffer: SharedFrames,
    capacity: usize,
    start: usize,
    len: usize,
    segments: [Segment; PACKETS],
    first: usize,
    count: usize,
}

impl Queue {
    const fn new() -> Self {
        Self {
            buffer: SharedFrames::new(),
            capacity: PIPE_BYTES,
            start: 0,
            len: 0,
            segments: [Segment { length: 0, sender: 0, rights: Rights::EMPTY }; PACKETS],
            first: 0,
            count: 0,
        }
    }

    fn stream_tail(&self, sender: u32, packet: bool) -> Option<usize> {
        if packet || self.count == 0 {
            return None;
        }
        let last = (self.first + self.count - 1) % PACKETS;
        (self.segments[last].sender == sender).then_some(last)
    }

    fn can_append(&self, sender: u32, packet: bool) -> bool {
        self.count < PACKETS || self.stream_tail(sender, packet).is_some()
    }

    fn remove_first(&mut self) {
        self.first = (self.first + 1) % PACKETS;
        self.count -= 1;
    }

    fn append(&mut self, data: &[u8], sender: u32, separate: bool, rights: Rights) {
        self.visit(self.start + self.len, data.len(), |frame, within, bytes| {
            frame.write(within, &data[bytes]);
        });
        self.len += data.len();
        if let Some(last) = self.stream_tail(sender, separate) {
            self.segments[last].length += data.len();
        } else {
            self.segments[(self.first + self.count) % PACKETS] = Segment {
                length: data.len(),
                sender,
                rights,
            };
            self.count += 1;
        }
    }

    fn active_slots(&self) -> impl Iterator<Item = usize> + use<> {
        let first = self.first;
        (0..self.count).map(move |offset| (first + offset) % PACKETS)
    }

    fn drain_rights(&mut self) -> [Rights; PACKETS] {
        let mut drained = [Rights::EMPTY; PACKETS];
        for index in self.active_slots() {
            drained[index] = core::mem::replace(&mut self.segments[index].rights, Rights::EMPTY);
        }
        drained
    }

    fn copy(&self, dest: &mut [u8]) {
        self.visit(self.start, dest.len(), |frame, within, bytes| {
            frame.read(within, &mut dest[bytes]);
        });
    }

    fn visit(
        &self,
        start: usize,
        length: usize,
        mut visit: impl FnMut(memory::SharedFrame, usize, core::ops::Range<usize>),
    ) {
        let mut copied = 0;
        while copied < length {
            let position = (start + copied) % self.capacity;
            let within = position % PAGE;
            let count = (PAGE - within).min(length - copied);
            visit(self.buffer.frame(position / PAGE), within, copied..copied + count);
            copied += count;
        }
    }

    fn discard(&mut self, amount: usize, packet: bool) {
        self.start = (self.start + amount) % self.capacity;
        self.len -= amount;
        if packet {
            self.remove_first();
        } else {
            let mut remaining = amount;
            while remaining != 0 {
                let segment = &mut self.segments[self.first];
                let taken = remaining.min(segment.length);
                remaining -= taken;
                segment.length -= taken;
                if segment.length == 0 {
                    self.remove_first();
                }
            }
        }
    }
}

struct End {
    live: bool,
    nonblocking: bool,
    read_open: bool,
    write_open: bool,
    kind: u64,
    passcred: bool,
    peer_pid: u32,
    rx: Queue,
}

impl End {
    const fn new() -> Self {
        Self {
            live: false,
            nonblocking: false,
            read_open: false,
            write_open: false,
            kind: STREAM,
            passcred: false,
            peer_pid: 0,
            rx: Queue::new(),
        }
    }

    fn attach(&mut self, nonblocking: bool, kind: u64, capacity: usize, buffer: SharedFrames, peer_pid: u32) {
        self.live = true;
        self.nonblocking = nonblocking;
        self.read_open = true;
        self.write_open = true;
        self.kind = kind;
        self.passcred = false;
        self.peer_pid = peer_pid;
        self.rx.buffer = buffer;
        self.rx.capacity = capacity;
        self.rx.start = 0;
        self.rx.len = 0;
        self.rx.first = 0;
        self.rx.count = 0;
    }
}

struct Pair(SharedFrame);

impl Pair {
    fn new() -> Result<Self, u64> {
        const _: () = assert!(size_of::<[End; 2]>() <= PAGE && PAGE % align_of::<End>() == 0);
        let pair = Self(SharedFrame::new().map_err(|_| super::NO_MEMORY)?);
        // The pair exclusively owns this frame for the lifetime of its ends.
        unsafe { pair.0.as_ptr().cast::<[End; 2]>().write([End::new(), End::new()]) };
        Ok(pair)
    }

    fn ends(&self) -> &[End; 2] {
        unsafe { &*self.0.as_ptr().cast::<[End; 2]>() }
    }

    fn ends_mut(&mut self) -> &mut [End; 2] {
        unsafe { &mut *self.0.as_ptr().cast::<[End; 2]>() }
    }
}

impl Drop for Pair {
    fn drop(&mut self) {
        unsafe { self.0.as_ptr().cast::<[End; 2]>().drop_in_place() };
        self.0.release();
    }
}

pub struct Local {
    pairs: [Option<Pair>; PAIRS],
}

impl Local {
    pub fn new() -> Self {
        Self { pairs: [const { None }; PAIRS] }
    }

    fn pair(&self, index: usize) -> &[End; 2] {
        self.pairs[index].as_ref().unwrap().ends()
    }

    fn pair_mut(&mut self, index: usize) -> &mut [End; 2] {
        self.pairs[index].as_mut().unwrap().ends_mut()
    }

    pub fn create(
        &mut self,
        fds: [usize; 2],
        family: u64,
        kind: u64,
        protocol: u64,
        address: u64,
    ) -> Result<[Endpoint; 2], u64> {
        if family != 1 {
            return Err(97); // EAFNOSUPPORT
        }
        let socket_type = kind & !(NONBLOCK | CLOEXEC);
        if !matches!(socket_type, STREAM | SEQPACKET) || protocol != 0 {
            return Err(93); // EPROTONOSUPPORT
        }
        let mut result = [0; 8];
        for (index, fd) in fds.iter().enumerate() {
            result[index * 4..index * 4 + 4].copy_from_slice(&(*fd as i32).to_ne_bytes());
        }
        memory::check_user(address as usize, result.len(), true).map_err(|_| FAULT)?;
        let ends = self.connect_pair(socket_type, [kind & NONBLOCK != 0; 2], [super::pid(); 2])?;
        if let Err(error) = write_user(address, &result) {
            for endpoint in ends {
                self.close(endpoint);
            }
            return Err(error);
        }
        Ok(ends)
    }

    pub(super) fn connect_pair(
        &mut self, socket_type: u64, nonblocking: [bool; 2], peer_pids: [u32; 2],
    ) -> Result<[Endpoint; 2], u64> {
        let pair = self.pairs.iter().position(Option::is_none).ok_or(TOO_MANY_FILES)?;
        let capacity = if socket_type == SEQPACKET { PACKET_BYTES } else { PIPE_BYTES };
        let mut buffers = [SharedFrames::new(), SharedFrames::new()];
        for buffer in &mut buffers {
            buffer.resize(capacity / PAGE).map_err(|_| super::NO_MEMORY)?;
        }
        let mut channel = Pair::new()?;
        for (side, (end, buffer)) in channel.ends_mut().iter_mut().zip(buffers).enumerate() {
            end.attach(nonblocking[side], socket_type, capacity, buffer, peer_pids[side]);
        }
        self.pairs[pair] = Some(channel);
        Ok([Endpoint { pair, side: 0 }, Endpoint { pair, side: 1 }])
    }

    pub fn close(&mut self, endpoint: Endpoint) -> [Rights; PACKETS] {
        let ends = self.pair_mut(endpoint.pair);
        let end = &mut ends[endpoint.side];
        end.live = false;
        end.read_open = false;
        end.write_open = false;
        let rights = end.rx.drain_rights();
        end.rx.buffer = SharedFrames::new();
        end.rx.len = 0;
        end.rx.count = 0;
        if !ends[1 - endpoint.side].live {
            self.pairs[endpoint.pair] = None;
        }
        rights
    }

    pub fn queued_rights(&self, endpoint: Endpoint) -> impl Iterator<Item = usize> + '_ {
        let queue = &self.pair(endpoint.pair)[endpoint.side].rx;
        queue.active_slots().flat_map(|index| queue.segments[index].rights.iter())
    }

    pub fn drain_rights(&mut self, endpoint: Endpoint) -> [Rights; PACKETS] {
        self.pair_mut(endpoint.pair)[endpoint.side].rx.drain_rights()
    }

    pub fn shutdown(&mut self, endpoint: Endpoint, how: u64) -> Syscall {
        let end = &mut self.pair_mut(endpoint.pair)[endpoint.side];
        match how {
            0 => end.read_open = false,
            1 => end.write_open = false,
            2 => {
                end.read_open = false;
                end.write_open = false;
            }
            _ => return Err(INVALID),
        }
        Ok(0)
    }

    pub fn nonblocking(&mut self, endpoint: Endpoint) -> &mut bool {
        &mut self.pair_mut(endpoint.pair)[endpoint.side].nonblocking
    }

    pub fn pipe_write(&mut self, endpoint: Endpoint, address: u64, length: u64) -> Syscall {
        self.pipe_write_with(endpoint, length as usize, |data| {
            memory::user_read(address as usize, data).map_err(|_| FAULT)
        })
    }

    pub fn pipe_writev(&mut self, endpoint: Endpoint, address: u64, count: u64) -> Syscall {
        if count > IOV_MAX as u64 {
            return Err(INVALID);
        }
        let vector = Message::from_iovec(address as usize, count as usize, 0, 0)?;
        self.pipe_write_with(endpoint, vector.length, |data| {
            vector.visit(data.len(), |pointer, range| {
                memory::user_read(pointer, &mut data[range]).map_err(|_| FAULT)
            })
        })
    }

    fn pipe_write_with(
        &mut self,
        endpoint: Endpoint,
        length: usize,
        fill: impl FnOnce(&mut [u8]) -> Result<(), u64>,
    ) -> Syscall {
        if length == 0 {
            return Ok(0);
        }
        let reader = &self.pair(endpoint.pair)[1 - endpoint.side];
        if reader.read_open
            && length <= PIPE_BYTES
            && length > PIPE_BYTES - reader.rx.len
        {
            return Err(AGAIN); // PIPE_BUF writes are atomic.
        }
        self.send_with(endpoint, length, 0, Rights::EMPTY, fill)
    }

    pub fn pipe_readiness(&self, endpoint: Endpoint, writing: bool, events: u16) -> u16 {
        let ends = self.pair(endpoint.pair);
        let peer = &ends[1 - endpoint.side];
        if writing {
            let out = if peer.rx.len < peer.rx.capacity && peer.rx.can_append(super::pid(), false) {
                events & net::OUT
            } else {
                0
            };
            out | if peer.live { 0 } else { 8 } // POLLERR
        } else {
            let input = if ends[endpoint.side].rx.len != 0 {
                events & net::IN
            } else {
                0
            };
            input | if peer.live { 0 } else { 16 } // POLLHUP
        }
    }

    pub fn setsockopt(
        &mut self,
        endpoint: Endpoint,
        level: u64,
        option: u64,
        value: u64,
        length: u64,
    ) -> Syscall {
        if (level, option) != (1, 16) {
            return Err(92);
        }
        if length < 4 {
            return Err(INVALID);
        }
        let mut bytes = [0; 4];
        memory::user_read(value as usize, &mut bytes).map_err(|_| FAULT)?;
        self.pair_mut(endpoint.pair)[endpoint.side].passcred = i32::from_ne_bytes(bytes) != 0;
        Ok(0)
    }

    pub fn getsockopt(
        &self,
        endpoint: Endpoint,
        level: u64,
        option: u64,
        output: u64,
        length: u64,
    ) -> Syscall {
        let end = &self.pair(endpoint.pair)[endpoint.side];
        if (level, option) == (1, 17) { // SO_PEERCRED
            let mut credentials = [0; 12];
            credentials[..4].copy_from_slice(&end.peer_pid.to_ne_bytes());
            credentials[4..8].copy_from_slice(&super::SESSION_UID.to_ne_bytes());
            credentials[8..].copy_from_slice(&super::SESSION_UID.to_ne_bytes());
            return write_option(output, length, &credentials);
        }
        let value: i32 = match (level, option) {
            (1, 3) => end.kind as i32, // SO_TYPE
            (1, 39) => 1,              // SO_DOMAIN
            (1, 16) => i32::from(end.passcred),
            (1, 7 | 8) => end.rx.capacity as i32, // SO_SNDBUF, SO_RCVBUF
            (1, 4 | 38) => 0,    // SO_ERROR, SO_PROTOCOL
            _ => return Err(92), // ENOPROTOOPT
        };
        write_option(output, length, &value.to_ne_bytes())
    }

    pub fn queued_bytes(&self, endpoint: Endpoint) -> i32 {
        self.pair(endpoint.pair)[endpoint.side].rx.len as i32
    }

    pub fn readiness(&self, endpoint: Endpoint, events: u16) -> u16 {
        const HUP: u16 = 16;
        const RDHUP: u16 = 0x2000;
        let end = &self.pair(endpoint.pair)[endpoint.side];
        let peer = &self.pair(endpoint.pair)[1 - endpoint.side];
        let eof = !end.read_open || !peer.write_open;
        let writable = !end.write_open
            || !peer.read_open
            || (peer.rx.len < peer.rx.capacity && peer.rx.can_append(super::pid(), end.kind == SEQPACKET));
        let mut ready = 0;
        if end.rx.count != 0 || eof {
            ready |= net::IN;
        }
        if writable {
            ready |= net::OUT;
        }
        if eof {
            ready |= RDHUP;
        }
        let hung_up = !peer.live || (!end.read_open && !end.write_open);
        (ready & events) | if hung_up { HUP } else { 0 }
    }

    pub fn send(&mut self, endpoint: Endpoint, address: u64, length: u64, flags: u64) -> Syscall {
        self.send_with(endpoint, length as usize, flags, Rights::EMPTY, |data| {
            memory::user_read(address as usize, data).map_err(|_| FAULT)
        })
    }

    pub fn send_message(
        &mut self,
        endpoint: Endpoint,
        address: u64,
        flags: u64,
        resolve: impl FnMut(i32) -> Result<usize, u64>,
    ) -> Result<(u64, Rights), u64> {
        let message = Message::load(address as usize, true)?;
        let rights = message.rights(resolve)?;
        let packet = self.pair(endpoint.pair)[endpoint.side].kind == SEQPACKET;
        // Linux ignores the receive-side close-on-exec flag on sendmsg.
        let count = self.send_with(endpoint, message.length, flags & !MSG_CMSG_CLOEXEC, rights, |data| {
            message.visit(data.len(), |pointer, range| {
                memory::user_read(pointer, &mut data[range]).map_err(|_| FAULT)
            })
        })?;
        Ok((count, if count == 0 && !packet { Rights::EMPTY } else { rights }))
    }

    fn send_with(
        &mut self,
        endpoint: Endpoint,
        length: usize,
        flags: u64,
        rights: Rights,
        fill: impl FnOnce(&mut [u8]) -> Result<(), u64>,
    ) -> Syscall {
        if flags & !(MSG_DONTWAIT | MSG_NOSIGNAL) != 0 {
            return Err(95);
        }
        let pair = self.pair_mut(endpoint.pair);
        if !pair[endpoint.side].write_open || !pair[1 - endpoint.side].read_open {
            return Err(32); // EPIPE
        }
        let packet = pair[endpoint.side].kind == SEQPACKET;
        if !packet && length == 0 {
            return Ok(0);
        }
        let rx = &mut pair[1 - endpoint.side].rx;
        if packet && length > rx.capacity {
            return Err(90);
        }
        let count = length.min(rx.capacity - rx.len);
        let sender = super::pid();
        let separate = packet || rights.len != 0;
        if (packet && count != length) || (!packet && count == 0) || !rx.can_append(sender, separate) {
            return Err(AGAIN);
        }
        let mut buffer = [0; PACKET_BYTES];
        fill(&mut buffer[..count])?;
        rx.append(&buffer[..count], sender, separate, rights);
        Ok(count as u64)
    }

    pub fn receive(
        &mut self,
        endpoint: Endpoint,
        address: u64,
        length: u64,
        flags: u64,
    ) -> Result<Received, u64> {
        self.receive_with(endpoint, length as usize, flags, |data, _, _, _| {
            write_user(address, data).map(|_| 0)
        })
    }

    pub fn receive_message(
        &mut self,
        endpoint: Endpoint,
        address: u64,
        flags: u64,
        targets: &[usize],
    ) -> Result<Received, u64> {
        let address = address as usize;
        let message = Message::load(address, false)?;
        self.receive_with(
            endpoint,
            message.length,
            flags & !MSG_CMSG_CLOEXEC,
            |data, full, credentials, rights| {
                let mut output_flags = (if full > data.len() {
                    MSG_TRUNC as u32
                } else {
                    0
                }) | (flags & MSG_CMSG_CLOEXEC) as u32;
                let mut control = [0; 32 + 16 + MAX_RIGHTS * 4];
                let mut control_len = 0;
                let capacity = if message.control == 0 { 0 } else { message.control_len };
                if let Some(sender) = credentials {
                    if capacity < 28 {
                        output_flags |= MSG_CTRUNC;
                    }
                    if capacity >= 16 {
                        control_len = capacity.min(32);
                        control[..8].copy_from_slice(&(capacity.min(28) as u64).to_ne_bytes());
                        control[8..12].copy_from_slice(&1i32.to_ne_bytes()); // SOL_SOCKET
                        control[12..16].copy_from_slice(&2i32.to_ne_bytes()); // SCM_CREDENTIALS
                        control[16..20].copy_from_slice(&sender.to_ne_bytes());
                        control[20..24].copy_from_slice(&super::SESSION_UID.to_ne_bytes());
                        control[24..28].copy_from_slice(&super::SESSION_UID.to_ne_bytes());
                    }
                }
                let room = capacity - control_len;
                let delivered = rights.len.min(targets.len()).min(room.saturating_sub(16) / 4);
                if delivered < rights.len {
                    output_flags |= MSG_CTRUNC;
                }
                if delivered != 0 {
                    let cmsg_size = 16 + delivered * 4;
                    let part = &mut control[control_len..control_len + cmsg_size];
                    part[..8].copy_from_slice(&cmsg_size.to_ne_bytes());
                    part[8..12].copy_from_slice(&1i32.to_ne_bytes()); // SOL_SOCKET
                    part[12..16].copy_from_slice(&1i32.to_ne_bytes()); // SCM_RIGHTS
                    for (&fd, word) in targets.iter().zip(part[16..].chunks_exact_mut(4)) {
                        word.copy_from_slice(&(fd as i32).to_ne_bytes());
                    }
                    control_len += cmsg_size.next_multiple_of(8).min(room);
                }
                let output_len = control_len.to_ne_bytes();
                let output_flags = output_flags.to_ne_bytes();
                let outputs: [(usize, &[u8]); 4] = [
                    (message.control, &control[..control_len]),
                    (address + 8, &[0; 4]),
                    (address + 40, &output_len),
                    (address + 48, &output_flags),
                ];
                // Validate every output before committing data or discarding a packet.
                message.visit(data.len(), |pointer, range| {
                    memory::user_write(pointer, &data[range], false).map_err(|_| FAULT)
                })?;
                for (pointer, bytes) in outputs {
                    memory::user_write(pointer, bytes, false).map_err(|_| FAULT)?;
                }
                message.visit(data.len(), |pointer, range| {
                    write_user(pointer as u64, &data[range]).map(|_| ())
                })?;
                for (pointer, bytes) in outputs {
                    write_user(pointer as u64, bytes)?;
                }
                Ok(delivered)
            },
        )
    }

    fn receive_with(
        &mut self,
        endpoint: Endpoint,
        length: usize,
        flags: u64,
        sink: impl FnOnce(&[u8], usize, Option<u32>, Rights) -> Result<usize, u64>,
    ) -> Result<Received, u64> {
        let pair = self.pair_mut(endpoint.pair);
        let peer_writes = pair[1 - endpoint.side].write_open;
        let end = &mut pair[endpoint.side];
        let packet = end.kind == SEQPACKET;
        let allowed = MSG_PEEK | MSG_DONTWAIT | if packet { MSG_TRUNC } else { 0 };
        if flags & !allowed != 0 {
            return Err(95);
        }
        if (!packet && length == 0) || end.rx.count == 0 {
            // No other thread can make an empty pair ready during this system call.
            if (packet || length != 0) && peer_writes && end.read_open {
                return Err(AGAIN);
            }
            sink(&[], 0, None, Rights::EMPTY)?;
            return Ok(Received { amount: 0, rights: Rights::EMPTY, delivered: 0, consumed: false });
        }
        let segment = end.rx.segments[end.rx.first];
        let full = if packet {
            segment.length
        } else if end.passcred
            || end.rx.active_slots().any(|index| end.rx.segments[index].rights.len != 0)
        {
            segment.length.min(length)
        } else {
            end.rx.len.min(length)
        };
        let count = full.min(length);
        let mut buffer = [0; PACKET_BYTES];
        end.rx.copy(&mut buffer[..count]);
        let rights = segment.rights;
        let delivered = sink(&buffer[..count], full, end.passcred.then_some(segment.sender), rights)?;
        let consumed = flags & MSG_PEEK == 0;
        if consumed {
            end.rx.segments[end.rx.first].rights = Rights::EMPTY;
            end.rx.discard(full, packet);
        }
        Ok(Received {
            amount: if flags & MSG_TRUNC != 0 { full } else { count } as u64,
            rights,
            delivered,
            consumed,
        })
    }
}


pub(super) fn write_option(output: u64, length: u64, value: &[u8]) -> Syscall {
    let mut capacity = [0; 4];
    memory::user_read(length as usize, &mut capacity).map_err(|_| FAULT)?;
    let count = u32::from_ne_bytes(capacity).min(value.len() as u32);
    memory::check_user(length as usize, capacity.len(), true).map_err(|_| FAULT)?;
    write_user(output, &value[..count as usize])?;
    write_user(length, &count.to_ne_bytes())
}
