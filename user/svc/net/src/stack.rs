//! Ethernet, ARP, IPv4, ICMP echo and UDP. One interface, one address; a
//! longest-prefix-match routing table picks the next hop for every outbound
//! packet and a small ARP cache maps next hops to hardware addresses.
//! Fragmented IPv4 datagrams are reassembled (bounded) before dispatch.

extern crate alloc;

use alloc::boxed::Box;
use k1k_rt::{sleep_ms, uptime_ns};

use crate::virtio::Nic;

pub type Ip = [u8; 4];
pub type Mac = [u8; 6];

pub const UNSET: Ip = [0; 4];
const ETH: usize = 14;
const IPH: usize = 20;
const ID_ECHO: u16 = 0x4B31;

pub fn checksum(data: &[u8]) -> u16 {
    fold(sum(data, 0))
}

pub fn sum(data: &[u8], mut acc: u32) -> u32 {
    for pair in data.chunks(2) {
        acc += u16::from_be_bytes([pair[0], *pair.get(1).unwrap_or(&0)]) as u32;
    }
    acc
}

pub fn fold(mut acc: u32) -> u16 {
    while acc >> 16 != 0 {
        acc = (acc & 0xFFFF) + (acc >> 16);
    }
    !(acc as u16)
}

pub fn eth(buf: &mut [u8], dst: Mac, src: Mac, ethertype: u16) {
    buf[0..6].copy_from_slice(&dst);
    buf[6..12].copy_from_slice(&src);
    buf[12..14].copy_from_slice(&ethertype.to_be_bytes());
}

/// What `poll` found in a received frame that the caller may care about.
#[allow(dead_code)] // fields are the interface the socket layer will use
pub enum Event {
    /// Nothing for the caller (idle, or handled here: ARP, echo requests).
    None,
    Udp {
        src: Ip,
        sport: u16,
        dport: u16,
        off: usize,
        len: usize,
    },
    EchoReply {
        seq: u16,
        len: usize,
    },
    Tcp {
        src: Ip,
        sport: u16,
        dport: u16,
        flags: u8,
        seq: u32,
        ack: u32,
        off: usize,
        len: usize,
    },
}

/// One IPv4 route: `prefix`/`mask` select the destinations and `next_hop` is
/// the router to reach them through (`None` = the destination is on-link).
#[derive(Clone, Copy)]
pub struct Route {
    pub prefix: Ip,
    pub mask: Ip,
    pub next_hop: Option<Ip>,
}

pub const MAX_ROUTES: usize = 8;

/// A tiny longest-prefix-match IPv4 routing table.
pub struct RouteTable {
    routes: [Route; MAX_ROUTES],
    count: usize,
}

impl RouteTable {
    pub fn new() -> RouteTable {
        RouteTable {
            routes: [Route {
                prefix: [0; 4],
                mask: [0; 4],
                next_hop: None,
            }; MAX_ROUTES],
            count: 0,
        }
    }

    pub fn add(&mut self, prefix: Ip, mask: Ip, next_hop: Option<Ip>) -> bool {
        if self.count >= MAX_ROUTES {
            return false;
        }
        self.routes[self.count] = Route {
            prefix,
            mask,
            next_hop,
        };
        self.count += 1;
        true
    }

    /// The next-hop address to ARP for when sending to `dst`: the `next_hop`
    /// of the longest matching prefix, or `dst` itself for an on-link route
    /// (and when nothing matches).
    pub fn resolve(&self, dst: Ip) -> Ip {
        let dst_u = u32::from_be_bytes(dst);
        let mut best_len: Option<u32> = None;
        let mut best_nh: Ip = dst;
        for route in &self.routes[..self.count] {
            let mask = u32::from_be_bytes(route.mask);
            if dst_u & mask != u32::from_be_bytes(route.prefix) & mask {
                continue;
            }
            let len = mask.leading_ones();
            if best_len.is_none_or(|bl| len > bl) {
                best_len = Some(len);
                best_nh = route.next_hop.unwrap_or(dst);
            }
        }
        best_nh
    }
}

/// IPv4 fragment reassembly, bounded so a hostile fragment stream cannot
/// exhaust memory: a fixed number of slots, a fixed per-datagram ceiling and
/// a timeout.
pub const REASM_SLOTS: usize = 4;
pub const REASM_MAX: usize = 4096;
pub const REASM_TIMEOUT_NS: u64 = 5_000_000_000;
/// Fragment offsets are in 8-byte units, so reception is tracked per block.
const REASM_BLOCK: usize = 8;
const REASM_BLOCKS: usize = REASM_MAX / REASM_BLOCK;
const REASM_WORDS: usize = REASM_BLOCKS / 64;

#[derive(Clone, Copy, PartialEq, Eq)]
struct ReasmKey {
    src: Ip,
    dst: Ip,
    id: u16,
    proto: u8,
}

struct ReasmSlot {
    key: ReasmKey,
    data: [u8; REASM_MAX],
    received: [u64; REASM_WORDS],
    /// Total payload length, known once the final (MF=0) fragment arrived.
    total: Option<usize>,
    created: u64,
}

impl ReasmSlot {
    fn new(key: ReasmKey, now: u64) -> ReasmSlot {
        ReasmSlot {
            key,
            data: [0; REASM_MAX],
            received: [0; REASM_WORDS],
            total: None,
            created: now,
        }
    }
    fn block_received(&self, block: usize) -> bool {
        self.received[block / 64] >> (block % 64) & 1 != 0
    }
    fn mark_received(&mut self, block: usize) {
        self.received[block / 64] |= 1 << (block % 64);
    }
}

/// A bounded IPv4 fragment reassembler keyed by (src, dst, id, proto).
pub struct ReassemblyTable {
    slots: [Option<Box<ReasmSlot>>; REASM_SLOTS],
}

impl ReassemblyTable {
    pub fn new() -> ReassemblyTable {
        ReassemblyTable {
            slots: core::array::from_fn(|_| None),
        }
    }

    /// Drop slots that have been idle past the timeout.
    pub fn expire(&mut self, now: u64) {
        for slot in self.slots.iter_mut() {
            if slot
                .as_ref()
                .is_some_and(|s| now.saturating_sub(s.created) > REASM_TIMEOUT_NS)
            {
                *slot = None;
            }
        }
    }

    /// Find the slot for `key`, allocating one (evicting the oldest when the
    /// table is full).
    fn slot_for(&mut self, key: ReasmKey, now: u64) -> usize {
        if let Some(i) = self
            .slots
            .iter()
            .position(|s| s.as_ref().is_some_and(|s| s.key == key))
        {
            return i;
        }
        if let Some(i) = self.slots.iter().position(|s| s.is_none()) {
            self.slots[i] = Some(Box::new(ReasmSlot::new(key, now)));
            return i;
        }
        let mut oldest = 0;
        let mut oldest_created = u64::MAX;
        for (j, s) in self.slots.iter().enumerate() {
            let created = s.as_ref().map(|s| s.created).unwrap_or(u64::MAX);
            if created < oldest_created {
                oldest = j;
                oldest_created = created;
            }
        }
        self.slots[oldest] = Some(Box::new(ReasmSlot::new(key, now)));
        oldest
    }

    /// Feed one fragment of `data` at byte offset `off` (`more` = the MF
    /// flag). When the datagram completes and fits in `out`, the payload is
    /// copied there and its length returned; otherwise `None`. Bounds and
    /// overlaps are checked without panicking; overlapping blocks are
    /// first-wins so a conflicting fragment cannot corrupt the datagram.
    pub fn push(
        &mut self,
        src: Ip,
        dst: Ip,
        id: u16,
        proto: u8,
        off: usize,
        more: bool,
        data: &[u8],
        now: u64,
        out: &mut [u8],
    ) -> Option<usize> {
        self.expire(now);
        // Bounds: the fragment must fit the reassembly ceiling.
        if data.is_empty() || off > REASM_MAX || data.len() > REASM_MAX - off {
            return None;
        }
        let key = ReasmKey {
            src,
            dst,
            id,
            proto,
        };
        let index = self.slot_for(key, now);
        let (total, fits) = {
            let slot = self.slots[index].as_mut().unwrap();
            slot.created = now;
            // Copy the fragment block by block; already-received blocks are
            // kept (first-wins) so overlaps cannot corrupt the datagram.
            let first_block = off / REASM_BLOCK;
            let end_block = (off + data.len() + REASM_BLOCK - 1) / REASM_BLOCK;
            for block in first_block..end_block {
                if slot.block_received(block) {
                    continue;
                }
                let block_start = block * REASM_BLOCK;
                let copy_start = block_start.max(off);
                let copy_end = (block_start + REASM_BLOCK).min(off + data.len());
                if copy_start < copy_end {
                    slot.data[copy_start..copy_end]
                        .copy_from_slice(&data[copy_start - off..copy_end - off]);
                }
                slot.mark_received(block);
            }
            if !more {
                slot.total = Some(off + data.len());
            }
            // Complete when the total is known and every block up to it
            // arrived.
            let Some(total) = slot.total else {
                return None;
            };
            let blocks_needed = (total + REASM_BLOCK - 1) / REASM_BLOCK;
            if !(0..blocks_needed).all(|b| slot.block_received(b)) {
                return None;
            }
            let fits = total <= out.len();
            if fits {
                out[..total].copy_from_slice(&slot.data[..total]);
            }
            (total, fits)
        };
        // Reassembly completed (or overflowed the dispatch buffer): free the
        // slot either way.
        self.slots[index] = None;
        fits.then_some(total)
    }
}

/// One learned ARP neighbour (IP → MAC).
#[derive(Clone, Copy)]
struct Neighbor {
    ip: Ip,
    mac: Mac,
}

const MAX_NEIGHBORS: usize = 8;

pub struct Stack {
    pub nic: Nic,
    pub ip: Ip,
    pub gateway: Ip,
    pub gw_mac: Mac,
    pub frame: [u8; 1536],
    pub routes: RouteTable,
    reasm: ReassemblyTable,
    neighbors: [Option<Neighbor>; MAX_NEIGHBORS],
    /// The last next-hop we ARP'd for and when, to rate-limit requests.
    arp_pending: Option<(Ip, u64)>,
}

impl Stack {
    pub fn new(nic: Nic, ip: Ip, gateway: Ip) -> Stack {
        Stack {
            nic,
            ip,
            gateway,
            gw_mac: [0xFF; 6],
            frame: [0; 1536],
            routes: RouteTable::new(),
            reasm: ReassemblyTable::new(),
            neighbors: core::array::from_fn(|_| None),
            arp_pending: None,
        }
    }

    /// Install the routes a DHCP lease implies: the on-link subnet (direct)
    /// and the default route through the gateway.
    pub fn populate_routes(&mut self, ip: Ip, mask: Ip, gateway: Ip) {
        let subnet = [
            ip[0] & mask[0],
            ip[1] & mask[1],
            ip[2] & mask[2],
            ip[3] & mask[3],
        ];
        self.routes.add(subnet, mask, None);
        self.routes.add([0, 0, 0, 0], [0, 0, 0, 0], Some(gateway));
    }

    fn arp(&mut self, op: u16, dst_mac: Mac, target_mac: Mac, target_ip: Ip) {
        let mut f = [0u8; 42];
        eth(&mut f, dst_mac, self.nic.mac, 0x0806);
        f[14..20].copy_from_slice(&[0, 1, 8, 0, 6, 4]);
        f[20..22].copy_from_slice(&op.to_be_bytes());
        f[22..28].copy_from_slice(&self.nic.mac);
        f[28..32].copy_from_slice(&self.ip);
        f[32..38].copy_from_slice(&target_mac);
        f[38..42].copy_from_slice(&target_ip);
        self.nic.send(&f);
    }

    /// Remember an IP → MAC mapping from an ARP reply we observed.
    fn arp_learn(&mut self, ip: Ip, mac: Mac) {
        if ip == UNSET || mac == [0; 6] {
            return;
        }
        for entry in self.neighbors.iter_mut().flatten() {
            if entry.ip == ip {
                entry.mac = mac;
                return;
            }
        }
        if let Some(slot) = self.neighbors.iter_mut().find(|e| e.is_none()) {
            *slot = Some(Neighbor { ip, mac });
        }
    }

    fn arp_lookup(&self, ip: Ip) -> Option<Mac> {
        self.neighbors
            .iter()
            .flatten()
            .find(|e| e.ip == ip)
            .map(|e| e.mac)
    }

    /// Broadcast an ARP request for `ip`, rate-limited to one per 500 ms.
    fn arp_ask(&mut self, ip: Ip) {
        let now = uptime_ns();
        if let Some((pending, last)) = self.arp_pending
            && pending == ip
            && now.saturating_sub(last) < 500_000_000
        {
            return;
        }
        self.arp(1, [0xFF; 6], [0; 6], ip);
        self.arp_pending = Some((ip, now));
    }

    /// Learn the gateway's hardware address; false if it never answers.
    pub fn resolve_gateway(&mut self) -> bool {
        let start = uptime_ns();
        let mut last = 0;
        while uptime_ns() - start < 3_000_000_000 {
            if last == 0 || uptime_ns() - last > 500_000_000 {
                self.arp(1, [0xFF; 6], [0; 6], self.gateway);
                last = uptime_ns();
            }
            if let Some(n) = self.nic.recv(&mut self.frame) {
                let f = &self.frame[..n];
                if n >= 42
                    && f[12..14] == [8, 6]
                    && f[20..22] == [0, 2]
                    && f[28..32] == self.gateway
                {
                    self.gw_mac.copy_from_slice(&f[22..28]);
                    let (gw, mac) = (self.gateway, self.gw_mac);
                    self.arp_learn(gw, mac);
                    return true;
                }
            }
            sleep_ms(1);
        }
        false
    }

    /// The MAC to send a frame to for an IPv4 destination: the routing table
    /// picks the next hop and the neighbour cache maps it to a hardware
    /// address.
    fn next_hop_mac(&mut self, dst: Ip) -> Mac {
        if dst == [255; 4] {
            return [0xFF; 6];
        }
        let next_hop = self.routes.resolve(dst);
        if let Some(mac) = self.arp_lookup(next_hop) {
            return mac;
        }
        // Unknown next hop: ask for its address (rate-limited) and send via
        // the gateway MAC in the meantime. QEMU's user-mode network is a
        // single L2 neighbour that answers for the whole subnet, so the
        // gateway MAC reaches every on-link address and the packet is not
        // needlessly dropped; the cache fills in when the ARP reply arrives.
        self.arp_ask(next_hop);
        self.gw_mac
    }

    /// Send an IPv4 packet; `payload` is the transport header and data.
    pub fn send_ip(&mut self, proto: u8, dst: Ip, payload: &[u8]) -> bool {
        let mut f = [0u8; 1536];
        let total = ETH + IPH + payload.len();
        if total > f.len() {
            return false;
        }
        let dst_mac = self.next_hop_mac(dst);
        eth(&mut f, dst_mac, self.nic.mac, 0x0800);
        let ip = &mut f[ETH..ETH + IPH];
        ip[0] = 0x45;
        ip[2..4].copy_from_slice(&((IPH + payload.len()) as u16).to_be_bytes());
        ip[8] = 64;
        ip[9] = proto;
        ip[12..16].copy_from_slice(&self.ip);
        ip[16..20].copy_from_slice(&dst);
        let c = checksum(ip);
        ip[10..12].copy_from_slice(&c.to_be_bytes());
        f[ETH + IPH..total].copy_from_slice(payload);
        self.nic.send(&f[..total])
    }

    pub fn send_udp(&mut self, dst: Ip, sport: u16, dport: u16, data: &[u8]) -> bool {
        let mut p = [0u8; 1500];
        let len = 8 + data.len();
        if len > p.len() {
            return false;
        }
        p[0..2].copy_from_slice(&sport.to_be_bytes());
        p[2..4].copy_from_slice(&dport.to_be_bytes());
        p[4..6].copy_from_slice(&(len as u16).to_be_bytes());
        p[8..len].copy_from_slice(data);
        // Pseudo-header: addresses, protocol, UDP length.
        let mut acc = sum(&self.ip, 0);
        acc = sum(&dst, acc) + 17 + len as u32;
        let mut c = fold(sum(&p[..len], acc));
        if c == 0 {
            c = 0xFFFF;
        }
        p[6..8].copy_from_slice(&c.to_be_bytes());
        self.send_ip(17, dst, &p[..len])
    }

    pub fn send_echo(&mut self, dst: Ip, seq: u16) -> bool {
        let mut p = [0u8; 8 + 32];
        p[0] = 8;
        p[4..6].copy_from_slice(&ID_ECHO.to_be_bytes());
        p[6..8].copy_from_slice(&seq.to_be_bytes());
        for (i, b) in p[8..].iter_mut().enumerate() {
            *b = i as u8;
        }
        let c = checksum(&p);
        p[2..4].copy_from_slice(&c.to_be_bytes());
        self.send_ip(1, dst, &p)
    }

    /// Take one received frame, answer what the stack answers by itself and
    /// report what is left for the caller.
    pub fn poll(&mut self) -> Event {
        let Some(n) = self.nic.recv(&mut self.frame) else {
            return Event::None;
        };
        // ARP: answer requests for our address, learn from replies.
        if n >= 42 && self.frame[12..14] == [8, 6] {
            let op = u16::from_be_bytes([self.frame[20], self.frame[21]]);
            let (mut mac, mut ip) = ([0u8; 6], [0u8; 4]);
            mac.copy_from_slice(&self.frame[22..28]);
            ip.copy_from_slice(&self.frame[28..32]);
            if op == 1 && self.frame[38..42] == self.ip {
                // Someone asks for our address.
                self.arp(2, mac, mac, ip);
            } else if op == 2 {
                self.arp_learn(ip, mac);
            }
            return Event::None;
        }
        if n < ETH + IPH || self.frame[12..14] != [8, 0] || self.frame[ETH] >> 4 != 4 {
            return Event::None;
        }
        let ihl = (self.frame[ETH] & 15) as usize * 4;
        let total =
            (u16::from_be_bytes([self.frame[ETH + 2], self.frame[ETH + 3]]) as usize).min(n - ETH);
        if ihl < IPH || total < ihl {
            return Event::None;
        }
        let proto = self.frame[ETH + 9];
        let mut src = [0u8; 4];
        src.copy_from_slice(&self.frame[ETH + 12..ETH + 16]);
        let mut dst = [0u8; 4];
        dst.copy_from_slice(&self.frame[ETH + 16..ETH + 20]);
        let frag = u16::from_be_bytes([self.frame[ETH + 6], self.frame[ETH + 7]]);
        let frag_off = ((frag & 0x1FFF) as usize) * 8;
        let more = frag & 0x2000 != 0;

        // Fragmented datagrams go through reassembly before any dispatch.
        let (t, tlen) = if frag_off != 0 || more {
            let id = u16::from_be_bytes([self.frame[ETH + 4], self.frame[ETH + 5]]);
            let plen = (total - ihl).min(1500);
            // Copy the fragment out of the frame: reassembly needs &mut
            // self.reasm and &mut self.frame, which a frame slice would
            // conflict with.
            let mut frag_buf = [0u8; 1500];
            frag_buf[..plen].copy_from_slice(&self.frame[ETH + ihl..ETH + ihl + plen]);
            let now = uptime_ns();
            let out_at = ETH + IPH;
            match self.reasm.push(
                src,
                dst,
                id,
                proto,
                frag_off,
                more,
                &frag_buf[..plen],
                now,
                &mut self.frame[out_at..],
            ) {
                Some(len) => (out_at, len),
                None => return Event::None,
            }
        } else {
            (ETH + ihl, total - ihl)
        };

        let dst_ok = dst == self.ip || dst == [255; 4];
        match proto {
            1 if tlen >= 8 && dst == self.ip => {
                let kind = self.frame[t];
                let id = u16::from_be_bytes([self.frame[t + 4], self.frame[t + 5]]);
                let seq = u16::from_be_bytes([self.frame[t + 6], self.frame[t + 7]]);
                match kind {
                    0 if id == ID_ECHO => Event::EchoReply { seq, len: tlen },
                    8 => {
                        let mut reply = [0u8; 1500];
                        let l = tlen.min(reply.len());
                        reply[..l].copy_from_slice(&self.frame[t..t + l]);
                        reply[0] = 0;
                        reply[2..4].copy_from_slice(&[0, 0]);
                        let c = checksum(&reply[..l]);
                        reply[2..4].copy_from_slice(&c.to_be_bytes());
                        self.send_ip(1, src, &reply[..l]);
                        Event::None
                    }
                    _ => Event::None,
                }
            }
            17 if dst_ok && tlen >= 8 => Event::Udp {
                src,
                sport: u16::from_be_bytes([self.frame[t], self.frame[t + 1]]),
                dport: u16::from_be_bytes([self.frame[t + 2], self.frame[t + 3]]),
                off: t + 8,
                len: tlen - 8,
            },
            6 if dst_ok && tlen >= 20 => {
                let doff = (self.frame[t + 12] >> 4) as usize * 4;
                if doff < 20 || doff > tlen {
                    return Event::None;
                }
                Event::Tcp {
                    src,
                    sport: u16::from_be_bytes([self.frame[t], self.frame[t + 1]]),
                    dport: u16::from_be_bytes([self.frame[t + 2], self.frame[t + 3]]),
                    flags: self.frame[t + 13],
                    seq: u32::from_be_bytes([
                        self.frame[t + 4],
                        self.frame[t + 5],
                        self.frame[t + 6],
                        self.frame[t + 7],
                    ]),
                    ack: u32::from_be_bytes([
                        self.frame[t + 8],
                        self.frame[t + 9],
                        self.frame[t + 10],
                        self.frame[t + 11],
                    ]),
                    off: t + doff,
                    len: tlen - doff,
                }
            }
            _ => Event::None,
        }
    }
}

/// Boot-time self-test for the routing table and the fragment reassembler.
/// Returns true when every check passes.
pub fn self_test() -> bool {
    // (a) Longest-prefix-match: a /24 beats a /16 and the /0 default route.
    let mut routes = RouteTable::new();
    routes.add([0, 0, 0, 0], [0, 0, 0, 0], Some([10, 0, 0, 1])); // default
    routes.add([10, 0, 0, 0], [255, 255, 0, 0], Some([10, 0, 0, 2])); // /16
    routes.add([10, 0, 2, 0], [255, 255, 255, 0], Some([10, 0, 2, 1])); // /24
    // 10.0.2.55 matches all three; the /24 must win.
    if routes.resolve([10, 0, 2, 55]) != [10, 0, 2, 1] {
        return false;
    }
    // 10.0.9.9 matches the /16 and the default; the /16 must win.
    if routes.resolve([10, 0, 9, 9]) != [10, 0, 0, 2] {
        return false;
    }
    // 192.168.1.1 matches only the default route.
    if routes.resolve([192, 168, 1, 1]) != [10, 0, 0, 1] {
        return false;
    }
    // An on-link route (next_hop None) resolves to the destination itself.
    let mut direct = RouteTable::new();
    direct.add([10, 0, 2, 0], [255, 255, 255, 0], None);
    if direct.resolve([10, 0, 2, 7]) != [10, 0, 2, 7] {
        return false;
    }

    // (b) Reassembly: an out-of-order two-fragment UDP datagram.
    let mut table = ReassemblyTable::new();
    let (src, dst, id, proto) = ([10, 0, 2, 2], [10, 0, 2, 15], 0x1234u16, 17u8);
    let full: [u8; 16] = *b"K1K-UDP-REASM-OK";
    let mut out = [0u8; 64];
    // Second fragment first (offset 8, last): not complete on its own.
    if table
        .push(src, dst, id, proto, 8, false, &full[8..16], 0, &mut out)
        .is_some()
    {
        return false;
    }
    // First fragment (offset 0, MF): now the datagram completes, in order.
    match table.push(src, dst, id, proto, 0, true, &full[0..8], 0, &mut out) {
        Some(n) if n == 16 && out[..16] == full => {}
        _ => return false,
    }
    // Out-of-bounds fragments are rejected safely, without panicking.
    if table
        .push(
            src,
            dst,
            0x9999,
            proto,
            REASM_MAX,
            false,
            &full[0..8],
            0,
            &mut out,
        )
        .is_some()
    {
        return false;
    }
    if table
        .push(
            src,
            dst,
            0x9999,
            proto,
            REASM_MAX - 4,
            false,
            &full[0..8],
            0,
            &mut out,
        )
        .is_some()
    {
        return false;
    }
    true
}
