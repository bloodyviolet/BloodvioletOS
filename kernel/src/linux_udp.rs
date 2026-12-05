//! Linux IPv4 datagram sockets backed by smoltcp.
use core::net::{Ipv4Addr, SocketAddrV4};
use smoltcp::{socket::udp, wire::{IpAddress, IpEndpoint, IpListenEndpoint}};

use super::{Streams, AGAIN, DONTWAIT, ERR, FAULT, FAMILY, IN, INVALID, NOSIGNAL, NOT_CONNECTED, NO_NETWORK, OUT};
use crate::{memory, network::UDP_BYTES};

type Syscall = super::Syscall;
const ADDRESS_BYTES: usize = 16;
const PEEK: u64 = 2;
const TRUNC: u64 = 0x20;

#[derive(Clone, Copy)]
pub(super) struct Datagram {
    pub(super) nonblocking: bool,
    peer: Option<SocketAddrV4>,
    receive_errors: bool,
}

impl Streams<'_, '_> {
    pub fn open_datagram(&mut self, family: u64, protocol: u64, nonblocking: bool) -> Result<usize, u64> {
        if family != 2 {
            return Err(FAMILY);
        }
        if !matches!(protocol, 0 | 17) {
            return Err(93);
        }
        self.net.as_ref().ok_or(NO_NETWORK)?;
        let index = self.datagrams.iter().position(Option::is_none).ok_or(super::super::TOO_MANY_FILES)?;
        self.datagrams[index] = Some(Datagram { nonblocking, peer: None, receive_errors: false });
        Ok(index)
    }

    pub fn close_datagram(&mut self, index: usize) {
        self.datagrams[index] = None;
        let net = self.net.as_mut().unwrap();
        net.clear_datagram_errors(index);
        net.app_datagram(index).close();
    }

    pub fn datagram_nonblocking(&mut self, index: usize) -> &mut bool {
        &mut self.datagrams[index].as_mut().unwrap().nonblocking
    }

    pub fn datagram_setsockopt(&mut self, index: usize, level: u64, option: u64, value: u64, size: u64) -> Syscall {
        if (level, option) != (0, 11) { // IPPROTO_IP, IP_RECVERR
            return Err(92);
        }
        if size < 4 {
            return Err(INVALID);
        }
        let mut enabled = [0; 4];
        memory::user_read(value as usize, &mut enabled).map_err(|_| FAULT)?;
        self.datagrams[index].as_mut().unwrap().receive_errors = i32::from_ne_bytes(enabled) != 0;
        if enabled == [0; 4] {
            self.net.as_mut().unwrap().clear_datagram_errors(index);
        }
        Ok(0)
    }

    pub fn datagram_getsockopt(&mut self, index: usize, level: u64, option: u64, value: u64, size: u64) -> Syscall {
        let mut length = [0; 4];
        memory::user_read(size as usize, &mut length).map_err(|_| FAULT)?;
        let length = (u32::from_ne_bytes(length) as usize).min(4);
        memory::check_user(value as usize, length, true).map_err(|_| FAULT)?;
        memory::check_user(size as usize, 4, true).map_err(|_| FAULT)?;
        let result = match (level, option) {
            (0, 11) => u32::from(self.datagrams[index].unwrap().receive_errors),
            (1, 4) => {
                self.net.as_mut().unwrap().poll();
                self.net.as_mut().unwrap().take_datagram_error(index).unwrap_or(0) as u32
            }
            _ => return Err(92),
        };
        memory::user_write(value as usize, &result.to_ne_bytes()[..length], true).map_err(|_| FAULT)?;
        memory::user_write(size as usize, &(length as u32).to_ne_bytes(), true).map_err(|_| FAULT)?;
        Ok(0)
    }

    pub fn bind_datagram(&mut self, index: usize, address: u64, length: u64) -> Syscall {
        let local = read_address(address, length)?;
        let net = self.net.as_mut().unwrap();
        let ip = *local.ip();
        if !ip.is_unspecified() && net.local() != Some(ip) {
            return Err(99); // EADDRNOTAVAIL
        }
        if net.app_datagram(index).is_open() {
            return Err(INVALID);
        }
        let port = match local.port() {
            0 => net.datagram_port().ok_or(98u64)?,
            port if net.datagram_port_available(port) => port,
            _ => return Err(98), // EADDRINUSE
        };
        let addr = (!ip.is_unspecified()).then_some(IpAddress::Ipv4(ip));
        net.app_datagram(index).bind(IpListenEndpoint { addr, port }).map_err(|_| INVALID)?;
        Ok(0)
    }

    fn autobind_datagram(&mut self, index: usize) -> Result<(), u64> {
        let net = self.net.as_mut().unwrap();
        if !net.configured() {
            return Err(NO_NETWORK);
        }
        if !net.app_datagram(index).is_open() {
            let port = net.datagram_port().ok_or(98u64)?;
            net.app_datagram(index).bind(port).map_err(|_| INVALID)?;
        }
        Ok(())
    }

    pub fn connect_datagram(&mut self, index: usize, address: u64, length: u64) -> Syscall {
        let mut family = [0; 2];
        if length < family.len() as u64 {
            return Err(INVALID);
        }
        memory::user_read(address as usize, &mut family).map_err(|_| FAULT)?;
        if family == [0; 2] {
            self.datagrams[index].as_mut().unwrap().peer = None;
        } else {
            let peer = destination(read_address(address, length)?)?;
            self.autobind_datagram(index)?;
            self.datagrams[index].as_mut().unwrap().peer = Some(peer);
        }
        self.net.as_mut().unwrap().clear_datagram_errors(index);
        Ok(0)
    }

    pub fn datagram_name(&mut self, index: usize, address: u64, length: u64, peer: bool) -> Syscall {
        let datagram = self.datagrams[index].unwrap();
        let endpoint = if peer {
            datagram.peer.ok_or(NOT_CONNECTED)?
        } else {
            let net = self.net.as_mut().unwrap();
            let bound = net.app_datagram(index).endpoint();
            let ip = bound.addr.map(|IpAddress::Ipv4(ip)| ip)
                .or_else(|| datagram.peer.and_then(|_| net.local()))
                .unwrap_or(Ipv4Addr::UNSPECIFIED);
            SocketAddrV4::new(ip, bound.port)
        };
        write_address(address, length, endpoint)?;
        Ok(0)
    }

    pub fn send_datagram(&mut self, index: usize, [address, length, flags, name, namelen]: [u64; 5]) -> Syscall {
        if flags & !(DONTWAIT | NOSIGNAL) != 0 {
            return Err(95);
        }
        if length > UDP_BYTES as u64 {
            return Err(90); // EMSGSIZE
        }
        let peer = if name == 0 {
            self.datagrams[index].unwrap().peer.ok_or(89u64)? // EDESTADDRREQ
        } else {
            destination(read_address(name, namelen)?)?
        };
        let mut bytes = [0; UDP_BYTES];
        let bytes = &mut bytes[..length as usize];
        memory::user_read(address as usize, bytes).map_err(|_| FAULT)?;
        self.autobind_datagram(index)?;
        let net = self.net.as_mut().unwrap();
        net.poll();
        if let Some(error) = net.take_datagram_error(index) {
            return Err(error);
        }
        net.app_datagram(index).send_slice(bytes, peer).map_err(|error| match error {
            udp::SendError::BufferFull => AGAIN,
            udp::SendError::Unaddressable => NO_NETWORK,
        })?;
        if self.datagrams[index].unwrap().receive_errors {
            net.track_datagram(index, peer);
        }
        net.poll();
        Ok(length)
    }

    pub fn receive_datagram(&mut self, index: usize, [address, length, flags, name, namelen]: [u64; 5]) -> Syscall {
        if flags & !(DONTWAIT | PEEK | TRUNC) != 0 {
            return Err(95);
        }
        let peer = self.datagrams[index].unwrap().peer;
        let net = self.net.as_mut().unwrap();
        net.poll();
        if let Some(error) = net.take_datagram_error(index) {
            return Err(error);
        }
        let socket = net.app_datagram(index);
        let (bytes, source) = ready_packet(socket, peer).ok_or(AGAIN)?;
        let copied = bytes.len().min(length as usize);
        memory::check_user(address as usize, copied, true).map_err(|_| FAULT)?;
        if name != 0 {
            write_address(name, namelen, source)?;
        }
        memory::user_write(address as usize, &bytes[..copied], true).map_err(|_| FAULT)?;
        let reported = if flags & TRUNC != 0 { bytes.len() } else { copied };
        if flags & PEEK == 0 {
            let _ = socket.recv();
        }
        Ok(reported as u64)
    }

    pub fn datagram_readiness(&mut self, index: usize, events: u16) -> u16 {
        let peer = self.datagrams[index].unwrap().peer;
        let net = self.net.as_mut().unwrap();
        let error = if net.datagram_error_ready(index) { ERR } else { 0 };
        let socket = net.app_datagram(index);
        let readable = events & IN != 0 && ready_packet(socket, peer).is_some();
        let writable = events & OUT != 0 && socket.can_send();
        error | (if readable { IN } else { 0 }) | (if writable { OUT } else { 0 })
    }
}

fn ready_packet<'a>(socket: &'a mut udp::Socket<'_>, peer: Option<SocketAddrV4>) -> Option<(&'a [u8], SocketAddrV4)> {
    loop {
        let source = socket.peek().ok()?.1.endpoint;
        let IpEndpoint { addr: IpAddress::Ipv4(ip), port } = source;
        let source = SocketAddrV4::new(ip, port);
        if peer.is_none_or(|peer| peer == source) {
            return socket.peek().ok().map(|(bytes, _)| (bytes, source));
        }
        let _ = socket.recv();
    }
}

pub(super) fn read_address(address: u64, length: u64) -> Result<SocketAddrV4, u64> {
    if length < ADDRESS_BYTES as u64 {
        return Err(INVALID);
    }
    let mut data = [0; ADDRESS_BYTES];
    memory::user_read(address as usize, &mut data).map_err(|_| FAULT)?;
    if u16::from_ne_bytes([data[0], data[1]]) != 2 {
        return Err(FAMILY);
    }
    Ok(SocketAddrV4::new(Ipv4Addr::new(data[4], data[5], data[6], data[7]),
        u16::from_be_bytes([data[2], data[3]])))
}

pub(super) fn destination(address: SocketAddrV4) -> Result<SocketAddrV4, u64> {
    let ip = address.ip();
    if address.port() == 0 || ip.octets()[0] == 0 || ip.octets()[0] >= 224 || ip.is_loopback() {
        return Err(INVALID);
    }
    Ok(address)
}

pub(super) fn write_address(address: u64, length: u64, source: SocketAddrV4) -> Result<(), u64> {
    let mut capacity = [0; 4];
    memory::user_read(length as usize, &mut capacity).map_err(|_| FAULT)?;
    let count = (u32::from_ne_bytes(capacity) as usize).min(ADDRESS_BYTES);
    memory::check_user(length as usize, capacity.len(), true).map_err(|_| FAULT)?;
    let mut data = [0; ADDRESS_BYTES];
    data[..2].copy_from_slice(&2u16.to_ne_bytes());
    data[2..4].copy_from_slice(&source.port().to_be_bytes());
    data[4..8].copy_from_slice(&source.ip().octets());
    memory::user_write(address as usize, &data[..count], true).map_err(|_| FAULT)?;
    memory::user_write(length as usize, &(ADDRESS_BYTES as u32).to_ne_bytes(), true).map_err(|_| FAULT)
}
