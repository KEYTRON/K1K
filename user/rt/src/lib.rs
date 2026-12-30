//! K1K user-space runtime.
//!
//! Programs are `no_std`/`no_main`, define `k1k_main` with [`main!`] and get
//! the process entry point, syscall wrappers, `log!`, a heap allocator and a
//! panic handler that reports through the kernel log and exits.

#![no_std]
// A service that runs out of heap reports what the heap looked like, which
// needs the unstable alloc error handler.
#![feature(alloc_error_handler)]

extern crate alloc;

use core::arch::{asm, naked_asm};
use core::fmt::{self, Write};

pub use heap::{heap_free, heap_stats};
pub use k1k_alloc::Stats as HeapStats;

pub mod file;
pub mod fsproto;
pub mod heap;
pub mod server;

/// The page the supervisor fills before a ring-3 task starts. Must match
/// `USER_INFO_BASE` in the kernel.
pub const INFO_BASE: u64 = 0x0000_7fff_ffff_0000 - 0x0000_0000_0002_0000;
const INFO_MAGIC: u64 = 0x3148_4F4F_425A_314B;
const INFO_LAYOUT: u64 = 1;

/// The first bytes of every ring-3 task, written by the supervisor.
#[repr(C)]
pub struct BootInfo {
    pub magic: u64,
    pub layout: u64,
    pub task_id: u32,
    pub _pad: u32,
    pub heap_base: u64,
    pub heap_size: u64,
    pub stack_top: u64,
    pub arg_len: u64,
}

/// The kernel's description of this task, or `None` if the boot info page is
/// missing or was written by a kernel this runtime does not understand.
pub fn boot_info() -> Option<&'static BootInfo> {
    let p = unsafe { &*(INFO_BASE as *const BootInfo) };
    (p.magic == INFO_MAGIC && p.layout == INFO_LAYOUT).then_some(p)
}

/// The launch arguments the spawner attached, as `key=value` lines.
pub fn args() -> &'static str {
    let Some(info) = boot_info() else {
        return "";
    };
    let len = (info.arg_len as usize).min(MAX_ARGS);
    let base = unsafe { (INFO_BASE as *const u8).add(core::mem::size_of::<BootInfo>()) };
    let bytes = unsafe { core::slice::from_raw_parts(base, len) };
    core::str::from_utf8(bytes)
        .unwrap_or("")
        .trim_end_matches('\0')
}

/// One `key=value` pair from the launch arguments.
pub fn arg(key: &str) -> Option<&'static str> {
    args().lines().find_map(|l| {
        let (k, v) = l.split_once('=')?;
        (k.trim() == key).then(|| v.trim())
    })
}

/// The capability slot the manifest granted under `name`, if any.
///
/// A service spawned from disk finds its file-server endpoint with
/// `granted("fs")` instead of assuming a slot number: the supervisor numbers
/// the capabilities in the order the manifest listed them and passes the
/// mapping to the service in the `caps=` argument.
pub fn granted(name: &str) -> Option<Cap> {
    let caps = arg("caps")?;
    for item in caps.split(',') {
        if let Some((n, slot)) = item.split_once('=')
            && n.trim() == name
        {
            return slot.trim().parse::<u32>().ok().map(Cap);
        }
    }
    None
}

/// How much of the boot info page's argument area the kernel fills.
pub const MAX_ARGS: usize = 1024;

pub mod sys {
    pub const LOG: u64 = 0;
    pub const EXIT: u64 = 1;
    pub const YIELD: u64 = 2;
    pub const SLEEP: u64 = 3;
    pub const SEND: u64 = 4;
    pub const RECV: u64 = 5;
    pub const INFO: u64 = 6;
    pub const SEND_CAP: u64 = 7;
    pub const CAP_DROP: u64 = 8;
    pub const MEM_CREATE: u64 = 9;
    pub const MEM_MAP: u64 = 10;
    pub const EP_CREATE: u64 = 11;
    pub const MEM_CREATE_DMA: u64 = 12;
    pub const MEM_PHYS: u64 = 13;
    pub const DEV_INFO: u64 = 14;
    pub const DEV_MAP: u64 = 15;
    pub const SPAWN: u64 = 16;
    pub const IRQ_BIND: u64 = 17;
    pub const IRQ_ACK: u64 = 18;
    pub const DEV_IRQ: u64 = 19;
    pub const PORT_IN: u64 = 20;
    pub const PORT_OUT: u64 = 21;
    /// `spawn` with a descriptor: image, name, capabilities and arguments.
    pub const SPAWN_DESC: u64 = 22;
    pub const NOTIFY_CREATE: u64 = 23;
    pub const NOTIFY_WAIT: u64 = 24;
    pub const NOTIFY_SIGNAL: u64 = 25;
    pub const TIME: u64 = 26;
    pub const CAP_REVOKE: u64 = 27;
    pub const CONSOLE_WRITE: u64 = 28;
    pub const DEV_CONFIG: u64 = 29;
    pub const CLOCK_REALTIME: u64 = 30;
    pub const GETRANDOM: u64 = 31;
    pub const TASK_LIST: u64 = 32;
    pub const WAIT: u64 = 33;
    pub const KILL: u64 = 34;
    pub const DMESG: u64 = 35;
}

/// Maximum capabilities one `spawn` can hand over.
pub const MAX_SPAWN_GRANTS: usize = 8;
/// Maximum launch-argument blob a `spawn` can attach.
pub const MAX_SPAWN_ARGS: usize = 1024;

/// Wire protocol of the `blk` block-device service.
pub mod blkproto {
    /// Client → blk: attach a DMA buffer (capability attached; page count in
    /// the high 32 bits of w0, since a capability message carries one word).
    pub const REGISTER_BUF: u64 = 1;
    /// Client → blk: where to send replies (endpoint capability attached).
    pub const SET_REPLY: u64 = 2;
    /// Client → blk: read `w2` blocks starting at LBA `w1` into the buffer.
    pub const READ: u64 = 3;
    /// Client → blk: write w2 blocks from the registered buffer at LBA w1.
    ///
    /// Only services that received the block endpoint can issue this. At
    /// present that is fs, which exposes a deliberately narrow FAT16 create
    /// primitive while K1FS is being built.
    pub const WRITE: u64 = 4;
    /// Client → blk: flush the device's volatile write cache. Replies when
    /// everything submitted before it is durable - the barrier a K1FS
    /// commit publishes through. No arguments, no data.
    pub const FLUSH: u64 = 5;
    /// Client → blk: query geometry. Replies `(STATUS_OK, total_sectors,
    /// sector_bytes)` so storage services like K1FS know the volume size.
    pub const INFO: u64 = 6;
    /// blk → client: w0 = status (0 = ok), w1 = blocks transferred,
    /// w2 = block size in bytes.
    pub const STATUS_OK: u64 = 0;
    pub const STATUS_ERR: u64 = 1;
    /// Largest single transfer, in blocks of 512 bytes (two PRP entries).
    pub const MAX_BLOCKS: u64 = 16;
}

/// Wire protocol of the `net` service. Data travels in a memory object the
/// client registers (like `blkproto`). Every request gets a reply on the
/// client's reply endpoint; server operations may complete after later packets
/// have been pumped, so a waiting client does not block other clients.
pub mod netproto {
    /// Attach a shared buffer (memory capability; page count in the high half of w0).
    pub const REGISTER_BUF: u64 = 1;
    /// Where to send replies (endpoint capability attached).
    pub const SET_REPLY: u64 = 2;
    /// Open a connection: `w1` = IPv4 address (big-endian u32), `w2` = port.
    pub const CONNECT: u64 = 3;
    /// Send `w2` bytes from buffer offset `w1`; reply value = bytes accepted.
    pub const SEND: u64 = 4;
    /// Receive up to `w2` bytes into buffer offset `w1`; reply value = bytes
    /// (0 = the peer closed). Blocks until data, close or timeout.
    pub const RECV: u64 = 5;
    pub const CLOSE: u64 = 6;
    /// Resolve the name of `w2` bytes at buffer offset `w1`; reply value = the
    /// IPv4 address as a big-endian u32 (status `STATUS_ERR` if it has none).
    pub const RESOLVE: u64 = 7;
    /// Bind a listening TCP socket: `w1` = port. Reply value = listener id.
    pub const LISTEN: u64 = 8;
    /// Wait for an inbound connection on `w1` = listener id. Reply value =
    /// socket id, word 2 = peer IPv4 (big-endian) << 16 | peer port.
    pub const ACCEPT: u64 = 9;
    /// Send on an explicit socket: `w1` = (sock_id << 32) | buffer offset,
    /// `w2` = length. Reply value = bytes sent.
    pub const SOCK_SEND: u64 = 10;
    /// Receive on an explicit socket with the same packed `w1` as SOCK_SEND;
    /// `w2` = maximum length. Reply value = bytes received (0 = EOF).
    pub const SOCK_RECV: u64 = 11;
    /// Close `w1` = sock_id, sending FIN when the connection is established.
    pub const SOCK_CLOSE: u64 = 12;
    /// Bind a UDP socket: `w1` = local port (0 = pick an ephemeral one).
    /// Reply value = handle, word 2 = the bound port.
    pub const UDP_BIND: u64 = 13;
    /// Send a datagram: `w1` = handle, `w2` = destination IPv4 (big-endian
    /// u32). The third argument rides in the high half of `w0` (word 3 is the
    /// capability slot), packed as `(destination port << 16) | length` — the
    /// same slot REGISTER_BUF uses for its page count. The payload is read
    /// from offset 0 of the client's shared buffer. Reply value = bytes sent.
    pub const UDP_SENDTO: u64 = 14;
    /// Receive a datagram: `w1` = handle, `w2` = flags (bit 0 = nonblock).
    /// The payload is written to offset 0 of the client's shared buffer.
    /// Reply value = length, word 2 = source IPv4 (big-endian u32) in the low
    /// half and the source port in the high half. With the nonblock flag and
    /// an empty queue the status is `STATUS_AGAIN`; without it the request
    /// stays pending until a datagram arrives.
    pub const UDP_RECVFROM: u64 = 15;
    /// Close `w1` = handle.
    pub const UDP_CLOSE: u64 = 16;
    /// Flag for ACCEPT in `w2` bit 0: reply `STATUS_AGAIN` at once when no
    /// connection is pending instead of parking the request. Callers that
    /// pass 0 keep the original blocking behaviour, so existing users are
    /// unaffected.
    pub const ACCEPT_NONBLOCK: u64 = 1;
    pub const STATUS_OK: u64 = 0;
    pub const STATUS_ERR: u64 = 1;
    pub const STATUS_TIMEOUT: u64 = 2;
    pub const STATUS_REFUSED: u64 = 3;
    /// A non-blocking operation found nothing ready (empty UDP queue, or
    /// ACCEPT with [`ACCEPT_NONBLOCK`] and no pending connection).
    pub const STATUS_AGAIN: u64 = 4;
    /// Interface snapshot at offset zero; reply value is the byte size.
    pub const OP_INFO: u64 = 17;
    /// Active sockets at offset zero; w1 is the maximum record count.
    /// Reply value is the number of records written.
    pub const OP_SOCKS: u64 = 18;
    pub const SOCK_CLOSED: u8 = 0;
    pub const SOCK_LISTEN: u8 = 1;
    pub const SOCK_SYN_SENT: u8 = 2;
    pub const SOCK_SYN_RECEIVED: u8 = 3;
    pub const SOCK_ESTABLISHED: u8 = 4;
    pub const SOCK_FIN_WAIT: u8 = 5;
    pub const SOCK_RESET: u8 = 6;
    pub const SOCK_BOUND: u8 = 7;

    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
    pub struct NetInfo {
        pub ip: [u8; 4],
        pub mask: [u8; 4],
        pub gateway: [u8; 4],
        pub dns: [u8; 4],
        pub mac: [u8; 6],
        pub rx_packets: u64,
        pub tx_packets: u64,
        pub rx_bytes: u64,
        pub tx_bytes: u64,
        pub tcp_active: u32,
        pub udp_active: u32,
        pub msix_enabled: u8,
    }

    impl NetInfo {
        // Addresses, MAC, four LE u64 counters, two LE u32 counts, MSI-X flag.
        pub const WIRE_SIZE: usize = 63;

        pub fn encode(&self, buf: &mut [u8]) -> bool {
            let Some(buf) = buf.get_mut(..Self::WIRE_SIZE) else {
                return false;
            };
            buf[0..4].copy_from_slice(&self.ip);
            buf[4..8].copy_from_slice(&self.mask);
            buf[8..12].copy_from_slice(&self.gateway);
            buf[12..16].copy_from_slice(&self.dns);
            buf[16..22].copy_from_slice(&self.mac);
            buf[22..30].copy_from_slice(&self.rx_packets.to_le_bytes());
            buf[30..38].copy_from_slice(&self.tx_packets.to_le_bytes());
            buf[38..46].copy_from_slice(&self.rx_bytes.to_le_bytes());
            buf[46..54].copy_from_slice(&self.tx_bytes.to_le_bytes());
            buf[54..58].copy_from_slice(&self.tcp_active.to_le_bytes());
            buf[58..62].copy_from_slice(&self.udp_active.to_le_bytes());
            buf[62] = self.msix_enabled;
            true
        }

        pub fn decode(buf: &[u8]) -> Option<Self> {
            let buf = buf.get(..Self::WIRE_SIZE)?;
            Some(Self {
                ip: buf[0..4].try_into().ok()?,
                mask: buf[4..8].try_into().ok()?,
                gateway: buf[8..12].try_into().ok()?,
                dns: buf[12..16].try_into().ok()?,
                mac: buf[16..22].try_into().ok()?,
                rx_packets: u64::from_le_bytes(buf[22..30].try_into().ok()?),
                tx_packets: u64::from_le_bytes(buf[30..38].try_into().ok()?),
                rx_bytes: u64::from_le_bytes(buf[38..46].try_into().ok()?),
                tx_bytes: u64::from_le_bytes(buf[46..54].try_into().ok()?),
                tcp_active: u32::from_le_bytes(buf[54..58].try_into().ok()?),
                udp_active: u32::from_le_bytes(buf[58..62].try_into().ok()?),
                msix_enabled: buf[62],
            })
        }
    }

    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
    pub struct SockEntry {
        pub proto: u8,
        pub state: u8,
        pub local_port: u16,
        pub remote_ip: [u8; 4],
        pub remote_port: u16,
    }

    impl SockEntry {
        pub const WIRE_SIZE: usize = 10;
        pub fn encode(&self, buf: &mut [u8]) {
            buf[0] = self.proto;
            buf[1] = self.state;
            buf[2..4].copy_from_slice(&self.local_port.to_le_bytes());
            buf[4..8].copy_from_slice(&self.remote_ip);
            buf[8..10].copy_from_slice(&self.remote_port.to_le_bytes());
        }
        pub fn decode(buf: &[u8]) -> Option<Self> {
            let buf = buf.get(..Self::WIRE_SIZE)?;
            Some(Self {
                proto: buf[0],
                state: buf[1],
                local_port: u16::from_le_bytes(buf[2..4].try_into().ok()?),
                remote_ip: buf[4..8].try_into().ok()?,
                remote_port: u16::from_le_bytes(buf[8..10].try_into().ok()?),
            })
        }
    }

    use super::{
        Cap, cap_drop, ep_create, granted, mem_create, mem_map, recv, rights, send, send_cap,
    };
    const PAGES: usize = 8;
    pub const BUF_SIZE: usize = PAGES * 4096;

    pub struct NetClient {
        net: Cap,
        reply: Cap,
        _buf_cap: Cap,
        buf: *mut u8,
    }

    impl NetClient {
        pub fn new() -> Option<NetClient> {
            let net = granted("net")?;
            let buf_cap = mem_create(PAGES).ok()?;
            let buf = match mem_map(buf_cap, true) {
                Ok(b) => b,
                Err(_) => {
                    let _ = cap_drop(buf_cap);
                    return None;
                }
            };
            let reply = match ep_create() {
                Ok(r) => r,
                Err(_) => {
                    let _ = cap_drop(buf_cap);
                    return None;
                }
            };
            if send_cap(
                net,
                buf_cap,
                rights::MAP_READ | rights::MAP_WRITE,
                REGISTER_BUF | (PAGES as u64) << 32,
            )
            .is_err()
                || send_cap(net, reply, rights::SEND, SET_REPLY).is_err()
            {
                let _ = cap_drop(reply);
                let _ = cap_drop(buf_cap);
                return None;
            }
            Some(NetClient {
                net,
                reply,
                _buf_cap: buf_cap,
                buf,
            })
        }

        pub fn ask(&mut self, op: u64, a: u64, b: u64) -> Option<[u64; 4]> {
            self.ask_raw(op, a, b)
        }

        /// Send a request with a fully formed first word (some operations pack an
        /// extra argument into its high half) and wait for the reply.
        pub fn ask_raw(&mut self, w0: u64, w1: u64, w2: u64) -> Option<[u64; 4]> {
            send(self.net, w0, w1, w2).ok()?;
            let m = recv(self.reply).ok()?;
            Some(m.words)
        }

        pub fn bytes(&self) -> &[u8] {
            unsafe { core::slice::from_raw_parts(self.buf, BUF_SIZE) }
        }

        pub fn bytes_mut(&mut self) -> &mut [u8] {
            unsafe { core::slice::from_raw_parts_mut(self.buf, BUF_SIZE) }
        }

        /// Read the interface snapshot from the registered buffer.
        pub fn info(&mut self) -> core::result::Result<NetInfo, i64> {
            let r = self.ask(OP_INFO, 0, 0).ok_or(-1)?;
            if r[0] != STATUS_OK || r[1] != NetInfo::WIRE_SIZE as u64 {
                return Err(-4);
            }
            NetInfo::decode(self.bytes()).ok_or(-4)
        }

        /// Copy at most `out.len()` active socket records.
        pub fn socks(&mut self, out: &mut [SockEntry]) -> core::result::Result<usize, i64> {
            let max = out.len().min(BUF_SIZE / SockEntry::WIRE_SIZE);
            let r = self.ask(OP_SOCKS, max as u64, 0).ok_or(-1)?;
            if r[0] != STATUS_OK || r[1] > max as u64 {
                return Err(-4);
            }
            let count = r[1] as usize;
            for (entry, src) in out[..count]
                .iter_mut()
                .zip(self.bytes().chunks_exact(SockEntry::WIRE_SIZE))
            {
                *entry = SockEntry::decode(src).ok_or(-4)?;
            }
            Ok(count)
        }
    }

    impl Drop for NetClient {
        fn drop(&mut self) {
            let _ = cap_drop(self.reply);
            let _ = cap_drop(self._buf_cap);
        }
    }
}

/// Capability rights bits, as understood by the kernel.
pub mod rights {
    pub const SEND: u32 = 1 << 0;
    pub const RECV: u32 = 1 << 1;
    pub const GRANT: u32 = 1 << 2;
    pub const MAP_READ: u32 = 1 << 3;
    pub const MAP_WRITE: u32 = 1 << 4;
    pub const DMA: u32 = 1 << 5;
    pub const SPAWN: u32 = 1 << 6;
}

/// Word 3 of a received message when no capability was attached.
pub const NO_CAP: u64 = u64::MAX;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i64)]
pub enum Error {
    Perm = -1,
    Again = -2,
    Fault = -3,
    Inval = -4,
    NoSys = -5,
    NoMem = -6,
    Unknown = -1000,
}

impl Error {
    fn from_raw(v: i64) -> Self {
        match v {
            -1 => Error::Perm,
            -2 => Error::Again,
            -3 => Error::Fault,
            -4 => Error::Inval,
            -5 => Error::NoSys,
            -6 => Error::NoMem,
            _ => Error::Unknown,
        }
    }
}

pub type Result<T> = core::result::Result<T, Error>;

fn check(v: i64) -> Result<u64> {
    if v < 0 {
        Err(Error::from_raw(v))
    } else {
        Ok(v as u64)
    }
}

#[inline(always)]
pub fn syscall(nr: u64, a0: u64, a1: u64, a2: u64, a3: u64) -> i64 {
    let ret: i64;
    unsafe {
        asm!(
            "syscall",
            inlateout("rax") nr as i64 => ret,
            in("rdi") a0,
            in("rsi") a1,
            in("rdx") a2,
            in("r10") a3,
            lateout("rcx") _,
            lateout("r11") _,
            options(nostack),
        );
    }
    ret
}

pub fn log_bytes(s: &[u8]) {
    syscall(sys::LOG, s.as_ptr() as u64, s.len() as u64, 0, 0);
}

/// Put raw text on the console through a `Console` capability: no prefix and no
/// newline added, so a prompt can stay on its line and a backspace erases.
/// Long text goes out in page-sized pieces.
pub fn console_write(console: Cap, s: &[u8]) -> Result<()> {
    for chunk in s.chunks(4096) {
        check(syscall(
            sys::CONSOLE_WRITE,
            console.0 as u64,
            chunk.as_ptr() as u64,
            chunk.len() as u64,
            0,
        ))?;
    }
    Ok(())
}

pub fn exit(code: i64) -> ! {
    syscall(sys::EXIT, code as u64, 0, 0, 0);
    loop {}
}

pub fn yield_now() {
    syscall(sys::YIELD, 0, 0, 0, 0);
}

/// Take a capability back, yours or another task's.
///
/// Revoking your own needs no authority. Revoking another task's needs `Control`
/// — the same authority that spawns services. The slot is dead afterwards: it
/// never names anything again, so a program that kept the number cannot find a
/// different object in its place.
pub fn cap_revoke(task: u32, slot: Cap) -> Result<()> {
    check(syscall(sys::CAP_REVOKE, task as u64, slot.0 as u64, 0, 0)).map(|_| ())
}

/// Wait for a task to finish and return its exit code.
///
/// With `nohang` the call returns `Err(Error::Again)` at once when the task is
/// still running; otherwise it blocks until the task exits. `Err(Error::Inval)`
/// means no such task ever existed.
pub fn wait_task(task_id: u32, nohang: bool) -> Result<i64> {
    let mut code: i64 = 0;
    let flags = if nohang { 1 } else { 0 };
    let ret = check(syscall(
        sys::WAIT,
        task_id as u64,
        flags,
        &mut code as *mut i64 as u64,
        0,
    ))?;
    if ret == task_id as u64 {
        Ok(code)
    } else {
        Err(Error::Unknown)
    }
}

/// Terminate a user task. Requires a `Control` capability with `SPAWN` — the
/// same authority that spawns services. Kernel tasks, idle tasks and the
/// caller itself cannot be killed.
pub fn kill_task(ctl: Cap, task_id: u32) -> Result<()> {
    // Exit code -9 (SIGKILL convention): the target exits with this code.
    check(syscall(
        sys::KILL,
        ctl.0 as u64,
        task_id as u64,
        (-9i64) as u64,
        0,
    ))
    .map(|_| ())
}

/// Nanoseconds since boot, monotonic on every core.
///
/// This is the clock to measure with: the tick counter it replaced advances in
/// whole interrupts and only on the boot processor, which is fine for a quantum
/// and useless for a delay.
pub fn uptime_ns() -> u64 {
    check(syscall(sys::TIME, 0, 0, 0, 0)).unwrap_or(0)
}

/// Milliseconds since boot.
pub fn time_ms() -> u64 {
    uptime_ns() / 1_000_000
}

/// UTC Unix timestamp in seconds, or zero if the kernel rejects the call.
pub fn clock_realtime() -> u64 {
    check(syscall(sys::CLOCK_REALTIME, 0, 0, 0, 0)).unwrap_or(0)
}

/// Fill a buffer with kernel random bytes, one syscall per 4096-byte chunk.
pub fn getrandom(buf: &mut [u8]) -> Result<usize> {
    let mut total = 0;
    for chunk in buf.chunks_mut(4096) {
        let expected = chunk.len();
        let n = check(syscall(
            sys::GETRANDOM,
            chunk.as_mut_ptr() as u64,
            expected as u64,
            0,
            0,
        ))? as usize;
        total += n;
        if n != expected {
            break;
        }
    }
    Ok(total)
}

pub fn sleep_ms(ms: u64) {
    syscall(sys::SLEEP, ms, 0, 0, 0);
}

/// A capability slot in this task's table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cap(pub u32);

#[derive(Debug, Clone, Copy, Default)]
pub struct Message {
    pub sender: u32,
    pub words: [u64; 4],
    /// Capability that arrived with the message, already in our table.
    pub cap: Option<Cap>,
}

pub fn send(cap: Cap, w0: u64, w1: u64, w2: u64) -> Result<()> {
    check(syscall(sys::SEND, cap.0 as u64, w0, w1, w2)).map(|_| ())
}

/// Send `w0` together with a copy of `what`, restricted to `rights`.
/// Requires `GRANT` on `what`.
pub fn send_cap(ep: Cap, what: Cap, rights: u32, w0: u64) -> Result<()> {
    check(syscall(
        sys::SEND_CAP,
        ep.0 as u64,
        what.0 as u64,
        rights as u64,
        w0,
    ))
    .map(|_| ())
}

pub fn recv(cap: Cap) -> Result<Message> {
    let mut words = [0u64; 4];
    let sender = check(syscall(
        sys::RECV,
        cap.0 as u64,
        words.as_mut_ptr() as u64,
        0,
        0,
    ))?;
    let cap = (words[3] != NO_CAP).then(|| Cap(words[3] as u32));
    Ok(Message {
        sender: sender as u32,
        words,
        cap,
    })
}

/// Like `recv`, but returns `Error::Again` at once when nothing is queued.
pub fn try_recv(cap: Cap) -> Result<Message> {
    let mut words = [0u64; 4];
    let sender = check(syscall(
        sys::RECV,
        cap.0 as u64,
        words.as_mut_ptr() as u64,
        1,
        0,
    ))?;
    let cap = (words[3] != NO_CAP).then(|| Cap(words[3] as u32));
    Ok(Message {
        sender: sender as u32,
        words,
        cap,
    })
}

pub fn cap_drop(cap: Cap) -> Result<()> {
    check(syscall(sys::CAP_DROP, cap.0 as u64, 0, 0, 0)).map(|_| ())
}

/// Allocate `pages` zeroed pages as a shareable memory object.
pub fn mem_create(pages: usize) -> Result<Cap> {
    check(syscall(sys::MEM_CREATE, pages as u64, 0, 0, 0)).map(|s| Cap(s as u32))
}

/// Map a memory object into our address space; returns its base address.
pub fn mem_map(cap: Cap, writable: bool) -> Result<*mut u8> {
    check(syscall(sys::MEM_MAP, cap.0 as u64, writable as u64, 0, 0)).map(|va| va as *mut u8)
}

/// Create an endpoint we own (SEND | RECV | GRANT).
pub fn ep_create() -> Result<Cap> {
    check(syscall(sys::EP_CREATE, 0, 0, 0, 0)).map(|s| Cap(s as u32))
}

/// Allocate physically contiguous zeroed pages suitable for DMA.
pub fn mem_create_dma(pages: usize) -> Result<Cap> {
    check(syscall(sys::MEM_CREATE_DMA, pages as u64, 0, 0, 0)).map(|s| Cap(s as u32))
}

/// Physical address of a DMA memory object.
pub fn mem_phys(cap: Cap) -> Result<u64> {
    check(syscall(sys::MEM_PHYS, cap.0 as u64, 0, 0, 0))
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Bar {
    pub base: u64,
    pub size: u64,
    pub io: bool,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct DevInfo {
    pub vendor: u16,
    pub device: u16,
    pub class: u8,
    pub subclass: u8,
    pub bus: u8,
    pub slot: u8,
    pub func: u8,
    pub bars: [Bar; 6],
}

/// Describe a PCI device capability.
pub fn dev_info(cap: Cap) -> Result<DevInfo> {
    let mut w = [0u64; 14];
    check(syscall(
        sys::DEV_INFO,
        cap.0 as u64,
        w.as_mut_ptr() as u64,
        0,
        0,
    ))?;
    let mut info = DevInfo {
        vendor: w[0] as u16,
        device: (w[0] >> 16) as u16,
        class: (w[0] >> 32) as u8,
        subclass: (w[0] >> 40) as u8,
        bus: (w[1] >> 16) as u8,
        slot: (w[1] >> 8) as u8,
        func: w[1] as u8,
        bars: [Bar::default(); 6],
    };
    for i in 0..6 {
        info.bars[i] = Bar {
            base: w[2 + 2 * i],
            size: w[3 + 2 * i] & !(1 << 63),
            io: w[3 + 2 * i] >> 63 != 0,
        };
    }
    Ok(info)
}

/// Map a device's memory BAR (uncached); returns its base address.
pub fn dev_map(cap: Cap, bar: usize) -> Result<*mut u8> {
    check(syscall(sys::DEV_MAP, cap.0 as u64, bar as u64, 0, 0)).map(|va| va as *mut u8)
}

/// Route an interrupt object to a target: an endpoint receives a message per
/// interrupt, a notification a signal.
pub fn irq_bind(irq: Cap, target: Cap) -> Result<()> {
    check(syscall(sys::IRQ_BIND, irq.0 as u64, target.0 as u64, 0, 0)).map(|_| ())
}

/// A notification the caller can signal, wait on and hand on.
pub fn notify_create() -> Result<Cap> {
    check(syscall(sys::NOTIFY_CREATE, 0, 0, 0, 0)).map(|s| Cap(s as u32))
}

/// How many signals a wait takes, and whether it sleeps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitMode {
    /// One signal, blocking until there is one.
    One,
    /// One signal, or `EAGAIN` if there is none.
    Poll,
    /// Every pending signal at once, blocking until there is at least one.
    All,
}

/// Take a signal. Returns how many were taken, or `EAGAIN` from a
/// [`WaitMode::Poll`] with nothing pending.
///
/// A signal that arrived before the wait is not lost: it is still there to be
/// taken, which is the whole point over a queue of messages.
pub fn notify_wait(cap: Cap, mode: WaitMode) -> Result<u32> {
    let mode = match mode {
        WaitMode::One => 0,
        WaitMode::Poll => 1,
        WaitMode::All => 2,
    };
    check(syscall(sys::NOTIFY_WAIT, cap.0 as u64, mode, 0, 0)).map(|n| n as u32)
}

/// Record `count` signals. Returns how many waiting tasks were woken.
pub fn notify_signal(cap: Cap, count: u32) -> Result<usize> {
    check(syscall(
        sys::NOTIFY_SIGNAL,
        cap.0 as u64,
        count as u64,
        0,
        0,
    ))
    .map(|n| n as usize)
}

/// Re-arm a level-triggered interrupt after servicing the device.
pub fn irq_ack(irq: Cap) -> Result<()> {
    check(syscall(sys::IRQ_ACK, irq.0 as u64, 0, 0, 0)).map(|_| ())
}

/// Read the first 256 bytes of a device's PCI configuration space.
pub fn dev_config(dev: Cap) -> Result<[u8; 256]> {
    let mut buf = [0u8; 256];
    check(syscall(
        sys::DEV_CONFIG,
        dev.0 as u64,
        buf.as_mut_ptr() as u64,
        0,
        0,
    ))?;
    Ok(buf)
}

/// Obtain an interrupt object (MSI-X entry 0) for a device we hold.
pub fn dev_irq(dev: Cap) -> Result<Cap> {
    check(syscall(sys::DEV_IRQ, dev.0 as u64, 0, 0, 0)).map(|s| Cap(s as u32))
}

/// Read `width` (1/2/4) bytes from port `offset` within a port capability.
pub fn port_in(ports: Cap, offset: u16, width: u8) -> Result<u32> {
    check(syscall(
        sys::PORT_IN,
        ports.0 as u64,
        offset as u64,
        width as u64,
        0,
    ))
    .map(|v| v as u32)
}

pub fn port_out(ports: Cap, offset: u16, width: u8, value: u32) -> Result<()> {
    check(syscall(
        sys::PORT_OUT,
        ports.0 as u64,
        offset as u64,
        width as u64,
        value as u64,
    ))
    .map(|_| ())
}

/// Start a supervised service from the ELF image in `image` (`size` bytes).
/// Requires a `Control` capability with `SPAWN`. Returns the new task id.
pub fn spawn(control: Cap, image: Cap, size: usize, name: &str) -> Result<u32> {
    spawn_with(control, image, size, name, &[], "")
}

/// A capability to hand a service being spawned, with the rights it may keep.
pub struct Grant {
    pub cap: Cap,
    pub rights: u32,
}

impl Grant {
    /// Hand `cap` over in full, minus the rights the spawner lacks anyway.
    pub fn full(cap: Cap) -> Self {
        Self {
            cap,
            rights: u32::MAX,
        }
    }

    /// Hand `cap` over with exactly these rights.
    pub fn with(cap: Cap, rights: u32) -> Self {
        Self { cap, rights }
    }
}

/// Start a supervised service with capabilities and launch arguments, and
/// return its task id.
///
/// `grants` become the new task's capability slots 0..n in order, each reduced
/// to the rights given here (never more than the spawner holds). `args` is a
/// `key=value` blob the service reads with [`arg`] — it is how a manifest
/// tells a service which slot its file-server endpoint ended up in.
pub fn spawn_with(
    control: Cap,
    image: Cap,
    size: usize,
    name: &str,
    grants: &[Grant],
    args: &str,
) -> Result<u32> {
    let name = &name.as_bytes()[..name.len().min(32)];
    if grants.len() > MAX_SPAWN_GRANTS || args.len() > MAX_SPAWN_ARGS {
        return Err(Error::Inval);
    }
    // [ctl, mem, size, name_ptr, name_len, n_grants, arg_ptr, arg_len] then
    // n_grants × { slot, rights }.
    let mut desc = [0u64; 8 + 2 * MAX_SPAWN_GRANTS];
    desc[0] = control.0 as u64;
    desc[1] = image.0 as u64;
    desc[2] = size as u64;
    desc[3] = name.as_ptr() as u64;
    desc[4] = name.len() as u64;
    desc[5] = grants.len() as u64;
    desc[6] = args.as_ptr() as u64;
    desc[7] = args.len() as u64;
    for (i, g) in grants.iter().enumerate() {
        desc[8 + i * 2] = g.cap.0 as u64;
        desc[9 + i * 2] = g.rights as u64;
    }
    let id = check(syscall(sys::SPAWN_DESC, desc.as_mut_ptr() as u64, 0, 0, 0))? as u32;
    Ok(id)
}

/// Where the capabilities a spawn handed over ended up.
///
/// The new task's table is the kernel's business, not the spawner's, so the
/// kernel writes this back: the task id and the slot number of each grant, in
/// the order they were listed. Without it a grantor knows it gave something away
/// and not what to ask for when it wants it back — see [`cap_revoke`].
#[derive(Debug, Clone, Copy)]
pub struct Receipt {
    pub task: u32,
    pub slots: [Cap; MAX_SPAWN_GRANTS],
}

impl Receipt {
    /// The slot holding the `n`th grant, or `None` if the kernel did not say.
    pub fn slot(&self, n: usize) -> Option<Cap> {
        match self.slots.get(n) {
            Some(cap) if cap.0 != u32::MAX => Some(*cap),
            _ => None,
        }
    }
}

/// [`spawn_with`], and learn where the grants landed.
pub fn spawn_with_receipt(
    control: Cap,
    image: Cap,
    size: usize,
    name: &str,
    grants: &[Grant],
    args: &str,
) -> Result<Receipt> {
    let name = &name.as_bytes()[..name.len().min(32)];
    if grants.len() > MAX_SPAWN_GRANTS || args.len() > MAX_SPAWN_ARGS {
        return Err(Error::Inval);
    }
    let mut desc = [0u64; 8 + 2 * MAX_SPAWN_GRANTS];
    desc[0] = control.0 as u64;
    desc[1] = image.0 as u64;
    desc[2] = size as u64;
    desc[3] = name.as_ptr() as u64;
    desc[4] = name.len() as u64;
    desc[5] = grants.len() as u64;
    desc[6] = args.as_ptr() as u64;
    desc[7] = args.len() as u64;
    for (i, g) in grants.iter().enumerate() {
        desc[8 + i * 2] = g.cap.0 as u64;
        desc[9 + i * 2] = g.rights as u64;
    }
    let mut receipt = [u64::MAX; 1 + MAX_SPAWN_GRANTS];
    let id = check(syscall(
        sys::SPAWN_DESC,
        desc.as_mut_ptr() as u64,
        receipt.as_mut_ptr() as u64,
        0,
        0,
    ))? as u32;
    if receipt[0] != u64::MAX {
        // The kernel knows the task id better than we do; trust its answer.
        debug_assert_eq!(receipt[0], id as u64, "receipt names a different task");
    }
    let mut slots = [Cap(u32::MAX); MAX_SPAWN_GRANTS];
    for (i, w) in receipt[1..].iter().enumerate() {
        slots[i] = if *w == u64::MAX {
            Cap(u32::MAX)
        } else {
            Cap(*w as u32)
        };
    }
    Ok(Receipt { task: id, slots })
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Info {
    pub uptime_ms: u64,
    pub task_id: u32,
}

pub fn info() -> Info {
    let mut buf = [0u64; 2];
    syscall(sys::INFO, buf.as_mut_ptr() as u64, 0, 0, 0);
    Info {
        uptime_ms: buf[0],
        task_id: buf[1] as u32,
    }
}

/// Copy the latest kernel log bytes into a caller buffer (up to 32 KiB).
pub const SYS_DMESG: u64 = sys::DMESG;

pub fn dmesg(buf: &mut [u8]) -> Result<usize> {
    check(syscall(
        SYS_DMESG,
        buf.as_mut_ptr() as u64,
        buf.len() as u64,
        0,
        0,
    ))
    .map(|n| n as usize)
}

/// `SYS_TASK_LIST`: packed 32-byte task records into a caller buffer.
pub const SYS_TASK_LIST: u64 = 32;
/// Bytes in one packed task record.
pub const TASK_INFO_BYTES: usize = 32;
/// Most records one call may ask for.
pub const TASK_LIST_MAX: usize = 128;

/// One task, as the kernel reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TaskInfo {
    pub id: u32,
    /// 0 = Ready, 1 = Running, 2 = Blocked, 3 = Sleeping, 4 = Dead.
    pub state: u8,
    pub is_user: bool,
    /// The CPU the task is on, or `None` when it is on none.
    pub cpu: Option<u32>,
    /// The task name, NUL-padded.
    pub name: [u8; 24],
}

impl TaskInfo {
    /// The name as text, without its NUL padding.
    pub fn name_str(&self) -> &str {
        let end = self
            .name
            .iter()
            .position(|b| *b == 0)
            .unwrap_or(self.name.len());
        core::str::from_utf8(&self.name[..end]).unwrap_or("")
    }
}

/// Every live task the kernel is willing to name. Empty when the call fails.
pub fn task_list() -> alloc::vec::Vec<TaskInfo> {
    let mut buf = [0u8; TASK_INFO_BYTES * TASK_LIST_MAX];
    let n = syscall(
        SYS_TASK_LIST,
        buf.as_mut_ptr() as u64,
        TASK_LIST_MAX as u64,
        0,
        0,
    );
    let mut out = alloc::vec::Vec::new();
    if n <= 0 {
        return out;
    }
    let n = (n as usize).min(TASK_LIST_MAX);
    for i in 0..n {
        let r = &buf[i * TASK_INFO_BYTES..(i + 1) * TASK_INFO_BYTES];
        let mut name = [0u8; 24];
        name.copy_from_slice(&r[8..32]);
        let cpu = u16::from_le_bytes([r[6], r[7]]);
        out.push(TaskInfo {
            id: u32::from_le_bytes([r[0], r[1], r[2], r[3]]),
            state: r[4],
            is_user: r[5] & 1 != 0,
            cpu: if cpu == 0xFFFF {
                None
            } else {
                Some(cpu as u32)
            },
            name,
        });
    }
    out
}

/// Fixed-size formatting buffer so `log!` needs no allocator.
pub struct LogBuf {
    buf: [u8; 512],
    len: usize,
}

impl LogBuf {
    pub const fn new() -> Self {
        Self {
            buf: [0; 512],
            len: 0,
        }
    }
    pub fn as_bytes(&self) -> &[u8] {
        &self.buf[..self.len]
    }
}

impl Default for LogBuf {
    fn default() -> Self {
        Self::new()
    }
}

impl Write for LogBuf {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let room = self.buf.len() - self.len;
        let n = s.len().min(room);
        self.buf[self.len..self.len + n].copy_from_slice(&s.as_bytes()[..n]);
        self.len += n;
        Ok(())
    }
}

#[doc(hidden)]
pub fn _log(args: fmt::Arguments) {
    let mut b = LogBuf::new();
    let _ = b.write_fmt(args);
    log_bytes(b.as_bytes());
}

#[macro_export]
macro_rules! log {
    ($($arg:tt)*) => { $crate::_log(format_args!($($arg)*)) };
}

/// Declare the program's entry function: `fn() -> !`.
#[macro_export]
macro_rules! main {
    ($f:path) => {
        #[unsafe(no_mangle)]
        pub extern "C" fn k1k_main() -> ! {
            let f: fn() -> ! = $f;
            f()
        }
    };
}

unsafe extern "C" {
    fn k1k_main() -> !;
}

/// Process entry. The kernel enters here via `iretq` with an arbitrary
/// 16-byte-aligned stack; realign and call the program.
#[unsafe(naked)]
#[unsafe(no_mangle)]
#[unsafe(link_section = ".text.entry")]
pub unsafe extern "C" fn _start() -> ! {
    naked_asm!(
        "xor ebp, ebp",
        "and rsp, -16",
        "call {main}",
        "ud2",
        main = sym k1k_main,
    );
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    log!("panic: {}", info);
    exit(101)
}

/// An allocation the task heap could not serve.
///
/// Rust's own handler says how many bytes it wanted and stops there, which for
/// a service means the supervisor restarts something that will fail the same way
/// forever. The heap's own counters are what tell the two apart: a heap that ran
/// out of room is a sizing question, a heap with plenty free is a bug in the
/// allocator.
#[alloc_error_handler]
fn out_of_memory(layout: core::alloc::Layout) -> ! {
    let s = heap::heap_stats();
    let blocks = unsafe { heap::with_heap(|h| h.blocks()) };
    log!(
        "out of memory: wanted {} bytes (align {}), heap {} KiB in {} region(s), {} KiB free, \
         {} blocks, {} live, {} allocs / {} frees, peak {} KiB",
        layout.size(),
        layout.align(),
        s.region_bytes / 1024,
        s.regions,
        s.region_bytes.saturating_sub(s.in_use) / 1024,
        blocks,
        s.live,
        s.allocs,
        s.frees,
        s.peak / 1024
    );
    exit(102)
}
