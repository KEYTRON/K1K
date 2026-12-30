//! A small multi-socket TCP stack.
//!
//! There is no thread or blocking wait in this module.  `TcpPool::pump` routes
//! one received segment to its socket, and `TcpPool::tick` drives retransmits
//! and the next stop-and-wait transmit chunk.  The service loop can therefore
//! service IPC requests and every socket between any two packets.

extern crate alloc;

use alloc::boxed::Box;
use alloc::vec::Vec;
use k1k_rt::uptime_ns;

use crate::stack::{Event, Ip, Stack, fold, sum};

pub const MSS: usize = 1360;
pub const RX: usize = 16384;
pub const MAX_SOCKS: usize = 8;
const MAX_ATTEMPTS: u8 = 5;
const RETRY_NS: u64 = 1_000_000_000;
const CLOSE_NS: u64 = 1_000_000_000;

const FIN: u8 = 1;
const SYN: u8 = 2;
const RST: u8 = 4;
const PSH: u8 = 8;
const ACK: u8 = 16;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum State {
    Closed,
    Listen,
    SynSent,
    SynReceived,
    Established,
    FinWait,
    Reset,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fail {
    Timeout,
    Refused,
    Closed,
}

/// The result of asking the pool for one frame.  TCP frames are consumed by
/// the pool; UDP and other events go back to the service loop (notably DNS).
pub enum Pump {
    Idle,
    Handled,
    Event(Event),
}

#[derive(Clone, Copy, Debug)]
pub struct SocketInfo {
    pub owner: u64,
    pub state: State,
    pub local_port: u16,
    pub remote_ip: Ip,
    pub remote_port: u16,
    pub listener: Option<usize>,
    pub accepted: bool,
}

#[derive(Clone, Copy)]
struct Inflight {
    seq: u32,
    end: u32,
    off: usize,
    len: usize,
    attempts: u8,
    deadline: u64,
}

#[derive(Clone, Copy, Default)]
struct Effect {
    ack: bool,
    resend_syn: bool,
}

pub struct Tcp {
    state: State,
    owner: u64,
    lport: u16,
    rip: Ip,
    rport: u16,
    snd_una: u32,
    snd_nxt: u32,
    rcv_nxt: u32,
    rx: Box<[u8]>,
    head: usize,
    len: usize,
    fin: bool,
    accepted: bool,
    listener: Option<usize>,
    handshake_complete: bool,
    iss: u32,
    attempts: u8,
    deadline: u64,
    tx: Vec<u8>,
    tx_pos: usize,
    inflight: Option<Inflight>,
    send_active: bool,
    send_done: bool,
    send_len: usize,
    failure: Option<Fail>,
    close_sent: bool,
    close_done: bool,
}

/// `a` is at or after `b` in sequence space.
fn geq(a: u32, b: u32) -> bool {
    a.wrapping_sub(b) < 0x8000_0000
}

impl Tcp {
    fn new(owner: u64) -> Tcp {
        // Do not put an RX array in the service's 64 KiB stack frame.  The
        // allocation belongs to the socket and is released with its slot.
        let mut rx = Vec::with_capacity(RX);
        rx.resize(RX, 0);
        Tcp {
            state: State::Closed,
            owner,
            lport: 0,
            rip: [0; 4],
            rport: 0,
            snd_una: 0,
            snd_nxt: 0,
            rcv_nxt: 0,
            rx: rx.into_boxed_slice(),
            head: 0,
            len: 0,
            fin: false,
            accepted: false,
            listener: None,
            handshake_complete: false,
            iss: 0,
            attempts: 0,
            deadline: 0,
            tx: Vec::new(),
            tx_pos: 0,
            inflight: None,
            send_active: false,
            send_done: false,
            send_len: 0,
            failure: None,
            close_sent: false,
            close_done: false,
        }
    }

    fn segment(&self, s: &mut Stack, flags: u8, seq: u32, data: &[u8]) {
        let mut p = [0u8; 1500];
        let syn = flags & SYN != 0;
        let hdr = if syn { 24 } else { 20 };
        let total = hdr + data.len();
        if total > p.len() {
            return;
        }
        p[0..2].copy_from_slice(&self.lport.to_be_bytes());
        p[2..4].copy_from_slice(&self.rport.to_be_bytes());
        p[4..8].copy_from_slice(&seq.to_be_bytes());
        p[8..12].copy_from_slice(&self.rcv_nxt.to_be_bytes());
        p[12] = (hdr as u8 / 4) << 4;
        p[13] = flags;
        let win = self.rx.len().saturating_sub(self.len).min(0xFFFF) as u16;
        p[14..16].copy_from_slice(&win.to_be_bytes());
        if syn {
            p[20..24].copy_from_slice(&[2, 4, (MSS >> 8) as u8, MSS as u8]);
        }
        p[hdr..total].copy_from_slice(data);
        let acc = sum(&s.ip, 0);
        let acc = sum(&self.rip, acc) + 6 + total as u32;
        let c = fold(sum(&p[..total], acc));
        p[16..18].copy_from_slice(&c.to_be_bytes());
        s.send_ip(6, self.rip, &p[..total]);
    }

    fn ack(&self, s: &mut Stack) {
        self.segment(s, ACK, self.snd_nxt, &[]);
    }

    fn fail(&mut self, fail: Fail) {
        if self.failure.is_none() {
            self.failure = Some(fail);
        }
        self.state = State::Reset;
        self.inflight = None;
    }

    /// Apply one segment without doing I/O.  The caller sends any requested
    /// ACK and drives the transmit state afterwards, which keeps frame borrows
    /// short and makes the state transitions explicit.
    fn on_segment(&mut self, flags: u8, seq: u32, ack: u32, data: &[u8]) -> Effect {
        if flags & RST != 0 {
            if self.state != State::Closed && self.state != State::Listen {
                let fail = if self.state == State::SynSent {
                    Fail::Refused
                } else {
                    Fail::Closed
                };
                self.fail(fail);
            }
            return Effect::default();
        }
        match self.state {
            State::SynSent => {
                if flags & (SYN | ACK) == SYN | ACK && ack == self.snd_nxt {
                    self.rcv_nxt = seq.wrapping_add(1);
                    self.snd_una = ack;
                    self.handshake_complete = true;
                    self.state = State::Established;
                    return Effect {
                        ack: true,
                        resend_syn: false,
                    };
                }
                Effect::default()
            }
            State::SynReceived => {
                if flags & SYN != 0 && flags & ACK == 0 {
                    return Effect {
                        ack: false,
                        resend_syn: true,
                    };
                }
                if flags & ACK != 0 && ack == self.snd_nxt && seq == self.rcv_nxt {
                    self.snd_una = ack;
                    self.handshake_complete = true;
                    self.state = State::Established;
                    return self.on_established(flags, seq, ack, data);
                }
                Effect::default()
            }
            State::Established | State::FinWait => self.on_established(flags, seq, ack, data),
            State::Closed | State::Listen | State::Reset => Effect::default(),
        }
    }

    fn on_established(&mut self, flags: u8, seq: u32, ack: u32, data: &[u8]) -> Effect {
        let mut effect = Effect::default();
        if flags & ACK != 0 && geq(ack, self.snd_una) && geq(self.snd_nxt, ack) {
            self.snd_una = ack;
            if let Some(inflight) = self.inflight
                && geq(ack, inflight.end)
            {
                self.tx_pos = inflight.off + inflight.len;
                self.inflight = None;
                if self.tx_pos >= self.tx.len() {
                    self.send_done = true;
                }
            }
        }

        // A retransmitted SYN-ACK needs another final ACK even though the
        // connection is already established.
        if flags & SYN != 0 {
            effect.ack = true;
        }
        if !data.is_empty() {
            effect.ack = true;
            if seq == self.rcv_nxt {
                let n = data.len().min(self.rx.len().saturating_sub(self.len));
                for &b in &data[..n] {
                    let at = (self.head + self.len) % self.rx.len();
                    self.rx[at] = b;
                    self.len += 1;
                }
                self.rcv_nxt = self.rcv_nxt.wrapping_add(n as u32);
            }
        }
        if flags & FIN != 0 && !self.fin && seq.wrapping_add(data.len() as u32) == self.rcv_nxt {
            self.rcv_nxt = self.rcv_nxt.wrapping_add(1);
            self.fin = true;
            effect.ack = true;
        }
        if self.state == State::FinWait && self.close_sent && geq(self.snd_una, self.snd_nxt) {
            self.close_done = true;
        }
        effect
    }

    fn drive_send(&mut self, s: &mut Stack, now: u64) {
        if self.state != State::Established
            || !self.send_active
            || self.send_done
            || self.inflight.is_some()
        {
            return;
        }
        if self.tx_pos >= self.tx.len() {
            self.send_done = true;
            return;
        }
        let off = self.tx_pos;
        let len = (self.tx.len() - off).min(MSS);
        let seq = self.snd_nxt;
        let end = seq.wrapping_add(len as u32);
        self.snd_nxt = end;
        self.inflight = Some(Inflight {
            seq,
            end,
            off,
            len,
            attempts: 1,
            deadline: now.saturating_add(RETRY_NS),
        });
        self.segment(s, PSH | ACK, seq, &self.tx[off..off + len]);
    }

    fn tick(&mut self, s: &mut Stack, now: u64) {
        match self.state {
            State::SynSent | State::SynReceived => {
                if now >= self.deadline {
                    if self.attempts >= MAX_ATTEMPTS {
                        self.fail(Fail::Timeout);
                    } else {
                        self.attempts += 1;
                        let flags = if self.state == State::SynSent {
                            SYN
                        } else {
                            SYN | ACK
                        };
                        self.segment(s, flags, self.iss, &[]);
                        self.deadline = now.saturating_add(RETRY_NS);
                    }
                }
            }
            State::FinWait => {
                if self.close_done || now >= self.deadline {
                    self.close_done = true;
                    self.state = State::Closed;
                }
            }
            _ => {}
        }

        if self.state == State::Established && self.send_active && !self.send_done {
            if let Some(mut inflight) = self.inflight {
                if now >= inflight.deadline {
                    if inflight.attempts >= MAX_ATTEMPTS {
                        self.fail(Fail::Timeout);
                    } else {
                        inflight.attempts += 1;
                        inflight.deadline = now.saturating_add(RETRY_NS);
                        self.inflight = Some(inflight);
                        self.segment(
                            s,
                            PSH | ACK,
                            inflight.seq,
                            &self.tx[inflight.off..inflight.off + inflight.len],
                        );
                    }
                }
            } else {
                self.drive_send(s, now);
            }
        }
    }

    fn start_send(&mut self, s: &mut Stack, data: &[u8], now: u64) -> Result<(), Fail> {
        if self.state != State::Established
            || !self.handshake_complete
            || self.send_active
            || self.failure.is_some()
        {
            return Err(Fail::Closed);
        }
        self.tx.clear();
        self.tx.extend_from_slice(data);
        self.tx_pos = 0;
        self.inflight = None;
        self.send_active = true;
        self.send_done = false;
        self.send_len = data.len();
        if data.is_empty() {
            self.send_done = true;
        } else {
            self.drive_send(s, now);
        }
        Ok(())
    }

    fn take_send_done(&mut self) -> Option<usize> {
        if !self.send_done {
            return None;
        }
        let n = self.send_len;
        self.send_done = false;
        self.send_active = false;
        self.send_len = 0;
        self.tx.clear();
        self.tx_pos = 0;
        self.inflight = None;
        Some(n)
    }

    fn recv(&mut self, s: &mut Stack, out: &mut [u8]) -> Result<Option<usize>, Fail> {
        if let Some(fail) = self.failure {
            return Err(fail);
        }
        if self.len == 0 {
            if self.fin {
                return Ok(Some(0));
            }
            return match self.state {
                State::Established | State::FinWait => Ok(None),
                State::Closed | State::Reset => Err(Fail::Closed),
                _ => Err(Fail::Closed),
            };
        }
        let n = out.len().min(self.len);
        for b in out.iter_mut().take(n) {
            *b = self.rx[self.head];
            self.head = (self.head + 1) % self.rx.len();
            self.len -= 1;
        }
        // The window re-opened; tell the peer.
        self.ack(s);
        Ok(Some(n))
    }

    fn close(&mut self, s: &mut Stack, now: u64) {
        match self.state {
            State::Established => {
                let seq = self.snd_nxt;
                self.snd_nxt = seq.wrapping_add(1);
                self.segment(s, FIN | ACK, seq, &[]);
                self.close_sent = true;
                self.deadline = now.saturating_add(CLOSE_NS);
                self.state = State::FinWait;
            }
            State::FinWait => {}
            _ => {
                self.close_done = true;
                self.state = State::Closed;
            }
        }
    }
}

pub struct TcpPool {
    sockets: [Option<Box<Tcp>>; MAX_SOCKS],
    next_port: u16,
    next_iss: u32,
}

impl TcpPool {
    pub fn new() -> TcpPool {
        TcpPool {
            sockets: core::array::from_fn(|_| None),
            next_port: 49152,
            next_iss: (uptime_ns() / 1000) as u32,
        }
    }

    fn free_slot(&self) -> Option<usize> {
        self.sockets.iter().position(|s| s.is_none())
    }

    fn alloc_port(&mut self) -> u16 {
        for _ in 0..2048 {
            let port = self.next_port;
            self.next_port = if self.next_port == 65000 {
                49152
            } else {
                self.next_port + 1
            };
            if self
                .sockets
                .iter()
                .flatten()
                .all(|t| t.lport != port || t.state == State::Closed)
            {
                return port;
            }
        }
        self.next_port
    }

    fn issue(&mut self) -> u32 {
        self.next_iss = self.next_iss.wrapping_add(0x9E37_79B9);
        self.next_iss ^ (uptime_ns() as u32)
    }

    pub fn listen(&mut self, owner: u64, port: u16) -> Result<usize, Fail> {
        if port == 0
            || self
                .sockets
                .iter()
                .flatten()
                .any(|t| t.state == State::Listen && t.lport == port)
        {
            return Err(Fail::Closed);
        }
        let slot = self.free_slot().ok_or(Fail::Closed)?;
        let mut t = Tcp::new(owner);
        t.state = State::Listen;
        t.lport = port;
        self.sockets[slot] = Some(Box::new(t));
        Ok(slot)
    }

    pub fn connect(
        &mut self,
        s: &mut Stack,
        owner: u64,
        ip: Ip,
        port: u16,
        now: u64,
    ) -> Result<usize, Fail> {
        if port == 0 {
            return Err(Fail::Closed);
        }
        let slot = self.free_slot().ok_or(Fail::Closed)?;
        let lport = self.alloc_port();
        let iss = self.issue();
        let mut t = Tcp::new(owner);
        t.state = State::SynSent;
        t.lport = lport;
        t.rip = ip;
        t.rport = port;
        t.iss = iss;
        t.snd_una = iss;
        t.snd_nxt = iss.wrapping_add(1);
        t.attempts = 1;
        t.deadline = now.saturating_add(RETRY_NS);
        t.segment(s, SYN, iss, &[]);
        self.sockets[slot] = Some(Box::new(t));
        Ok(slot)
    }

    pub fn info(&self, id: usize) -> Option<SocketInfo> {
        self.sockets.get(id)?.as_ref().map(|t| SocketInfo {
            owner: t.owner,
            state: t.state,
            local_port: t.lport,
            remote_ip: t.rip,
            remote_port: t.rport,
            listener: t.listener,
            accepted: t.accepted,
        })
    }

    pub fn failure(&self, id: usize) -> Option<Fail> {
        self.sockets.get(id)?.as_ref()?.failure
    }

    pub fn closed(&self, id: usize) -> bool {
        self.sockets
            .get(id)
            .and_then(|s| s.as_ref())
            .is_some_and(|t| t.close_done || t.state == State::Closed)
    }

    pub fn connected(&self, id: usize) -> bool {
        self.sockets
            .get(id)
            .and_then(|s| s.as_ref())
            .is_some_and(|t| t.handshake_complete && t.failure.is_none())
    }

    pub fn release(&mut self, id: usize) {
        if let Some(slot) = self.sockets.get_mut(id) {
            *slot = None;
        }
    }

    pub fn peer_value(&self, id: usize) -> Option<u64> {
        let t = self.sockets.get(id)?.as_ref()?;
        Some(((u32::from_be_bytes(t.rip) as u64) << 16) | t.rport as u64)
    }

    /// Return an established, not-yet-accepted child of `listener`.
    pub fn accept_ready(&self, listener: usize) -> Option<usize> {
        self.sockets.iter().enumerate().find_map(|(id, slot)| {
            let t = slot.as_ref()?;
            (t.listener == Some(listener)
                && t.state == State::Established
                && !t.accepted
                && t.failure.is_none()
                && !t.close_sent)
                .then_some(id)
        })
    }

    /// Transfer a passive child to the task whose ACCEPT is being answered.
    pub fn mark_accepted(&mut self, id: usize, owner: u64) -> Option<u64> {
        let t = self.sockets.get_mut(id)?.as_mut()?;
        if !t.handshake_complete || t.accepted || t.failure.is_some() {
            return None;
        }
        t.accepted = true;
        t.owner = owner;
        self.peer_value(id)
    }

    pub fn start_send(
        &mut self,
        s: &mut Stack,
        id: usize,
        data: &[u8],
        now: u64,
    ) -> Result<(), Fail> {
        self.sockets
            .get_mut(id)
            .and_then(|slot| slot.as_mut())
            .ok_or(Fail::Closed)?
            .start_send(s, data, now)
    }

    pub fn take_send_done(&mut self, id: usize) -> Option<usize> {
        self.sockets
            .get_mut(id)
            .and_then(|slot| slot.as_mut())?
            .take_send_done()
    }

    pub fn recv(
        &mut self,
        s: &mut Stack,
        id: usize,
        out: &mut [u8],
    ) -> Result<Option<usize>, Fail> {
        self.sockets
            .get_mut(id)
            .and_then(|slot| slot.as_mut())
            .ok_or(Fail::Closed)?
            .recv(s, out)
    }

    pub fn close(&mut self, s: &mut Stack, id: usize, now: u64) -> Result<(), Fail> {
        let t = self
            .sockets
            .get_mut(id)
            .and_then(|slot| slot.as_mut())
            .ok_or(Fail::Closed)?;
        if t.failure.is_some() {
            return Err(t.failure.unwrap());
        }
        t.close(s, now);
        Ok(())
    }

    /// Route one frame.  Non-TCP events are returned untouched so the service
    /// loop can run its asynchronous DNS resolver without dropping TCP data.
    pub fn pump(&mut self, s: &mut Stack) -> Pump {
        match s.poll() {
            Event::None => Pump::Idle,
            Event::Tcp {
                src,
                sport,
                dport,
                flags,
                seq,
                ack,
                off,
                len,
            } => {
                self.on_tcp(s, src, sport, dport, flags, seq, ack, off, len);
                Pump::Handled
            }
            other => Pump::Event(other),
        }
    }

    fn on_tcp(
        &mut self,
        s: &mut Stack,
        src: Ip,
        sport: u16,
        dport: u16,
        flags: u8,
        seq: u32,
        ack: u32,
        off: usize,
        len: usize,
    ) {
        let now = uptime_ns();
        let matched = self.sockets.iter().enumerate().find_map(|(id, slot)| {
            let t = slot.as_ref()?;
            (t.state != State::Closed
                && t.state != State::Listen
                && src == t.rip
                && sport == t.rport
                && dport == t.lport)
                .then_some(id)
        });

        if let Some(id) = matched {
            let (effect, was) = {
                let t = self.sockets[id].as_mut().unwrap();
                let was = t.state;
                let effect = t.on_segment(flags, seq, ack, &s.frame[off..off + len]);
                (effect, was)
            };
            let t = self.sockets[id].as_mut().unwrap();
            if effect.resend_syn && was == State::SynReceived {
                t.segment(s, SYN | ACK, t.iss, &[]);
                t.deadline = now.saturating_add(RETRY_NS);
            }
            if effect.ack {
                t.ack(s);
            }
            t.drive_send(s, now);
            return;
        }

        // A SYN for a listener creates a child in SynReceived.  Existing
        // children were matched above, so retransmitted SYNs take the resend
        // path rather than consuming another pool slot.
        if flags & SYN != 0 && flags & ACK == 0 {
            let listener = self.sockets.iter().enumerate().find_map(|(id, slot)| {
                let t = slot.as_ref()?;
                (t.state == State::Listen && t.lport == dport).then_some(id)
            });
            if let Some(listener) = listener
                && let Some(slot) = self.free_slot()
            {
                let owner = self.sockets[listener].as_ref().unwrap().owner;
                let iss = self.issue();
                let mut t = Tcp::new(owner);
                t.state = State::SynReceived;
                t.owner = owner;
                t.listener = Some(listener);
                t.lport = dport;
                t.rip = src;
                t.rport = sport;
                t.rcv_nxt = seq.wrapping_add(1);
                t.iss = iss;
                t.snd_una = iss;
                t.snd_nxt = iss.wrapping_add(1);
                t.attempts = 1;
                t.deadline = now.saturating_add(RETRY_NS);
                t.segment(s, SYN | ACK, iss, &[]);
                self.sockets[slot] = Some(Box::new(t));
                return;
            }
            // No listener or no free child slot: refuse this SYN, but never
            // disturb any of the other sockets in the pool.
            send_reset(s, src, dport, sport, ack, seq.wrapping_add(1));
        }
    }

    /// Drive handshake retransmits, data retransmits and close timeouts for
    /// every socket, not just the socket that happened to issue an IPC call.
    pub fn tick(&mut self, s: &mut Stack, now: u64) {
        for slot in self.sockets.iter_mut().flatten() {
            slot.tick(s, now);
        }
    }
}

/// Refuse an inbound SYN for which no listener/child slot exists.
fn send_reset(s: &mut Stack, dst: Ip, lport: u16, rport: u16, seq: u32, ack: u32) {
    let mut p = [0u8; 20];
    p[0..2].copy_from_slice(&lport.to_be_bytes());
    p[2..4].copy_from_slice(&rport.to_be_bytes());
    p[4..8].copy_from_slice(&seq.to_be_bytes());
    p[8..12].copy_from_slice(&ack.to_be_bytes());
    p[12] = 5 << 4;
    p[13] = RST | ACK;
    let acc = sum(&s.ip, 0);
    let acc = sum(&dst, acc) + 6 + p.len() as u32;
    let c = fold(sum(&p, acc));
    p[16..18].copy_from_slice(&c.to_be_bytes());
    s.send_ip(6, dst, &p);
}
