//! k1srv — a small ring-3 HTTP status/admin server.
//!
//! It uses the server side of netproto (LISTEN/ACCEPT/SOCK_RECV/SOCK_SEND/
//! SOCK_CLOSE), so accepting and serving one connection never stops the net
//! service from driving outbound clients or other inbound connections.
#![no_std]
#![no_main]

extern crate alloc;

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use k1k_rt::file::FileClient;
use k1k_rt::{
    Cap, clock_realtime, ep_create, granted, info, log, mem_create, mem_map, netproto, recv,
    rights, send, send_cap, sleep_ms,
};

const NET_PAGES: usize = 8;
const NET_BUF: usize = NET_PAGES * 4096;
const REQUEST_CAP: usize = 4096;
const PORT: u16 = 8080;
const UDP_PORT: u16 = 8081;

struct NetLink {
    net: Cap,
    reply: Cap,
    _buf_cap: Cap,
    buf: *mut u8,
}

impl NetLink {
    fn new() -> Option<NetLink> {
        let net = granted("net")?;
        let buf_cap = mem_create(NET_PAGES).ok()?;
        let buf = mem_map(buf_cap, true).ok()?;
        let reply = ep_create().ok()?;
        send_cap(
            net,
            buf_cap,
            rights::MAP_READ | rights::MAP_WRITE,
            netproto::REGISTER_BUF | (NET_PAGES as u64) << 32,
        )
        .ok()?;
        send_cap(net, reply, rights::SEND, netproto::SET_REPLY).ok()?;
        Some(NetLink {
            net,
            reply,
            _buf_cap: buf_cap,
            buf,
        })
    }

    fn ask(&self, op: u64, a: u64, b: u64) -> Option<[u64; 4]> {
        self.ask_raw(op, a, b)
    }

    /// Send a request with a fully formed first word (some operations pack an
    /// extra argument into its high half) and wait for the reply.
    fn ask_raw(&self, w0: u64, w1: u64, w2: u64) -> Option<[u64; 4]> {
        send(self.net, w0, w1, w2).ok()?;
        let m = recv(self.reply).ok()?;
        Some(m.words)
    }

    fn bytes(&self) -> &[u8] {
        unsafe { core::slice::from_raw_parts(self.buf, NET_BUF) }
    }

    fn bytes_mut(&mut self) -> &mut [u8] {
        unsafe { core::slice::from_raw_parts_mut(self.buf, NET_BUF) }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Route {
    Status,
    K1fs,
    NotFound,
}

fn main() -> ! {
    let Some(mut link) = NetLink::new() else {
        log!("k1srv: cannot connect to net (need the net capability)");
        k1k_rt::exit(1);
    };

    // net may still be doing DHCP when this disk-loaded service starts. Its
    // request queue preserves LISTEN, so normally the first call succeeds;
    // retry a rejected bind without taking down the rest of the system.
    let listener = loop {
        let r = link.ask(netproto::LISTEN, PORT as u64, 0);
        if let Some(r) = r
            && r[0] == netproto::STATUS_OK
        {
            break r[1];
        }
        log!("k1srv: LISTEN on :8080 failed; retrying");
        sleep_ms(100);
    };
    log!("k1srv: listening on tcp :8080");

    // Bind the UDP socket alongside the TCP listener.
    let udp_handle = loop {
        let r = link.ask(netproto::UDP_BIND, UDP_PORT as u64, 0);
        if let Some(r) = r
            && r[0] == netproto::STATUS_OK
        {
            break r[1];
        }
        log!("k1srv: UDP_BIND on :8081 failed; retrying");
        sleep_ms(100);
    };
    log!("k1srv: listening on udp :8081");

    // Interleave both services so neither starves the other: drain any queued
    // UDP datagrams non-blocking, then poll the TCP listener non-blocking.
    // While a TCP connection is being served, inbound datagrams wait in the
    // net service's bounded per-socket ring and are drained on the next pass.
    loop {
        loop {
            match udp_recvfrom(&link, udp_handle) {
                UdpPoll::Data(len, src_ip, src_port) => {
                    udp_respond(&mut link, udp_handle, len, src_ip, src_port)
                }
                UdpPoll::Empty | UdpPoll::Error => break,
            }
        }
        match accept_nonblock(&link, listener) {
            Some(sock) => {
                serve_connection(&mut link, sock);
                let _ = link.ask(netproto::SOCK_CLOSE, sock, 0);
            }
            None => sleep_ms(1),
        }
    }
}

/// The result of a non-blocking UDP_RECVFROM poll.
enum UdpPoll {
    /// A datagram of `len` bytes is in the shared buffer; (src_ip, src_port).
    Data(usize, u32, u16),
    /// The queue is empty (STATUS_AGAIN).
    Empty,
    Error,
}

/// Poll the UDP socket once, non-blocking.
fn udp_recvfrom(link: &NetLink, handle: u64) -> UdpPoll {
    let Some(r) = link.ask(netproto::UDP_RECVFROM, handle, 1) else {
        return UdpPoll::Error;
    };
    if r[0] == netproto::STATUS_AGAIN {
        return UdpPoll::Empty;
    }
    if r[0] != netproto::STATUS_OK {
        return UdpPoll::Error;
    }
    let len = (r[1] as usize).min(NET_BUF);
    let src_ip = r[2] as u32;
    let src_port = (r[2] >> 32) as u16;
    UdpPoll::Data(len, src_ip, src_port)
}

/// Send a datagram back to the given peer.
fn udp_sendto(link: &mut NetLink, handle: u64, dst_ip: u32, dst_port: u16, data: &[u8]) -> bool {
    let n = data.len().min(NET_BUF);
    link.bytes_mut()[..n].copy_from_slice(&data[..n]);
    // UDP_SENDTO packs (dst_port << 16) | len into the high half of word 0.
    let packed = ((dst_port as u64) << 16) | n as u64;
    let r = link.ask_raw(netproto::UDP_SENDTO | (packed << 32), handle, dst_ip as u64);
    r.is_some_and(|r| r[0] == netproto::STATUS_OK)
}

/// Answer a received datagram: "PING" -> pong, "STATUS" -> a status line.
fn udp_respond(link: &mut NetLink, handle: u64, len: usize, src_ip: u32, src_port: u16) {
    let n = len.min(NET_BUF);
    let is_ping = link.bytes()[..n].starts_with(b"PING");
    let is_status = link.bytes()[..n].starts_with(b"STATUS");
    if is_ping {
        udp_sendto(link, handle, src_ip, src_port, b"K1SRV-UDP-PONG\n");
    } else if is_status {
        let me = info();
        let line = format!(
            "K1OS/K1K udp status: up {} ms, utc {}\n",
            me.uptime_ms,
            clock_realtime()
        );
        udp_sendto(link, handle, src_ip, src_port, line.as_bytes());
    }
}

/// Poll the TCP listener once, non-blocking; returns a new socket if a
/// connection is pending.
fn accept_nonblock(link: &NetLink, listener: u64) -> Option<u64> {
    let r = link.ask(netproto::ACCEPT, listener, netproto::ACCEPT_NONBLOCK)?;
    (r[0] == netproto::STATUS_OK).then_some(r[1])
}

fn serve_connection(link: &mut NetLink, sock: u64) {
    let Some(used) = receive_request(link, sock) else {
        return;
    };
    let route = route(link.bytes().get(..used).unwrap_or(&[]));
    let (status, body) = match route {
        Route::Status => ("200 OK", status_body()),
        Route::K1fs => match k1fs_body() {
            Some(body) => ("200 OK", body),
            None => ("404 Not Found", String::from("k1fs unavailable\n")),
        },
        Route::NotFound => ("404 Not Found", String::from("404 Not Found\n")),
    };
    let header = format!(
        "HTTP/1.0 {}\r\nContent-Type: text/plain\r\nConnection: close\r\n\r\n",
        status
    );
    let mut response = Vec::with_capacity(header.len() + body.len());
    response.extend_from_slice(header.as_bytes());
    response.extend_from_slice(body.as_bytes());
    send_all(link, sock, &response);
}

/// Read until the first LF, retaining fragments in the registered buffer.
/// A peer that closes after sending a complete first line is still served.
fn receive_request(link: &NetLink, sock: u64) -> Option<usize> {
    let mut used = 0usize;
    while used < REQUEST_CAP {
        let want = REQUEST_CAP - used;
        let r = link.ask(netproto::SOCK_RECV, (sock << 32) | used as u64, want as u64)?;
        if r[0] != netproto::STATUS_OK {
            return None;
        }
        let n = r[1] as usize;
        if n > want {
            return None;
        }
        if n == 0 {
            return (used > 0).then_some(used);
        }
        used += n;
        if link.bytes()[..used].contains(&b'\n') {
            return Some(used);
        }
    }
    Some(used)
}

fn route(request: &[u8]) -> Route {
    let end = request
        .iter()
        .position(|b| *b == b'\n')
        .unwrap_or(request.len());
    let Ok(line) = core::str::from_utf8(&request[..end]) else {
        return Route::NotFound;
    };
    let line = line.trim_end_matches('\r');
    let mut words = line.split_whitespace();
    if words.next() != Some("GET") {
        return Route::NotFound;
    }
    match words.next() {
        Some("/") | Some("/status") => Route::Status,
        Some("/k1fs") => Route::K1fs,
        _ => Route::NotFound,
    }
}

fn status_body() -> String {
    let me = info();
    let mut body = String::from("K1OS/K1K status: ok\n");
    body.push_str(&format!("version: {}\n", env!("CARGO_PKG_VERSION")));
    body.push_str(&format!("uptime_ms: {}\n", me.uptime_ms));
    body.push_str(&format!("utc_epoch: {}\n", clock_realtime()));
    body.push_str(&format!("task_id: {}\n", me.task_id));
    body
}

fn k1fs_body() -> Option<String> {
    let ep = granted("k1fs")?;
    let mut fs = FileClient::new(ep, 16).ok()?;
    let entries = fs.list_utf8("/").ok();
    fs.disconnect();
    let entries = entries?;
    let mut body = String::from("K1OS/K1K status: ok\n");
    for entry in entries {
        body.push_str(&entry.name);
        if entry.is_dir {
            body.push('/');
        }
        body.push('\n');
    }
    Some(body)
}

fn send_all(link: &mut NetLink, sock: u64, mut data: &[u8]) -> bool {
    while !data.is_empty() {
        let n = data.len().min(NET_BUF);
        link.bytes_mut()[..n].copy_from_slice(&data[..n]);
        let r = match link.ask(netproto::SOCK_SEND, sock << 32, n as u64) {
            Some(r) => r,
            None => return false,
        };
        if r[0] != netproto::STATUS_OK || r[1] == 0 || r[1] as usize > n {
            return false;
        }
        data = &data[r[1] as usize..];
    }
    true
}

k1k_rt::main!(main);
