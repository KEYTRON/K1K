//! net — the network driver, running in ring 3. The kernel hands it a virtio
//! network device (slot 0). For now it speaks just enough Ethernet, ARP, IPv4
//! and ICMP to find the gateway and ping it; sockets come on top of this.
#![no_std]
#![no_main]

mod dhcp;
mod dns;
mod stack;
mod tcp;
mod virtio;

use k1k_rt::{Cap, dev_info, exit, log, mem_map, netproto, send, sleep_ms, try_recv, uptime_ns};
use stack::{Event, Stack};
use tcp::{Fail, Tcp};
use virtio::Nic;

const DEVICE: Cap = Cap(0);

fn main() -> ! {
    let info = match dev_info(DEVICE) {
        Ok(i) => i,
        Err(e) => {
            log!("no network device capability ({:?}); nothing to drive", e);
            exit(0);
        }
    };
    log!(
        "pci {:02x}:{:02x}.{} {:04x}:{:04x}",
        info.bus,
        info.slot,
        info.func,
        info.vendor,
        info.device
    );
    let mut nic = match Nic::init(DEVICE) {
        Ok(n) => n,
        Err(e) => {
            log!("virtio-net init failed: {:?}", e);
            exit(2);
        }
    };
    let m = nic.mac;
    log!(
        "virtio-net ready, mac {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
        m[0],
        m[1],
        m[2],
        m[3],
        m[4],
        m[5]
    );
    let Some(lease) = dhcp::acquire(&mut nic) else {
        log!("dhcp: no lease");
        exit(1);
    };
    let (our_ip, gateway) = (lease.ip, lease.router);
    log!(
        "dhcp: leased {}.{}.{}.{}, router {}.{}.{}.{}, dns {}.{}.{}.{}",
        our_ip[0],
        our_ip[1],
        our_ip[2],
        our_ip[3],
        gateway[0],
        gateway[1],
        gateway[2],
        gateway[3],
        lease.dns[0],
        lease.dns[1],
        lease.dns[2],
        lease.dns[3]
    );

    let mut net = Stack::new(nic, our_ip, gateway);
    if !net.resolve_gateway() {
        log!(
            "gateway {}.{}.{}.{} did not answer ARP",
            gateway[0],
            gateway[1],
            gateway[2],
            gateway[3]
        );
        exit(1);
    }
    let g = net.gw_mac;
    log!(
        "gateway is at {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
        g[0],
        g[1],
        g[2],
        g[3],
        g[4],
        g[5]
    );

    net.send_echo(gateway, 1);
    let sent = uptime_ns();
    let mut pinged = false;
    while !pinged && uptime_ns() - sent < 3_000_000_000 {
        if let Event::EchoReply { len, .. } = net.poll() {
            log!(
                "ping {}.{}.{}.{}: reply, {} bytes",
                gateway[0],
                gateway[1],
                gateway[2],
                gateway[3],
                len
            );
            pinged = true;
        }
        sleep_ms(1);
    }
    if !pinged {
        log!("ping: no reply");
        exit(1);
    }

    // Names need a resolver upstream, which a CI box may not have: not fatal.
    match dns::resolve(&mut net, lease.dns, "keytron-prime.org") {
        Some(a) => log!(
            "dns: keytron-prime.org is {}.{}.{}.{}",
            a[0],
            a[1],
            a[2],
            a[3]
        ),
        None => log!("dns: no answer for keytron-prime.org"),
    }

    serve(&mut net, lease.dns)
}

/// Slot 0 is the device, slot 1 the request endpoint.
const REQUESTS: Cap = Cap(1);

/// Reply `(status, value)` to the client, if it has told us where.
fn reply(to: Option<Cap>, status: u64, value: u64) {
    if let Some(ep) = to {
        let _ = send(ep, status, value, 0);
    }
}

#[derive(Clone, Copy)]
struct NetClient {
    task: u64,
    buf: Option<(*mut u8, usize)>,
    reply_to: Option<Cap>,
}

const MAX_CLIENTS: usize = 8;

fn client_slot(clients: &mut [Option<NetClient>; MAX_CLIENTS], task: u64) -> Option<usize> {
    if let Some(i) = clients
        .iter()
        .position(|c| c.is_some_and(|c| c.task == task))
    {
        return Some(i);
    }
    if let Some(i) = clients.iter().position(|c| c.is_none()) {
        clients[i] = Some(NetClient {
            task,
            buf: None,
            reply_to: None,
        });
        return Some(i);
    }
    None
}

fn client_reply(clients: &[Option<NetClient>; MAX_CLIENTS], task: u64) -> Option<Cap> {
    clients
        .iter()
        .flatten()
        .find(|c| c.task == task)
        .and_then(|c| c.reply_to)
}

fn client_buf(clients: &[Option<NetClient>; MAX_CLIENTS], task: u64) -> Option<(*mut u8, usize)> {
    clients
        .iter()
        .flatten()
        .find(|c| c.task == task)
        .and_then(|c| c.buf)
}

/// Answer ARP and ping, and serve TCP/DNS requests for multiple clients.
/// Each client keeps its own buffer and reply endpoint so concurrent services
/// (e.g. `netget` and `warpcheck`) never clobber one another; because there is
/// one underlying TCP slot for now, a second `CONNECT` waits in `pending`
/// until the current owner sends `CLOSE`.
fn serve(net: &mut Stack, dns_server: stack::Ip) -> ! {
    use netproto as p;
    let mut tcp = Tcp::new();
    let mut clients: [Option<NetClient>; MAX_CLIENTS] = [None; MAX_CLIENTS];
    let mut tcp_owner: Option<u64> = None;
    let mut pending: [Option<(u64, u32, u16)>; MAX_CLIENTS] = [None; MAX_CLIENTS];
    log!("up; answering ARP and ping, serving TCP requests");
    loop {
        tcp.pump(net);
        let Ok(m) = try_recv(REQUESTS) else {
            sleep_ms(1);
            continue;
        };
        let sender = m.sender as u64;
        let (op, arg) = (m.words[0] & 0xFFFF_FFFF, m.words[0] >> 32);
        match op {
            p::REGISTER_BUF => match m.cap.map(|c| mem_map(c, true)) {
                Some(Ok(ptr)) => {
                    if let Some(idx) = client_slot(&mut clients, sender) {
                        if let Some(c) = clients[idx].as_mut() {
                            c.buf = Some((ptr, arg as usize * 4096));
                        }
                    }
                }
                other => log!("cannot map the client buffer: {:?}", other),
            },
            p::SET_REPLY => {
                if let Some(idx) = client_slot(&mut clients, sender) {
                    if let Some(c) = clients[idx].as_mut() {
                        c.reply_to = m.cap;
                    }
                }
            }
            p::CONNECT => {
                let ip_u32 = m.words[1] as u32;
                let port = m.words[2] as u16;
                if let Some(owner) = tcp_owner
                    && owner != sender
                {
                    if let Some(slot) = pending.iter_mut().find(|s| s.is_none()) {
                        *slot = Some((sender, ip_u32, port));
                    } else {
                        reply(client_reply(&clients, sender), p::STATUS_ERR, 0);
                    }
                    continue;
                }
                let ip = ip_u32.to_be_bytes();
                let status = match tcp.connect(net, ip, port) {
                    Ok(()) => {
                        tcp_owner = Some(sender);
                        p::STATUS_OK
                    }
                    Err(Fail::Refused) => p::STATUS_REFUSED,
                    Err(Fail::Timeout) => p::STATUS_TIMEOUT,
                    Err(Fail::Closed) => p::STATUS_ERR,
                };
                reply(client_reply(&clients, sender), status, 0);
            }
            p::SEND | p::RECV => {
                let reply_to = client_reply(&clients, sender);
                if tcp_owner != Some(sender) {
                    reply(reply_to, p::STATUS_ERR, 0);
                    continue;
                }
                let (off, len) = (m.words[1] as usize, m.words[2] as usize);
                let Some((ptr, _)) = client_buf(&clients, sender)
                    .filter(|(_, size)| off.saturating_add(len) <= *size)
                else {
                    reply(reply_to, p::STATUS_ERR, 0);
                    continue;
                };
                let area = unsafe { core::slice::from_raw_parts_mut(ptr.add(off), len) };
                let result = if op == p::SEND {
                    tcp.send(net, area)
                } else {
                    tcp.recv(net, area)
                };
                match result {
                    Ok(n) => reply(reply_to, p::STATUS_OK, n as u64),
                    Err(Fail::Timeout) => reply(reply_to, p::STATUS_TIMEOUT, 0),
                    Err(_) => reply(reply_to, p::STATUS_ERR, 0),
                }
            }
            p::RESOLVE => {
                let reply_to = client_reply(&clients, sender);
                let (off, len) = (m.words[1] as usize, m.words[2] as usize);
                let name = client_buf(&clients, sender)
                    .filter(|(_, size)| off.saturating_add(len) <= *size && len <= 253)
                    .and_then(|(ptr, _)| {
                        let bytes = unsafe { core::slice::from_raw_parts(ptr.add(off), len) };
                        core::str::from_utf8(bytes).ok()
                    });
                match name.and_then(|n| dns::resolve(net, dns_server, n)) {
                    Some(ip) => reply(reply_to, p::STATUS_OK, u32::from_be_bytes(ip) as u64),
                    None => reply(reply_to, p::STATUS_ERR, 0),
                }
            }
            p::CLOSE => {
                let reply_to = client_reply(&clients, sender);
                if tcp_owner == Some(sender) {
                    tcp.close(net);
                    tcp_owner = None;
                }
                reply(reply_to, p::STATUS_OK, 0);
                // Hand the freed TCP slot to the next waiting client, if any.
                if tcp_owner.is_none() {
                    for slot in pending.iter_mut() {
                        let Some((waiter, ip_u32, port)) = slot.take() else {
                            continue;
                        };
                        let status = match tcp.connect(net, ip_u32.to_be_bytes(), port) {
                            Ok(()) => {
                                tcp_owner = Some(waiter);
                                p::STATUS_OK
                            }
                            Err(Fail::Refused) => p::STATUS_REFUSED,
                            Err(Fail::Timeout) => p::STATUS_TIMEOUT,
                            Err(Fail::Closed) => p::STATUS_ERR,
                        };
                        reply(client_reply(&clients, waiter), status, 0);
                        if tcp_owner.is_some() {
                            break;
                        }
                    }
                }
            }
            other => log!("unknown request {} from task {}", other, m.sender),
        }
    }
}

k1k_rt::main!(main);
