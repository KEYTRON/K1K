//! net — the network driver, running in ring 3. The kernel hands it a virtio
//! network device (slot 0). Ethernet, ARP, IPv4, ICMP, UDP/DNS and a small
//! multi-socket TCP stack live here; clients reach them through netproto.
#![no_std]
#![no_main]

extern crate alloc;

mod dhcp;
mod dns;
mod stack;
mod tcp;
mod udp;
mod virtio;

use alloc::vec::Vec;
use k1k_rt::{
    Cap, Message, WaitMode, dev_info, dev_irq, exit, irq_bind, log, mem_map, netproto,
    notify_create, notify_wait, send, sleep_ms, try_recv, uptime_ns,
};
use stack::{Event, Stack};
use tcp::{Fail, MAX_SOCKS, Pump, State, TcpPool};
use udp::{MAX_PAYLOAD, MAX_UDP_SOCKS, UdpPool};
use virtio::Nic;

const DEVICE: Cap = Cap(0);
const RECV_NS: u64 = 10_000_000_000;
const DNS_NS: u64 = 1_500_000_000;
/// The host-side fixture resolver (tools/fixture-server.py) answers the
/// k1k.test zone on this UDP port of the gateway.
const FIXTURE_DNS_PORT: u16 = 18793;

/// Whether the name belongs to the local fixture zone.
fn is_fixture_name(name: &str) -> bool {
    let n = name.trim_end_matches('.').as_bytes();
    n.eq_ignore_ascii_case(b"k1k.test")
        || (n.len() > 9 && n[n.len() - 9..].eq_ignore_ascii_case(b".k1k.test"))
}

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

    // Routing and reassembly self-test before any traffic flows.
    if stack::self_test() {
        log!("route/reassembly self-test: ok");
    } else {
        log!("route/reassembly self-test: FAILED");
    }

    // Bind the device's MSI-X vector 0 to a notification before the device is
    // set DRIVER_OK, so no interrupt can be missed. Without it the driver
    // falls back to polling.
    let irq_notify = match (dev_irq(DEVICE), notify_create()) {
        (Ok(irq), Ok(notify)) => match irq_bind(irq, notify) {
            Ok(()) => {
                log!("virtio-net MSI-X bound");
                Some(notify)
            }
            Err(e) => {
                log!("virtio-net MSI-X irq_bind failed ({:?}); polling", e);
                None
            }
        },
        (irq, notify) => {
            log!(
                "virtio-net MSI-X unavailable ({:?} / {:?}); polling",
                irq,
                notify
            );
            None
        }
    };
    let mut nic = match Nic::init(DEVICE, irq_notify.is_some()) {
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
    net.populate_routes(our_ip, lease.mask, gateway);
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
    let mut spins = 0u32;
    while !pinged && uptime_ns() - sent < 3_000_000_000 {
        if let Event::EchoReply { len, .. } = net.poll() {
            // The nanosecond clock, not the tick counter: sleeping a
            // millisecond before the answer lands would add a whole tick to
            // whatever RTT is being measured.
            let rtt_ns = uptime_ns().saturating_sub(sent);
            log!(
                "ping {}.{}.{}.{}: reply, {} bytes, {} us",
                gateway[0],
                gateway[1],
                gateway[2],
                gateway[3],
                len,
                (rtt_ns / 1000).max(1)
            );
            pinged = true;
        }
        // Spin-yield first, so the reply is taken as soon as it arrives and the
        // measured RTT is the real one; sleep only once it is clearly slow.
        if spins < 4096 {
            spins += 1;
            k1k_rt::yield_now();
        } else {
            sleep_ms(1);
        }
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

    // The local fixture zone: tools/fixture-server.py answers on UDP 18793 of
    // the gateway. A boot without it (an offline K1OS image) is not fatal.
    match dns::resolve_port(&mut net, gateway, FIXTURE_DNS_PORT, "k1k.test") {
        Some(a) => log!("dns: k1k.test is {}.{}.{}.{}", a[0], a[1], a[2], a[3]),
        None => log!("dns: no local fixture answer for k1k.test"),
    }

    serve(&mut net, lease.dns, gateway, lease.mask, irq_notify)
}

/// Slot 0 is the device, slot 1 the request endpoint.
const REQUESTS: Cap = Cap(1);
const MAX_CLIENTS: usize = 32;

/// Reply `(status, value, extra)` to the client, if it has told us where.
fn reply(to: Option<Cap>, status: u64, value: u64, extra: u64) {
    if let Some(ep) = to {
        let _ = send(ep, status, value, extra);
    }
}

fn status_for(fail: Fail) -> u64 {
    match fail {
        Fail::Timeout => netproto::STATUS_TIMEOUT,
        Fail::Refused => netproto::STATUS_REFUSED,
        Fail::Closed => netproto::STATUS_ERR,
    }
}

/// Wire IDs are one-based so zero remains an unambiguous error value.
fn wire_id(id: usize) -> u64 {
    id as u64 + 1
}

fn socket_id(raw: u64) -> Option<usize> {
    let id = raw.checked_sub(1)?;
    (id < MAX_SOCKS as u64).then_some(id as usize)
}

/// UDP wire handles are one-based so zero remains an unambiguous error value.
fn udp_socket_id(raw: u64) -> Option<usize> {
    let id = raw.checked_sub(1)?;
    (id < MAX_UDP_SOCKS as u64).then_some(id as usize)
}

enum Pending {
    Connect {
        sock: usize,
    },
    Send {
        sock: usize,
    },
    Recv {
        sock: usize,
        off: usize,
        max: usize,
        deadline: u64,
    },
    Accept {
        listener: usize,
    },
    Resolve {
        name: Vec<u8>,
    },
    UdpRecv {
        handle: usize,
    },
}

struct NetClient {
    task: u64,
    buf: Option<(*mut u8, usize)>,
    reply_to: Option<Cap>,
    /// The socket used by legacy CONNECT/SEND/RECV/CLOSE calls.
    default_sock: Option<usize>,
    pending: Option<Pending>,
}

#[derive(Clone, Copy)]
struct AcceptWaiter {
    listener: usize,
    client: usize,
    task: u64,
}

struct DnsActive {
    client: usize,
    server: stack::Ip,
    port: u16,
    packet: Vec<u8>,
    attempts: u8,
    deadline: u64,
}

struct Service<'a> {
    net: &'a mut Stack,
    dns_server: stack::Ip,
    gateway: stack::Ip,
    mask: stack::Ip,
    pool: TcpPool,
    udp: UdpPool,
    irq_notify: Option<Cap>,
    clients: [Option<NetClient>; MAX_CLIENTS],
    accepts: [Option<AcceptWaiter>; MAX_CLIENTS],
    dns: Option<DnsActive>,
}

impl<'a> Service<'a> {
    fn new(
        net: &'a mut Stack,
        dns_server: stack::Ip,
        gateway: stack::Ip,
        mask: stack::Ip,
        irq_notify: Option<Cap>,
    ) -> Service<'a> {
        Service {
            net,
            dns_server,
            gateway,
            mask,
            pool: TcpPool::new(),
            udp: UdpPool::new(),
            irq_notify,
            clients: core::array::from_fn(|_| None),
            accepts: core::array::from_fn(|_| None),
            dns: None,
        }
    }

    fn client_slot(&mut self, task: u64) -> Option<usize> {
        if let Some(i) = self
            .clients
            .iter()
            .position(|c| c.as_ref().is_some_and(|c| c.task == task))
        {
            return Some(i);
        }
        let free = self.clients.iter().position(|c| c.is_none()).or_else(|| {
            // Reclaim slots left behind by exited/restarted tasks via SYS_TASK_LIST.
            let alive = k1k_rt::task_list();
            let mut reclaimed = None;
            for (idx, slot) in self.clients.iter_mut().enumerate() {
                if let Some(c) = slot.as_ref()
                    && !alive.iter().any(|t| u64::from(t.id) == c.task)
                {
                    if let Some(ep) = c.reply_to {
                        let _ = k1k_rt::cap_drop(ep);
                    }
                    *slot = None;
                    if reclaimed.is_none() {
                        reclaimed = Some(idx);
                    }
                }
            }
            reclaimed
        })?;
        self.clients[free] = Some(NetClient {
            task,
            buf: None,
            reply_to: None,
            default_sock: None,
            pending: None,
        });
        Some(free)
    }

    fn reply_client(&self, client: usize, status: u64, value: u64, extra: u64) {
        let to = self
            .clients
            .get(client)
            .and_then(|c| c.as_ref())
            .and_then(|c| c.reply_to);
        reply(to, status, value, extra);
    }

    fn clear_default(&mut self, sock: usize) {
        for client in self.clients.iter_mut().flatten() {
            if client.default_sock == Some(sock) {
                client.default_sock = None;
            }
        }
    }

    fn run(&mut self) -> ! {
        log!(
            "up; answering ARP and ping, serving {} TCP sockets for {} clients",
            MAX_SOCKS,
            MAX_CLIENTS
        );
        loop {
            let mut worked = false;
            // Drain MSI-X interrupt notifications so a pending interrupt never
            // stalls the device; the frames themselves are picked up by the
            // pump below either way.
            if let Some(notify) = self.irq_notify {
                for _ in 0..64 {
                    if notify_wait(notify, WaitMode::Poll).is_err() {
                        break;
                    }
                    worked = true;
                }
            }
            // Drain frames in bounded batches so IPC cannot be starved by a
            // busy network. Every TCP frame goes through the whole pool.
            for _ in 0..64 {
                match self.pool.pump(self.net) {
                    Pump::Idle => break,
                    Pump::Handled => worked = true,
                    Pump::Event(event) => {
                        worked = true;
                        self.on_event(event);
                    }
                }
            }

            let now = uptime_ns();
            self.pool.tick(self.net, now);
            self.reap_sockets();
            self.complete_clients(now);
            self.complete_accepts();
            self.tick_dns(now);

            // Accept all currently queued requests without waiting for any
            // one of them. Replies are sent by the completion passes above.
            for _ in 0..64 {
                let Ok(m) = try_recv(REQUESTS) else {
                    break;
                };
                worked = true;
                self.request(m, uptime_ns());
            }

            let now = uptime_ns();
            self.reap_sockets();
            self.complete_clients(now);
            self.complete_accepts();
            self.tick_dns(now);
            if !worked {
                sleep_ms(1);
            }
        }
    }

    fn on_event(&mut self, event: Event) {
        match event {
            Event::Udp {
                src,
                sport,
                dport,
                off,
                len,
            } => self.on_udp(src, sport, dport, off, len),
            Event::EchoReply { .. } | Event::Tcp { .. } | Event::None => {}
        }
    }

    fn on_udp(&mut self, src: stack::Ip, sport: u16, dport: u16, off: usize, len: usize) {
        // DNS answers belong to the resolver, not to a UDP socket.
        if self
            .dns
            .as_ref()
            .is_some_and(|active| sport == active.port && dport == dns::PORT)
        {
            let answer = {
                let Some(active) = self.dns.as_ref() else {
                    return;
                };
                if src != active.server {
                    return;
                }
                dns::answer(&self.net.frame[off..off + len])
            };
            if let Some(ip) = answer {
                let client = self.dns.as_ref().map(|d| d.client);
                self.dns = None;
                if let Some(client) = client {
                    self.finish_resolve(client, netproto::STATUS_OK, u32::from_be_bytes(ip) as u64);
                }
            }
            return;
        }
        // Everything else goes to the matching bound UDP socket, if any. The
        // payload is copied out of the frame so the pool borrow is independent.
        let mut buf = [0u8; MAX_PAYLOAD];
        let n = len.min(buf.len());
        buf[..n].copy_from_slice(&self.net.frame[off..off + n]);
        self.udp.deliver(src, sport, dport, &buf[..n]);
    }

    fn finish_resolve(&mut self, client: usize, status: u64, value: u64) {
        if let Some(c) = self.clients.get_mut(client).and_then(|c| c.as_mut())
            && matches!(c.pending, Some(Pending::Resolve { .. }))
        {
            c.pending = None;
            self.reply_client(client, status, value, 0);
        }
    }

    fn tick_dns(&mut self, now: u64) {
        let mut expired = None;
        let mut retry = false;
        if let Some(active) = self.dns.as_mut() {
            if now >= active.deadline {
                if active.attempts >= 3 {
                    expired = Some(active.client);
                } else {
                    active.attempts += 1;
                    active.deadline = now.saturating_add(DNS_NS);
                    retry = true;
                }
            }
        }
        if expired.is_some() {
            self.dns = None;
        }
        if retry && let Some(active) = self.dns.as_ref() {
            self.net
                .send_udp(active.server, dns::PORT, active.port, &active.packet);
        }
        if let Some(client) = expired {
            self.finish_resolve(client, netproto::STATUS_ERR, 0);
        }
        self.pump_dns_queue(now);
    }

    /// Start the oldest queued resolution when the single DNS transaction
    /// slot is free. Other clients remain pending without blocking TCP.
    fn pump_dns_queue(&mut self, now: u64) {
        if self.dns.is_some() {
            return;
        }
        for idx in 0..MAX_CLIENTS {
            let name = {
                let Some(c) = self.clients[idx].as_ref() else {
                    continue;
                };
                match &c.pending {
                    Some(Pending::Resolve { name }) => name.clone(),
                    _ => continue,
                }
            };
            let packet = core::str::from_utf8(&name)
                .ok()
                .and_then(|name| dns::query(name));
            let Some(packet) = packet else {
                if let Some(c) = self.clients[idx].as_mut() {
                    c.pending = None;
                }
                self.reply_client(idx, netproto::STATUS_ERR, 0, 0);
                continue;
            };
            // The fixture zone lives on the gateway's own resolver port, so
            // both sh and libc resolve k1k.test through it.
            let (server, port) = match core::str::from_utf8(&name) {
                Ok(text) if is_fixture_name(text) => (self.gateway, FIXTURE_DNS_PORT),
                _ => (self.dns_server, 53),
            };
            self.net.send_udp(server, dns::PORT, port, &packet);
            self.dns = Some(DnsActive {
                client: idx,
                server,
                port,
                packet,
                attempts: 1,
                deadline: now.saturating_add(DNS_NS),
            });
            break;
        }
    }

    fn request(&mut self, m: Message, now: u64) {
        use netproto as p;
        let sender = m.sender as u64;
        let Some(idx) = self.client_slot(sender) else {
            log!("too many net clients; dropping task {}", m.sender);
            return;
        };
        let op = m.words[0] & 0xFFFF_FFFF;
        let arg = (m.words[0] >> 32) as usize;
        if op != p::REGISTER_BUF
            && op != p::SET_REPLY
            && self.clients[idx]
                .as_ref()
                .is_some_and(|c| c.pending.is_some())
        {
            self.reply_client(idx, p::STATUS_ERR, 0, 0);
            return;
        }

        match op {
            p::OP_INFO | p::OP_SOCKS => self.telemetry(idx, op, m.words[1] as usize),
            p::REGISTER_BUF => match m.cap.map(|c| mem_map(c, true)) {
                Some(Ok(ptr)) if arg > 0 && arg <= 1024 => {
                    if let Some(c) = self.clients[idx].as_mut() {
                        c.buf = Some((ptr, arg * 4096));
                    }
                }
                other => log!("cannot map the client buffer: {:?}", other),
            },
            p::SET_REPLY => {
                if let Some(c) = self.clients[idx].as_mut() {
                    c.reply_to = m.cap;
                }
            }
            p::LISTEN => {
                let result = self.pool.listen(sender, m.words[1] as u16);
                match result {
                    Ok(listener) => self.reply_client(idx, p::STATUS_OK, wire_id(listener), 0),
                    Err(_) => self.reply_client(idx, p::STATUS_ERR, 0, 0),
                }
            }
            p::ACCEPT => {
                let listener = socket_id(m.words[1]);
                let nonblock = m.words[2] & netproto::ACCEPT_NONBLOCK != 0;
                match listener {
                    Some(listener) => self.start_accept(idx, listener, nonblock),
                    None => self.reply_client(idx, p::STATUS_ERR, 0, 0),
                }
            }
            p::CONNECT => {
                let old = self.clients[idx].as_ref().and_then(|c| c.default_sock);
                if old.is_some_and(|sock| self.pool.info(sock).is_some()) {
                    self.reply_client(idx, p::STATUS_ERR, 0, 0);
                    return;
                }
                let ip = (m.words[1] as u32).to_be_bytes();
                let port = m.words[2] as u16;
                match self.pool.connect(self.net, sender, ip, port, now) {
                    Ok(sock) => {
                        if let Some(c) = self.clients[idx].as_mut() {
                            c.default_sock = Some(sock);
                            c.pending = Some(Pending::Connect { sock });
                        }
                    }
                    Err(fail) => self.reply_client(idx, status_for(fail), 0, 0),
                }
            }
            p::SEND | p::SOCK_SEND => {
                let (sock, off, len) = if op == p::SEND {
                    let sock = self.clients[idx].as_ref().and_then(|c| c.default_sock);
                    (sock, m.words[1] as usize, m.words[2] as usize)
                } else {
                    let packed = m.words[1];
                    (
                        socket_id(packed >> 32),
                        (packed & 0xFFFF_FFFF) as usize,
                        m.words[2] as usize,
                    )
                };
                let Some(sock) = sock else {
                    self.reply_client(idx, p::STATUS_ERR, 0, 0);
                    return;
                };
                self.begin_send(idx, sock, off, len, now);
            }
            p::RECV | p::SOCK_RECV => {
                let (sock, off, max) = if op == p::RECV {
                    let sock = self.clients[idx].as_ref().and_then(|c| c.default_sock);
                    (sock, m.words[1] as usize, m.words[2] as usize)
                } else {
                    let packed = m.words[1];
                    (
                        socket_id(packed >> 32),
                        (packed & 0xFFFF_FFFF) as usize,
                        m.words[2] as usize,
                    )
                };
                let Some(sock) = sock else {
                    self.reply_client(idx, p::STATUS_ERR, 0, 0);
                    return;
                };
                self.begin_recv(idx, sock, off, max, now);
            }
            p::CLOSE => {
                let sock = self.clients[idx].as_ref().and_then(|c| c.default_sock);
                if let Some(sock) = sock {
                    let result = self.pool.close(self.net, sock, now);
                    self.clear_default(sock);
                    match result {
                        Ok(()) => self.reply_client(idx, p::STATUS_OK, 0, 0),
                        Err(fail) => self.reply_client(idx, status_for(fail), 0, 0),
                    }
                } else {
                    self.reply_client(idx, p::STATUS_OK, 0, 0);
                }
            }
            p::SOCK_CLOSE => {
                let Some(sock) = socket_id(m.words[1]) else {
                    self.reply_client(idx, p::STATUS_ERR, 0, 0);
                    return;
                };
                if !self.owns_socket(idx, sock) {
                    self.reply_client(idx, p::STATUS_ERR, 0, 0);
                    return;
                }
                match self.pool.close(self.net, sock, now) {
                    Ok(()) => {
                        self.clear_default(sock);
                        self.reply_client(idx, p::STATUS_OK, 0, 0);
                    }
                    Err(fail) => self.reply_client(idx, status_for(fail), 0, 0),
                }
            }
            p::RESOLVE => {
                let (off, len) = (m.words[1] as usize, m.words[2] as usize);
                let name = self.clients[idx]
                    .as_ref()
                    .and_then(|c| c.buf)
                    .filter(|(_, size)| {
                        off.checked_add(len).is_some_and(|end| end <= *size)
                            && len > 0
                            && len <= 253
                    })
                    .map(|(ptr, _)| {
                        let bytes = unsafe { core::slice::from_raw_parts(ptr.add(off), len) };
                        bytes.to_vec()
                    });
                let Some(name) = name else {
                    self.reply_client(idx, p::STATUS_ERR, 0, 0);
                    return;
                };
                if core::str::from_utf8(&name)
                    .ok()
                    .and_then(|name| dns::query(name))
                    .is_none()
                {
                    self.reply_client(idx, p::STATUS_ERR, 0, 0);
                    return;
                }
                if let Some(c) = self.clients[idx].as_mut() {
                    c.pending = Some(Pending::Resolve { name });
                }
                self.pump_dns_queue(now);
            }
            p::UDP_BIND => {
                let port = m.words[1] as u16;
                match self.udp.bind(sender, port) {
                    Some((handle, bound)) => {
                        self.reply_client(idx, p::STATUS_OK, handle as u64 + 1, bound as u64)
                    }
                    None => self.reply_client(idx, p::STATUS_ERR, 0, 0),
                }
            }
            p::UDP_SENDTO => {
                let Some(handle) = udp_socket_id(m.words[1]) else {
                    self.reply_client(idx, p::STATUS_ERR, 0, 0);
                    return;
                };
                if !self.owns_udp(idx, handle) {
                    self.reply_client(idx, p::STATUS_ERR, 0, 0);
                    return;
                }
                let dst = (m.words[2] as u32).to_be_bytes();
                // The third argument rides in the high half of word 0 (word 3
                // is the capability slot): (dst_port << 16) | len.
                let packed = (m.words[0] >> 32) as u32;
                let dport = (packed >> 16) as u16;
                let len = (packed & 0xFFFF) as usize;
                let buf = self.clients[idx].as_ref().and_then(|c| c.buf);
                let Some((ptr, size)) = buf else {
                    self.reply_client(idx, p::STATUS_ERR, 0, 0);
                    return;
                };
                if len > size || len > MAX_PAYLOAD {
                    self.reply_client(idx, p::STATUS_ERR, 0, 0);
                    return;
                }
                let data = unsafe { core::slice::from_raw_parts(ptr, len) };
                if self.udp.sendto(self.net, handle, dst, dport, data) {
                    self.reply_client(idx, p::STATUS_OK, len as u64, 0);
                } else {
                    self.reply_client(idx, p::STATUS_ERR, 0, 0);
                }
            }
            p::UDP_RECVFROM => {
                let Some(handle) = udp_socket_id(m.words[1]) else {
                    self.reply_client(idx, p::STATUS_ERR, 0, 0);
                    return;
                };
                if !self.owns_udp(idx, handle) {
                    self.reply_client(idx, p::STATUS_ERR, 0, 0);
                    return;
                }
                let nonblock = m.words[2] & 1 != 0;
                let buf = self.clients[idx].as_ref().and_then(|c| c.buf);
                let Some((ptr, size)) = buf else {
                    self.reply_client(idx, p::STATUS_ERR, 0, 0);
                    return;
                };
                let out = unsafe { core::slice::from_raw_parts_mut(ptr, size.min(MAX_PAYLOAD)) };
                match self.udp.recvfrom(handle, out) {
                    Some((len, src, sport)) => {
                        let packed = ((sport as u64) << 32) | u32::from_be_bytes(src) as u64;
                        self.reply_client(idx, p::STATUS_OK, len as u64, packed);
                    }
                    None if nonblock => self.reply_client(idx, p::STATUS_AGAIN, 0, 0),
                    None => {
                        // Blocking: park the request until a datagram arrives.
                        if let Some(c) = self.clients[idx].as_mut() {
                            c.pending = Some(Pending::UdpRecv { handle });
                        }
                    }
                }
            }
            p::UDP_CLOSE => {
                let Some(handle) = udp_socket_id(m.words[1]) else {
                    self.reply_client(idx, p::STATUS_ERR, 0, 0);
                    return;
                };
                if !self.owns_udp(idx, handle) {
                    self.reply_client(idx, p::STATUS_ERR, 0, 0);
                    return;
                }
                self.udp.close(handle);
                // Wake any blocked RECVFROM waiter on this socket.
                self.fail_udp_waiters(handle);
                self.reply_client(idx, p::STATUS_OK, 0, 0);
            }
            other => {
                log!("unknown request {} from task {}", other, m.sender);
                self.reply_client(idx, p::STATUS_ERR, 0, 0);
            }
        }
    }

    fn telemetry(&self, idx: usize, op: u64, max: usize) {
        use netproto as p;
        let Some((ptr, len)) = self.clients[idx].as_ref().and_then(|c| c.buf) else {
            self.reply_client(idx, p::STATUS_ERR, 0, 0);
            return;
        };
        let buf = unsafe { core::slice::from_raw_parts_mut(ptr, len) };
        let tcp = (0..MAX_SOCKS)
            .filter_map(|id| self.pool.info(id))
            .filter(|s| !matches!(s.state, State::Closed | State::Reset));
        let udp = (0..MAX_UDP_SOCKS).filter_map(|id| self.udp.info(id));
        if op == p::OP_INFO {
            let info = p::NetInfo {
                ip: self.net.ip,
                mask: self.mask,
                gateway: self.gateway,
                dns: self.dns_server,
                mac: self.net.nic.mac,
                rx_packets: self.net.nic.rx_packets,
                tx_packets: self.net.nic.tx_packets,
                rx_bytes: self.net.nic.rx_bytes,
                tx_bytes: self.net.nic.tx_bytes,
                tcp_active: tcp.count() as u32,
                udp_active: udp.count() as u32,
                msix_enabled: u8::from(self.irq_notify.is_some()),
            };
            if info.encode(buf) {
                self.reply_client(idx, p::STATUS_OK, p::NetInfo::WIRE_SIZE as u64, 0);
            } else {
                self.reply_client(idx, p::STATUS_ERR, 0, 0);
            }
            return;
        }
        let entries = tcp
            .map(|s| p::SockEntry {
                proto: 6,
                state: match s.state {
                    State::Closed => p::SOCK_CLOSED,
                    State::Listen => p::SOCK_LISTEN,
                    State::SynSent => p::SOCK_SYN_SENT,
                    State::SynReceived => p::SOCK_SYN_RECEIVED,
                    State::Established => p::SOCK_ESTABLISHED,
                    State::FinWait => p::SOCK_FIN_WAIT,
                    State::Reset => p::SOCK_RESET,
                },
                local_port: s.local_port,
                remote_ip: s.remote_ip,
                remote_port: s.remote_port,
            })
            .chain(udp.map(|(_, port)| p::SockEntry {
                proto: 17,
                state: p::SOCK_BOUND,
                local_port: port,
                remote_ip: [0; 4],
                remote_port: 0,
            }));
        let mut count = 0;
        for (entry, dst) in entries
            .take(max)
            .zip(buf.chunks_exact_mut(p::SockEntry::WIRE_SIZE))
        {
            entry.encode(dst);
            count += 1;
        }
        self.reply_client(idx, p::STATUS_OK, count, 0);
    }

    fn owns_socket(&self, client: usize, sock: usize) -> bool {
        let Some(task) = self.clients[client].as_ref().map(|c| c.task) else {
            return false;
        };
        self.pool.info(sock).is_some_and(|info| info.owner == task)
    }

    fn owns_udp(&self, client: usize, handle: usize) -> bool {
        let Some(task) = self.clients[client].as_ref().map(|c| c.task) else {
            return false;
        };
        self.udp
            .info(handle)
            .is_some_and(|(owner, _)| owner == task)
    }

    /// Reply to every blocked UDP_RECVFROM waiter on a closed socket.
    fn fail_udp_waiters(&mut self, handle: usize) {
        use netproto as p;
        for idx in 0..MAX_CLIENTS {
            let mut reply_to = None;
            if let Some(c) = self.clients[idx].as_mut()
                && matches!(c.pending, Some(Pending::UdpRecv { handle: h }) if h == handle)
            {
                c.pending = None;
                reply_to = c.reply_to;
            }
            if reply_to.is_some() {
                reply(reply_to, p::STATUS_ERR, 0, 0);
            }
        }
    }

    fn begin_send(&mut self, client: usize, sock: usize, off: usize, len: usize, now: u64) {
        use netproto as p;
        let (task, buf) = {
            let Some(c) = self.clients[client].as_ref() else {
                return;
            };
            (c.task, c.buf)
        };
        let Some((ptr, size)) = buf else {
            self.reply_client(client, p::STATUS_ERR, 0, 0);
            return;
        };
        if off.checked_add(len).is_none_or(|end| end > size)
            || !self
                .pool
                .info(sock)
                .is_some_and(|info| info.owner == task && info.state == State::Established)
        {
            self.reply_client(client, p::STATUS_ERR, 0, 0);
            return;
        }
        let area = unsafe { core::slice::from_raw_parts(ptr.add(off), len) };
        match self.pool.start_send(self.net, sock, area, now) {
            Ok(()) => {
                if let Some(c) = self.clients[client].as_mut() {
                    c.pending = Some(Pending::Send { sock });
                }
            }
            Err(fail) => self.reply_client(client, status_for(fail), 0, 0),
        }
    }

    fn begin_recv(&mut self, client: usize, sock: usize, off: usize, max: usize, now: u64) {
        use netproto as p;
        let (task, buf) = {
            let Some(c) = self.clients[client].as_ref() else {
                return;
            };
            (c.task, c.buf)
        };
        let Some((ptr, size)) = buf else {
            self.reply_client(client, p::STATUS_ERR, 0, 0);
            return;
        };
        if off.checked_add(max).is_none_or(|end| end > size)
            || !self.pool.info(sock).is_some_and(|info| {
                info.owner == task && matches!(info.state, State::Established | State::FinWait)
            })
        {
            self.reply_client(client, p::STATUS_ERR, 0, 0);
            return;
        }
        if max == 0 {
            self.reply_client(client, p::STATUS_OK, 0, 0);
            return;
        }
        // Keep the pointer only as a validated raw address; the actual copy
        // happens when data or EOF is ready, while this client is waiting.
        let _ = ptr;
        if let Some(c) = self.clients[client].as_mut() {
            c.pending = Some(Pending::Recv {
                sock,
                off,
                max,
                deadline: now.saturating_add(RECV_NS),
            });
        }
    }

    fn start_accept(&mut self, client: usize, listener: usize, nonblock: bool) {
        use netproto as p;
        let Some(task) = self.clients[client].as_ref().map(|c| c.task) else {
            self.reply_client(client, p::STATUS_ERR, 0, 0);
            return;
        };
        let valid = self
            .pool
            .info(listener)
            .is_some_and(|info| info.owner == task && info.state == State::Listen);
        if !valid {
            self.reply_client(client, p::STATUS_ERR, 0, 0);
            return;
        }
        if let Some(sock) = self.pool.accept_ready(listener)
            && let Some(peer) = self.pool.mark_accepted(sock, task)
        {
            self.reply_client(client, p::STATUS_OK, wire_id(sock), peer);
            return;
        }
        if nonblock {
            // Nothing pending and the caller does not want to wait.
            self.reply_client(client, p::STATUS_AGAIN, 0, 0);
            return;
        }
        let Some(slot) = self.accepts.iter().position(|w| w.is_none()) else {
            self.reply_client(client, p::STATUS_ERR, 0, 0);
            return;
        };
        self.accepts[slot] = Some(AcceptWaiter {
            listener,
            client,
            task,
        });
        if let Some(c) = self.clients[client].as_mut() {
            c.pending = Some(Pending::Accept { listener });
        }
    }

    /// Complete passive accepts after every pump and after every ACCEPT
    /// request. If no waiter exists, the child stays unaccepted in the pool.
    fn complete_accepts(&mut self) {
        use netproto as p;
        for wi in 0..MAX_CLIENTS {
            let Some(waiter) = self.accepts[wi] else {
                continue;
            };
            let valid = self.clients[waiter.client].as_ref().is_some_and(|c| {
                c.task == waiter.task
                    && matches!(
                        &c.pending,
                        Some(Pending::Accept { listener }) if *listener == waiter.listener
                    )
            });
            if !valid {
                self.accepts[wi] = None;
                continue;
            }
            let Some(sock) = self.pool.accept_ready(waiter.listener) else {
                continue;
            };
            let Some(peer) = self.pool.mark_accepted(sock, waiter.task) else {
                continue;
            };
            self.accepts[wi] = None;
            if let Some(c) = self.clients[waiter.client].as_mut() {
                c.pending = None;
            }
            self.reply_client(waiter.client, p::STATUS_OK, wire_id(sock), peer);
        }
    }

    fn complete_clients(&mut self, now: u64) {
        use netproto as p;
        for idx in 0..MAX_CLIENTS {
            let pending = self.clients[idx].as_mut().and_then(|c| c.pending.take());
            let Some(pending) = pending else {
                continue;
            };
            match pending {
                Pending::Connect { sock } => {
                    if self.pool.connected(sock) {
                        self.reply_client(idx, p::STATUS_OK, 0, 0);
                    } else if self.pool.info(sock).is_some() {
                        if let Some(c) = self.clients[idx].as_mut() {
                            c.pending = Some(Pending::Connect { sock });
                        }
                    } else {
                        self.reply_client(idx, p::STATUS_ERR, 0, 0);
                    }
                }
                Pending::Send { sock } => {
                    if let Some(n) = self.pool.take_send_done(sock) {
                        self.reply_client(idx, p::STATUS_OK, n as u64, 0);
                    } else if self.pool.info(sock).is_some() {
                        if let Some(c) = self.clients[idx].as_mut() {
                            c.pending = Some(Pending::Send { sock });
                        }
                    } else {
                        self.reply_client(idx, p::STATUS_ERR, 0, 0);
                    }
                }
                Pending::Recv {
                    sock,
                    off,
                    max,
                    deadline,
                } => {
                    if now >= deadline {
                        self.reply_client(idx, p::STATUS_TIMEOUT, 0, 0);
                        continue;
                    }
                    let buf = self.clients[idx].as_ref().and_then(|c| c.buf);
                    let Some((ptr, size)) = buf else {
                        self.reply_client(idx, p::STATUS_ERR, 0, 0);
                        continue;
                    };
                    if off.checked_add(max).is_none_or(|end| end > size) {
                        self.reply_client(idx, p::STATUS_ERR, 0, 0);
                        continue;
                    }
                    let out = unsafe { core::slice::from_raw_parts_mut(ptr.add(off), max) };
                    match self.pool.recv(self.net, sock, out) {
                        Ok(Some(n)) => self.reply_client(idx, p::STATUS_OK, n as u64, 0),
                        Ok(None) => {
                            if let Some(c) = self.clients[idx].as_mut() {
                                c.pending = Some(Pending::Recv {
                                    sock,
                                    off,
                                    max,
                                    deadline,
                                });
                            }
                        }
                        Err(fail) => self.reply_client(idx, status_for(fail), 0, 0),
                    }
                }
                Pending::Accept { listener } => {
                    if let Some(c) = self.clients[idx].as_mut() {
                        c.pending = Some(Pending::Accept { listener });
                    }
                }
                Pending::Resolve { name } => {
                    if let Some(c) = self.clients[idx].as_mut() {
                        c.pending = Some(Pending::Resolve { name });
                    }
                }
                Pending::UdpRecv { handle } => {
                    if !self.owns_udp(idx, handle) {
                        self.reply_client(idx, p::STATUS_ERR, 0, 0);
                        continue;
                    }
                    let buf = self.clients[idx].as_ref().and_then(|c| c.buf);
                    let Some((ptr, size)) = buf else {
                        self.reply_client(idx, p::STATUS_ERR, 0, 0);
                        continue;
                    };
                    let out =
                        unsafe { core::slice::from_raw_parts_mut(ptr, size.min(MAX_PAYLOAD)) };
                    match self.udp.recvfrom(handle, out) {
                        Some((len, src, sport)) => {
                            let packed = ((sport as u64) << 32) | u32::from_be_bytes(src) as u64;
                            self.reply_client(idx, p::STATUS_OK, len as u64, packed);
                        }
                        None => {
                            // Still nothing; keep waiting for a datagram.
                            if let Some(c) = self.clients[idx].as_mut() {
                                c.pending = Some(Pending::UdpRecv { handle });
                            }
                        }
                    }
                }
            }
        }
    }

    /// Reply to operations tied to a failed/closed socket, then release its
    /// slot. Passive children also wake any ACCEPT waiter on their listener.
    fn reap_sockets(&mut self) {
        for sock in 0..MAX_SOCKS {
            let failure = self.pool.failure(sock);
            let closed = self.pool.closed(sock);
            if failure.is_none() && !closed {
                continue;
            }
            let info = self.pool.info(sock);
            let fail = failure.unwrap_or(Fail::Closed);
            self.fail_socket_clients(sock, fail);
            self.fail_accepts_for(sock, info, fail);
            self.clear_default(sock);
            self.pool.release(sock);
        }
    }

    fn fail_socket_clients(&mut self, sock: usize, fail: Fail) {
        for idx in 0..MAX_CLIENTS {
            let mut reply_to = None;
            if let Some(c) = self.clients[idx].as_mut() {
                let matches = match &c.pending {
                    Some(Pending::Connect { sock: id })
                    | Some(Pending::Send { sock: id })
                    | Some(Pending::Recv { sock: id, .. }) => *id == sock,
                    _ => false,
                };
                if matches {
                    c.pending = None;
                    if c.default_sock == Some(sock) {
                        c.default_sock = None;
                    }
                    reply_to = c.reply_to;
                }
            }
            if reply_to.is_some() {
                reply(reply_to, status_for(fail), 0, 0);
            }
        }
    }

    fn fail_accepts_for(&mut self, sock: usize, info: Option<tcp::SocketInfo>, fail: Fail) {
        for idx in 0..MAX_CLIENTS {
            let Some(waiter) = self.accepts[idx] else {
                continue;
            };
            let matches = waiter.listener == sock
                || info
                    .is_some_and(|info| info.listener == Some(waiter.listener) && !info.accepted);
            if !matches {
                continue;
            }
            self.accepts[idx] = None;
            let mut reply_to = None;
            if let Some(c) = self.clients[waiter.client].as_mut()
                && c.task == waiter.task
                && matches!(
                    &c.pending,
                    Some(Pending::Accept { listener }) if *listener == waiter.listener
                )
            {
                c.pending = None;
                reply_to = c.reply_to;
            }
            if reply_to.is_some() {
                reply(reply_to, status_for(fail), 0, 0);
            }
        }
    }
}

/// Answer ARP and ping, and serve TCP/UDP/DNS requests for multiple clients.
fn serve(
    net: &mut Stack,
    dns_server: stack::Ip,
    gateway: stack::Ip,
    mask: stack::Ip,
    irq_notify: Option<Cap>,
) -> ! {
    Service::new(net, dns_server, gateway, mask, irq_notify).run()
}

k1k_rt::main!(main);
