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
mod virtio;

use alloc::vec::Vec;
use k1k_rt::{
    Cap, Message, dev_info, exit, log, mem_map, netproto, send, sleep_ms, try_recv, uptime_ns,
};
use stack::{Event, Stack};
use tcp::{Fail, MAX_SOCKS, Pump, State, TcpPool};
use virtio::Nic;

const DEVICE: Cap = Cap(0);
const RECV_NS: u64 = 10_000_000_000;
const DNS_NS: u64 = 1_500_000_000;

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
const MAX_CLIENTS: usize = 8;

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
    packet: Vec<u8>,
    attempts: u8,
    deadline: u64,
}

struct Service<'a> {
    net: &'a mut Stack,
    dns_server: stack::Ip,
    pool: TcpPool,
    clients: [Option<NetClient>; MAX_CLIENTS],
    accepts: [Option<AcceptWaiter>; MAX_CLIENTS],
    dns: Option<DnsActive>,
}

impl<'a> Service<'a> {
    fn new(net: &'a mut Stack, dns_server: stack::Ip) -> Service<'a> {
        Service {
            net,
            dns_server,
            pool: TcpPool::new(),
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
        let i = self.clients.iter().position(|c| c.is_none())?;
        self.clients[i] = Some(NetClient {
            task,
            buf: None,
            reply_to: None,
            default_sock: None,
            pending: None,
        });
        Some(i)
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
        if sport != 53 || dport != dns::PORT {
            return;
        }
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
                .send_udp(active.server, dns::PORT, 53, &active.packet);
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
            self.net.send_udp(self.dns_server, dns::PORT, 53, &packet);
            self.dns = Some(DnsActive {
                client: idx,
                server: self.dns_server,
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
                match listener {
                    Some(listener) => self.start_accept(idx, listener),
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
            other => {
                log!("unknown request {} from task {}", other, m.sender);
                self.reply_client(idx, p::STATUS_ERR, 0, 0);
            }
        }
    }

    fn owns_socket(&self, client: usize, sock: usize) -> bool {
        let Some(task) = self.clients[client].as_ref().map(|c| c.task) else {
            return false;
        };
        self.pool.info(sock).is_some_and(|info| info.owner == task)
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

    fn start_accept(&mut self, client: usize, listener: usize) {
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

/// Answer ARP and ping, and serve TCP/DNS requests for multiple clients.
fn serve(net: &mut Stack, dns_server: stack::Ip) -> ! {
    Service::new(net, dns_server).run()
}

k1k_rt::main!(main);
