//! Ethernet-backed IPv4 services. Buffer storage is owned by the live kernel.
use core::arch::x86_64::_rdtsc;
use core::net::{Ipv4Addr, SocketAddrV4};
use smoltcp::{
    iface::{Config, Interface, PollIngressSingleResult, SocketHandle, SocketSet, SocketStorage},
    phy::{self, ChecksumCapabilities, DeviceCapabilities, Medium},
    socket::{dhcpv4, dns, icmp, raw, tcp, udp},
    time::Instant,
    wire::{
        DnsQueryType, EthernetAddress, Icmpv4DstUnreachable, Icmpv4Packet, Icmpv4Repr, IpAddress,
        IpProtocol, IpVersion, Ipv4Cidr, Ipv4Packet,
    },
};

use crate::{
    bytes::Result,
    cpu,
    dma::{wait_ready, Dma},
    hardware::{Device, Hardware},
    rtl8139::{Adapter, MAX_FRAME},
};

const ECHO_ID: u16 = 0x5350;
const ECHO_DATA: &[u8] = b"BloodvioletOS Ethernet";

fn now() -> Instant {
    Instant::from_millis((cpu::ticks() as i64) * 10)
}

fn parse_ip(raw: &str) -> Result<Ipv4Addr> {
    let address: Ipv4Addr = raw.parse().map_err(|_| "invalid IPv4 address")?;
    let [first, ..] = address.octets();
    if first == 0 || first == 127 || first >= 224 {
        return Err("expected a unicast IPv4 address");
    }
    Ok(address)
}

fn random_seed(mac: [u8; 6]) -> u64 {
    let mut value = [0; 8];
    if cpu::fill_random(&mut value) {
        return u64::from_ne_bytes(value);
    }
    let [a, b, c, d, e, f] = mac;
    (unsafe { _rdtsc() }) ^ u64::from_le_bytes([a, b, c, d, e, f, 0, 0])
}

struct Ethernet(Adapter);

struct Received {
    buffer: [u8; MAX_FRAME],
    length: usize,
}

impl phy::RxToken for Received {
    fn consume<R, F: FnOnce(&[u8]) -> R>(self, receive: F) -> R {
        receive(&self.buffer[..self.length])
    }
}

struct Transmit<'a>(&'a mut Adapter);

impl phy::TxToken for Transmit<'_> {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, length: usize, fill: F) -> R {
        let mut buffer = [0; MAX_FRAME];
        let frame = &mut buffer[..length];
        let result = fill(frame);
        let _ = self.0.transmit(frame);
        result
    }
}

impl phy::Device for Ethernet {
    type RxToken<'a> = Received;
    type TxToken<'a> = Transmit<'a>;

    fn receive(&mut self, _: Instant) -> Option<(Self::RxToken<'_>, Self::TxToken<'_>)> {
        if !self.0.can_transmit() {
            return None;
        }
        let mut buffer = [0; MAX_FRAME];
        let length = self.0.receive(&mut buffer)?;
        Some((Received { buffer, length }, Transmit(&mut self.0)))
    }

    fn transmit(&mut self, _: Instant) -> Option<Self::TxToken<'_>> {
        self.0.can_transmit().then_some(Transmit(&mut self.0))
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut capabilities = DeviceCapabilities::default();
        capabilities.medium = Medium::Ethernet;
        capabilities.max_transmission_unit = MAX_FRAME;
        capabilities
    }
}

pub const APPLICATION_STREAMS: usize = 4;
pub const APPLICATION_DATAGRAMS: usize = 8;
pub const UDP_BYTES: usize = MAX_FRAME - 14 - 20 - 8; // Ethernet, IPv4, UDP headers.
const UDP_PACKETS: usize = 4;

pub struct Buffers<'a> {
    sockets: [SocketStorage<'a>; 5 + APPLICATION_STREAMS + APPLICATION_DATAGRAMS],
    queries: [Option<dns::DnsQuery>; 1],
    tcp_rx: [u8; 8192],
    tcp_tx: [u8; 2048],
    app_rx: [[u8; 8192]; APPLICATION_STREAMS],
    app_tx: [[u8; 2048]; APPLICATION_STREAMS],
    udp_rx: [[u8; UDP_PACKETS * UDP_BYTES]; APPLICATION_DATAGRAMS],
    udp_tx: [[u8; UDP_PACKETS * UDP_BYTES]; APPLICATION_DATAGRAMS],
    udp_receive: [[udp::PacketMetadata; UDP_PACKETS]; APPLICATION_DATAGRAMS],
    udp_send: [[udp::PacketMetadata; UDP_PACKETS]; APPLICATION_DATAGRAMS],
    icmp_error_bytes: [u8; 4 * MAX_FRAME],
    icmp_error_packets: [raw::PacketMetadata; 4],
    icmp_rx: [u8; 384],
    icmp_tx: [u8; 128],
    icmp_packets: [icmp::PacketMetadata; 3],
    icmp_request: [icmp::PacketMetadata; 1],
}

impl Buffers<'_> {
    pub fn new() -> Self {
        Self {
            sockets: [SocketStorage::EMPTY; 5 + APPLICATION_STREAMS + APPLICATION_DATAGRAMS],
            queries: [None],
            tcp_rx: [0; 8192],
            tcp_tx: [0; 2048],
            app_rx: [[0; 8192]; APPLICATION_STREAMS],
            app_tx: [[0; 2048]; APPLICATION_STREAMS],
            udp_rx: [[0; UDP_PACKETS * UDP_BYTES]; APPLICATION_DATAGRAMS],
            udp_tx: [[0; UDP_PACKETS * UDP_BYTES]; APPLICATION_DATAGRAMS],
            udp_receive: [[udp::PacketMetadata::EMPTY; UDP_PACKETS]; APPLICATION_DATAGRAMS],
            udp_send: [[udp::PacketMetadata::EMPTY; UDP_PACKETS]; APPLICATION_DATAGRAMS],
            icmp_error_bytes: [0; 4 * MAX_FRAME],
            icmp_error_packets: [raw::PacketMetadata::EMPTY; 4],
            icmp_rx: [0; 384],
            icmp_tx: [0; 128],
            icmp_packets: [icmp::PacketMetadata::EMPTY; 3],
            icmp_request: [icmp::PacketMetadata::EMPTY],
        }
    }
}

#[derive(Clone, Copy)]
struct DatagramError {
    local: SocketAddrV4,
    peer: SocketAddrV4,
    errno: u64,
}

fn datagram_error(bytes: &[u8], local: Ipv4Addr) -> Option<DatagramError> {
    let packet = Ipv4Packet::new_checked(bytes).ok()?;
    if packet.dst_addr() != local {
        return None;
    }
    let packet = Icmpv4Packet::new_checked(packet.payload()).ok()?;
    let (header, data, errno) = match Icmpv4Repr::parse(&packet, &ChecksumCapabilities::default()).ok()? {
        Icmpv4Repr::DstUnreachable { header, data, reason } => {
            let errno = match reason {
                Icmpv4DstUnreachable::PortUnreachable => 111, // ECONNREFUSED
                Icmpv4DstUnreachable::NetUnreachable => 101, // ENETUNREACH
                Icmpv4DstUnreachable::FragRequired => 90, // EMSGSIZE
                _ => 113, // EHOSTUNREACH
            };
            (header, data, errno)
        }
        Icmpv4Repr::TimeExceeded { header, data, .. } => (header, data, 113),
        _ => return None,
    };
    if header.next_header != IpProtocol::Udp || header.src_addr != local || data.len() < 8 {
        return None;
    }
    // ICMP may quote only the UDP header. Its length field describes the original packet.
    let port = |index| u16::from_be_bytes([data[index], data[index + 1]]);
    Some(DatagramError {
        local: SocketAddrV4::new(header.src_addr, port(0)),
        peer: SocketAddrV4::new(header.dst_addr, port(2)),
        errno,
    })
}

pub struct Network<'a> {
    link: Option<(Interface, Ethernet)>,
    sockets: SocketSet<'a>,
    dhcp: Option<SocketHandle>,
    dns: SocketHandle,
    tcp: SocketHandle,
    app_tcp: [SocketHandle; APPLICATION_STREAMS],
    app_closing: [Option<usize>; APPLICATION_STREAMS],
    app_udp: [SocketHandle; APPLICATION_DATAGRAMS],
    icmp: SocketHandle,
    icmp_errors: SocketHandle,
    udp_destinations: [Option<(SocketAddrV4, SocketAddrV4)>; APPLICATION_DATAGRAMS],
    udp_errors: [Option<u64>; APPLICATION_DATAGRAMS],
    nameservers: [Option<Ipv4Addr>; 3],
    sequence: u16,
    port: u16,
}

impl<'a> Network<'a> {
    pub fn scan(pci: &Hardware, mut dma: Dma, buffers: &'a mut Buffers<'a>) -> Self {
        let mut link = None;
        let mut port = 49152;
        for device in pci
            .devices()
            .iter()
            .filter(|device| Adapter::supported(device))
        {
            match Adapter::attach(device, &mut dma) {
                Ok(adapter) => {
                    println!(
                        "Ethernet {:02x}:{:02x}.{}: RTL8139 C+ DMA ready",
                        device.bus, device.slot, device.function
                    );
                    let mut config = Config::new(EthernetAddress(adapter.mac).into());
                    config.random_seed = random_seed(adapter.mac);
                    port += (config.random_seed >> 32) as u16 & 0x3fff;
                    let mut device = Ethernet(adapter);
                    let iface = Interface::new(config, &mut device, now());
                    link = Some((iface, device));
                    break;
                }
                Err(reason) => println!("RTL8139: {}", reason),
            }
        }
        let mut sockets = SocketSet::new(&mut buffers.sockets[..]);
        let dns = sockets.add(dns::Socket::new(&[], &mut buffers.queries[..]));
        let tcp = sockets.add(tcp::Socket::new(
            tcp::SocketBuffer::new(&mut buffers.tcp_rx[..]),
            tcp::SocketBuffer::new(&mut buffers.tcp_tx[..]),
        ));
        let mut storage = buffers.app_rx.iter_mut().zip(buffers.app_tx.iter_mut());
        let app_tcp = core::array::from_fn(|_| {
            let (rx, tx) = storage.next().unwrap();
            sockets.add(tcp::Socket::new(
                tcp::SocketBuffer::new(&mut rx[..]),
                tcp::SocketBuffer::new(&mut tx[..]),
            ))
        });
        let mut udp_storage = buffers.udp_rx.iter_mut().zip(&mut buffers.udp_tx)
            .zip(buffers.udp_receive.iter_mut().zip(&mut buffers.udp_send));
        let app_udp = core::array::from_fn(|_| {
            let ((rx, tx), (receive, send)) = udp_storage.next().unwrap();
            sockets.add(udp::Socket::new(
                udp::PacketBuffer::new(&mut receive[..], &mut rx[..]),
                udp::PacketBuffer::new(&mut send[..], &mut tx[..]),
            ))
        });
        let mut echo = icmp::Socket::new(
            icmp::PacketBuffer::new(&mut buffers.icmp_packets[..], &mut buffers.icmp_rx[..]),
            icmp::PacketBuffer::new(&mut buffers.icmp_request[..], &mut buffers.icmp_tx[..]),
        );
        let _ = echo.bind(icmp::Endpoint::Ident(ECHO_ID));
        let icmp = sockets.add(echo);
        let icmp_errors = sockets.add(raw::Socket::new(
            IpVersion::Ipv4,
            IpProtocol::Icmp,
            raw::PacketBuffer::new(&mut buffers.icmp_error_packets[..], &mut buffers.icmp_error_bytes[..]),
            raw::PacketBuffer::new(&mut [][..], &mut [][..]),
        ));
        Self {
            link,
            sockets,
            dhcp: None,
            dns,
            tcp,
            app_tcp,
            app_closing: [None; APPLICATION_STREAMS],
            app_udp,
            icmp,
            icmp_errors,
            udp_destinations: [None; APPLICATION_DATAGRAMS],
            udp_errors: [None; APPLICATION_DATAGRAMS],
            nameservers: [None; 3],
            sequence: 0,
            port,
        }
    }

    pub fn active(&self, device: &Device) -> bool {
        self.link
            .as_ref()
            .is_some_and(|(_, nic)| nic.0.address == device.address())
    }

    pub fn local(&self) -> Option<Ipv4Addr> {
        self.link.as_ref().and_then(|(iface, _)| iface.ipv4_addr())
    }

    pub fn status(&self) {
        let Some((_, Ethernet(nic))) = &self.link else {
            println!("No supported Ethernet controller");
            return;
        };
        let [a, b, c, d, e, f] = nic.mac;
        println!(
            "RTL8139 C+ {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}, link {}",
            a,
            b,
            c,
            d,
            e,
            f,
            if nic.link() { "up" } else { "down" }
        );
        if let Some(address) = self.local() {
            println!(
                "{} IPv4 {}",
                if self.dhcp.is_some() {
                    "DHCP"
                } else {
                    "Static"
                },
                address
            );
        } else if self.dhcp.is_some() {
            println!("Awaiting DHCP");
        }
    }

    pub fn configure(&mut self, input: &str) -> Result<()> {
        if self.link.is_none() {
            return Err("no supported Ethernet controller");
        }
        let mut parts = input.split_ascii_whitespace();
        let address = parts
            .next()
            .ok_or("usage is ip ADDRESS[/PREFIX] [GATEWAY [DNS]]")?;
        let (address, prefix) = address.split_once('/').unwrap_or((address, "24"));
        let address = parse_ip(address)?;
        let prefix = prefix
            .parse::<u8>()
            .ok()
            .filter(|&bits| bits <= 32)
            .ok_or("invalid IPv4 prefix")?;
        let router = parts.next().map(parse_ip).transpose()?;
        let dns = parts.next().map(parse_ip).transpose()?.map(IpAddress::Ipv4);
        if parts.next().is_some() {
            return Err("usage is ip ADDRESS[/PREFIX] [GATEWAY [DNS]]");
        }
        if let Some(handle) = self.dhcp.take() {
            self.sockets.remove(handle);
        }
        self.apply(Some(Ipv4Cidr::new(address, prefix)), router, dns.as_slice());
        println!("Static IPv4 {}", address);
        Ok(())
    }

    fn apply(&mut self, address: Option<Ipv4Cidr>, router: Option<Ipv4Addr>, dns: &[IpAddress]) {
        let Some((iface, _)) = &mut self.link else {
            return;
        };
        if iface.ipv4_addr() != address.map(|value| value.address()) {
            self.udp_destinations.fill(None);
            self.udp_errors.fill(None);
            self.sockets.get_mut::<tcp::Socket>(self.tcp).abort();
            for handle in self.app_tcp {
                self.sockets.get_mut::<tcp::Socket>(handle).abort();
            }
        }
        iface.update_ip_addrs(|addresses| {
            addresses.clear();
            if let Some(address) = address {
                let _ = addresses.push(address.into());
            }
        });
        iface.routes_mut().remove_default_ipv4_route();
        if let Some(router) = router {
            let _ = iface.routes_mut().add_default_ipv4_route(router);
        }
        self.sockets
            .get_mut::<dns::Socket>(self.dns)
            .update_servers(dns);
        self.nameservers = core::array::from_fn(|index| match dns.get(index) {
            Some(IpAddress::Ipv4(address)) => Some(*address),
            _ => None,
        });
    }

    pub fn begin_dhcp(&mut self) -> Result<()> {
        if self.link.is_none() {
            return Err("no supported Ethernet controller");
        }
        if self.dhcp.is_none() {
            self.apply(None, None, &[]);
            self.dhcp = Some(self.sockets.add(dhcpv4::Socket::new()));
        }
        Ok(())
    }

    pub fn poll(&mut self) {
        let Some((iface, device)) = &mut self.link else {
            return;
        };
        for (index, deadline) in self.app_closing.iter_mut().enumerate() {
            if let Some(at) = *deadline {
                let socket = self.sockets.get_mut::<tcp::Socket>(self.app_tcp[index]);
                if matches!(socket.state(), tcp::State::Closed | tcp::State::TimeWait) {
                    *deadline = None;
                } else if cpu::ticks() >= at {
                    socket.abort();
                    *deadline = None;
                }
            }
        }
        let instant = now();
        for _ in 0..8 {
            if iface.poll_ingress_single(instant, device, &mut self.sockets)
                == PollIngressSingleResult::None
            {
                break;
            }
        }
        iface.poll_egress(instant, device, &mut self.sockets);
        let local = iface.ipv4_addr();
        let errors = self.sockets.get_mut::<raw::Socket>(self.icmp_errors);
        while let Ok(bytes) = errors.recv() {
            if let Some(error) = local.and_then(|local| datagram_error(bytes, local)) {
                let endpoints = Some((error.local, error.peer));
                if let Some(index) = self.udp_destinations.iter().position(|&entry| entry == endpoints) {
                    self.udp_errors[index] = Some(error.errno);
                }
            }
        }
        let Some(handle) = self.dhcp else { return };
        match self.sockets.get_mut::<dhcpv4::Socket>(handle).poll() {
            Some(dhcpv4::Event::Configured(config)) => {
                let address = config.address;
                let router = config.router;
                let mut servers = [IpAddress::Ipv4(Ipv4Addr::UNSPECIFIED); 3];
                let count = config.dns_servers.len().min(servers.len());
                for (out, &value) in servers.iter_mut().zip(config.dns_servers.iter()) {
                    *out = IpAddress::Ipv4(value);
                }
                self.apply(Some(address), router, &servers[..count]);
                println!("DHCP IPv4 {}", address);
            }
            Some(dhcpv4::Event::Deconfigured) => self.apply(None, None, &[]),
            None => {}
        }
    }

    pub fn ready(&mut self) -> Result<()> {
        if self.local().is_some() {
            return Ok(());
        }
        if !cpu::timer_ready() {
            return Err("automatic network configuration requires a system timer");
        }
        self.begin_dhcp()?;
        if wait_ready(600, || {
            self.poll();
            self.local().is_some()
        }) {
            Ok(())
        } else {
            Err("DHCP lease timed out")
        }
    }

    pub fn resolve(&mut self, host: &str) -> Result<Ipv4Addr> {
        if host.parse::<Ipv4Addr>().is_ok() {
            return parse_ip(host);
        }
        if self.nameservers[0].is_none() {
            return Err("no DNS server configured");
        }
        let (iface, _) = self
            .link
            .as_mut()
            .ok_or("no supported Ethernet controller")?;
        let query = self
            .sockets
            .get_mut::<dns::Socket>(self.dns)
            .start_query(iface.context(), host, DnsQueryType::A)
            .map_err(|_| "could not start IPv4 DNS lookup")?;
        let mut found = None;
        if !wait_ready(500, || {
            self.poll();
            match self
                .sockets
                .get_mut::<dns::Socket>(self.dns)
                .get_query_result(query)
            {
                Ok(values) => {
                    found = values.first().map(|&IpAddress::Ipv4(address)| address);
                    true
                }
                Err(dns::GetQueryResultError::Failed) => true,
                Err(dns::GetQueryResultError::Pending) => false,
            }
        }) {
            self.sockets
                .get_mut::<dns::Socket>(self.dns)
                .cancel_query(query);
            return Err("DNS lookup timed out");
        }
        let address = found.ok_or("DNS returned no IPv4 address")?;
        if address.octets()[0] == 0 || address.is_loopback() || address.octets()[0] >= 224 {
            return Err("DNS returned an invalid unicast address");
        }
        Ok(address)
    }

    pub fn tcp_connect(&mut self, destination: SocketAddrV4) -> Result<()> {
        self.connect(self.tcp, destination)
    }

    pub fn app_connect(&mut self, slot: usize, destination: SocketAddrV4) -> Result<()> {
        self.app_closing[slot] = None;
        self.connect(self.app_tcp[slot], destination)
    }

    pub fn app_close(&mut self, slot: usize) {
        if cpu::timer_ready() {
            self.app_stream(slot).close();
            self.app_closing[slot] = Some(cpu::ticks().saturating_add(200));
        } else {
            self.app_stream(slot).abort();
        }
    }

    fn next_port(&mut self) -> u16 {
        self.port = if self.port == u16::MAX { 49152 } else { self.port + 1 };
        self.port
    }

    fn connect(&mut self, handle: SocketHandle, destination: SocketAddrV4) -> Result<()> {
        let port = self.next_port();
        let (iface, _) = self
            .link
            .as_mut()
            .ok_or("no supported Ethernet controller")?;
        let socket = self.sockets.get_mut::<tcp::Socket>(handle);
        socket.abort();
        socket
            .connect(iface.context(), destination, port)
            .map_err(|_| "could not connect TCP")
    }

    pub fn tcp(&mut self) -> &mut tcp::Socket<'a> {
        self.sockets.get_mut(self.tcp)
    }

    pub fn app_stream(&mut self, slot: usize) -> &mut tcp::Socket<'a> {
        self.sockets.get_mut(self.app_tcp[slot])
    }

    pub fn app_datagram(&mut self, slot: usize) -> &mut udp::Socket<'a> {
        self.sockets.get_mut(self.app_udp[slot])
    }

    pub fn track_datagram(&mut self, index: usize, peer: SocketAddrV4) {
        let port = self.app_datagram(index).endpoint().port;
        self.udp_destinations[index] = self.local().map(|ip| (SocketAddrV4::new(ip, port), peer));
    }

    pub fn datagram_error_ready(&self, index: usize) -> bool {
        self.udp_errors[index].is_some()
    }

    pub fn take_datagram_error(&mut self, index: usize) -> Option<u64> {
        self.udp_errors[index].take()
    }

    pub fn clear_datagram_errors(&mut self, index: usize) {
        self.udp_destinations[index] = None;
        self.udp_errors[index] = None;
    }

    pub fn datagram_port(&mut self) -> Option<u16> {
        for _ in 49152..=u16::MAX {
            let port = self.next_port();
            if self.datagram_port_available(port) {
                return Some(port);
            }
        }
        None
    }

    pub fn datagram_port_available(&mut self, port: u16) -> bool {
        (0..APPLICATION_DATAGRAMS).all(|slot| self.app_datagram(slot).endpoint().port != port)
    }

    pub fn nameservers(&self) -> impl Iterator<Item = Ipv4Addr> + '_ {
        self.nameservers.iter().flatten().copied()
    }

    pub fn configured(&self) -> bool {
        self.local().is_some()
    }

    pub fn ping(&mut self, address: &str) -> Result<()> {
        let target = parse_ip(address)?;
        if self.link.is_none() {
            return Err("no supported Ethernet controller");
        }
        let local = self
            .local()
            .ok_or("set a static IPv4 address with ip A.B.C.D")?;
        if target == local {
            return Err("ping requires a peer address");
        }
        self.sequence = self.sequence.wrapping_add(1);
        let sequence = self.sequence;
        let socket = self.sockets.get_mut::<icmp::Socket>(self.icmp);
        let request = Icmpv4Repr::EchoRequest {
            ident: ECHO_ID,
            seq_no: sequence,
            data: ECHO_DATA,
        };
        let remote = IpAddress::Ipv4(target);
        let buffer = socket
            .send(request.buffer_len(), remote)
            .map_err(|_| "ICMP queue is busy")?;
        request.emit(
            &mut Icmpv4Packet::new_unchecked(buffer),
            &ChecksumCapabilities::default(),
        );
        if !wait_ready(100, || {
            self.poll();
            let mut packet = [0; 128];
            while let Ok((length, source)) = self
                .sockets
                .get_mut::<icmp::Socket>(self.icmp)
                .recv_slice(&mut packet)
            {
                if source != remote {
                    continue;
                }
                if let Ok(received) = Icmpv4Packet::new_checked(&packet[..length]) {
                    if let Ok(Icmpv4Repr::EchoReply {
                        ident,
                        seq_no,
                        data,
                    }) = Icmpv4Repr::parse(&received, &ChecksumCapabilities::default())
                    {
                        if ident == ECHO_ID && seq_no == sequence && data == ECHO_DATA {
                            return true;
                        }
                    }
                }
            }
            false
        }) {
            return Err("ICMP echo reply timed out");
        }
        println!("ICMP reply from {}", target);
        Ok(())
    }
}
