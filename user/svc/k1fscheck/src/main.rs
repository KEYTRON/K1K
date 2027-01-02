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
const STORE_DIR: &str = "/warp/store";
const STAGING_DIR: &str = "/warp/staging";
const PREV_DIR: &str = "/warp/prev";
const NEXT_RECORD: &str = "/warp/staging/k1k-demo.next";
const ACTIVE_RECORD: &str = "/warp/active/k1k-demo";
const PREV_RECORD: &str = "/warp/prev/k1k-demo";
const V1: &str = "k1k-demo-1.0.0";
const V2: &str = "k1k-demo-2.0.0";

fn fail(what: &str) -> ! {
    log!("k1fscheck: FAIL: {}", what);
    exit(1)
}

fn fill_pattern(buf: &mut [u8]) {
    for (i, b) in buf.iter_mut().enumerate() {
        *b = ((i * 37 + 13) & 0xff) as u8;
    }
}

/// The activation record a package version leaves in /warp/active.
fn record(ver: &str) -> alloc::vec::Vec<u8> {
    alloc::format!("k1k-demo -> /warp/store/{ver} (version {ver})\n").into_bytes()
}

fn store_path(ver: &str, name: &str) -> alloc::string::String {
    alloc::format!("{STORE_DIR}/{ver}/{name}")
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

fn read_all(fs: &FileClient, path: &str) -> alloc::vec::Vec<u8> {
    let f = fs.open(path).unwrap_or_else(|_| fail("open for read"));
    let mut out = alloc::vec::Vec::new();
    fs.read_all(f, &mut out)
        .unwrap_or_else(|_| fail("read_all"));
    let _ = fs.close(f);
    out
}

/// Install one version into the store: a long-named version directory with
/// manifest.json and payload.
fn install(fs: &FileClient, ver: &str) {
    let dir = alloc::format!("{STORE_DIR}/{ver}");
    if let Err(e) = fs.mkdir(&dir)
        && e != EXISTS
    {
        fail("mkdir store package");
    }
    let manifest = alloc::format!("{{\"name\":\"k1k-demo\",\"version\":\"{ver}\"}}\n");
    fs.create(&store_path(ver, "manifest.json"), manifest.as_bytes(), true)
        .unwrap_or_else(|_| fail("create manifest.json"));
    let mut payload = alloc::vec![0u8; PAYLOAD_LEN];
    for (i, b) in payload.iter_mut().enumerate() {
        *b = ((i * 31 + 7) as u8) ^ ver.as_bytes()[ver.len() - 1];
    }
    fs.create(&store_path(ver, "payload"), &payload, true)
        .unwrap_or_else(|_| fail("create payload"));
}

/// Stage the record for `ver` and activate it with one atomic cross-directory
/// rename over the current /warp/active/k1k-demo.
fn activate(fs: &FileClient, ver: &str) {
    let _ = fs.unlink(NEXT_RECORD);
    fs.create(NEXT_RECORD, &record(ver), false)
        .unwrap_or_else(|_| fail("stage next record"));
    fs.rename(NEXT_RECORD, ACTIVE_RECORD)
        .unwrap_or_else(|_| fail("atomic activation"));
}

fn crypt_wire_check(ep: k1k_rt::Cap) {
    use k1k_rt::fsproto::*;
    use k1k_rt::{cap_drop, ep_create, mem_create, mem_map, recv, rights, send, send_cap};
    let cap = mem_create(1).unwrap_or_else(|_| fail("crypt wire buffer"));
    let base = mem_map(cap, true).unwrap_or_else(|_| fail("crypt wire map"));
    let reply = ep_create().unwrap_or_else(|_| fail("crypt wire reply"));
    send_cap(
        ep,
        cap,
        rights::MAP_READ | rights::MAP_WRITE,
        REGISTER_BUF | (1 << 32),
    )
    .unwrap_or_else(|_| fail("crypt wire register"));
    send_cap(ep, reply, rights::SEND, CONNECT).unwrap_or_else(|_| fail("crypt wire connect"));
    let buf = unsafe { core::slice::from_raw_parts_mut(base, 4096) };
    let request = |op| {
        send(ep, op, 8, 0).unwrap_or_else(|_| fail("crypt wire send"));
        recv(reply)
            .unwrap_or_else(|_| fail("crypt wire receive"))
            .words
    };
    for op in [
        OPEN,
        READ,
        CREATE_ROOT,
        CREATE,
        LIST,
        LIST2,
        MKDIR,
        UNLINK,
        RENAME,
        RMDIR,
        STAT,
        OP_STATFS,
    ] {
        if request(op)[0] != STATUS_LOCKED {
            fail("crypt wire locked status");
        }
    }
    buf[..8].copy_from_slice(&5u64.to_le_bytes());
    buf[DATA_OFF..DATA_OFF + 5].copy_from_slice(b"wrong");
    if request(CRYPT_UNLOCK)[0] != EACCES || buf[DATA_OFF..DATA_OFF + 5] != [0; 5] {
        fail("crypt wire wrong passphrase wipe");
    }
    send(ep, BYE, 0, 0).unwrap_or_else(|_| fail("crypt wire disconnect"));
    let _ = cap_drop(reply);
    let _ = cap_drop(cap);
}

// Activated only by the dedicated encrypted-volume test manifest.
fn crypt_check(fs: &FileClient) -> ! {
    use k1k_rt::fsproto::*;
    let path = "/crypt-lifecycle.bin";
    let password = b"k1fs-test-passphrase";
    if fs.crypt_status() != Ok((CRYPT_LOCKED, 1))
        || fs.open(README).is_ok()
        || fs.create(path, b"x", false) != Err(STATUS_LOCKED)
        || fs.mkdir("/locked") != Err(STATUS_LOCKED)
        || fs.list_utf8("/") != Err(STATUS_LOCKED)
        || fs.unlink(path) != Err(STATUS_LOCKED)
        || fs.rename(path, "/other") != Err(STATUS_LOCKED)
        || fs.rmdir("/locked") != Err(STATUS_LOCKED)
        || fs.stat(README).is_ok()
    {
        fail("locked volume gate");
    }
    if fs.crypt_unlock(b"wrong") != Err(EACCES) || fs.crypt_status() != Ok((CRYPT_LOCKED, 1)) {
        fail("wrong passphrase");
    }
    fs.crypt_unlock(password)
        .unwrap_or_else(|_| fail("crypt unlock"));
    if fs.crypt_status() != Ok((CRYPT_UNLOCKED, 1)) {
        fail("unlocked status");
    }
    let payload = vec![0x5a; PAYLOAD_LEN];
    fs.create(path, &payload, true)
        .unwrap_or_else(|_| fail("crypt create"));
    if read_all(fs, path) != payload {
        fail("crypt read");
    }
    let file = fs.open(path).unwrap_or_else(|_| fail("crypt open"));
    fs.crypt_lock().unwrap_or_else(|_| fail("crypt lock"));
    if fs.crypt_status() != Ok((CRYPT_LOCKED, 1)) || fs.read(file, 0, &mut [0; 1]).is_ok() {
        fail("crypt locked read");
    }
    fs.crypt_unlock(password)
        .unwrap_or_else(|_| fail("crypt re-unlock"));
    if fs.read(file, 0, &mut [0; 1]).is_ok() || read_all(fs, path) != payload {
        fail("crypt remount or stale handle");
    }
    fs.crypt_lock().unwrap_or_else(|_| fail("crypt final lock"));
    log!("k1fscheck: encrypted lifecycle: ok");
    exit(0)
}

fn main() -> ! {
    let Some(ep) = granted("k1fs") else {
        fail("no k1fs capability");
    };
    if k1k_rt::arg("name") == Some("k1fscryptcheck") {
        crypt_wire_check(ep);
    }
    let fs = FileClient::new(ep, 16).unwrap_or_else(|_| fail("cannot connect to k1fs"));

    if k1k_rt::arg("name") == Some("k1fscryptcheck") {
        crypt_check(&fs);
    }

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

    // 7. The native K1FS WARP store: versioned packages under /warp/store, a
    //    staged record under /warp/staging, the live one under /warp/active
    //    and the previous one under /warp/prev. Every activation is one
    //    atomic cross-directory rename.
    for dir in [STORE_DIR, STAGING_DIR, PREV_DIR] {
        if let Err(e) = fs.mkdir(dir)
            && e != EXISTS
        {
            fail("mkdir warp store layout");
        }
    }

    install(&fs, V1);
    activate(&fs, V1);
    if read_all(&fs, ACTIVE_RECORD) != record(V1) {
        fail("1.0.0 activation record");
    }
    if fs.stat(NEXT_RECORD).is_ok() {
        fail("staging record survived activation");
    }

    // Upgrade: snapshot the live record to /warp/prev, then atomically
    // overwrite /warp/active with the 2.0.0 record.
    install(&fs, V2);
    let live = read_all(&fs, ACTIVE_RECORD);
    fs.create(PREV_RECORD, &live, true)
        .unwrap_or_else(|_| fail("snapshot prev record"));
    activate(&fs, V2);
    if read_all(&fs, ACTIVE_RECORD) != record(V2) {
        fail("2.0.0 activation record");
    }
    if read_all(&fs, PREV_RECORD) != record(V1) {
        fail("prev snapshot must hold 1.0.0");
    }

    // Rollback to 1.0.0, then re-activate 2.0.0 and leave it on disk.
    activate(&fs, V1);
    if read_all(&fs, ACTIVE_RECORD) != record(V1) {
        fail("rollback record");
    }
    activate(&fs, V2);
    if read_all(&fs, ACTIVE_RECORD) != record(V2) {
        fail("re-activation record");
    }
    if !contains(
        &read_all(&fs, &store_path(V2, "manifest.json")),
        V2.as_bytes(),
    ) {
        fail("store manifest must name 2.0.0");
    }
    log!("k1fscheck: warp store activate/rollback: ok");
    exit(0)
}

k1k_rt::main!(main);
