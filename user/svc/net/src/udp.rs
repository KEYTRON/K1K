//! A bounded pool of UDP sockets for the netproto UDP_BIND / UDP_SENDTO /
//! UDP_RECVFROM / UDP_CLOSE operations. Each socket owns a small ring of
//! received datagrams; when the ring is full the oldest datagram is dropped
//! rather than growing without bound.

extern crate alloc;

use alloc::boxed::Box;

use crate::stack::{Ip, Stack};

pub const MAX_UDP_SOCKS: usize = 8;
/// Datagrams buffered per socket.
pub const RX_DATAGRAMS: usize = 4;
/// Largest UDP payload we buffer or deliver.
pub const MAX_PAYLOAD: usize = 1500;

#[derive(Clone, Copy)]
struct Datagram {
    src: Ip,
    sport: u16,
    len: u16,
}

pub struct UdpSocket {
    owner: u64,
    port: u16,
    buf: Box<[u8]>,
    meta: [Datagram; RX_DATAGRAMS],
    head: usize,
    count: usize,
}

impl UdpSocket {
    fn new(owner: u64, port: u16) -> UdpSocket {
        let mut buf = alloc::vec::Vec::with_capacity(RX_DATAGRAMS * MAX_PAYLOAD);
        buf.resize(RX_DATAGRAMS * MAX_PAYLOAD, 0);
        UdpSocket {
            owner,
            port,
            buf: buf.into_boxed_slice(),
            meta: [Datagram {
                src: [0; 4],
                sport: 0,
                len: 0,
            }; RX_DATAGRAMS],
            head: 0,
            count: 0,
        }
    }

    /// Enqueue a received datagram; false when the ring is full (the caller
    /// drops it). The payload is truncated to MAX_PAYLOAD.
    fn deliver(&mut self, src: Ip, sport: u16, data: &[u8]) -> bool {
        if self.count >= RX_DATAGRAMS {
            return false;
        }
        let n = data.len().min(MAX_PAYLOAD);
        let tail = (self.head + self.count) % RX_DATAGRAMS;
        self.buf[tail * MAX_PAYLOAD..tail * MAX_PAYLOAD + n].copy_from_slice(&data[..n]);
        self.meta[tail] = Datagram {
            src,
            sport,
            len: n as u16,
        };
        self.count += 1;
        true
    }

    /// Pop the oldest datagram into `out`; returns (len, src, sport).
    fn recv(&mut self, out: &mut [u8]) -> Option<(usize, Ip, u16)> {
        if self.count == 0 {
            return None;
        }
        let d = self.meta[self.head];
        let n = (d.len as usize).min(out.len());
        out[..n].copy_from_slice(&self.buf[self.head * MAX_PAYLOAD..self.head * MAX_PAYLOAD + n]);
        self.head = (self.head + 1) % RX_DATAGRAMS;
        self.count -= 1;
        Some((n, d.src, d.sport))
    }
}

pub struct UdpPool {
    socks: [Option<Box<UdpSocket>>; MAX_UDP_SOCKS],
    next_port: u16,
}

impl UdpPool {
    pub fn new() -> UdpPool {
        UdpPool {
            socks: core::array::from_fn(|_| None),
            next_port: 49152,
        }
    }

    fn free_slot(&self) -> Option<usize> {
        self.socks.iter().position(|s| s.is_none())
    }

    fn alloc_port(&mut self) -> u16 {
        for _ in 0..2048 {
            let port = self.next_port;
            self.next_port = if self.next_port == 65000 {
                49152
            } else {
                self.next_port + 1
            };
            if self.socks.iter().flatten().all(|s| s.port != port) {
                return port;
            }
        }
        self.next_port
    }

    /// Bind a socket; port 0 picks an ephemeral port. Returns (handle, port).
    pub fn bind(&mut self, owner: u64, port: u16) -> Option<(usize, u16)> {
        let port = if port == 0 { self.alloc_port() } else { port };
        if self.socks.iter().flatten().any(|s| s.port == port) {
            return None;
        }
        let slot = self.free_slot()?;
        self.socks[slot] = Some(Box::new(UdpSocket::new(owner, port)));
        Some((slot, port))
    }

    pub fn info(&self, handle: usize) -> Option<(u64, u16)> {
        self.socks.get(handle)?.as_ref().map(|s| (s.owner, s.port))
    }

    pub fn close(&mut self, handle: usize) -> bool {
        match self.socks.get_mut(handle) {
            Some(slot) => {
                let had = slot.is_some();
                *slot = None;
                had
            }
            None => false,
        }
    }

    /// Send a datagram from the socket's bound port.
    pub fn sendto(
        &mut self,
        s: &mut Stack,
        handle: usize,
        dst: Ip,
        dport: u16,
        data: &[u8],
    ) -> bool {
        let Some(sock) = self.socks.get(handle).and_then(|slot| slot.as_ref()) else {
            return false;
        };
        let sport = sock.port;
        s.send_udp(dst, sport, dport, data)
    }

    /// Deliver a received datagram to the socket bound to `dport`. Returns
    /// the handle of the socket that took it, if any.
    pub fn deliver(&mut self, src: Ip, sport: u16, dport: u16, data: &[u8]) -> Option<usize> {
        let (handle, sock) = self
            .socks
            .iter_mut()
            .enumerate()
            .find(|(_, slot)| slot.as_ref().is_some_and(|s| s.port == dport))?;
        sock.as_mut()
            .unwrap()
            .deliver(src, sport, data)
            .then_some(handle)
    }

    /// Pop the oldest datagram on `handle` into `out`.
    pub fn recvfrom(&mut self, handle: usize, out: &mut [u8]) -> Option<(usize, Ip, u16)> {
        self.socks.get_mut(handle)?.as_mut()?.recv(out)
    }
}
