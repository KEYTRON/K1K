//! The file service protocol: how a ring-3 service asks `fs` for files.
//!
//! `fs` is an ordinary capability service: it owns one endpoint, granted at
//! start, and every message a client sends arrives there. A client connects in
//! two messages, each carrying one capability — the shared buffer that carries
//! request arguments and results, and the endpoint its replies must go to.
//! After that a request is one message and the reply is the next one, in order,
//! so a client keeps exactly one request in flight.
//!
//! Nothing but the buffer crosses the boundary: paths, directory listings and
//! file contents are bytes in shared memory, so no service has to trust a
//! pointer and the kernel stays out of the file business entirely. A request
//! message is
//!
//! ```text
//! w0 = opcode      w1 = bytes written in the request block      w2 = result bytes wanted
//! ```
//!
//! and the reply carries `[status, arg0, arg1]` (word 3 stays empty). The
//! request block and the result block live at fixed offsets in the buffer, so
//! neither side has to describe its own memory in the message.

/// Fixed layout of the shared buffer, in bytes from its base.
pub const REQ_OFF: usize = 0;
/// A request never needs more than this; the rest of the first page is slack.
pub const REQ_MAX: usize = 64;
pub const DATA_OFF: usize = 128;

/// Client → server, capability attached: the shared request/result buffer.
/// The high 32 bits of w0 carry its size in pages.
pub const REGISTER_BUF: u64 = 1;
/// Client → server, capability attached: where replies to this client go.
pub const CONNECT: u64 = 2;
/// Request block `[path_off, path_len]`.
pub const OPEN: u64 = 3;
/// Request block `[handle, file_offset, dest_off, count]`.
pub const READ: u64 = 4;
/// Request block `[path_off, path_len]`.
pub const STAT: u64 = 5;
/// Request block `[path_off, path_len, max_records, rec_off]`.
pub const LIST: u64 = 6;
/// Request block `[handle]`.
pub const CLOSE: u64 = 7;
/// The client is going away; the server drops its state.
pub const BYE: u64 = 8;
/// Request block `[path_off, path_len, data_off, data_len]`. This deliberately
/// creates only a root-level FAT16 8.3 file; new code uses [`CREATE`], which
/// covers subdirectories and replacement.
pub const CREATE_ROOT: u64 = 9;
/// Request block `[path_off, path_len, data_off, data_len, flags]`. Creates an
/// 8.3 file in any existing directory; `flags` bit [`CREATE_REPLACE`] turns
/// the call into an atomic replace of an existing regular file (after a crash
/// the old or the new content is visible, never a mix). Without the flag an
/// existing name fails with [`EXISTS`].
pub const CREATE: u64 = 10;
/// `CREATE` flag: replace an existing regular file instead of failing.
pub const CREATE_REPLACE: u64 = 1;
/// Request block `[path_off, path_len]`. Creates one subdirectory (8.3 name).
pub const MKDIR: u64 = 11;
/// Request block `[path_off, path_len]`. Removes one regular file; the name
/// disappears before the cluster chain is released, so a crash can only leak
/// space. Directories are refused.
pub const UNLINK: u64 = 12;
/// Request block `[old_off, old_len, new_off, new_len]`. Renames a file or
/// directory. FAT16 allows same-directory renames without overwrite; K1FS
/// allows same- or cross-directory renames and atomic file overwrite.
pub const RENAME: u64 = 13;
/// Request block `[path_off, path_len, rec_off, buf_len]`. Lists a directory
/// with variable-length UTF-8 names into `buf[rec_off..rec_off+buf_len]`.
/// Reply: `(OK, count, bytes_written)`.
pub const LIST2: u64 = 14;
/// Request block `[path_off, path_len]`. Removes one empty directory.
pub const RMDIR: u64 = 15;

/// Request block `[0]`; returns a 24-byte record at DATA_OFF.
pub const OP_STATFS: u64 = 16;
/// Request [0], returns (OK, state, active_slots).
pub const CRYPT_STATUS: u64 = 17;
/// Request [passphrase_len], bytes at DATA_OFF (wiped by server).
/// Passphrases fit in the first mapped page (registration sizes are client claims).
pub const CRYPT_UNLOCK: u64 = 18;
pub const MAX_PASSPHRASE: usize = 4096 - DATA_OFF;
/// Request [0], flush and lock the encrypted volume.
pub const CRYPT_LOCK: u64 = 19;
pub const CRYPT_PLAIN: u64 = 0;
pub const CRYPT_LOCKED: u64 = 1;
pub const CRYPT_UNLOCKED: u64 = 2;

pub const FS_KIND_FAT16: u32 = 1;
pub const FS_KIND_K1FS: u32 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StatFs {
    pub block_size: u32,
    pub total_blocks: u64,
    pub free_blocks: u64,
    pub fs_kind: u32,
}

impl StatFs {
    pub const WIRE_SIZE: usize = 24;

    pub fn write_reply(&self, buf: &mut [u8]) -> (u64, u64, u64) {
        let Some(dst) = buf.get_mut(DATA_OFF..DATA_OFF + Self::WIRE_SIZE) else {
            return (NOSPC, 0, 0);
        };
        dst[0..4].copy_from_slice(&self.block_size.to_le_bytes());
        dst[4..8].copy_from_slice(&self.fs_kind.to_le_bytes());
        dst[8..16].copy_from_slice(&self.total_blocks.to_le_bytes());
        dst[16..24].copy_from_slice(&self.free_blocks.to_le_bytes());
        (OK, Self::WIRE_SIZE as u64, 0)
    }

    pub fn decode(buf: &[u8]) -> Option<Self> {
        let src = buf.get(DATA_OFF..DATA_OFF + Self::WIRE_SIZE)?;
        Some(Self {
            block_size: u32::from_le_bytes(src[0..4].try_into().ok()?),
            fs_kind: u32::from_le_bytes(src[4..8].try_into().ok()?),
            total_blocks: u64::from_le_bytes(src[8..16].try_into().ok()?),
            free_blocks: u64::from_le_bytes(src[16..24].try_into().ok()?),
        })
    }
}

/// Reply status codes, in `w0`. Anything but [`OK`] leaves `w1`/`w2` unset.
pub const OK: u64 = 0;
pub const NOENT: u64 = 1;
pub const ISDIR: u64 = 2;
pub const NOTDIR: u64 = 3;
pub const BADF: u64 = 4;
pub const IO: u64 = 5;
pub const INVAL: u64 = 6;
/// No space: the client's buffer is too small, or the disk is full.
pub const NOSPC: u64 = 7;
pub const TOOBIG: u64 = 8;
pub const NOCONN: u64 = 9;
/// The name already exists (create without replace, mkdir, rename target).
pub const EXISTS: u64 = 10;
/// `RMDIR` on a directory that still holds entries.
pub const NOTEMPTY: u64 = 11;
pub const STATUS_LOCKED: u64 = 12;
pub const EACCES: u64 = 13;

/// Clear sensitive shared data even when the compiler sees no later reads.
pub fn wipe_password(bytes: &mut [u8]) {
    for byte in bytes {
        unsafe { core::ptr::write_volatile(byte, 0) };
    }
    core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
}

/// Fixed header bytes of one [`LIST2`] record before the UTF-8 name:
/// `[name_len: u16, kind: u8 (1=file, 2=dir), flags: u8, rec_len: u32, size: u64]`.
pub const UTF8_DIR_HDR: usize = 16;

/// Bytes one directory listing record occupies: the 8.3 name, the attribute
/// byte and the size.
pub const DIR_REC: usize = 16;
/// Longest path a client may ask for.
pub const MAX_PATH: usize = 255;
/// Clients a server tracks at once.
pub const MAX_CLIENTS: usize = 16;
/// Largest single `read`. The server copies out of its own cluster buffer, so
/// the real limit is the smaller of this and the registered buffer.
pub const MAX_READ: usize = 32 * 1024;

/// A directory entry as the server reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirRec {
    pub name: [u8; 11],
    pub attr: u8,
    pub size: u32,
}

impl DirRec {
    pub fn is_dir(&self) -> bool {
        self.attr & 0x10 != 0
    }

    /// "NAME    EXT" → "NAME.EXT", the way the directory stores it.
    pub fn display<'a>(&self, out: &'a mut [u8; 13]) -> &'a str {
        let mut n = 0;
        for &b in &self.name[..8] {
            if b == b' ' {
                break;
            }
            out[n] = b;
            n += 1;
        }
        if self.name[8] != b' ' {
            out[n] = b'.';
            n += 1;
            for &b in &self.name[8..] {
                if b == b' ' {
                    break;
                }
                out[n] = b;
                n += 1;
            }
        }
        core::str::from_utf8(&out[..n]).unwrap_or("?")
    }
}

/// Metadata about a path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stat {
    pub size: u64,
    pub is_dir: bool,
}

pub fn status_name(code: u64) -> &'static str {
    match code {
        OK => "ok",
        NOENT => "no such file",
        ISDIR => "is a directory",
        NOTDIR => "not a directory",
        BADF => "bad file handle",
        IO => "i/o error",
        INVAL => "invalid request",
        NOSPC => "no space",
        TOOBIG => "request too large",
        NOCONN => "not connected",
        EXISTS => "already exists",
        NOTEMPTY => "directory not empty",
        STATUS_LOCKED => "volume locked",
        EACCES => "access denied",
        _ => "unknown status",
    }
}

/// Read up to [`REQ_MAX`] bytes of a client's request block.
pub fn req_u64(buf: &[u8], index: usize) -> u64 {
    let off = REQ_OFF + index * 8;
    if off + 8 > buf.len() {
        return 0;
    }
    let mut b = [0u8; 8];
    b.copy_from_slice(&buf[off..off + 8]);
    u64::from_le_bytes(b)
}

/// The bytes a client wrote into the data area, bounds-checked.
pub fn req_bytes(buf: &[u8], off: u64, len: u64) -> Option<&[u8]> {
    let off = off as usize;
    let len = len as usize;
    let end = off.checked_add(len)?;
    if end > buf.len() {
        return None;
    }
    Some(&buf[off..end])
}

/// The mutable part of a client's data area, bounds-checked.
pub fn req_mut(buf: &mut [u8], off: u64, len: u64) -> Option<&mut [u8]> {
    let off = off as usize;
    let len = len as usize;
    let end = off.checked_add(len)?;
    if end > buf.len() {
        return None;
    }
    Some(&mut buf[off..end])
}

/// Write one listing record into a client's data area.
pub fn put_dir_rec(buf: &mut [u8], off: u64, rec: &DirRec) -> bool {
    let Some(dst) = req_mut(buf, off, DIR_REC as u64) else {
        return false;
    };
    dst[..11].copy_from_slice(&rec.name);
    dst[11] = rec.attr;
    dst[12..16].copy_from_slice(&rec.size.to_le_bytes());
    true
}

/// Write one variable-length UTF-8 [`LIST2`] record at `off` (within `limit`
/// bytes from the buffer base). Returns the 8-byte-aligned record length if it
/// fit, or `None` if the caller's listing buffer is full.
pub fn put_utf8_dir_rec(
    buf: &mut [u8],
    off: usize,
    limit: usize,
    name: &[u8],
    is_dir: bool,
    size: u64,
) -> Option<usize> {
    if name.len() > MAX_PATH {
        return None;
    }
    let rec_len = (UTF8_DIR_HDR + name.len() + 7) & !7;
    let end = off.checked_add(rec_len)?;
    if end > limit || end > buf.len() {
        return None;
    }
    let dst = &mut buf[off..end];
    dst.fill(0);
    dst[0..2].copy_from_slice(&(name.len() as u16).to_le_bytes());
    dst[2] = if is_dir { 2 } else { 1 };
    dst[3] = 0;
    dst[4..8].copy_from_slice(&(rec_len as u32).to_le_bytes());
    dst[8..16].copy_from_slice(&size.to_le_bytes());
    dst[UTF8_DIR_HDR..UTF8_DIR_HDR + name.len()].copy_from_slice(name);
    Some(rec_len)
}
