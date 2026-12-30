//! k1kc-sys — the part of the C library that needs a system call.
//!
//! The rest of the C library (`libc/src/*.c`) is plain C on top of the handful of
//! functions here, so everything that touches K1K sits in one small file:
//! console and keyboard through the capabilities the manifest granted (`console`,
//! `tty`), the heap `k1k-rt` provides, and whole-file reads through the file
//! service (`fs`). This crate is linked into a C program as a static library; it
//! brings the runtime's `_start`, which calls `k1k_main`, which calls `main`.
#![no_std]

extern crate alloc;

use alloc::alloc::{Layout, alloc, dealloc};
use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;
use core::ffi::{c_char, c_int};

use core::cell::UnsafeCell;
use k1k_rt::file::FileClient;

use k1k_rt::{
    Cap, cap_drop, console_write, ep_create, fsproto, granted, info, log_bytes, mem_create,
    mem_map, netproto, recv, rights, send, send_cap,
};

unsafe extern "C" {
    fn main(argc: c_int, argv: *const *const c_char) -> c_int;
    fn setenv(name: *const c_char, value: *const c_char, overwrite: c_int) -> c_int;
}

/// Most entries `argv` can hold, `argv[0]` included.
const MAX_ARGV: usize = 32;

/// One `env=NAME=VALUE` line of the launch arguments, both halves ready to
/// be handed to `setenv`.
struct EnvSeed {
    name: Vec<u8>,
    value: Vec<u8>,
}

/// Close the token that starts at `start`: terminate it in `buf` and record
/// where it began, unless `starts` already holds `max` entries.
fn end_token(buf: &mut Vec<u8>, starts: &mut Vec<usize>, start: Option<usize>, max: usize) {
    if let Some(start) = start {
        buf.push(0);
        if starts.len() < max {
            starts.push(start);
        }
    }
}

/// Split `text` into whitespace-separated tokens, honouring `"..."` quoting,
/// writing each one NUL-terminated into `buf` and its offset into `starts`.
/// At most `max` tokens are recorded; any beyond that are dropped.
fn tokenize(text: &str, buf: &mut Vec<u8>, starts: &mut Vec<usize>, max: usize) {
    let mut quoted = false;
    let mut start: Option<usize> = None;
    for &b in text.as_bytes() {
        match b {
            b'"' => {
                if start.is_none() {
                    start = Some(buf.len());
                }
                quoted = !quoted;
            }
            b' ' | b'\t' | b'\r' | b'\n' if !quoted => {
                end_token(buf, starts, start.take(), max);
            }
            _ => {
                if start.is_none() {
                    start = Some(buf.len());
                }
                buf.push(b);
            }
        }
    }
    end_token(buf, starts, start.take(), max);
}

/// Entry point of every C program: `_start` in `k1k-rt` jumps here.
///
/// The launch arguments the spawner attached (`k1k_rt::args()`) become the C
/// environment and `argv`: `argv0=` (or `name=`) names `argv[0]`, `args=`
/// carries the user arguments, and every `env=NAME=VALUE` line goes through
/// `setenv` before `main` runs.  The lines the kernel cares about (`caps=`,
/// `oneshot=1`, `k1fs=1`) are left alone.
#[unsafe(no_mangle)]
pub extern "C" fn k1k_main() -> ! {
    let mut argv0: Option<&str> = None;
    let mut user_args: Option<&str> = None;
    let mut envs: Vec<EnvSeed> = Vec::new();
    for line in k1k_rt::args().lines() {
        let line = line.trim();
        if let Some(value) = line.strip_prefix("argv0=") {
            argv0 = Some(value.trim());
        } else if let Some(value) = line.strip_prefix("name=") {
            if argv0.is_none() {
                argv0 = Some(value.trim());
            }
        } else if let Some(value) = line.strip_prefix("args=") {
            user_args = Some(value);
        } else if let Some(value) = line.strip_prefix("env=")
            && let Some((name, value)) = value.split_once('=')
        {
            let mut name = name.trim().as_bytes().to_vec();
            name.push(0);
            let mut value = value.trim().as_bytes().to_vec();
            value.push(0);
            envs.push(EnvSeed { name, value });
        }
    }

    // The C environment is in place before main sees it.
    for env in &envs {
        unsafe { setenv(env.name.as_ptr().cast(), env.value.as_ptr().cast(), 1) };
    }

    let mut buf: Vec<u8> = Vec::new();
    let mut starts: Vec<usize> = Vec::new();
    let name = argv0.filter(|s| !s.is_empty()).unwrap_or("program");
    buf.extend_from_slice(name.as_bytes());
    buf.push(0);
    starts.push(0);
    if let Some(args) = user_args {
        tokenize(args, &mut buf, &mut starts, MAX_ARGV - 1);
    }
    // Pointers are taken only now that the buffer has stopped growing.
    let base = buf.as_ptr();
    let mut argv: Vec<*const c_char> = starts
        .iter()
        .map(|&start| unsafe { base.add(start) }.cast())
        .collect();
    argv.push(core::ptr::null());
    let argc = (argv.len() - 1) as c_int;
    let code = unsafe { main(argc, argv.as_ptr()) };
    k1k_rt::exit(code as i64)
}

/// The id of this task, as `getpid` reports it.
#[unsafe(no_mangle)]
pub extern "C" fn k1kc_getpid() -> c_int {
    info().task_id as c_int
}

/// Terminate the program with `code`.
#[unsafe(no_mangle)]
pub extern "C" fn k1kc_exit(code: c_int) -> ! {
    k1k_rt::exit(code as i64)
}

/// Write bytes to the console (descriptors 1 and 2). Without a `console`
/// capability the text goes to the kernel log instead, prefix and all.
///
/// # Safety
/// `buf` must be valid for `len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn k1kc_write(_fd: c_int, buf: *const u8, len: usize) -> isize {
    let s = unsafe { core::slice::from_raw_parts(buf, len) };
    match granted("console") {
        Some(c) => match console_write(c, s) {
            Ok(()) => len as isize,
            Err(_) => -1,
        },
        None => {
            log_bytes(s);
            len as isize
        }
    }
}

/// The next key from the terminal, blocking; -1 without a `tty` capability.
#[unsafe(no_mangle)]
pub extern "C" fn k1kc_getkey() -> c_int {
    let Some(tty) = granted("tty") else {
        return -1;
    };
    match recv(tty) {
        Ok(m) => (m.words[0] & 0xff) as c_int,
        Err(_) => -1,
    }
}

/// Milliseconds since boot.
#[unsafe(no_mangle)]
pub extern "C" fn k1kc_uptime_ms() -> u64 {
    info().uptime_ms
}

/// Nanoseconds since boot (the kernel's monotonic clock).
#[unsafe(no_mangle)]
pub extern "C" fn k1kc_uptime_ns() -> u64 {
    k1k_rt::uptime_ns()
}

/// Size and kind of a file or directory, on whichever volume the path routes
/// to. 0 on success, -1 without the capability for that volume, -2 when the
/// file service cannot be reached, -3 when there is no such entry.
///
/// # Safety
/// `path` must be valid for `path_len` bytes; the out-pointers must be writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn k1kc_stat(
    path: *const u8,
    path_len: usize,
    out_size: *mut u64,
    out_is_dir: *mut c_int,
) -> c_int {
    let Some(path) = fs_path(path, path_len) else {
        return -3;
    };
    let (cap, sub) = route(path);
    let Some(ep) = granted(cap) else {
        return -1;
    };
    let Ok(mut fs) = FileClient::new(Cap(ep.0), 16) else {
        return -2;
    };
    let r = fs.stat(&sub);
    fs.disconnect();
    match r {
        Ok(st) => {
            unsafe {
                if !out_size.is_null() {
                    *out_size = st.size;
                }
                if !out_is_dir.is_null() {
                    *out_is_dir = st.is_dir as c_int;
                }
            }
            0
        }
        Err(_) => -3,
    }
}

/// UTC Unix timestamp in seconds.
#[unsafe(no_mangle)]
pub extern "C" fn k1kc_time() -> i64 {
    k1k_rt::clock_realtime() as i64
}

#[unsafe(no_mangle)]
pub extern "C" fn k1kc_task_id() -> u32 {
    info().task_id
}

/// Memory from the task heap, 16-byte aligned; null when it is exhausted.
#[unsafe(no_mangle)]
pub extern "C" fn k1kc_alloc(size: usize) -> *mut u8 {
    match Layout::from_size_align(size.max(1), 16) {
        Ok(l) => unsafe { alloc(l) },
        Err(_) => core::ptr::null_mut(),
    }
}

/// Give back memory from [`k1kc_alloc`], with the size it was asked for.
///
/// # Safety
/// `ptr` and `size` must be exactly what `k1kc_alloc` was called with.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn k1kc_free(ptr: *mut u8, size: usize) {
    if let Ok(l) = Layout::from_size_align(size.max(1), 16) {
        unsafe { dealloc(ptr, l) };
    }
}

/// Read a whole file through the file service into a fresh buffer. Returns 0 and
/// sets `*out`/`*out_len`, or a negative number: -1 no `fs` capability, -2 cannot
/// reach the service, -3 no such file, -4 read failed. The connection lasts only
/// for this call, because the file service takes one client at a time. Free the
/// buffer with [`k1kc_unload`].
///
/// # Safety
/// `path` must be valid for `path_len` bytes; `out` and `out_len` must be writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn k1kc_load(
    path: *const u8,
    path_len: usize,
    out: *mut *mut u8,
    out_len: *mut usize,
) -> c_int {
    let Ok(path) = core::str::from_utf8(unsafe { core::slice::from_raw_parts(path, path_len) })
    else {
        return -3;
    };
    let (cap, sub) = route(path);
    let Some(ep) = granted(cap) else {
        return -1;
    };
    let Ok(mut fs) = FileClient::new(Cap(ep.0), 16) else {
        return -2;
    };
    let result = (|| {
        let file = fs.open(&sub).map_err(|_| -3)?;
        let mut data = Vec::new();
        let read = fs.read_all(file, &mut data);
        let _ = fs.close(file);
        read.map_err(|_| -4)?;
        Ok(data)
    })();
    fs.disconnect();
    match result {
        Ok(data) => {
            let boxed = data.into_boxed_slice();
            unsafe {
                *out_len = boxed.len();
                *out = Box::into_raw(boxed).cast();
            }
            0
        }
        Err(code) => code,
    }
}

/// Free a buffer from [`k1kc_load`].
///
/// # Safety
/// `ptr`/`len` must be exactly what `k1kc_load` returned.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn k1kc_unload(ptr: *mut u8, len: usize) {
    if !ptr.is_null() {
        drop(unsafe { Box::from_raw(core::ptr::slice_from_raw_parts_mut(ptr, len)) });
    }
}

/// The writable FAT16 compatibility API (mkdir/create/unlink/rename), shared
/// contract of the four calls below: 0 on success; on refusal the fsproto
/// status ([`fsproto::NOENT`], [`fsproto::EXISTS`], ...), so a C caller can
/// tell an existing name from a missing parent; -1 without an `fs`
/// capability, -2 when the file service cannot be reached. One short
/// connection per call, like [`k1kc_load`]: the service takes one client at a
/// time.
/// `k1kc_rename` across the two volumes: the two names live on different
/// filesystems, so there is nothing to rename.
pub const K1KC_EXDEV: c_int = -3;

/// Which volume a path lives on, and the path as that volume sees it.
///
/// `/k1fs` and `/k1fs/...` belong to the optional native K1FS volume and
/// arrive there with the prefix stripped (`/` for the volume root);
/// everything else belongs to the FAT16 compatibility volume. A program
/// without a `k1fs` grant never routes there, so its behaviour is exactly
/// what it was before the second volume existed.
fn route(path: &str) -> (&'static str, String) {
    if path == "/k1fs" {
        ("k1fs", String::from("/"))
    } else if let Some(rest) = path.strip_prefix("/k1fs/") {
        let mut sub = String::with_capacity(rest.len() + 1);
        sub.push('/');
        sub.push_str(rest);
        ("k1fs", sub)
    } else {
        ("fs", String::from(path))
    }
}

/// One short connection to the volume `cap` names: the operation runs on its
/// `FileClient`, then the connection is dropped (the file service takes one
/// client at a time). 0 on success, the fsproto status on refusal, -1 without
/// the capability, -2 when the service cannot be reached.
fn with_vol(cap: &str, op: impl FnOnce(&mut FileClient) -> core::result::Result<(), u64>) -> c_int {
    let Some(ep) = granted(cap) else {
        return -1;
    };
    let Ok(mut fs) = FileClient::new(Cap(ep.0), 16) else {
        return -2;
    };
    let r = op(&mut fs);
    fs.disconnect();
    match r {
        Ok(()) => 0,
        Err(status) => status as c_int,
    }
}

/// Run `op` against the volume `path` routes to, with the sub-path that
/// volume expects.
fn with_routed(
    path: &str,
    op: impl FnOnce(&mut FileClient, &str) -> core::result::Result<(), u64>,
) -> c_int {
    let (cap, sub) = route(path);
    with_vol(cap, |fs| op(fs, &sub))
}

fn fs_path<'a>(path: *const u8, path_len: usize) -> Option<&'a str> {
    core::str::from_utf8(unsafe { core::slice::from_raw_parts(path, path_len) }).ok()
}

/// Create one subdirectory (the parent must exist).
///
/// # Safety
/// `path` must be valid for `path_len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn k1kc_mkdir(path: *const u8, path_len: usize) -> c_int {
    let Some(path) = fs_path(path, path_len) else {
        return fsproto::INVAL as c_int;
    };
    with_routed(path, |fs, p| fs.mkdir(p))
}

/// Create a file in any existing directory, with the whole content in one
/// call; `replace` swaps an existing regular file atomically.
///
/// # Safety
/// `path` must be valid for `path_len` bytes; `data` for `data_len`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn k1kc_create(
    path: *const u8,
    path_len: usize,
    data: *const u8,
    data_len: usize,
    replace: c_int,
) -> c_int {
    let Some(path) = fs_path(path, path_len) else {
        return fsproto::INVAL as c_int;
    };
    let data = if data_len == 0 {
        &[]
    } else {
        unsafe { core::slice::from_raw_parts(data, data_len) }
    };
    with_routed(path, |fs, p| fs.create(p, data, replace != 0))
}

/// Remove one regular file; directories are refused (see [`k1kc_rmdir`]).
///
/// # Safety
/// `path` must be valid for `path_len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn k1kc_unlink(path: *const u8, path_len: usize) -> c_int {
    let Some(path) = fs_path(path, path_len) else {
        return fsproto::INVAL as c_int;
    };
    with_routed(path, |fs, p| fs.unlink(p))
}

/// Rename within one volume; an existing destination is replaced
/// atomically. Both names must live on the same volume: a rename across
/// `/` and `/k1fs` is [`K1KC_EXDEV`].
///
/// # Safety
/// Both paths must be valid for their lengths.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn k1kc_rename(
    old_path: *const u8,
    old_len: usize,
    new_path: *const u8,
    new_len: usize,
) -> c_int {
    let (Some(old), Some(new)) = (fs_path(old_path, old_len), fs_path(new_path, new_len)) else {
        return fsproto::INVAL as c_int;
    };
    let (old_cap, old_sub) = route(old);
    let (new_cap, new_sub) = route(new);
    if old_cap != new_cap {
        return K1KC_EXDEV;
    }
    with_vol(old_cap, |fs| fs.rename(&old_sub, &new_sub))
}

/// Remove one empty directory; a non-empty one is refused with
/// `fsproto::NOTEMPTY`.
///
/// # Safety
/// `path` must be valid for `path_len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn k1kc_rmdir(path: *const u8, path_len: usize) -> c_int {
    let Some(path) = fs_path(path, path_len) else {
        return fsproto::INVAL as c_int;
    };
    with_routed(path, |fs, p| fs.rmdir(p))
}

/// One client connection to the `net` service: its request endpoint, our reply
/// endpoint and the shared buffer the data travels in.
struct NetLink {
    net: Cap,
    reply: Cap,
    buf: *mut u8,
}

struct NetCell(UnsafeCell<Option<NetLink>>);
// A C program here is one task with one thread of control.
unsafe impl Sync for NetCell {}
static NET: NetCell = NetCell(UnsafeCell::new(None));
const NET_PAGES: usize = 8;
const NET_BUF: usize = NET_PAGES * 4096;

/// The link to `net`, set up on first use (needs the `net` capability).
fn net_link() -> Option<&'static NetLink> {
    let slot = unsafe { &mut *NET.0.get() };
    if slot.is_none() {
        let net = granted("net")?;
        let mem = mem_create(NET_PAGES).ok()?;
        let buf = mem_map(mem, true).ok()?;
        let reply = ep_create().ok()?;
        send_cap(
            net,
            mem,
            rights::MAP_READ | rights::MAP_WRITE,
            netproto::REGISTER_BUF | (NET_PAGES as u64) << 32,
        )
        .ok()?;
        send_cap(net, reply, rights::SEND, netproto::SET_REPLY).ok()?;
        *slot = Some(NetLink { net, reply, buf });
    }
    slot.as_ref()
}

fn net_ask(l: &NetLink, op: u64, a: u64, b: u64) -> Option<(u64, u64)> {
    send(l.net, op, a, b).ok()?;
    let m = recv(l.reply).ok()?;
    Some((m.words[0], m.words[1]))
}

/// Open a TCP connection to `ip` (four bytes, network order, as one u32 read
/// big-endian) and `port`. 0 on success; positive `netproto` status on refusal
/// or timeout; negative when there is no `net` capability.
#[unsafe(no_mangle)]
pub extern "C" fn k1kc_net_connect(ip_be: u32, port: u16) -> c_int {
    let Some(l) = net_link() else { return -1 };
    match net_ask(l, netproto::CONNECT, ip_be as u64, port as u64) {
        Some((status, _)) => status as c_int,
        None => -2,
    }
}

/// Send all `len` bytes; the number sent, or -1.
///
/// # Safety
/// `data` must be valid for `len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn k1kc_net_send(data: *const u8, len: usize) -> isize {
    let Some(l) = net_link() else { return -1 };
    let mut done = 0;
    while done < len {
        let n = (len - done).min(NET_BUF);
        unsafe { core::ptr::copy_nonoverlapping(data.add(done), l.buf, n) };
        match net_ask(l, netproto::SEND, 0, n as u64) {
            Some((0, sent)) if sent as usize == n => done += n,
            _ => return -1,
        }
    }
    done as isize
}

/// Receive up to `max` bytes: the count, 0 when the peer closed, -1 on error
/// and -2 on timeout.
///
/// # Safety
/// `out` must be writable for `max` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn k1kc_net_recv(out: *mut u8, max: usize) -> isize {
    let Some(l) = net_link() else { return -1 };
    let want = max.min(NET_BUF);
    match net_ask(l, netproto::RECV, 0, want as u64) {
        Some((0, n)) => {
            unsafe { core::ptr::copy_nonoverlapping(l.buf, out, n as usize) };
            n as isize
        }
        Some((s, _)) if s == netproto::STATUS_TIMEOUT => -2,
        _ => -1,
    }
}

/// Close the connection.
#[unsafe(no_mangle)]
pub extern "C" fn k1kc_net_close() {
    if let Some(l) = net_link() {
        let _ = net_ask(l, netproto::CLOSE, 0, 0);
    }
}

/// Last-resort timing mix for a kernel that rejects `GETRANDOM`. This is not
/// secure randomness; current kernels supply RDRAND or their own mixed fallback.
fn timing_entropy(out: &mut [u8]) {
    let mut x = k1k_rt::uptime_ns() ^ ((k1kc_task_id() as u64) << 40);
    for (i, byte) in out.iter_mut().enumerate() {
        let tsc = unsafe { core::arch::x86_64::_rdtsc() };
        x ^= tsc.rotate_left((i % 63) as u32 + 1);
        x = x.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ (x >> 29);
        *byte = (x >> 24) as u8;
        if i % 8 == 7 {
            k1k_rt::yield_now();
        }
    }
}

/// Fill `out` from the kernel entropy source, falling back to the old timing
/// mix only when the syscall fails.
///
/// # Safety
/// `out` must be writable for `len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn k1kc_entropy(out: *mut u8, len: usize) {
    if len == 0 {
        return;
    }
    let bytes = unsafe { core::slice::from_raw_parts_mut(out, len) };
    if k1k_rt::getrandom(bytes).is_ok() {
        return;
    }
    timing_entropy(bytes);
}

/// Resolve `name` (`len` bytes, no terminator) to an IPv4 address, stored
/// big-endian in `*ip_be`. 0 on success, -1 otherwise.
///
/// # Safety
/// `name` must be valid for `len` bytes and `ip_be` writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn k1kc_net_resolve(name: *const u8, len: usize, ip_be: *mut u32) -> c_int {
    let Some(l) = net_link() else { return -1 };
    if len == 0 || len > 253 {
        return -1;
    }
    unsafe { core::ptr::copy_nonoverlapping(name, l.buf, len) };
    match net_ask(l, netproto::RESOLVE, 0, len as u64) {
        Some((0, ip)) => {
            unsafe { *ip_be = ip as u32 };
            0
        }
        _ => -1,
    }
}
/// The handle of the socket netproto::CONNECT opens: the service keeps one
/// default socket per client, and SEND/RECV/CLOSE act on it.
const SOCK_DEFAULT: c_int = 1;

/// Like net_ask, with the third reply word (peer address, bound port).
fn net_ask3(l: &NetLink, w0: u64, a: u64, b: u64) -> Option<(u64, u64, u64)> {
    send(l.net, w0, a, b).ok()?;
    let m = recv(l.reply).ok()?;
    Some((m.words[0], m.words[1], m.words[2]))
}

/// Connect to ip_be:port over TCP. The handle is the client's default socket;
/// -1 without a net capability, -2 timeout, -3 refused, -4 any other refusal
/// (including a default socket that is still open).
#[unsafe(no_mangle)]
pub extern "C" fn k1kc_sock_tcp_connect(ip_be: u32, port: u16) -> c_int {
    let Some(l) = net_link() else { return -1 };
    match net_ask(l, netproto::CONNECT, ip_be as u64, port as u64) {
        Some((0, _)) => SOCK_DEFAULT,
        Some((s, _)) if s == netproto::STATUS_TIMEOUT => -2,
        Some((s, _)) if s == netproto::STATUS_REFUSED => -3,
        _ => -4,
    }
}

/// Listen on port; the listener id, or -1.
#[unsafe(no_mangle)]
pub extern "C" fn k1kc_sock_tcp_listen(port: u16) -> c_int {
    let Some(l) = net_link() else { return -1 };
    match net_ask(l, netproto::LISTEN, port as u64, 0) {
        Some((0, id)) => id as c_int,
        _ => -1,
    }
}

/// Accept on listener handle; the socket id, or -1 (-2 when nothing is
/// pending). The peer comes back big-endian / host order.
#[unsafe(no_mangle)]
pub extern "C" fn k1kc_sock_tcp_accept(
    handle: c_int,
    out_ip: *mut u32,
    out_port: *mut u16,
) -> c_int {
    let Some(l) = net_link() else { return -1 };
    match net_ask3(l, netproto::ACCEPT, handle as u64, 0) {
        Some((0, sock, packed)) => {
            unsafe {
                if !out_ip.is_null() {
                    *out_ip = (packed >> 16) as u32;
                }
                if !out_port.is_null() {
                    *out_port = (packed & 0xFFFF) as u16;
                }
            }
            sock as c_int
        }
        Some((s, _, _)) if s == netproto::STATUS_AGAIN => -2,
        _ => -1,
    }
}

/// Send all len bytes on handle; the count, or -1.
///
/// # Safety
/// buf must be valid for len bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn k1kc_sock_tcp_send(handle: c_int, buf: *const u8, len: usize) -> isize {
    let Some(l) = net_link() else { return -1 };
    let (op, packed) = if handle == SOCK_DEFAULT {
        (netproto::SEND, 0)
    } else {
        (netproto::SOCK_SEND, (handle as u64) << 32)
    };
    let mut done = 0usize;
    while done < len {
        let n = (len - done).min(NET_BUF);
        unsafe { core::ptr::copy_nonoverlapping(buf.add(done), l.buf, n) };
        match net_ask(l, op, packed, n as u64) {
            Some((0, sent)) if sent as usize == n => done += n,
            Some((0, sent)) if sent as usize > 0 && (sent as usize) < n => done += sent as usize,
            _ => return -1,
        }
    }
    done as isize
}

/// Receive up to len bytes: the count, 0 when the peer closed, -1 on error
/// and -2 on timeout.
///
/// # Safety
/// out must be writable for len bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn k1kc_sock_tcp_recv(handle: c_int, out: *mut u8, len: usize) -> isize {
    let Some(l) = net_link() else { return -1 };
    let want = len.min(NET_BUF);
    let (op, packed) = if handle == SOCK_DEFAULT {
        (netproto::RECV, 0)
    } else {
        (netproto::SOCK_RECV, (handle as u64) << 32)
    };
    match net_ask(l, op, packed, want as u64) {
        Some((0, n)) => {
            let n = (n as usize).min(want);
            unsafe { core::ptr::copy_nonoverlapping(l.buf, out, n) };
            n as isize
        }
        Some((s, _)) if s == netproto::STATUS_TIMEOUT => -2,
        _ => -1,
    }
}

/// Close socket handle; 0 or -1.
#[unsafe(no_mangle)]
pub extern "C" fn k1kc_sock_tcp_close(handle: c_int) -> c_int {
    let Some(l) = net_link() else { return -1 };
    let r = if handle == SOCK_DEFAULT {
        net_ask(l, netproto::CLOSE, 0, 0)
    } else {
        net_ask(l, netproto::SOCK_CLOSE, handle as u64, 0)
    };
    match r {
        Some((0, _)) => 0,
        _ => -1,
    }
}

/// Bind a UDP socket to port (0 picks one); the handle, or -1.
#[unsafe(no_mangle)]
pub extern "C" fn k1kc_sock_udp_bind(port: u16) -> c_int {
    let Some(l) = net_link() else { return -1 };
    match net_ask3(l, netproto::UDP_BIND, port as u64, 0) {
        Some((0, handle, _)) => handle as c_int,
        _ => -1,
    }
}

/// Send one datagram; the bytes sent, or -1.
///
/// # Safety
/// buf must be valid for len bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn k1kc_sock_udp_sendto(
    handle: c_int,
    ip_be: u32,
    port: u16,
    buf: *const u8,
    len: usize,
) -> isize {
    let Some(l) = net_link() else { return -1 };
    let n = len.min(NET_BUF).min(0xFFFF);
    unsafe { core::ptr::copy_nonoverlapping(buf, l.buf, n) };
    // The destination port and the length ride in the high half of word 0.
    let packed = ((port as u64) << 16) | n as u64;
    match net_ask(
        l,
        netproto::UDP_SENDTO | (packed << 32),
        handle as u64,
        ip_be as u64,
    ) {
        Some((0, sent)) => sent as isize,
        _ => -1,
    }
}

/// Receive one datagram: the length, -1 on error, -2 when nothing is ready.
///
/// # Safety
/// out must be writable for len bytes; the out-pointers must be writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn k1kc_sock_udp_recvfrom(
    handle: c_int,
    out: *mut u8,
    len: usize,
    out_ip: *mut u32,
    out_port: *mut u16,
) -> isize {
    let Some(l) = net_link() else { return -1 };
    match net_ask3(l, netproto::UDP_RECVFROM, handle as u64, 0) {
        Some((0, n, packed)) => {
            let n = (n as usize).min(len);
            unsafe {
                core::ptr::copy_nonoverlapping(l.buf, out, n);
                if !out_ip.is_null() {
                    *out_ip = packed as u32;
                }
                if !out_port.is_null() {
                    *out_port = (packed >> 32) as u16;
                }
            }
            n as isize
        }
        Some((s, _, _)) if s == netproto::STATUS_AGAIN => -2,
        _ => -1,
    }
}

/// Close UDP socket handle; 0 or -1.
#[unsafe(no_mangle)]
pub extern "C" fn k1kc_sock_udp_close(handle: c_int) -> c_int {
    let Some(l) = net_link() else { return -1 };
    match net_ask(l, netproto::UDP_CLOSE, handle as u64, 0) {
        Some((0, _)) => 0,
        _ => -1,
    }
}

const MAP_SLOTS: usize = 64;
/// How many released regions stay mapped for reuse before their capability
/// goes back to the kernel for good.
const MAP_KEEP: usize = 4;

/// Page-backed mappings: the address the kernel chose, the page count, the
/// capability, whether we still hold it, and whether it is handed out.
struct Maps {
    addr: [usize; MAP_SLOTS],
    pages: [usize; MAP_SLOTS],
    cap: [u32; MAP_SLOTS],
    held: [bool; MAP_SLOTS],
    live: [bool; MAP_SLOTS],
}

struct MapCell(UnsafeCell<Maps>);
// A C program here is one task with one thread of control.
unsafe impl Sync for MapCell {}

static MAPS: MapCell = MapCell(UnsafeCell::new(Maps {
    addr: [0; MAP_SLOTS],
    pages: [0; MAP_SLOTS],
    cap: [0; MAP_SLOTS],
    held: [false; MAP_SLOTS],
    live: [false; MAP_SLOTS],
}));

/// Map pages fresh zeroed 4 KiB pages read-write, as one memory object; null
/// when the kernel refuses or the table is full.
#[unsafe(no_mangle)]
pub extern "C" fn k1kc_mmap_pages(pages: usize) -> *mut u8 {
    if pages == 0 {
        return core::ptr::null_mut();
    }
    let maps = unsafe { &mut *MAPS.0.get() };
    // A released region of the same size is still mapped: hand it out again
    // instead of asking the kernel for more.
    for i in 0..MAP_SLOTS {
        if maps.held[i] && !maps.live[i] && maps.pages[i] == pages {
            maps.live[i] = true;
            return maps.addr[i] as *mut u8;
        }
    }
    let Some(empty) = (0..MAP_SLOTS).find(|&i| !maps.held[i] && !maps.live[i]) else {
        return core::ptr::null_mut();
    };
    let Ok(cap) = mem_create(pages) else {
        return core::ptr::null_mut();
    };
    let Ok(addr) = mem_map(cap, true) else {
        let _ = cap_drop(cap);
        return core::ptr::null_mut();
    };
    maps.addr[empty] = addr as usize;
    maps.pages[empty] = pages;
    maps.cap[empty] = cap.0;
    maps.held[empty] = true;
    maps.live[empty] = true;
    addr
}

/// Give a mapping from k1kc_mmap_pages back: 0, or -1 when ptr is not one of
/// ours. A few released regions stay mapped for reuse; beyond that the
/// capability is dropped and the slot is free again.
#[unsafe(no_mangle)]
pub extern "C" fn k1kc_munmap_pages(ptr: *mut u8, pages: usize) -> c_int {
    let _ = pages;
    let maps = unsafe { &mut *MAPS.0.get() };
    let Some(i) = (0..MAP_SLOTS).find(|&i| maps.live[i] && maps.addr[i] == ptr as usize) else {
        return -1;
    };
    maps.live[i] = false;
    let idle = (0..MAP_SLOTS)
        .filter(|&j| maps.held[j] && !maps.live[j])
        .count();
    if idle > MAP_KEEP {
        let _ = cap_drop(Cap(maps.cap[i]));
        maps.held[i] = false;
        maps.addr[i] = 0;
        maps.pages[i] = 0;
        maps.cap[i] = 0;
    }
    0
}

/// Wait for task `pid` to finish.  Returns the pid once it exited and stores
/// its exit code in `*out_code`; 0 when `nohang` is set and the task is
/// still running; -1 when there is no such task; -2 on invalid arguments.
///
/// # Safety
/// `out_code` must be writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn k1kc_wait(pid: c_int, nohang: c_int, out_code: *mut i64) -> c_int {
    if pid < 1 || out_code.is_null() {
        return -2;
    }
    match k1k_rt::wait_task(pid as u32, nohang != 0) {
        Ok(code) => {
            unsafe { *out_code = code };
            pid
        }
        Err(k1k_rt::Error::Again) => 0,
        Err(_) => -1,
    }
}

/// Terminate task `pid` through the `control` capability: 0 on success,
/// -1 (EPERM) without the capability or when the kernel refuses, -2 (ESRCH)
/// when there is no such task.
#[unsafe(no_mangle)]
pub extern "C" fn k1kc_kill(pid: c_int, code: c_int) -> c_int {
    let _ = code;
    let Some(ctl) = granted("control") else {
        return -1;
    };
    if pid < 1 {
        return -2;
    }
    match k1k_rt::kill_task(ctl, pid as u32) {
        Ok(()) => 0,
        Err(k1k_rt::Error::Inval) => -2,
        Err(_) => -1,
    }
}

/// Load the ELF image at `path` (on `/` or `/k1fs`) and start it as a
/// oneshot task that inherits this task's `fs`, `k1fs`, `net` and
/// `console` capabilities.  `args` carries the extra launch-argument lines
/// (`args=...`, `env=NAME=VALUE`); `argv0=`, `caps=` and `oneshot=1`
/// are added here.  Returns the new pid, or -1 without `control`, -2 when
/// there is no such file, -3 on any other failure.
///
/// # Safety
/// `path` must be valid for `path_len` bytes and `args` for `args_len`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn k1kc_spawn_elf(
    path: *const u8,
    path_len: usize,
    args: *const u8,
    args_len: usize,
) -> c_int {
    if path.is_null() || path_len == 0 {
        return -2;
    }
    let Some(ctl) = granted("control") else {
        return -1;
    };
    let path_str =
        match core::str::from_utf8(unsafe { core::slice::from_raw_parts(path, path_len) }) {
            Ok(s) => s,
            Err(_) => return -2,
        };

    let mut data: *mut u8 = core::ptr::null_mut();
    let mut len: usize = 0;
    let rc = unsafe { k1kc_load(path, path_len, &mut data, &mut len) };
    if rc != 0 || data.is_null() || len == 0 {
        if !data.is_null() {
            unsafe { k1kc_unload(data, len) };
        }
        return if rc == -3 { -2 } else { -3 };
    }

    let size = len;
    let pages = size.div_ceil(4096).max(1);
    let img = match k1k_rt::mem_create(pages) {
        Ok(c) => c,
        Err(_) => {
            unsafe { k1kc_unload(data, len) };
            return -3;
        }
    };
    let dst = match k1k_rt::mem_map(img, true) {
        Ok(p) => p,
        Err(_) => {
            unsafe { k1kc_unload(data, len) };
            return -3;
        }
    };
    unsafe { core::ptr::copy_nonoverlapping(data, dst, size) };
    unsafe { k1kc_unload(data, len) };

    // The child gets the capabilities this task holds, never control or tty.
    let mut grants: Vec<k1k_rt::Grant> = Vec::new();
    let mut caps = String::new();
    for (name, right) in [
        ("fs", rights::SEND),
        ("k1fs", rights::SEND),
        ("net", rights::SEND),
        ("console", rights::MAP_WRITE),
    ] {
        if let Some(c) = granted(name) {
            if !caps.is_empty() {
                caps.push(',');
            }
            let slot = grants.len();
            caps.push_str(name);
            caps.push('=');
            if slot >= 10 {
                caps.push((b'0' + (slot / 10) as u8) as char);
            }
            caps.push((b'0' + (slot % 10) as u8) as char);
            grants.push(k1k_rt::Grant::with(c, right));
        }
    }

    let mut blob = String::new();
    blob.push_str("argv0=");
    blob.push_str(path_str);
    blob.push('\n');
    if !args.is_null() && args_len > 0 {
        let extra = unsafe { core::slice::from_raw_parts(args, args_len) };
        if let Ok(text) = core::str::from_utf8(extra) {
            blob.push_str(text);
        }
    }
    blob.push_str("caps=");
    blob.push_str(&caps);
    blob.push_str("\noneshot=1");

    let leaf = path_str.rsplit('/').next().unwrap_or(path_str);
    let stem = leaf.split('.').next().unwrap_or(leaf);

    match k1k_rt::spawn_with(ctl, img, size, stem, &grants, &blob) {
        Ok(pid) => pid as c_int,
        Err(k1k_rt::Error::Perm) => -1,
        Err(_) => -3,
    }
}

/// Sleep for ms milliseconds; the whole point of the POSIX sleep family.
#[unsafe(no_mangle)]
pub extern "C" fn k1kc_sleep_ms(ms: u64) {
    k1k_rt::sleep_ms(ms);
}

/// List one directory into buf as type:name lines (d for a directory, f for a
/// file), on whichever volume the path routes to. Returns the bytes written,
/// -1 without the capability for that volume, -2 when the file service cannot
/// be reached, -3 when there is no such directory. The listing uses LIST2
/// (UTF-8 names) and stops when buf is full, so a caller sizes the buffer once
/// and reads what fits.
///
/// # Safety
/// path must be valid for path_len bytes and buf for buf_cap.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn k1kc_list_dir(
    path: *const u8,
    path_len: usize,
    buf: *mut u8,
    buf_cap: usize,
) -> isize {
    let Some(path) = fs_path(path, path_len) else {
        return -3;
    };
    if buf.is_null() || buf_cap == 0 {
        return -2;
    }
    let (cap, sub) = route(path);
    let Some(ep) = granted(cap) else {
        return -1;
    };
    let Ok(mut fs) = FileClient::new(Cap(ep.0), 16) else {
        return -2;
    };
    let listed = fs.list_utf8(&sub);
    fs.disconnect();
    let entries = match listed {
        Ok(entries) => entries,
        Err(_) => return -3,
    };
    let out = unsafe { core::slice::from_raw_parts_mut(buf, buf_cap) };
    let mut used = 0usize;
    for entry in entries.iter() {
        let name = entry.name.as_bytes();
        let need = 2 + name.len() + 1;
        if used + need > buf_cap {
            break;
        }
        out[used] = if entry.is_dir { b'd' } else { b'f' };
        out[used + 1] = b':';
        out[used + 2..used + 2 + name.len()].copy_from_slice(name);
        out[used + 2 + name.len()] = b'\n';
        used += need;
    }
    used as isize
}
