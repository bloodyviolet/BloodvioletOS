//! Linux IPv4 stream descriptors backed by the native Span TCP stack.
use core::net::{Ipv4Addr, SocketAddrV4};
use smoltcp::{socket::tcp::State, wire::{IpAddress, IpEndpoint}};

use crate::{
    cpu,
    dma::wait_ready,
    memory,
    network::{Network, APPLICATION_DATAGRAMS, APPLICATION_STREAMS},
};

use super::{Syscall, AGAIN, CLOEXEC, FAULT, INVALID, NONBLOCK};

#[path = "linux_udp.rs"]
mod udp;

pub const IN: u16 = 1;
pub const OUT: u16 = 4;
const ERR: u16 = 8;
const HUP: u16 = 16;
const RDHUP: u16 = 0x2000;

const PIPE: u64 = 32;
const FAMILY: u64 = 97;
const NO_NETWORK: u64 = 101;
const RESET: u64 = 104;
const IS_CONNECTED: u64 = 106;
const NOT_CONNECTED: u64 = 107;
const TIMEOUT: u64 = 110;
const REFUSED: u64 = 111;
const ALREADY: u64 = 114;
const IN_PROGRESS: u64 = 115;

const DONTWAIT: u64 = 0x40;
const NOSIGNAL: u64 = 0x4000;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Connection {
    Idle,
    Connecting,
    Open,
    Failed,
}

#[derive(Clone, Copy)]
struct Stream {
    nonblocking: bool,
    connection: Connection,
    error: u64,
    keepalive_idle: u32,
    keepalive_interval: u32,
    keepalive_probes: u32,
}

pub struct Streams<'n, 'buf> {
    net: Option<&'n mut Network<'buf>>,
    slots: [Option<Stream>; APPLICATION_STREAMS],
    datagrams: [Option<udp::Datagram>; APPLICATION_DATAGRAMS],
}

impl<'n, 'buf> Streams<'n, 'buf> {
    pub fn new(net: Option<&'n mut Network<'buf>>) -> Self {
        Self {
            net,
            slots: [None; APPLICATION_STREAMS],
            datagrams: [None; APPLICATION_DATAGRAMS],
        }
    }

    pub fn open(&mut self, family: u64, kind: u64, protocol: u64) -> Result<usize, u64> {
        if family != 2 {
            return Err(FAMILY);
        }
        if kind & !(NONBLOCK | CLOEXEC) != 1 || !matches!(protocol, 0 | 6) {
            return Err(93); // EPROTONOSUPPORT
        }
        let net = self.net.as_mut().ok_or(NO_NETWORK)?;
        net.poll();
        let index = self
            .slots
            .iter()
            .enumerate()
            .find(|(i, slot)| {
                slot.is_none()
                    && matches!(net.app_stream(*i).state(), State::Closed | State::TimeWait)
            })
            .map(|(index, _)| index)
            .ok_or(super::TOO_MANY_FILES)?;
        let socket = net.app_stream(index);
        socket.set_nagle_enabled(true);
        socket.set_keep_alive(None);
        socket.set_timeout(None);
        self.slots[index] = Some(Stream {
            nonblocking: kind & NONBLOCK != 0,
            connection: Connection::Idle,
            error: 0,
            keepalive_idle: 7200,
            keepalive_interval: 75,
            keepalive_probes: 9,
        });
        Ok(index)
    }

    pub fn pump(&mut self) {
        let Some(net) = self.net.as_mut() else { return };
        net.poll();
        for (index, stream) in self.slots.iter_mut().enumerate() {
            let Some(stream) = stream else { continue };
            let state = net.app_stream(index).state();
            match (stream.connection, state) {
                (Connection::Connecting, State::Established | State::CloseWait) => {
                    stream.connection = Connection::Open;
                }
                (Connection::Connecting, State::Closed) => {
                    stream.connection = Connection::Failed;
                    stream.error = REFUSED;
                }
                (Connection::Open, State::Closed) => {
                    stream.connection = Connection::Failed;
                    stream.error = RESET;
                }
                _ => {}
            }
        }
    }

    fn take_error(&mut self, index: usize) -> u64 {
        core::mem::take(&mut self.slots[index].as_mut().unwrap().error)
    }

    pub fn connect(&mut self, index: usize, address: u64, length: u64) -> Syscall {
        let destination = udp::destination(udp::read_address(address, length)?)?;
        self.pump();
        match self.slots[index].unwrap().connection {
            Connection::Connecting => return Err(ALREADY),
            Connection::Open => return Err(IS_CONNECTED),
            _ => {}
        }
        let net = self.net.as_mut().ok_or(NO_NETWORK)?;
        if !net.configured() {
            return Err(NO_NETWORK);
        }
        net.app_connect(index, destination)
            .map_err(|_| NO_NETWORK)?;
        let stream = self.slots[index].as_mut().unwrap();
        stream.connection = Connection::Connecting;
        stream.error = 0;
        if stream.nonblocking {
            self.pump();
            return Err(IN_PROGRESS);
        }
        if !cpu::timer_ready() {
            net.app_stream(index).abort();
            self.slots[index].as_mut().unwrap().connection = Connection::Idle;
            return Err(NO_NETWORK);
        }
        if !wait_ready(150, || {
            self.pump();
            self.slots[index].unwrap().connection != Connection::Connecting
        }) {
            self.net.as_mut().unwrap().app_stream(index).abort();
            self.slots[index].as_mut().unwrap().connection = Connection::Failed;
            return Err(TIMEOUT);
        }
        let error = self.take_error(index);
        if error != 0 {
            Err(error)
        } else {
            Ok(0)
        }
    }

    pub fn close(&mut self, index: usize) {
        self.slots[index] = None;
        let net = self.net.as_mut().unwrap();
        net.app_close(index);
        net.poll();
    }

    pub fn nonblocking(&mut self, index: usize) -> &mut bool {
        &mut self.slots[index].as_mut().unwrap().nonblocking
    }

    pub fn tcp_name(&mut self, index: usize, address: u64, length: u64, peer: bool) -> Syscall {
        self.pump();
        let stream = self.slots[index].unwrap();
        let socket = self.net.as_mut().unwrap().app_stream(index);
        let endpoint = if peer {
            if stream.connection != Connection::Open {
                return Err(NOT_CONNECTED);
            }
            socket.remote_endpoint().ok_or(NOT_CONNECTED)?
        } else {
            socket.local_endpoint().unwrap_or(IpEndpoint {
                addr: IpAddress::Ipv4(Ipv4Addr::UNSPECIFIED),
                port: 0,
            })
        };
        let IpAddress::Ipv4(ip) = endpoint.addr;
        udp::write_address(address, length, SocketAddrV4::new(ip, endpoint.port))?;
        Ok(0)
    }

    pub fn tcp_setsockopt(
        &mut self, index: usize, level: u64, option: u64, value: u64, length: u64,
    ) -> Syscall {
        if !matches!((level, option), (1, 9) | (6, 1 | 4..=6)) {
            return Err(92); // ENOPROTOOPT
        }
        if length < 4 {
            return Err(INVALID);
        }
        let mut bytes = [0; 4];
        memory::user_read(value as usize, &mut bytes).map_err(|_| FAULT)?;
        let value = i32::from_ne_bytes(bytes);
        let stream = self.slots[index].as_mut().unwrap();
        let socket = self.net.as_mut().unwrap().app_stream(index);
        if (level, option) == (6, 1) {
            socket.set_nagle_enabled(value == 0); // TCP_NODELAY
            return Ok(0);
        }
        let enabled = if (level, option) == (1, 9) {
            value != 0 // SO_KEEPALIVE
        } else {
            match option {
                4 if (1..=32767).contains(&value) => stream.keepalive_idle = value as u32,
                5 if (1..=32767).contains(&value) => stream.keepalive_interval = value as u32,
                6 if (1..=127).contains(&value) => stream.keepalive_probes = value as u32,
                _ => return Err(INVALID),
            }
            socket.keep_alive().is_some()
        };
        // smoltcp has one probe interval and a separate deadline. Preserve the
        // idle period and use the Linux retry budget as the unanswered deadline.
        let seconds = smoltcp::time::Duration::from_secs;
        socket.set_keep_alive(enabled.then(|| seconds(u64::from(stream.keepalive_idle))));
        let timeout = u64::from(stream.keepalive_idle)
            + u64::from(stream.keepalive_interval) * u64::from(stream.keepalive_probes);
        socket.set_timeout(enabled.then(|| seconds(timeout)));
        Ok(0)
    }

    pub fn tcp_getsockopt(
        &mut self,
        index: usize,
        level: u64,
        option: u64,
        value: u64,
        length: u64,
    ) -> Syscall {
        if !matches!((level, option), (1, 4 | 9) | (6, 1 | 4..=6)) {
            return Err(92);
        }
        let mut size = [0; 4];
        memory::user_read(length as usize, &mut size).map_err(|_| FAULT)?;
        if u32::from_ne_bytes(size) < 4 {
            return Err(INVALID);
        }
        memory::user_write(length as usize, &4u32.to_ne_bytes(), false).map_err(|_| FAULT)?;
        self.pump();
        let stream = self.slots[index].unwrap();
        let socket = self.net.as_mut().unwrap().app_stream(index);
        let result = match (level, option) {
            (1, 4) => stream.error as u32,
            (1, 9) => u32::from(socket.keep_alive().is_some()),
            (6, 1) => u32::from(!socket.nagle_enabled()),
            (6, 4) => stream.keepalive_idle,
            (6, 5) => stream.keepalive_interval,
            (6, 6) => stream.keepalive_probes,
            _ => unreachable!(),
        };
        memory::user_write(value as usize, &result.to_ne_bytes(), true).map_err(|_| FAULT)?;
        memory::user_write(length as usize, &4u32.to_ne_bytes(), true).map_err(|_| FAULT)?;
        if (level, option) == (1, 4) {
            self.take_error(index);
        }
        Ok(0)
    }

    pub fn readiness(&mut self, index: usize, events: u16) -> u16 {
        let stream = self.slots[index].unwrap();
        let tcp = self.net.as_mut().unwrap().app_stream(index);
        match stream.connection {
            Connection::Idle => HUP | (events & OUT),
            Connection::Connecting => 0,
            Connection::Failed => HUP | if stream.error != 0 { ERR } else { 0 },
            Connection::Open => {
                let mut ready = 0;
                if tcp.can_recv() || !tcp.may_recv() {
                    ready |= IN;
                }
                if tcp.can_send() {
                    ready |= OUT;
                }
                if !tcp.may_recv() {
                    ready |= RDHUP;
                }
                ready & events
            }
        }
    }

    pub fn send(&mut self, index: usize, address: u64, length: u64, flags: u64) -> Syscall {
        self.transfer(index, address, length, flags, false)
    }

    pub fn receive(&mut self, index: usize, address: u64, length: u64, flags: u64) -> Syscall {
        self.transfer(index, address, length, flags, true)
    }

    fn transfer(
        &mut self,
        index: usize,
        address: u64,
        length: u64,
        flags: u64,
        receive: bool,
    ) -> Syscall {
        let allowed = if receive {
            DONTWAIT
        } else {
            DONTWAIT | NOSIGNAL
        };
        if flags & !allowed != 0 {
            return Err(95);
        }
        if length == 0 {
            return Ok(0);
        }
        let nonblocking = self.slots[index].unwrap().nonblocking || flags & DONTWAIT != 0;
        let mut result = Err(AGAIN);
        let mut try_transfer = || {
            self.pump();
            let stream = self.slots[index].unwrap();
            result = match stream.connection {
                Connection::Idle => Err(NOT_CONNECTED),
                Connection::Connecting => Err(AGAIN),
                Connection::Failed if stream.error != 0 => Err(self.take_error(index)),
                Connection::Failed => {
                    if receive {
                        Ok(0)
                    } else {
                        Err(PIPE)
                    }
                }
                Connection::Open => self.transfer_ready(index, address, length as usize, receive),
            };
            result != Err(AGAIN)
        };
        if nonblocking || !cpu::timer_ready() {
            try_transfer();
        } else {
            wait_ready(200, try_transfer);
        }
        result
    }

    fn transfer_ready(
        &mut self,
        index: usize,
        address: u64,
        requested: usize,
        receive: bool,
    ) -> Syscall {
        let net = self.net.as_mut().unwrap();
        let tcp = net.app_stream(index);
        let mut buffer = [0; 2048];
        let address = address as usize;
        let limit = buffer.len().min(requested);
        let count = if receive {
            if !tcp.can_recv() {
                return if tcp.may_recv() { Err(AGAIN) } else { Ok(0) };
            }
            let size = limit.min(tcp.recv_queue());
            let data = &mut buffer[..size];
            memory::user_write(address, data, false).map_err(|_| FAULT)?;
            let count = tcp.recv_slice(data).map_err(|_| NOT_CONNECTED)?;
            memory::user_write(address, &data[..count], true).map_err(|_| FAULT)?;
            count
        } else {
            if !tcp.may_send() {
                return Err(PIPE);
            }
            if !tcp.can_send() {
                return Err(AGAIN);
            }
            let size = limit.min(tcp.send_capacity() - tcp.send_queue());
            let data = &mut buffer[..size];
            memory::user_read(address, data).map_err(|_| FAULT)?;
            tcp.send_slice(data).map_err(|_| PIPE)?
        };
        net.poll();
        Ok(count as u64)
    }
}

impl Drop for Streams<'_, '_> {
    fn drop(&mut self) {
        if let Some(net) = self.net.as_mut() {
            for (index, slot) in self.slots.iter().enumerate() {
                if slot.is_some() {
                    net.app_close(index);
                }
            }
            for (index, slot) in self.datagrams.iter().enumerate() {
                if slot.is_some() {
                    net.clear_datagram_errors(index);
                    net.app_datagram(index).close();
                }
            }
            net.poll();
        }
    }
}
