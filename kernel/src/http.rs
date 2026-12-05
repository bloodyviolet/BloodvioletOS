//! Bounded HTTP transport diagnostic for the live kernel.
use core::{fmt::Write, net::SocketAddrV4, str};

use crate::{bytes::Result, console, dma::wait_ready, network::Network, screen::Text};

pub fn preview(network: &mut Network<'_>, url: &str) -> Result<()> {
    let url = url
        .strip_prefix("http://")
        .ok_or("fetch requires an http:// URL")?;
    if url.is_empty() || url.len() > 200 || !url.bytes().all(|b| (0x21..=0x7e).contains(&b)) {
        return Err("invalid HTTP URL");
    }
    let url = url.split('#').next().unwrap_or("");
    let split = url.find(['/', '?']).unwrap_or(url.len());
    let (authority, path) = url.split_at(split);
    let (host, port) = match authority.split_once(':') {
        Some((host, port)) => (
            host,
            port.parse::<u16>()
                .ok()
                .filter(|&port| port != 0)
                .ok_or("invalid HTTP port")?,
        ),
        None => (authority, 80),
    };
    if host.is_empty()
        || !host
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-'))
    {
        return Err("invalid HTTP host");
    }
    let slash = if path.starts_with('/') { "" } else { "/" };
    let mut request = Text::<512>::new();
    let _ = write!(request, "GET {slash}{path} HTTP/1.0\r\nHost: {authority}\r\nConnection: close\r\nAccept-Encoding: identity\r\n\r\n");
    network.ready()?;
    let destination = SocketAddrV4::new(network.resolve(host)?, port);
    println!("HTTP peer {}", destination);
    network.tcp_connect(destination)?;
    let result = exchange(network, request.bytes());
    if result.is_ok() {
        network.tcp().close();
    } else {
        network.tcp().abort();
    }
    result
}

struct Response {
    status: u16,
    start: usize,
    content_length: Option<usize>,
}

fn headers(input: &[u8]) -> Result<Option<Response>> {
    let mut slots = [httparse::EMPTY_HEADER; 48];
    let mut reply = httparse::Response::new(&mut slots);
    let start = match reply
        .parse(input)
        .map_err(|_| "invalid or oversized HTTP headers")?
    {
        httparse::Status::Complete(start) => start,
        httparse::Status::Partial => return Ok(None),
    };
    let status = reply.code.ok_or("HTTP status missing")?;
    let mut content_length = None;
    for header in reply.headers {
        if header.name.eq_ignore_ascii_case("transfer-encoding")
            || (header.name.eq_ignore_ascii_case("content-encoding")
                && !header.value.eq_ignore_ascii_case(b"identity"))
        {
            return Err("fetch supports identity-encoded response bodies");
        }
        if header.name.eq_ignore_ascii_case("content-length") {
            let length = str::from_utf8(header.value)
                .ok()
                .and_then(|value| value.trim().parse::<usize>().ok())
                .ok_or("invalid HTTP content length")?;
            if content_length.is_some_and(|previous| previous != length) {
                return Err("conflicting HTTP content lengths");
            }
            content_length = Some(length);
        }
    }
    if matches!(status, 204 | 304) {
        content_length = Some(0);
    }
    Ok(Some(Response {
        status,
        start,
        content_length,
    }))
}

fn exchange(network: &mut Network<'_>, request: &[u8]) -> Result<()> {
    use smoltcp::socket::tcp::State;
    let mut outcome = Ok(());
    let mut sent = 0;
    let connected = wait_ready(500, || {
        network.poll();
        let tcp = network.tcp();
        if tcp.state() == State::Closed {
            outcome = Err("HTTP connection refused");
            return true;
        }
        if tcp.can_send() {
            match tcp.send_slice(&request[sent..]) {
                Ok(count) => sent += count,
                Err(_) => {
                    outcome = Err("HTTP request could not be sent");
                    return true;
                }
            }
        }
        sent == request.len()
    });
    outcome?;
    if !connected {
        return Err("HTTP connection timed out");
    }

    let mut response = [0u8; 16384];
    let mut used = 0;
    let mut metadata = Ok(None);
    let mut ended = false;
    let received = wait_ready(700, || {
        network.poll();
        let tcp = network.tcp();
        if tcp.can_recv() && used < response.len() {
            if let Ok(count) = tcp.recv_slice(&mut response[used..]) {
                used += count;
                if matches!(metadata, Ok(None)) {
                    metadata = headers(&response[..used]);
                }
            }
        }
        ended = !tcp.may_recv() && !tcp.can_recv();
        let body_received = match &metadata {
            Ok(Some(headers)) => headers
                .content_length
                .is_some_and(|length| used - headers.start >= length),
            Ok(None) => false,
            Err(_) => true,
        };
        body_received || ended || used == response.len()
    });
    let metadata = metadata?;
    if !received {
        return Err("HTTP response timed out");
    }
    let headers = metadata.ok_or("incomplete HTTP headers")?;
    let body = &response[headers.start..used];
    let length = headers.content_length.unwrap_or(body.len());
    if ended && length > body.len() {
        return Err("HTTP response ended early");
    }
    println!("HTTP {}", headers.status);
    let preview = &body[..body.len().min(length).min(1024)];
    console::safe_text(preview);
    if !preview.ends_with(b"\n") {
        println!();
    }
    if preview.len() < length || (!ended && headers.content_length.is_none()) {
        println!("HTTP preview truncated");
    }
    Ok(())
}
