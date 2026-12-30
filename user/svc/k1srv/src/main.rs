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
use k1k_rt::netproto::{self, BUF_SIZE as NET_BUF, NetClient, SockEntry};
use k1k_rt::{clock_realtime, granted, info, log, sleep_ms, time_ms};

const REQUEST_CAP: usize = 4096;
const PORT: u16 = 8080;
const UDP_PORT: u16 = 8081;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Route {
    Status,
    K1fs,
    Metrics,
    Dmesg,
    NotFound,
}

fn main() -> ! {
    let Some(mut link) = NetClient::new() else {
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
    let mut fs = None;
    loop {
        loop {
            match udp_recvfrom(&mut link, udp_handle) {
                UdpPoll::Data(len, src_ip, src_port) => {
                    udp_respond(&mut link, udp_handle, len, src_ip, src_port)
                }
                UdpPoll::Empty | UdpPoll::Error => break,
            }
        }
        match accept_nonblock(&mut link, listener) {
            Some(sock) => {
                serve_connection(&mut link, sock, &mut fs);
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
fn udp_recvfrom(link: &mut NetClient, handle: u64) -> UdpPoll {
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
fn udp_sendto(link: &mut NetClient, handle: u64, dst_ip: u32, dst_port: u16, data: &[u8]) -> bool {
    let n = data.len().min(NET_BUF);
    link.bytes_mut()[..n].copy_from_slice(&data[..n]);
    // UDP_SENDTO packs (dst_port << 16) | len into the high half of word 0.
    let packed = ((dst_port as u64) << 16) | n as u64;
    let r = link.ask_raw(netproto::UDP_SENDTO | (packed << 32), handle, dst_ip as u64);
    r.is_some_and(|r| r[0] == netproto::STATUS_OK)
}

/// Answer a received datagram: "PING" -> pong, "STATUS" -> a status line.
fn udp_respond(link: &mut NetClient, handle: u64, len: usize, src_ip: u32, src_port: u16) {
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
fn accept_nonblock(link: &mut NetClient, listener: u64) -> Option<u64> {
    let r = link.ask(netproto::ACCEPT, listener, netproto::ACCEPT_NONBLOCK)?;
    (r[0] == netproto::STATUS_OK).then_some(r[1])
}

fn serve_connection(link: &mut NetClient, sock: u64, fs: &mut Option<FileClient>) {
    let Some(used) = receive_request(link, sock) else {
        return;
    };
    let route = route(link.bytes().get(..used).unwrap_or(&[]));
    let (status, body) = match route {
        Route::Status => ("200 OK", status_body()),
        Route::K1fs => match k1fs_client(fs).and_then(k1fs_body) {
            Some(body) => ("200 OK", body),
            None => ("404 Not Found", String::from("k1fs unavailable\n")),
        },
        Route::Metrics => match metrics_body(link, fs) {
            Some(body) => ("200 OK", body),
            None => (
                "503 Service Unavailable",
                String::from("telemetry unavailable\n"),
            ),
        },
        Route::Dmesg => {
            let mut buf = [0u8; 4096];
            match k1k_rt::dmesg(&mut buf) {
                Ok(n) => {
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        n
                    );
                    if send_all(link, sock, header.as_bytes()) {
                        send_all(link, sock, &buf[..n]);
                    }
                    return;
                }
                Err(_) => (
                    "503 Service Unavailable",
                    String::from("dmesg unavailable\n"),
                ),
            }
        }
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
fn receive_request(link: &mut NetClient, sock: u64) -> Option<usize> {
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
        Some("/metrics") => Route::Metrics,
        Some("/dmesg") => Route::Dmesg,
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

/// Keep the file connection across requests so repeated probes do not
/// allocate a fresh shared buffer and reply endpoint each time.
fn k1fs_client(fs: &mut Option<FileClient>) -> Option<&mut FileClient> {
    if fs.is_none() {
        *fs = Some(FileClient::new(granted("k1fs")?, 16).ok()?);
    }
    fs.as_mut()
}

fn k1fs_body(fs: &mut FileClient) -> Option<String> {
    let entries = fs.list_utf8("/").ok()?;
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

fn metrics_body(link: &mut NetClient, fs: &mut Option<FileClient>) -> Option<String> {
    let net = link.info().ok()?;
    // The net service has eight TCP and eight UDP slots. Allow ample room for
    // future pool growth while keeping the request bounded by the shared buffer.
    let mut sockets = [SockEntry::default(); 64];
    let count = link.socks(&mut sockets).ok()?;
    let ip = |a: [u8; 4]| format!("{}.{}.{}.{}", a[0], a[1], a[2], a[3]);
    let mut body = format!(
        "{{\"net_ip\":\"{}\",\"net_gateway\":\"{}\",\"net_rx_packets\":{},\"net_tx_packets\":{},\"net_rx_bytes\":{},\"net_tx_bytes\":{},\"net_tcp_active\":{},\"net_udp_active\":{},\"net_socket_count\":{},\"uptime_ms\":{}",
        ip(net.ip),
        ip(net.gateway),
        net.rx_packets,
        net.tx_packets,
        net.rx_bytes,
        net.tx_bytes,
        net.tcp_active,
        net.udp_active,
        count,
        time_ms()
    );
    if granted("k1fs").is_some() {
        let stat = k1fs_client(fs)?.statfs().ok()?;
        body.push_str(&format!(
            ",\"k1fs_block_size\":{},\"k1fs_blocks_total\":{},\"k1fs_blocks_free\":{}",
            stat.block_size, stat.total_blocks, stat.free_blocks
        ));
    }
    body.push_str("}\n");
    Some(body)
}

fn send_all(link: &mut NetClient, sock: u64, mut data: &[u8]) -> bool {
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
