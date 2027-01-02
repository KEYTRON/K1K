//! Client side of the [`crate::fsproto`] protocol: a service's handle on the
//! file server.

use alloc::string::String;
use alloc::vec::Vec;

use crate::fsproto::*;
use crate::{
    Cap, Error, Result, cap_drop, ep_create, log, mem_create, mem_map, recv, rights, send, send_cap,
};

/// Pages of shared memory a client registers by default: room for a path, a
/// full [`MAX_READ`] and a directory listing.
pub const DEFAULT_PAGES: usize = 16;
/// Kept apart from the path and listing areas so a create request never
/// overwrites its own file name before `fs` has parsed it.
const CREATE_DATA_OFF: usize = DATA_OFF + MAX_PATH + 8;

/// Log which half of the handshake failed and pass the error on: the codes are
/// kernel-level and mean little without the step that produced them.
fn step(what: &str, e: Error) -> Error {
    log!("file client: cannot {}: {:?}", what, e);
    e
}

/// One entry returned by [`FileClient::list_utf8`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Utf8DirEntry {
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
}

/// An open file on the server. Handles are small integers owned by the server,
/// valid until [`FileClient::close`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct File(pub u32);

/// A connected file-service client: one shared buffer plus one reply endpoint.
/// Rebuilt from raw parts each time: a `&mut [u8]` borrowed from `&self` would
/// be a lie the borrow checker rightly refuses.
///
/// # Safety
/// `base` must point at `len` writable bytes that outlive the returned slice,
/// and nothing else may write them while the slice is alive.
unsafe fn view<'a>(base: *mut u8, len: usize) -> &'a mut [u8] {
    unsafe { core::slice::from_raw_parts_mut(base, len) }
}

pub struct FileClient {
    listen: Cap,
    reply: Cap,
    buf: Cap,
    base: *mut u8,
    len: usize,
    disconnected: bool,
}

impl FileClient {
    /// Connect to the file server listening on `listen`.
    ///
    /// `listen` is the server's endpoint (the service finds it with
    /// [`crate::granted`]); this registers a `pages`-page buffer and a reply
    /// endpoint under the calling task.
    pub fn new(listen: Cap, pages: usize) -> Result<Self> {
        let pages = pages.clamp(2, 64);
        // Name every step: "Perm" on its own tells a service author nothing.
        let buf = mem_create(pages).map_err(|e| step("create the shared buffer", e))?;
        let base = match mem_map(buf, true) {
            Ok(b) => b,
            Err(e) => {
                let _ = cap_drop(buf);
                return Err(step("map the shared buffer", e));
            }
        };
        let reply = match ep_create() {
            Ok(r) => r,
            Err(e) => {
                let _ = cap_drop(buf);
                return Err(step("create a reply endpoint", e));
            }
        };
        if let Err(e) = send_cap(listen, reply, rights::SEND, CONNECT) {
            let _ = cap_drop(reply);
            let _ = cap_drop(buf);
            return Err(step("connect", e));
        }
        if let Err(e) = send_cap(
            listen,
            buf,
            rights::MAP_READ | rights::MAP_WRITE,
            REGISTER_BUF | (pages as u64) << 32,
        ) {
            let _ = send(listen, BYE, 0, 0);
            let _ = cap_drop(reply);
            let _ = cap_drop(buf);
            return Err(step("register the shared buffer", e));
        }
        Ok(FileClient {
            listen,
            reply,
            buf,
            base,
            len: pages * 4096,
            disconnected: false,
        })
    }

    /// Send a request block and wait for the reply. `args` are the request
    /// block words; the caller has already put any bytes it needs into the
    /// data area.
    fn request(&self, op: u64, args: &[u64], want: usize) -> Result<[u64; 4]> {
        let buf = unsafe { view(self.base, self.len) };
        if args.is_empty() || args.len() * 8 > REQ_MAX || REQ_OFF + args.len() * 8 > buf.len() {
            return Err(Error::Inval);
        }
        for (i, a) in args.iter().enumerate() {
            let off = REQ_OFF + i * 8;
            buf[off..off + 8].copy_from_slice(&a.to_le_bytes());
        }
        send(self.listen, op, (args.len() * 8) as u64, want as u64)?;
        let m = recv(self.reply)?;
        if m.words[0] != OK {
            return Ok(m.words);
        }
        Ok(m.words)
    }

    fn put_path(&self, path: &str) -> Result<u64> {
        if path.is_empty() || path.len() > MAX_PATH {
            return Err(Error::Inval);
        }
        let buf = unsafe { view(self.base, self.len) };
        let dst = buf
            .get_mut(DATA_OFF..DATA_OFF + path.len())
            .ok_or(Error::NoMem)?;
        dst.copy_from_slice(path.as_bytes());
        Ok(DATA_OFF as u64)
    }

    /// Open `path` for reading.
    pub fn open(&self, path: &str) -> Result<File> {
        let off = self.put_path(path)?;
        let r = self.request(OPEN, &[off, path.len() as u64, 0, 0], 0)?;
        if r[0] != OK {
            return Err(Error::Inval);
        }
        if r[1] == 0 {
            return Err(Error::Inval);
        }
        Ok(File(r[1] as u32))
    }

    pub fn close(&self, f: File) -> Result<()> {
        self.request(CLOSE, &[f.0 as u64, 0, 0, 0], 0)?;
        Ok(())
    }

    /// Read up to `buf.len()` bytes at `offset`; returns how many arrived. A
    /// short read means end of file.
    pub fn read(&self, f: File, offset: u64, buf: &mut [u8]) -> Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let dest = DATA_OFF;
        if dest + buf.len().min(MAX_READ) > self.len {
            return Err(Error::NoMem);
        }
        let count = buf.len().min(MAX_READ);
        let r = self.request(
            READ,
            &[f.0 as u64, offset, dest as u64, count as u64],
            count,
        )?;
        if r[0] != OK {
            return Err(Error::Inval);
        }
        let n = (r[1] as usize).min(count);
        // The server filled the data area of our shared buffer; hand the bytes
        // to the caller from there.
        let shared = unsafe { view(self.base, self.len) };
        buf[..n].copy_from_slice(&shared[dest..dest + n]);
        Ok(n)
    }

    /// Read a whole file, growing `out` as needed. Returns the byte count.
    pub fn read_all(&self, f: File, out: &mut Vec<u8>) -> Result<usize> {
        let mut off = 0u64;
        let mut chunk = [0u8; 1024];
        loop {
            let n = self.read(f, off, &mut chunk)?;
            if n == 0 {
                return Ok(off as usize);
            }
            out.extend_from_slice(&chunk[..n]);
            off += n as u64;
        }
    }

    /// Return (volume state, active key slots).
    pub fn crypt_status(&self) -> core::result::Result<(u64, u64), u64> {
        let r = self.request(CRYPT_STATUS, &[0], 0).map_err(|_| NOCONN)?;
        if r[0] != OK {
            return Err(r[0]);
        }
        Ok((r[1], r[2]))
    }

    /// Unlock using bytes copied into the shared buffer and wiped after reply.
    /// The caller retains responsibility for its own passphrase storage.
    pub fn crypt_unlock(&self, password: &[u8]) -> core::result::Result<(), u64> {
        if password.len() > MAX_PASSPHRASE || password.len() > self.len - DATA_OFF {
            return Err(INVAL);
        }
        let shared = unsafe { view(self.base, self.len) };
        shared[DATA_OFF..DATA_OFF + password.len()].copy_from_slice(password);
        let result = self.request(CRYPT_UNLOCK, &[password.len() as u64], 0);
        let shared = unsafe { view(self.base, self.len) };
        wipe_password(&mut shared[DATA_OFF..DATA_OFF + password.len()]);
        let r = result.map_err(|_| NOCONN)?;
        if r[0] != OK {
            return Err(r[0]);
        }
        Ok(())
    }

    pub fn crypt_lock(&self) -> core::result::Result<(), u64> {
        let r = self.request(CRYPT_LOCK, &[0], 0).map_err(|_| NOCONN)?;
        if r[0] != OK {
            return Err(r[0]);
        }
        Ok(())
    }

    /// Report allocation geometry and current free blocks for the mounted volume.
    pub fn statfs(&mut self) -> core::result::Result<StatFs, i64> {
        let r = self
            .request(OP_STATFS, &[0], StatFs::WIRE_SIZE)
            .map_err(|e| e as i64)?;
        if r[0] != OK {
            return Err(r[0] as i64);
        }
        if r[1] != StatFs::WIRE_SIZE as u64 {
            return Err(Error::Inval as i64);
        }
        StatFs::decode(unsafe { view(self.base, self.len) }).ok_or(Error::Inval as i64)
    }

    pub fn stat(&self, path: &str) -> Result<Stat> {
        let off = self.put_path(path)?;
        let r = self.request(STAT, &[off, path.len() as u64, 0, 0], 0)?;
        if r[0] != OK {
            return Err(Error::Inval);
        }
        Ok(Stat {
            size: r[1],
            is_dir: r[2] != 0,
        })
    }

    /// Create a new 8.3 regular file in the volume root.
    ///
    /// This is intentionally a narrow bootstrap primitive for the FAT
    /// compatibility volume, not a general writable POSIX API: it refuses
    /// subdirectories and an existing name. [`FileClient::create`] covers
    /// both.
    pub fn create_root(&self, path: &str, data: &[u8]) -> Result<()> {
        if !path.starts_with('/') || path.len() < 2 || path[1..].contains('/') {
            return Err(Error::Inval);
        }
        let path_off = self.put_path(path)?;
        if data.len() > u32::MAX as usize || CREATE_DATA_OFF + data.len() > self.len {
            return Err(Error::NoMem);
        }
        let shared = unsafe { view(self.base, self.len) };
        shared[CREATE_DATA_OFF..CREATE_DATA_OFF + data.len()].copy_from_slice(data);
        let r = self.request(
            CREATE_ROOT,
            &[
                path_off,
                path.len() as u64,
                CREATE_DATA_OFF as u64,
                data.len() as u64,
            ],
            0,
        )?;
        if r[0] != OK {
            return Err(Error::Inval);
        }
        Ok(())
    }

    /// Create one subdirectory. The parent must exist and the name must be a
    /// free 8.3 name. On refusal the error is the fsproto status ([`EXISTS`],
    /// [`NOENT`], ...), so callers can tell "already there" from "no parent".
    pub fn mkdir(&self, path: &str) -> core::result::Result<(), u64> {
        let off = self.put_path(path).map_err(|_| INVAL)?;
        let r = self
            .request(MKDIR, &[off, path.len() as u64], 0)
            .map_err(|_| NOCONN)?;
        if r[0] != OK {
            return Err(r[0]);
        }
        Ok(())
    }

    /// Create an 8.3 file in any existing directory. With `replace` an
    /// existing regular file is swapped atomically — after a crash the old or
    /// the new content is visible, never a mix; a missing name is simply
    /// created. Without it an existing name is refused with [`EXISTS`]. The
    /// error is the fsproto status.
    pub fn create(&self, path: &str, data: &[u8], replace: bool) -> core::result::Result<(), u64> {
        if !path.starts_with('/') {
            return Err(INVAL);
        }
        let path_off = self.put_path(path).map_err(|_| INVAL)?;
        if data.len() > u32::MAX as usize || CREATE_DATA_OFF + data.len() > self.len {
            return Err(NOSPC);
        }
        let shared = unsafe { view(self.base, self.len) };
        shared[CREATE_DATA_OFF..CREATE_DATA_OFF + data.len()].copy_from_slice(data);
        let flags = if replace { CREATE_REPLACE } else { 0 };
        let r = self
            .request(
                CREATE,
                &[
                    path_off,
                    path.len() as u64,
                    CREATE_DATA_OFF as u64,
                    data.len() as u64,
                    flags,
                ],
                0,
            )
            .map_err(|_| NOCONN)?;
        if r[0] != OK {
            return Err(r[0]);
        }
        Ok(())
    }

    /// Remove one regular file. Directories are refused: there is no rmdir.
    /// The error is the fsproto status.
    pub fn unlink(&self, path: &str) -> core::result::Result<(), u64> {
        let off = self.put_path(path).map_err(|_| INVAL)?;
        let r = self
            .request(UNLINK, &[off, path.len() as u64], 0)
            .map_err(|_| NOCONN)?;
        if r[0] != OK {
            return Err(r[0]);
        }
        Ok(())
    }

    /// Rename within one directory; the new name must not exist ([`EXISTS`]).
    /// Moving between directories is a create plus an unlink, not a rename.
    /// The error is the fsproto status.
    pub fn rename(&self, old: &str, new: &str) -> core::result::Result<(), u64> {
        if !old.starts_with('/') || !new.starts_with('/') || new.len() > MAX_PATH {
            return Err(INVAL);
        }
        let old_off = self.put_path(old).map_err(|_| INVAL)?;
        // The second path shares the data area with create payloads; rename
        // carries no payload, so the space is free to use.
        let new_off = CREATE_DATA_OFF;
        let buf = unsafe { view(self.base, self.len) };
        let dst = buf.get_mut(new_off..new_off + new.len()).ok_or(NOSPC)?;
        dst.copy_from_slice(new.as_bytes());
        let r = self
            .request(
                RENAME,
                &[old_off, old.len() as u64, new_off as u64, new.len() as u64],
                0,
            )
            .map_err(|_| NOCONN)?;
        if r[0] != OK {
            return Err(r[0]);
        }
        Ok(())
    }

    /// Remove one empty directory. The error is the fsproto status
    /// ([`NOENT`], [`NOTDIR`], [`NOTEMPTY`], [`INVAL`]).
    pub fn rmdir(&self, path: &str) -> core::result::Result<(), u64> {
        let off = self.put_path(path).map_err(|_| INVAL)?;
        let r = self
            .request(RMDIR, &[off, path.len() as u64], 0)
            .map_err(|_| NOCONN)?;
        if r[0] != OK {
            return Err(r[0]);
        }
        Ok(())
    }

    /// List a directory with full UTF-8 names ([`LIST2`]). Works on K1FS
    /// (native UTF-8 names up to 255 bytes) and FAT16 (projected 8.3 names).
    pub fn list_utf8(&self, path: &str) -> core::result::Result<Vec<Utf8DirEntry>, u64> {
        let path_off = self.put_path(path).map_err(|_| INVAL)?;
        let rec_off = CREATE_DATA_OFF;
        if rec_off >= self.len {
            return Err(NOSPC);
        }
        let avail = self.len - rec_off;
        let r = self
            .request(
                LIST2,
                &[path_off, path.len() as u64, rec_off as u64, avail as u64],
                avail,
            )
            .map_err(|_| NOCONN)?;
        if r[0] != OK {
            return Err(r[0]);
        }
        let count = r[1] as usize;
        let used = (r[2] as usize).min(avail);
        let buf = unsafe { view(self.base, self.len) };
        let mut out = Vec::with_capacity(count);
        let mut pos = 0usize;
        while pos + UTF8_DIR_HDR <= used && out.len() < count {
            let base = rec_off + pos;
            let name_len = u16::from_le_bytes([buf[base], buf[base + 1]]) as usize;
            let kind = buf[base + 2];
            let rec_len =
                u32::from_le_bytes([buf[base + 4], buf[base + 5], buf[base + 6], buf[base + 7]])
                    as usize;
            let size = u64::from_le_bytes([
                buf[base + 8],
                buf[base + 9],
                buf[base + 10],
                buf[base + 11],
                buf[base + 12],
                buf[base + 13],
                buf[base + 14],
                buf[base + 15],
            ]);
            if rec_len < UTF8_DIR_HDR || pos + rec_len > used || UTF8_DIR_HDR + name_len > rec_len {
                break;
            }
            let name_bytes = &buf[base + UTF8_DIR_HDR..base + UTF8_DIR_HDR + name_len];
            let name = core::str::from_utf8(name_bytes).unwrap_or("?").into();
            out.push(Utf8DirEntry {
                name,
                is_dir: kind == 2,
                size,
            });
            pos += rec_len;
        }
        Ok(out)
    }

    /// List a directory into `out`, returning how many entries were written.
    pub fn list(&self, path: &str, out: &mut [DirRec]) -> Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        let path_off = self.put_path(path)?;
        let rec_off = DATA_OFF + MAX_PATH + 8;
        let want = out.len() * DIR_REC;
        if rec_off + want > self.len {
            return Err(Error::NoMem);
        }
        let r = self.request(
            LIST,
            &[
                path_off,
                path.len() as u64,
                out.len() as u64,
                rec_off as u64,
            ],
            want,
        )?;
        if r[0] != OK {
            return Err(Error::Inval);
        }
        let n = (r[1] as usize).min(out.len());
        let buf = unsafe { view(self.base, self.len) };
        for (i, slot) in out.iter_mut().enumerate().take(n) {
            let off = rec_off + i * DIR_REC;
            let src = &buf[off..off + DIR_REC];
            let mut name = [0u8; 11];
            name.copy_from_slice(&src[..11]);
            let mut size = [0u8; 4];
            size.copy_from_slice(&src[12..16]);
            *slot = DirRec {
                name,
                attr: src[11],
                size: u32::from_le_bytes(size),
            };
        }
        Ok(n)
    }

    /// Tell the server this client is going away and release our local
    /// reply/buffer capability slots so repeated connections do not exhaust
    /// the caller's 256-slot CSpace.
    pub fn disconnect(&mut self) {
        if self.disconnected {
            return;
        }
        self.disconnected = true;
        let _ = send(self.listen, BYE, 0, 0);
        let _ = cap_drop(self.reply);
        let _ = cap_drop(self.buf);
    }

    pub fn buffer_cap(&self) -> Cap {
        self.buf
    }
}

impl Drop for FileClient {
    fn drop(&mut self) {
        self.disconnect();
    }
}
