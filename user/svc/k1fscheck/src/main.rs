//! K1FS ring-3 end-to-end smoke test.
//!
//! Exercises the dedicated `k1fs` service over `fsproto` (including UTF-8 long
//! names, `LIST2`, extent-backed files > 4 KiB, cross-directory atomic
//! `RENAME` overwrite matching WARP package activation, and `RMDIR`) against
//! the real second NVMe volume so `make test` can remount and verify persistence
//! on the host after QEMU exits.
#![no_std]
#![no_main]

extern crate alloc;

use alloc::vec;
use k1k_rt::file::FileClient;
use k1k_rt::fsproto::{EXISTS, NOTEMPTY};
use k1k_rt::{exit, granted, log};

const README: &str = "/README.k1fs";
const WARP_DIR: &str = "/warp";
const STAGE_DIR: &str = "/warp/stage";
const ACTIVE_DIR: &str = "/warp/active";
const PKG_NAME: &str = "k1k-demo-пакет.bin";
const STAGE_PKG: &str = "/warp/stage/k1k-demo-пакет.bin";
const ACTIVE_PKG: &str = "/warp/active/k1k-demo-пакет.bin";
const PAYLOAD_LEN: usize = 9000;

fn fail(what: &str) -> ! {
    log!("k1fscheck: FAIL: {}", what);
    exit(1)
}

fn fill_pattern(buf: &mut [u8]) {
    for (i, b) in buf.iter_mut().enumerate() {
        *b = ((i * 37 + 13) & 0xff) as u8;
    }
}

fn main() -> ! {
    let Some(ep) = granted("k1fs") else {
        fail("no k1fs capability");
    };
    let fs = FileClient::new(ep, 16).unwrap_or_else(|_| fail("cannot connect to k1fs"));

    // 1. Verify seed long-name file created on the host by mkfs-k1fs.
    let rf = fs
        .open(README)
        .unwrap_or_else(|_| fail("open /README.k1fs"));
    let mut rbuf = [0u8; 64];
    let rn = fs
        .read(rf, 0, &mut rbuf)
        .unwrap_or_else(|_| fail("read /README.k1fs"));
    let _ = fs.close(rf);
    let rtext = core::str::from_utf8(&rbuf[..rn]).unwrap_or("");
    if !rtext.starts_with("K1FS v1") {
        fail("unexpected /README.k1fs content");
    }

    // 2. Prepare /warp/{stage,active} (tolerating leftover state on restart).
    for dir in [WARP_DIR, STAGE_DIR, ACTIVE_DIR] {
        if let Err(e) = fs.mkdir(dir)
            && e != EXISTS
        {
            fail("mkdir failed");
        }
    }
    let _ = fs.unlink(STAGE_PKG);
    let _ = fs.unlink(ACTIVE_PKG);

    // 3. Create, refuse duplicate, replace in place.
    fs.create(ACTIVE_PKG, b"v1-old", false)
        .unwrap_or_else(|_| fail("create active v1"));
    if fs.create(ACTIVE_PKG, b"dup", false) != Err(EXISTS) {
        fail("duplicate create must return EXISTS");
    }
    fs.create(ACTIVE_PKG, b"v1-replaced", true)
        .unwrap_or_else(|_| fail("replace active v1"));

    // 4. Write a >4 KiB extent-backed package payload into /warp/stage and
    //    atomically activate it into /warp/active with cross-dir RENAME.
    let mut payload = vec![0u8; PAYLOAD_LEN];
    fill_pattern(&mut payload);
    fs.create(STAGE_PKG, &payload, false)
        .unwrap_or_else(|_| fail("create staged extent file"));
    fs.rename(STAGE_PKG, ACTIVE_PKG)
        .unwrap_or_else(|_| fail("cross-dir rename activate failed"));
    if fs.stat(STAGE_PKG).is_ok() {
        fail("staged file still present after rename");
    }

    // 5. Read back the activated extent file and list /warp/active with LIST2.
    let af = fs
        .open(ACTIVE_PKG)
        .unwrap_or_else(|_| fail("open active pkg"));
    let mut got = alloc::vec::Vec::new();
    let total = fs
        .read_all(af, &mut got)
        .unwrap_or_else(|_| fail("read_all active pkg"));
    let _ = fs.close(af);
    if total != PAYLOAD_LEN || got != payload {
        fail("activated payload mismatch");
    }

    let entries = fs
        .list_utf8(ACTIVE_DIR)
        .unwrap_or_else(|_| fail("list_utf8 /warp/active failed"));
    if !entries
        .iter()
        .any(|e| e.name == PKG_NAME && !e.is_dir && e.size == PAYLOAD_LEN as u64)
    {
        fail("LIST2 missing UTF-8 package entry");
    }
    log!("k1fscheck: utf8/list2: ok");

    // 6. RMDIR refuses non-empty /warp/active and removes now-empty /warp/stage.
    if fs.rmdir(ACTIVE_DIR) != Err(NOTEMPTY) {
        fail("rmdir non-empty must return NOTEMPTY");
    }
    fs.rmdir(STAGE_DIR)
        .unwrap_or_else(|_| fail("rmdir empty /warp/stage failed"));
    if fs.stat(STAGE_DIR).is_ok() {
        fail("/warp/stage still exists after rmdir");
    }
    log!("k1fscheck: cross-dir activate/rmdir: ok");
    exit(0)
}

k1k_rt::main!(main);
