//! k1fs — native crash-safe file system service running in ring 3.
//!
//! Capability isolation: this service receives ONLY two capabilities from the
//! kernel: slot 0 = its block-device request endpoint (`blk1`), slot 1 = its
//! own `fsproto` request endpoint. It has no spawn authority, no console, no
//! network, and no access to the FAT16 boot volume.
#![no_std]
#![no_main]

extern crate alloc;

mod fat {
    pub trait BlockDevice {
        fn read(&mut self, lba: u64, count: usize, out: &mut [u8]) -> Result<(), ()>;
        fn write(&mut self, lba: u64, count: usize, data: &[u8]) -> Result<(), ()>;
        fn flush(&mut self) -> Result<(), ()>;
    }
}

#[allow(dead_code)]
#[path = "../../fs/src/k1fs.rs"]
mod k1fs;

use fat::BlockDevice;
use k1fs::{BLOCK, Inode, K1fs, K1fsErr};
use k1k_rt::fsproto;
#[path = "../../fs/src/k1fs_volume.rs"]
mod k1fs_volume;
use k1fs_volume::K1fsVolume;
use k1k_rt::fsproto::*;
use k1k_rt::server::Server;
use k1k_rt::{
    Cap, blkproto as proto, ep_create, exit, info, log, mem_create_dma, mem_map, recv, rights,
    send, send_cap,
};

const BLK: Cap = Cap(0);
const SERVE: Cap = Cap(1);

const BUF_PAGES: usize = 16;
const MAX_OPEN: usize = 32;

type Reply = (u64, u64, u64);

struct Blk {
    reply: Cap,
    buf: *mut u8,
}

impl Blk {
    fn geometry(&mut self) -> Result<(u64, u64), ()> {
        send(BLK, proto::INFO, 0, 0).map_err(|_| ())?;
        let m = recv(self.reply).map_err(|_| ())?;
        if m.words[0] != proto::STATUS_OK || m.words[1] == 0 || m.words[2] == 0 {
            return Err(());
        }
        Ok((m.words[1], m.words[2]))
    }
}

impl BlockDevice for Blk {
    fn read(&mut self, lba: u64, count: usize, out: &mut [u8]) -> Result<(), ()> {
        let mut done = 0usize;
        while done < count {
            let n = (count - done).min(proto::MAX_BLOCKS as usize);
            send(BLK, proto::READ, lba + done as u64, n as u64).map_err(|_| ())?;
            let m = recv(self.reply).map_err(|_| ())?;
            if m.words[0] != proto::STATUS_OK {
                return Err(());
            }
            let bytes = n * 512;
            unsafe {
                core::ptr::copy_nonoverlapping(self.buf, out[done * 512..].as_mut_ptr(), bytes);
            }
            done += n;
        }
        Ok(())
    }

    fn write(&mut self, lba: u64, count: usize, data: &[u8]) -> Result<(), ()> {
        if data.len() < count * 512 {
            return Err(());
        }
        let mut done = 0usize;
        while done < count {
            let n = (count - done).min(proto::MAX_BLOCKS as usize);
            unsafe {
                core::ptr::copy_nonoverlapping(data[done * 512..].as_ptr(), self.buf, n * 512);
            }
            send(BLK, proto::WRITE, lba + done as u64, n as u64).map_err(|_| ())?;
            let m = recv(self.reply).map_err(|_| ())?;
            if m.words[0] != proto::STATUS_OK {
                return Err(());
            }
            done += n;
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), ()> {
        send(BLK, proto::FLUSH, 0, 0).map_err(|_| ())?;
        let m = recv(self.reply).map_err(|_| ())?;
        if m.words[0] != proto::STATUS_OK {
            return Err(());
        }
        Ok(())
    }
}

fn random_bytes(bytes: &mut [u8]) -> Result<(), ()> {
    match k1k_rt::getrandom(bytes) {
        Ok(n) if n == bytes.len() => Ok(()),
        _ => Err(()),
    }
}

fn fail(msg: &str) -> ! {
    log!("{}", msg);
    exit(2)
}

fn k1fs_status(e: K1fsErr) -> u64 {
    match e {
        K1fsErr::NoEnt => NOENT,
        K1fsErr::IsDir => ISDIR,
        K1fsErr::NotDir => NOTDIR,
        K1fsErr::Exists => EXISTS,
        K1fsErr::NotEmpty => NOTEMPTY,
        K1fsErr::NoSpc => NOSPC,
        K1fsErr::Inval => INVAL,
        _ => IO,
    }
}

fn take_path(buf: &[u8]) -> Result<&str, u64> {
    let off = req_u64(buf, 0);
    let len = req_u64(buf, 1);
    if len == 0 || len as usize > MAX_PATH {
        return Err(INVAL);
    }
    let bytes = req_bytes(buf, off, len).ok_or(INVAL)?;
    let path = core::str::from_utf8(bytes).map_err(|_| INVAL)?;
    if !path.starts_with('/') {
        return Err(INVAL);
    }
    Ok(path)
}

fn main() -> ! {
    let buf_cap = mem_create_dma(BUF_PAGES).unwrap_or_else(|_| fail("dma buffer failed"));
    let buf = mem_map(buf_cap, true).unwrap_or_else(|_| fail("map buffer failed"));
    let reply = ep_create().unwrap_or_else(|_| fail("reply endpoint failed"));

    send_cap(
        BLK,
        buf_cap,
        rights::MAP_READ | rights::MAP_WRITE | rights::DMA,
        proto::REGISTER_BUF | (BUF_PAGES as u64) << 32,
    )
    .unwrap_or_else(|_| fail("register buffer failed"));
    send_cap(BLK, reply, rights::SEND, proto::SET_REPLY)
        .unwrap_or_else(|_| fail("set reply failed"));

    let mut dev = Blk { reply, buf };
    let (sectors, sector_bytes) = dev
        .geometry()
        .unwrap_or_else(|_| fail("blk geometry query failed"));
    let device_blocks = (sectors.saturating_mul(sector_bytes)) / BLOCK as u64;
    let mut volume = K1fsVolume::detect(dev, device_blocks).unwrap_or_else(|e| {
        log!("mount failed ({:?}) on {} blocks", e, device_blocks);
        exit(2);
    });
    if let Ok((fs, _)) = volume.mounted() {
        log!(
            "mounted K1FS slot {} gen {} ({} blocks, {} free)",
            fs.slot as char,
            fs.sb.generation,
            fs.sb.total_blocks,
            fs.free_count()
        );
    } else {
        log!("K1FS encrypted volume locked");
    }

    let mut srv = Server::new(SERVE);
    let mut open: [Option<Inode>; MAX_OPEN] = [const { None }; MAX_OPEN];
    log!(
        "serving K1FS on task {} (up to {} open files, {} clients)",
        info().task_id,
        MAX_OPEN,
        MAX_CLIENTS
    );
    loop {
        let Some(req) = srv.recv() else {
            log!("lost client endpoint; exiting for restart");
            exit(3);
        };
        let r = dispatch(&mut srv, &mut volume, &mut open, &req);
        if srv.reply(&req, r.0, r.1, r.2).is_err() {
            log!("cannot reply to task {}", req.client);
        }
    }
}

fn dispatch(
    srv: &mut Server,
    volume: &mut K1fsVolume<Blk>,
    open: &mut [Option<Inode>; MAX_OPEN],
    req: &k1k_rt::server::Request,
) -> Reply {
    if req.op != CRYPT_UNLOCK && (req.req_len == 0 || req.req_len > REQ_MAX as u64) {
        return (INVAL, 0, 0);
    }
    let Some((ptr, len)) = srv.client_buffer(req.client) else {
        return (NOCONN, 0, 0);
    };
    if len < DATA_OFF {
        return (NOSPC, 0, 0);
    }
    match req.op {
        CRYPT_STATUS => {
            let (state, slots) = volume.status();
            return (OK, state, slots);
        }
        CRYPT_UNLOCK => {
            // Only the first page is guaranteed to be mapped. Do not form
            // a larger slice from the client's claimed registration size.
            let payload = unsafe { core::slice::from_raw_parts_mut(ptr, len.min(4096)) };
            let pass_len = req_u64(payload, 0);
            if req.req_len != 8 || pass_len > MAX_PASSPHRASE as u64 {
                wipe_password(&mut payload[DATA_OFF..]);
                return (INVAL, 0, 0);
            }
            let Some(password) = req_mut(payload, DATA_OFF as u64, pass_len) else {
                wipe_password(&mut payload[DATA_OFF..]);
                return (INVAL, 0, 0);
            };
            return match volume.unlock(password, random_bytes) {
                Ok(()) => (OK, 0, 0),
                Err(status) => (status, 0, 0),
            };
        }
        CRYPT_LOCK => {
            return match volume.lock() {
                Ok(()) => {
                    for mut inode in open.iter_mut().filter_map(Option::take) {
                        wipe_password(&mut inode.inline);
                    }
                    (OK, 0, 0)
                }
                Err(status) => (status, 0, 0),
            };
        }
        OPEN | READ | STAT | OP_STATFS | LIST | LIST2 | CLOSE | CREATE_ROOT | CREATE | MKDIR
        | UNLINK | RENAME | RMDIR => {}
        _ => return (INVAL, 0, 0),
    }
    let (fs, dev) = match volume.mounted() {
        Ok(mounted) => mounted,
        Err(status) => return (status, 0, 0),
    };
    let buf: &mut [u8] = unsafe { core::slice::from_raw_parts_mut(ptr, len) };

    match req.op {
        OPEN => op_open(fs, dev, open, buf),
        READ => op_read(fs, dev, open, buf),
        STAT => op_stat(fs, dev, buf),
        OP_STATFS => StatFs {
            block_size: BLOCK as u32,
            total_blocks: fs.sb.total_blocks,
            free_blocks: fs.free_count(),
            fs_kind: FS_KIND_K1FS,
        }
        .write_reply(buf),
        LIST => op_list(fs, dev, buf),
        LIST2 => op_list2(fs, dev, buf),
        CLOSE => op_close(open, buf),
        CREATE_ROOT => op_create_root(fs, dev, buf),
        CREATE => op_create(fs, dev, buf),
        MKDIR => op_mkdir(fs, dev, buf),
        UNLINK => op_unlink(fs, dev, buf),
        RENAME => op_rename(fs, dev, buf),
        RMDIR => op_rmdir(fs, dev, buf),
        _ => (INVAL, 0, 0),
    }
}

fn op_open(
    fs: &mut K1fs,
    dev: &mut impl BlockDevice,
    open: &mut [Option<Inode>; MAX_OPEN],
    buf: &[u8],
) -> Reply {
    let path = match take_path(buf) {
        Ok(p) => p,
        Err(e) => return (e, 0, 0),
    };
    let inode = match fs.lookup(dev, path) {
        Ok(i) => i,
        Err(e) => return (k1fs_status(e), 0, 0),
    };
    if inode.is_dir() {
        return (ISDIR, 0, 0);
    }
    for (i, slot) in open.iter_mut().enumerate() {
        if slot.is_none() {
            *slot = Some(inode);
            return (OK, i as u64 + 1, 0);
        }
    }
    (NOSPC, 0, 0)
}

fn op_read(
    fs: &mut K1fs,
    dev: &mut impl BlockDevice,
    open: &[Option<Inode>; MAX_OPEN],
    buf: &mut [u8],
) -> Reply {
    let handle = req_u64(buf, 0);
    let offset = req_u64(buf, 1);
    let dest = req_u64(buf, 2);
    let count = req_u64(buf, 3);
    if count == 0 {
        return (OK, 0, 0);
    }
    if count as usize > MAX_READ {
        return (TOOBIG, 0, 0);
    }
    let Some(Some(inode)) = handle.checked_sub(1).and_then(|i| open.get(i as usize)) else {
        return (BADF, 0, 0);
    };
    let Some(dst) = req_mut(buf, dest, count) else {
        return (NOSPC, 0, 0);
    };
    match fs.read_file(dev, inode, offset, dst) {
        Ok(n) => (OK, n as u64, 0),
        Err(e) => (k1fs_status(e), 0, 0),
    }
}

fn op_stat(fs: &mut K1fs, dev: &mut impl BlockDevice, buf: &[u8]) -> Reply {
    let path = match take_path(buf) {
        Ok(p) => p,
        Err(e) => return (e, 0, 0),
    };
    match fs.lookup(dev, path) {
        Ok(inode) => (
            OK,
            if inode.is_dir() { 0 } else { inode.size },
            if inode.is_dir() { 1 } else { 0 },
        ),
        Err(e) => (k1fs_status(e), 0, 0),
    }
}

fn op_list(fs: &mut K1fs, dev: &mut impl BlockDevice, buf: &mut [u8]) -> Reply {
    let path = match take_path(buf) {
        Ok(p) => p,
        Err(e) => return (e, 0, 0),
    };
    let max = req_u64(buf, 2);
    let rec_off = req_u64(buf, 3);
    if max == 0 || max as usize > MAX_READ / DIR_REC {
        return (INVAL, 0, 0);
    }
    if req_bytes(buf, rec_off, max * DIR_REC as u64).is_none() {
        return (NOSPC, 0, 0);
    }
    let dir = match fs.lookup(dev, path) {
        Ok(i) if i.is_dir() => i,
        Ok(_) => return (NOTDIR, 0, 0),
        Err(e) => return (k1fs_status(e), 0, 0),
    };
    let entries = match fs.list_dir(dev, &dir) {
        Ok(e) => e,
        Err(e) => return (k1fs_status(e), 0, 0),
    };
    let mut count = 0u64;
    for entry in entries.iter().take(max as usize) {
        let mut name = [b' '; 11];
        let copy = entry.name.len().min(11);
        name[..copy].copy_from_slice(&entry.name[..copy]);
        let size = if entry.kind == 1 {
            fs.read_inode(dev, entry.target)
                .map(|i| i.size.min(u32::MAX as u64) as u32)
                .unwrap_or(0)
        } else {
            0
        };
        let rec = DirRec {
            name,
            attr: if entry.kind == 2 { 0x10 } else { 0 },
            size,
        };
        if !put_dir_rec(buf, rec_off + count * DIR_REC as u64, &rec) {
            return (NOSPC, 0, 0);
        }
        count += 1;
    }
    (OK, count, 0)
}

fn op_list2(fs: &mut K1fs, dev: &mut impl BlockDevice, buf: &mut [u8]) -> Reply {
    let path = match take_path(buf) {
        Ok(p) => p,
        Err(e) => return (e, 0, 0),
    };
    let rec_off = req_u64(buf, 2) as usize;
    let buf_len = req_u64(buf, 3) as usize;
    if buf_len == 0
        || rec_off
            .checked_add(buf_len)
            .is_none_or(|end| end > buf.len())
    {
        return (NOSPC, 0, 0);
    }
    let dir = match fs.lookup(dev, path) {
        Ok(i) if i.is_dir() => i,
        Ok(_) => return (NOTDIR, 0, 0),
        Err(e) => return (k1fs_status(e), 0, 0),
    };
    let entries = match fs.list_dir(dev, &dir) {
        Ok(e) => e,
        Err(e) => return (k1fs_status(e), 0, 0),
    };
    let limit = rec_off + buf_len;
    let mut pos = rec_off;
    let mut count = 0u64;
    for entry in &entries {
        let is_dir = entry.kind == 2;
        let size = if is_dir {
            0
        } else {
            fs.read_inode(dev, entry.target)
                .map(|i| i.size)
                .unwrap_or(0)
        };
        let Some(written) = put_utf8_dir_rec(buf, pos, limit, &entry.name, is_dir, size) else {
            return (NOSPC, 0, 0);
        };
        pos += written;
        count += 1;
    }
    (OK, count, (pos - rec_off) as u64)
}

fn op_close(open: &mut [Option<Inode>; MAX_OPEN], buf: &[u8]) -> Reply {
    let handle = req_u64(buf, 0);
    match open.get_mut(handle.wrapping_sub(1) as usize) {
        Some(slot) if slot.is_some() => {
            *slot = None;
            (OK, 0, 0)
        }
        _ => (BADF, 0, 0),
    }
}

fn op_create_root(fs: &mut K1fs, dev: &mut impl BlockDevice, buf: &[u8]) -> Reply {
    let path = match take_path(buf) {
        Ok(p) => p,
        Err(e) => return (e, 0, 0),
    };
    let Some(name) = path.strip_prefix('/') else {
        return (INVAL, 0, 0);
    };
    if name.is_empty() || name.contains('/') {
        return (INVAL, 0, 0);
    }
    let Some(data) = req_bytes(buf, req_u64(buf, 2), req_u64(buf, 3)) else {
        return (NOSPC, 0, 0);
    };
    match fs.create_file_opt(dev, path, data, false) {
        Ok(()) => (OK, 0, 0),
        Err(e) => (k1fs_status(e), 0, 0),
    }
}

fn op_create(fs: &mut K1fs, dev: &mut impl BlockDevice, buf: &[u8]) -> Reply {
    let path = match take_path(buf) {
        Ok(p) => p,
        Err(e) => return (e, 0, 0),
    };
    let Some(data) = req_bytes(buf, req_u64(buf, 2), req_u64(buf, 3)) else {
        return (NOSPC, 0, 0);
    };
    let replace = req_u64(buf, 4) & CREATE_REPLACE != 0;
    match fs.create_file_opt(dev, path, data, replace) {
        Ok(()) => (OK, 0, 0),
        Err(e) => (k1fs_status(e), 0, 0),
    }
}

fn op_mkdir(fs: &mut K1fs, dev: &mut impl BlockDevice, buf: &[u8]) -> Reply {
    let path = match take_path(buf) {
        Ok(p) => p,
        Err(e) => return (e, 0, 0),
    };
    match fs.mkdir(dev, path) {
        Ok(()) => (OK, 0, 0),
        Err(e) => (k1fs_status(e), 0, 0),
    }
}

fn op_unlink(fs: &mut K1fs, dev: &mut impl BlockDevice, buf: &[u8]) -> Reply {
    let path = match take_path(buf) {
        Ok(p) => p,
        Err(e) => return (e, 0, 0),
    };
    match fs.unlink(dev, path) {
        Ok(()) => (OK, 0, 0),
        Err(e) => (k1fs_status(e), 0, 0),
    }
}

fn op_rename(fs: &mut K1fs, dev: &mut impl BlockDevice, buf: &[u8]) -> Reply {
    let old = match take_path(buf) {
        Ok(p) => p,
        Err(e) => return (e, 0, 0),
    };
    let new = match req_bytes(buf, req_u64(buf, 2), req_u64(buf, 3))
        .and_then(|b| core::str::from_utf8(b).ok())
    {
        Some(n) if n.starts_with('/') && n.len() <= MAX_PATH => n,
        _ => return (INVAL, 0, 0),
    };
    match fs.rename(dev, old, new) {
        Ok(()) => (OK, 0, 0),
        Err(e) => (k1fs_status(e), 0, 0),
    }
}

fn op_rmdir(fs: &mut K1fs, dev: &mut impl BlockDevice, buf: &[u8]) -> Reply {
    let path = match take_path(buf) {
        Ok(p) => p,
        Err(e) => return (e, 0, 0),
    };
    match fs.rmdir(dev, path) {
        Ok(()) => (OK, 0, 0),
        Err(e) => (k1fs_status(e), 0, 0),
    }
}

k1k_rt::main!(main);
