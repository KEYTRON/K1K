// Host regression for the K1FS slice that tools/k1fs-test.rs builds out of
// user/svc/fs/src/k1fs.rs. The image is a scratch file created by Make; the
// test rewrites every state it needs, so order matters and is spelled out
// step by step.
extern crate alloc;

#[path = "../user/svc/fs/src/fat.rs"]
mod fat;
#[path = "../user/svc/fs/src/k1fs.rs"]
mod k1fs;

#[allow(dead_code)]
#[path = "../user/rt/src/fsproto.rs"]
mod fsproto;
#[path = "../user/svc/fs/src/k1fs_volume.rs"]
mod k1fs_volume;

use std::env;
use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom, Write};

use k1fs::{BLOCK, K1fs, K1fsErr, ROOT_NONE, SECTORS_PER_BLOCK, Superblock};

struct Disk(std::fs::File);

impl fat::BlockDevice for Disk {
    fn read(&mut self, lba: u64, count: usize, out: &mut [u8]) -> Result<(), ()> {
        let bytes = count.checked_mul(512).ok_or(())?;
        if out.len() < bytes {
            return Err(());
        }
        self.0
            .seek(SeekFrom::Start(lba.checked_mul(512).ok_or(())?))
            .map_err(|_| ())?;
        self.0.read_exact(&mut out[..bytes]).map_err(|_| ())
    }

    fn write(&mut self, lba: u64, count: usize, data: &[u8]) -> Result<(), ()> {
        let bytes = count.checked_mul(512).ok_or(())?;
        if data.len() < bytes {
            return Err(());
        }
        self.0
            .seek(SeekFrom::Start(lba.checked_mul(512).ok_or(())?))
            .map_err(|_| ())?;
        self.0.write_all(&data[..bytes]).map_err(|_| ())?;
        self.0.flush().map_err(|_| ())
    }

    fn flush(&mut self) -> Result<(), ()> {
        self.0.sync_data().map_err(|_| ())
    }
}

impl Disk {
    fn read_block(&mut self, block: u64) -> [u8; BLOCK] {
        let mut buf = [0u8; BLOCK];
        fat::BlockDevice::read(
            self,
            block * SECTORS_PER_BLOCK,
            SECTORS_PER_BLOCK as usize,
            &mut buf,
        )
        .expect("read block");
        buf
    }

    fn write_block(&mut self, block: u64, buf: &[u8; BLOCK]) {
        fat::BlockDevice::write(
            self,
            block * SECTORS_PER_BLOCK,
            SECTORS_PER_BLOCK as usize,
            buf,
        )
        .expect("write block");
    }
}

fn expect_mount(disk: &mut Disk, blocks: u64, slot: u8, generation: u64) {
    let m = K1fs::mount(disk, blocks).expect("mount");
    assert_eq!(m.slot, slot, "mount must pick slot {slot}");
    assert_eq!(
        m.sb.generation, generation,
        "mount must see generation {generation}"
    );
    assert_eq!(m.sb.root_block, ROOT_NONE, "fresh volume has no root yet");
    assert_eq!(m.sb.total_blocks, blocks);
}

fn write_superblock(disk: &mut Disk, slot_block: u64, generation: u64, blocks: u64) {
    let sb = Superblock {
        generation,
        root_block: ROOT_NONE,
        total_blocks: blocks,
        log_block_size: BLOCK.trailing_zeros(),
    };
    let mut raw = [0u8; BLOCK];
    sb.encode(&mut raw);
    disk.write_block(slot_block, &raw);
}

fn garbage_block() -> [u8; BLOCK] {
    let mut g = [0u8; BLOCK];
    for (i, b) in g.iter_mut().enumerate() {
        *b = (i as u8).wrapping_mul(167).wrapping_add(42);
    }
    g
}

const WARP_V1: &str = "k1k-demo-1.0.0";
const WARP_V2: &str = "k1k-demo-2.0.0";
const WARP_ACTIVE: &str = "/warp/active/k1k-demo";
const WARP_NEXT: &str = "/warp/staging/k1k-demo.next";
const WARP_PREV: &str = "/warp/prev/k1k-demo";

/// The activation record a package version leaves in /warp/active.
fn warp_record(ver: &str) -> Vec<u8> {
    format!("k1k-demo -> /warp/store/{ver} (version {ver})\n").into_bytes()
}

/// Install one version into the store: a long-named version directory with
/// manifest.json and payload.
fn warp_install<D: fat::BlockDevice>(fs: &mut K1fs, dev: &mut D, ver: &str) -> Result<(), K1fsErr> {
    let dir = format!("/warp/store/{ver}");
    let _ = fs.mkdir(dev, &dir);
    fs.create_file_opt(
        dev,
        &format!("{dir}/manifest.json"),
        format!("{{\"name\":\"k1k-demo\",\"version\":\"{ver}\"}}\n").as_bytes(),
        true,
    )?;
    fs.create_file_opt(
        dev,
        &format!("{dir}/payload"),
        format!("payload-{ver}").as_bytes(),
        true,
    )
}

/// Stage the record for `ver` and activate it with one atomic cross-directory
/// rename over the current active record.
fn warp_activate<D: fat::BlockDevice>(
    fs: &mut K1fs,
    dev: &mut D,
    ver: &str,
) -> Result<(), K1fsErr> {
    let _ = fs.unlink(dev, WARP_NEXT);
    fs.create_file(dev, WARP_NEXT, &warp_record(ver))?;
    fs.rename(dev, WARP_NEXT, WARP_ACTIVE)
}

/// Install `to`, snapshot the live record into /warp/prev, then activate.
fn warp_upgrade<D: fat::BlockDevice>(fs: &mut K1fs, dev: &mut D, to: &str) -> Result<(), K1fsErr> {
    warp_install(fs, dev, to)?;
    let live = warp_read(fs, dev, WARP_ACTIVE).ok_or(K1fsErr::NoEnt)?;
    fs.create_file_opt(dev, WARP_PREV, &live, true)?;
    warp_activate(fs, dev, to)
}

fn warp_read<D: fat::BlockDevice>(fs: &K1fs, dev: &mut D, path: &str) -> Option<Vec<u8>> {
    let ino = fs.lookup(dev, path).ok()?;
    let mut out = vec![0u8; ino.size as usize];
    let n = fs.read_file(dev, &ino, 0, &mut out).ok()?;
    out.truncate(n);
    Some(out)
}

/// After any power cut the volume must scan cleanly and the active record must
/// be exactly one whole version - never missing, never partial.
fn warp_check(image: &str, blocks: u64) {
    let mut disk = Disk(
        OpenOptions::new()
            .read(true)
            .write(true)
            .open(image)
            .expect("open for warp check"),
    );
    let fs = K1fs::mount(&mut disk, blocks).expect("mount after warp power cut");
    assert!(
        fs.free_count() <= fs.sb.total_blocks,
        "block accounting must stay inside the volume"
    );
    let active =
        warp_read(&fs, &mut disk, WARP_ACTIVE).expect("active record must never go missing");
    assert!(
        active == warp_record(WARP_V1) || active == warp_record(WARP_V2),
        "active record must be cleanly 1.0.0 or 2.0.0, got {:?}",
        core::str::from_utf8(&active).unwrap_or("<binary>")
    );
}

fn main() {
    crypt_vectors();
    let image = env::args().nth(1).expect("usage: k1fs-test <disk.img>");
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&image)
        .expect("open disk image");
    let blocks = file.metadata().expect("stat").len() / BLOCK as u64;
    assert!(blocks >= k1fs::MIN_BLOCKS, "test image too small");
    let mut disk = Disk(file);

    // mkfs refuses a volume with no room for the two slots.
    assert_eq!(
        K1fs::mkfs(&mut disk, k1fs::MIN_BLOCKS - 1),
        Err(K1fsErr::Inval),
        "mkfs must reject a device below MIN_BLOCKS"
    );

    // 1. mkfs writes both slots at generation 1; mount picks A on the tie.
    K1fs::mkfs(&mut disk, blocks).expect("mkfs");
    expect_mount(&mut disk, blocks, b'A', 1);
    println!("k1fs: mkfs/mount: ok");

    // 2. A slot destroyed -> B carries the volume.
    disk.write_block(k1fs::SLOT_A_BLOCK, &garbage_block());
    expect_mount(&mut disk, blocks, b'B', 1);
    write_superblock(&mut disk, k1fs::SLOT_A_BLOCK, 1, blocks);
    println!("k1fs: corrupt A falls back to B: ok");

    // 3. Newer generation wins over a healthy older slot.
    write_superblock(&mut disk, k1fs::SLOT_B_BLOCK, 2, blocks);
    expect_mount(&mut disk, blocks, b'B', 2);
    write_superblock(&mut disk, k1fs::SLOT_B_BLOCK, 1, blocks);
    println!("k1fs: newer generation wins: ok");

    // 4. A header byte flipped under a valid magic is a CRC miss, not a
    //    mountable superblock.
    let mut raw = disk.read_block(k1fs::SLOT_B_BLOCK);
    raw[100] ^= 0x01;
    disk.write_block(k1fs::SLOT_B_BLOCK, &raw);
    expect_mount(&mut disk, blocks, b'A', 1);
    write_superblock(&mut disk, k1fs::SLOT_B_BLOCK, 1, blocks);
    println!("k1fs: crc mismatch is rejected: ok");

    // 5. Both slots unreadable: nothing to mount.
    disk.write_block(k1fs::SLOT_A_BLOCK, &garbage_block());
    disk.write_block(k1fs::SLOT_B_BLOCK, &garbage_block());
    assert!(
        matches!(K1fs::mount(&mut disk, blocks), Err(K1fsErr::NoSuperblock)),
        "no valid slot must be NoSuperblock"
    );
    println!("k1fs: no valid superblock: ok");

    // 6. A structurally valid volume that does not fit the device is Inval,
    //    distinct from an absent one.
    write_superblock(&mut disk, k1fs::SLOT_A_BLOCK, 1, blocks);
    write_superblock(&mut disk, k1fs::SLOT_B_BLOCK, 1, blocks);
    assert!(
        matches!(K1fs::mount(&mut disk, blocks - 1), Err(K1fsErr::Inval)),
        "volume past the device must be Inval"
    );
    println!("k1fs: geometry bounds: ok");

    // 7. The CoW allocator: distinct data blocks, never a superblock slot.
    K1fs::mkfs(&mut disk, blocks).expect("mkfs for allocator tests");
    let mut fs = K1fs::mount(&mut disk, blocks).expect("mount for allocator tests");
    let a = fs.alloc().expect("alloc a");
    let b = fs.alloc().expect("alloc b");
    let c = fs.alloc().expect("alloc c");
    assert!(
        a < b && b < c,
        "allocation must be deterministic and distinct"
    );
    assert!(
        a >= k1fs::FIRST_DATA_BLOCK && fs.is_used(a) && fs.is_used(b) && fs.is_used(c),
        "allocated blocks must come from the data range and be marked used"
    );
    assert!(fs.is_used(k1fs::SLOT_A_BLOCK) && fs.is_used(k1fs::SLOT_B_BLOCK));
    println!("k1fs: allocator hands out distinct data blocks: ok");

    // 8. Commit publishes the new root: a real (empty) root directory this
    //    time - mount now scans the tree, and a garbage root must not pass.
    let slot_before = fs.slot;
    let next_gen = fs.sb.generation + 1;
    disk.write_block(a, &k1fs::Inode::empty_dir().encode(a, next_gen));
    fs.commit(&mut disk, a).expect("commit root a");
    assert_eq!(fs.sb.generation, 2);
    assert_ne!(fs.slot, slot_before, "commit must flip the slot");
    let mut fs = K1fs::mount(&mut disk, blocks).expect("remount after commit");
    let flipped = if slot_before == b'A' { b'B' } else { b'A' };
    assert_eq!(
        fs.slot, flipped,
        "remount must pick the freshly written slot"
    );
    assert_eq!(fs.sb.generation, 2);
    assert_eq!(
        fs.sb.root_block, a,
        "committed root must survive the remount"
    );
    assert!(fs.is_used(a), "the committed root block stays used");
    let d = fs.alloc().expect("alloc after commit");
    assert_ne!(d, a, "the committed root must not be handed out again");
    println!("k1fs: commit publishes the new root: ok");

    // 9. Freed blocks return to the pool after the commit that drops them.
    fs.free(a);
    fs.commit(&mut disk, k1fs::ROOT_NONE)
        .expect("commit empty root");
    let mut fs = K1fs::mount(&mut disk, blocks).expect("remount after free");
    assert_eq!(fs.sb.root_block, k1fs::ROOT_NONE);
    assert!(!fs.is_used(a), "the freed root is free again after remount");
    assert_eq!(
        fs.alloc().expect("realloc the freed block"),
        a,
        "the freed block must be allocatable again"
    );
    println!("k1fs: freed blocks return to the pool: ok");

    // 10. Exhaustion reports NoSpc: a volume of MIN_BLOCKS has total-2
    //     allocatable blocks and not one more.
    K1fs::mkfs(&mut disk, k1fs::MIN_BLOCKS).expect("mkfs tiny volume");
    let mut tiny = K1fs::mount(&mut disk, blocks).expect("mount tiny volume");
    for _ in k1fs::FIRST_DATA_BLOCK..k1fs::MIN_BLOCKS {
        tiny.alloc().expect("alloc within capacity");
    }
    assert!(
        matches!(tiny.alloc(), Err(K1fsErr::NoSpc)),
        "alloc past capacity must be NoSpc"
    );
    println!("k1fs: exhaustion reports NoSpc: ok");

    // 11. Build a real tree on a fresh volume: root with an inline file
    //     A.TXT and an empty directory DOC, all blocks CoW-allocated.
    K1fs::mkfs(&mut disk, blocks).expect("mkfs for tree tests");
    let mut fs = K1fs::mount(&mut disk, blocks).expect("mount for tree tests");
    let fi = fs.alloc().expect("alloc file inode");
    let di = fs.alloc().expect("alloc dir inode");
    let dp = fs.alloc().expect("alloc dir page");
    let root = fs.alloc().expect("alloc root inode");
    let next_gen = fs.sb.generation + 1;
    disk.write_block(
        fi,
        &k1fs::Inode::file(b"hello, K1FS")
            .expect("file")
            .encode(fi, next_gen),
    );
    disk.write_block(di, &k1fs::Inode::empty_dir().encode(di, next_gen));
    let page = k1fs::DirPage::new(vec![
        k1fs::DirEntry {
            name: b"A.TXT".to_vec(),
            kind: 1,
            target: fi,
        },
        k1fs::DirEntry {
            name: b"DOC".to_vec(),
            kind: 2,
            target: di,
        },
    ]);
    disk.write_block(dp, &page.encode(dp, next_gen).expect("encode dir page"));
    let mut root_inode = k1fs::Inode::empty_dir();
    root_inode.dir_first = dp;
    root_inode.dir_pages = 1;
    root_inode.size = 2;
    disk.write_block(root, &root_inode.encode(root, next_gen));
    fs.commit(&mut disk, root).expect("commit tree");
    println!("k1fs: tree written and committed: ok");

    // 12. A fresh mount scans the tree clean; lookups resolve; the inline
    //     file reads back whole and in slices.
    let mut fs = K1fs::mount(&mut disk, blocks).expect("remount tree");
    let f = fs.lookup(&mut disk, "/A.TXT").expect("lookup A.TXT");
    assert!(!f.is_dir() && f.size == 11, "A.TXT is an 11-byte file");
    let mut buf = [0u8; 11];
    let n = fs
        .read_file(&mut disk, &f, 0, &mut buf)
        .expect("read A.TXT");
    assert_eq!(n, 11);
    assert_eq!(&buf, b"hello, K1FS");
    let mut tail = [0u8; 4];
    fs.read_file(&mut disk, &f, 7, &mut tail)
        .expect("read tail");
    assert_eq!(&tail, b"K1FS");
    let doc = fs.lookup(&mut disk, "/DOC").expect("lookup DOC");
    assert!(doc.is_dir(), "DOC is a directory");
    assert!(
        matches!(fs.lookup(&mut disk, "/DOC/LOST"), Err(K1fsErr::NoEnt)),
        "a missing name is NoEnt"
    );
    let root_dir = fs.lookup(&mut disk, "/").expect("lookup /");
    let listing = fs.list_dir(&mut disk, &root_dir).expect("list /");
    assert_eq!(listing.len(), 2, "root lists both entries");
    println!("k1fs: lookup and inline read: ok");

    // 13. An extent file: two data blocks with a hole between them, read
    //     across the boundaries, hole zero-filled.
    let d1 = fs.alloc().expect("alloc data 1");
    let d2 = fs.alloc().expect("alloc data 2");
    let ef = fs.alloc().expect("alloc extent file inode");
    let mut payload_a = [0u8; k1fs::BLOCK];
    let mut payload_b = [0u8; k1fs::BLOCK];
    payload_a.fill(0xA5);
    payload_b.fill(0x5A);
    disk.write_block(d1, &payload_a);
    disk.write_block(d2, &payload_b);
    let extent_file = k1fs::Inode {
        mode: k1fs::MODE_REG,
        size: 3 * k1fs::BLOCK as u64,
        inline: Vec::new(),
        extents: vec![
            k1fs::Extent {
                lba: d1,
                nblocks: 1,
                hole: false,
            },
            k1fs::Extent {
                lba: 0,
                nblocks: 1,
                hole: true,
            },
            k1fs::Extent {
                lba: d2,
                nblocks: 1,
                hole: false,
            },
        ],
        ext_overflow: k1fs::ROOT_NONE,
        dir_first: k1fs::ROOT_NONE,
        dir_pages: 0,
    };
    let ef_raw = extent_file.encode(ef, next_gen + 1);
    disk.write_block(ef, &ef_raw);
    let np = fs.alloc().expect("alloc new dir page");
    let page = k1fs::DirPage::new(vec![
        k1fs::DirEntry {
            name: b"A.TXT".to_vec(),
            kind: 1,
            target: fi,
        },
        k1fs::DirEntry {
            name: b"BIG.BIN".to_vec(),
            kind: 1,
            target: ef,
        },
        k1fs::DirEntry {
            name: b"DOC".to_vec(),
            kind: 2,
            target: di,
        },
    ]);
    disk.write_block(
        np,
        &page.encode(np, next_gen + 1).expect("encode new dir page"),
    );
    let mut root_inode = k1fs::Inode::empty_dir();
    root_inode.dir_first = np;
    root_inode.dir_pages = 1;
    root_inode.size = 3;
    let root2 = fs.alloc().expect("alloc new root inode");
    disk.write_block(root2, &root_inode.encode(root2, next_gen + 1));
    let mut fs = fs;
    fs.commit(&mut disk, root2).expect("commit extent file");
    let fs = K1fs::mount(&mut disk, blocks).expect("remount with extent file");
    let f = fs.lookup(&mut disk, "/BIG.BIN").expect("lookup BIG.BIN");
    assert_eq!(f.size, 3 * k1fs::BLOCK as u64);
    let mut head = [0u8; 16];
    fs.read_file(&mut disk, &f, 0, &mut head)
        .expect("read head");
    assert!(head.iter().all(|&b| b == 0xA5), "first block payload");
    let mut hole = [0xFFu8; 16];
    fs.read_file(&mut disk, &f, k1fs::BLOCK as u64, &mut hole)
        .expect("read hole");
    assert!(hole.iter().all(|&b| b == 0), "hole reads as zeros");
    let mut mid = [0u8; 16];
    fs.read_file(&mut disk, &f, 2 * k1fs::BLOCK as u64, &mut mid)
        .expect("read third block");
    assert!(mid.iter().all(|&b| b == 0x5A), "third block payload");
    println!("k1fs: extent and hole reads: ok");

    // 14. A torn write inside a reachable block is an honest mount failure
    //     that names the block; rewriting the block repairs the volume.
    let mut broken = ef_raw;
    broken[k1fs::BLOCK - 40] ^= 0x01;
    disk.write_block(ef, &broken);
    assert!(
        matches!(K1fs::mount(&mut disk, blocks), Err(K1fsErr::MetaCrc(b)) if b == ef),
        "a flipped byte in a reachable block must fail the mount naming it"
    );
    disk.write_block(ef, &ef_raw);
    K1fs::mount(&mut disk, blocks).expect("remount after repair");
    println!("k1fs: torn write refuses to mount, repair remounts: ok");

    // 15. Two extents claiming one data block are corruption: the second
    //     claim is an Alias and the mount fails.
    let mut fs = K1fs::mount(&mut disk, blocks).expect("mount for alias test");
    let af = fs.alloc().expect("alloc alias file inode");
    let alias_file = k1fs::Inode {
        mode: k1fs::MODE_REG,
        size: k1fs::BLOCK as u64,
        inline: Vec::new(),
        extents: vec![k1fs::Extent {
            lba: d1,
            nblocks: 1,
            hole: false,
        }],
        ext_overflow: k1fs::ROOT_NONE,
        dir_first: k1fs::ROOT_NONE,
        dir_pages: 0,
    };
    disk.write_block(af, &alias_file.encode(af, next_gen + 2));
    let np2 = fs.alloc().expect("alloc alias dir page");
    let page = k1fs::DirPage::new(vec![
        k1fs::DirEntry {
            name: b"A.TXT".to_vec(),
            kind: 1,
            target: fi,
        },
        k1fs::DirEntry {
            name: b"ALIAS".to_vec(),
            kind: 1,
            target: af,
        },
        k1fs::DirEntry {
            name: b"BIG.BIN".to_vec(),
            kind: 1,
            target: ef,
        },
        k1fs::DirEntry {
            name: b"DOC".to_vec(),
            kind: 2,
            target: di,
        },
    ]);
    disk.write_block(
        np2,
        &page
            .encode(np2, next_gen + 2)
            .expect("encode alias dir page"),
    );
    let mut root_inode = k1fs::Inode::empty_dir();
    root_inode.dir_first = np2;
    root_inode.dir_pages = 1;
    root_inode.size = 4;
    let root3 = fs.alloc().expect("alloc alias root inode");
    disk.write_block(root3, &root_inode.encode(root3, next_gen + 2));
    fs.commit(&mut disk, root3).expect("commit alias tree");
    assert!(
        matches!(K1fs::mount(&mut disk, blocks), Err(K1fsErr::Alias(b)) if b == d1),
        "a shared data block must fail the mount as an alias"
    );
    println!("k1fs: shared data block is an alias: ok");

    // 16. Mutations on a fresh volume: create files and directories, each a
    //     full commit, surviving remounts.
    K1fs::mkfs(&mut disk, blocks).expect("mkfs for mutation tests");
    let mut fs = K1fs::mount(&mut disk, blocks).expect("mount for mutations");
    fs.init_root(&mut disk).expect("init root");
    fs.create_file(&mut disk, "/A.TXT", b"hello, mutations")
        .expect("create A.TXT");
    fs.mkdir(&mut disk, "/DOC").expect("mkdir DOC");
    fs.create_file(&mut disk, "/DOC/B.TXT", b"nested content")
        .expect("create DOC/B.TXT");
    let fs = K1fs::mount(&mut disk, blocks).expect("remount mutations");
    let f = fs.lookup(&mut disk, "/A.TXT").expect("A.TXT resolves");
    let mut buf = [0u8; 16];
    fs.read_file(&mut disk, &f, 0, &mut buf)
        .expect("read A.TXT");
    assert_eq!(&buf, b"hello, mutations");
    let nested = fs.lookup(&mut disk, "/DOC/B.TXT").expect("nested resolves");
    assert_eq!(nested.size, 14);
    println!("k1fs: create/mkdir survive a remount: ok");

    // 17. Refusals: duplicates, missing parents, files as directories,
    //     unlinked names.
    let mut fs = fs;
    assert!(
        matches!(
            fs.create_file(&mut disk, "/A.TXT", b"x"),
            Err(K1fsErr::Exists)
        ),
        "duplicate create is Exists"
    );
    assert!(
        matches!(
            fs.create_file(&mut disk, "/LOST/C.TXT", b"x"),
            Err(K1fsErr::NoEnt)
        ),
        "a missing parent is NoEnt"
    );
    assert!(
        matches!(fs.mkdir(&mut disk, "/A.TXT/D"), Err(K1fsErr::NotDir)),
        "a file is not a directory"
    );
    assert!(
        matches!(fs.unlink(&mut disk, "/DOC"), Err(K1fsErr::IsDir)),
        "unlink refuses directories"
    );
    assert!(
        matches!(fs.unlink(&mut disk, "/NOPE"), Err(K1fsErr::NoEnt)),
        "unlink of a missing name is NoEnt"
    );
    println!("k1fs: mutation refusals: ok");

    // 18. unlink removes the name; the blocks of the old version become free
    //     space again with the commit.
    fs.unlink(&mut disk, "/A.TXT").expect("unlink A.TXT");
    assert!(
        matches!(fs.lookup(&mut disk, "/A.TXT"), Err(K1fsErr::NoEnt)),
        "unlinked name is gone"
    );
    let fs = K1fs::mount(&mut disk, blocks).expect("remount after unlink");
    assert!(
        matches!(fs.lookup(&mut disk, "/A.TXT"), Err(K1fsErr::NoEnt)),
        "unlink survives the remount"
    );
    let root_dir = fs.lookup(&mut disk, "/").expect("lookup /");
    let listing = fs.list_dir(&mut disk, &root_dir).expect("list /");
    assert_eq!(listing.len(), 1, "only DOC remains");
    println!("k1fs: unlink frees the name: ok");

    // 19. rename within a directory, including onto an existing file (the
    //     WARP activation shape: name stays, target swaps, old blocks freed).
    let mut fs = fs;
    fs.rename(&mut disk, "/DOC/B.TXT", "/DOC/C.TXT")
        .expect("rename B to C");
    assert!(matches!(
        fs.lookup(&mut disk, "/DOC/B.TXT"),
        Err(K1fsErr::NoEnt)
    ));
    let c = fs.lookup(&mut disk, "/DOC/C.TXT").expect("C resolves");
    assert_eq!(c.size, 14, "rename keeps the inode");
    fs.create_file(&mut disk, "/DOC/D.TXT", b"replace me")
        .expect("create D");
    fs.rename(&mut disk, "/DOC/C.TXT", "/DOC/D.TXT")
        .expect("rename onto D");
    assert!(matches!(
        fs.lookup(&mut disk, "/DOC/C.TXT"),
        Err(K1fsErr::NoEnt)
    ));
    let d = fs.lookup(&mut disk, "/DOC/D.TXT").expect("D resolves");
    assert_eq!(d.size, 14, "overwrite swapped the target, not the name");
    let mut content = [0u8; 14];
    fs.read_file(&mut disk, &d, 0, &mut content)
        .expect("read overwritten D");
    assert_eq!(&content, b"nested content");
    fs.create_file(&mut disk, "/E.TXT", b"occupied")
        .expect("create E");
    assert!(
        matches!(fs.rename(&mut disk, "/DOC", "/E.TXT"), Err(K1fsErr::IsDir)),
        "a directory refuses to be renamed onto an existing name"
    );
    assert!(
        matches!(fs.rename(&mut disk, "/E.TXT", "/DOC"), Err(K1fsErr::IsDir)),
        "a file refuses to be renamed onto a directory"
    );
    let fs = K1fs::mount(&mut disk, blocks).expect("remount after renames");
    let doc = fs.lookup(&mut disk, "/DOC").expect("DOC survives");
    let listing = fs.list_dir(&mut disk, &doc).expect("list DOC");
    assert_eq!(listing.len(), 1, "only D.TXT remains in DOC");
    println!("k1fs: rename and overwrite survive a remount: ok");

    // 20. A large file exercises data extents and the EXT chain: 1 MiB of
    //     patterned data is 256 blocks - more extents than an inode holds.
    let mut fs = fs;
    let big: Vec<u8> = (0..(1024 * 1024)).map(|n| (n / 4096) as u8).collect();
    fs.create_file(&mut disk, "/BIG.BIN", &big)
        .expect("create BIG.BIN");
    let fs = K1fs::mount(&mut disk, blocks).expect("remount with BIG.BIN");
    let f = fs.lookup(&mut disk, "/BIG.BIN").expect("BIG.BIN resolves");
    assert_eq!(f.size, 1024 * 1024);
    for (offset, expect) in [
        (0usize, 0u8),
        (4096, 1),
        (4096 * 100, 100),
        (1024 * 1024 - 1, 255),
    ] {
        let mut sample = [0u8; 1];
        fs.read_file(&mut disk, &f, offset as u64, &mut sample)
            .expect("sample BIG.BIN");
        assert_eq!(sample[0], expect, "byte at {offset}");
    }
    let mut sample = [0u8; 64];
    fs.read_file(&mut disk, &f, 4096 * 128 + 100, &mut sample)
        .expect("read across extents");
    assert_eq!(sample[0], 128, "cross-extent read");
    println!("k1fs: 1 MiB file through EXT chain round-trips: ok");

    // 21. NoSpc is decided before anything is written: a full volume refuses
    //     the create and mounts unchanged afterwards.
    K1fs::mkfs(&mut disk, k1fs::MIN_BLOCKS).expect("mkfs tiny volume");
    let mut tiny = K1fs::mount(&mut disk, blocks).expect("mount tiny");
    tiny.init_root(&mut disk).expect("tiny root");
    let generation_before = tiny.sb.generation;
    let payload = [0u8; k1fs::BLOCK * 8];
    assert!(
        matches!(
            tiny.create_file(&mut disk, "/BIG", &payload),
            Err(K1fsErr::NoSpc)
        ),
        "a create that does not fit is NoSpc"
    );
    let tiny = K1fs::mount(&mut disk, blocks).expect("tiny remounts untouched");
    assert_eq!(
        tiny.sb.generation, generation_before,
        "NoSpc leaves no trace"
    );
    println!("k1fs: NoSpc is decided before any write: ok");

    // 22. Power cuts at every single write of a commit. The commit creates a
    //     file in a subdirectory, so the sequence propagates through the
    //     parent and the root. After each cut the volume must mount the old
    //     tree exactly - the same names, the same content, the same
    //     generation.
    K1fs::mkfs(&mut disk, blocks).expect("mkfs for crash tests");
    let mut fs = K1fs::mount(&mut disk, blocks).expect("mount for crash tests");
    fs.init_root(&mut disk).expect("crash-test root");
    fs.create_file(&mut disk, "/A.TXT", b"old")
        .expect("seed file");
    fs.mkdir(&mut disk, "/DOC").expect("seed dir");
    let generation = fs.sb.generation;
    disk.0
        .seek(SeekFrom::Start(0))
        .expect("rewind for snapshot");
    let mut snapshot = Vec::new();
    disk.0.read_to_end(&mut snapshot).expect("snapshot");

    let writes = {
        let mut cd = CountingDisk {
            file: restore(&image, &snapshot),
            writes: 0,
        };
        let mut fs = K1fs::mount(&mut cd, blocks).expect("counting mount");
        fs.create_file(&mut cd, "/DOC/B.TXT", b"propagated")
            .expect("counting create");
        cd.writes
    };
    for cut in 0..writes {
        let mut fd = FaultDisk {
            file: restore(&image, &snapshot),
            cut,
        };
        let mut fs = K1fs::mount(&mut fd, blocks).expect("fault mount");
        assert!(
            fs.create_file(&mut fd, "/DOC/B.TXT", b"propagated")
                .is_err(),
            "a cut at write {cut} must abort the commit"
        );
        expect_old_state(&image, blocks, generation);
    }
    println!("k1fs: power cut at every write of a commit keeps the old tree: ok ({writes} cuts)");

    // 23. Cross-directory rename (disjoint branches, moving up to ancestor,
    //     moving down into descendant, atomic cross-dir overwrite, UTF-8 names,
    //     directory move + cycle refusal) plus exact live block reclamation.
    K1fs::mkfs(&mut disk, blocks).expect("mkfs for slice 6");
    let mut fs = K1fs::mount(&mut disk, blocks).expect("mount for slice 6");
    fs.init_root(&mut disk).expect("init root");
    fs.mkdir(&mut disk, "/stage").expect("mkdir stage");
    fs.mkdir(&mut disk, "/stage/pkg-1.2.3")
        .expect("mkdir stage/pkg");
    fs.mkdir(&mut disk, "/active").expect("mkdir active");
    fs.mkdir(&mut disk, "/active/bin")
        .expect("mkdir active/bin");
    fs.create_file(
        &mut disk,
        "/stage/pkg-1.2.3/k1k-service-UTF8-тест.elf",
        b"new-version-payload",
    )
    .expect("create staged");
    fs.create_file(&mut disk, "/active/bin/current.elf", b"old-version")
        .expect("create active");

    // 23a. Disjoint branches + atomic overwrite (WARP staging -> active).
    fs.rename(
        &mut disk,
        "/stage/pkg-1.2.3/k1k-service-UTF8-тест.elf",
        "/active/bin/current.elf",
    )
    .expect("cross-dir rename overwrite");
    assert!(matches!(
        fs.lookup(&mut disk, "/stage/pkg-1.2.3/k1k-service-UTF8-тест.elf"),
        Err(K1fsErr::NoEnt)
    ));
    let cur = fs
        .lookup(&mut disk, "/active/bin/current.elf")
        .expect("active resolves");
    let mut out = vec![0u8; cur.size as usize];
    fs.read_file(&mut disk, &cur, 0, &mut out)
        .expect("read active");
    assert_eq!(&out, b"new-version-payload");

    // 23b. Move UP to ancestor (Case B: nparent is LCA) and DOWN into descendant (Case C).
    fs.rename(&mut disk, "/active/bin/current.elf", "/active/top.elf")
        .expect("move up to ancestor");
    assert!(matches!(
        fs.lookup(&mut disk, "/active/bin/current.elf"),
        Err(K1fsErr::NoEnt)
    ));
    fs.rename(&mut disk, "/active/top.elf", "/active/bin/down.elf")
        .expect("move down into descendant");
    let down = fs
        .lookup(&mut disk, "/active/bin/down.elf")
        .expect("down resolves");
    assert_eq!(down.size, 19);

    // 23c. Move a directory across branches and refuse a cycle.
    fs.create_file(&mut disk, "/stage/pkg-1.2.3/note.txt", b"inside")
        .expect("create note");
    assert!(
        matches!(
            fs.rename(&mut disk, "/stage", "/stage/pkg-1.2.3/loop"),
            Err(K1fsErr::Inval)
        ),
        "moving a directory into its own subtree must be refused"
    );
    fs.rename(&mut disk, "/stage/pkg-1.2.3", "/active/moved-pkg")
        .expect("move dir across branches");
    assert!(matches!(
        fs.lookup(&mut disk, "/stage/pkg-1.2.3"),
        Err(K1fsErr::NoEnt)
    ));
    let note = fs
        .lookup(&mut disk, "/active/moved-pkg/note.txt")
        .expect("moved dir keeps its children");
    assert_eq!(note.size, 6);

    // 23d. create_file_opt with replace=true swaps atomically and refuses dirs.
    fs.create_file_opt(
        &mut disk,
        "/active/moved-pkg/note.txt",
        b"replaced-inline",
        true,
    )
    .expect("replace file");
    assert!(
        matches!(
            fs.create_file_opt(&mut disk, "/active/moved-pkg", b"x", true),
            Err(K1fsErr::IsDir)
        ),
        "replace onto a directory must be IsDir"
    );
    let rep = fs
        .lookup(&mut disk, "/active/moved-pkg/note.txt")
        .expect("replaced file");
    let mut rbuf = vec![0u8; rep.size as usize];
    fs.read_file(&mut disk, &rep, 0, &mut rbuf)
        .expect("read replaced");
    assert_eq!(&rbuf, b"replaced-inline");

    // 23e. rmdir: refuses non-empty, regular file, root; succeeds on empty dir.
    assert!(matches!(
        fs.rmdir(&mut disk, "/active/moved-pkg"),
        Err(K1fsErr::NotEmpty)
    ));
    assert!(matches!(
        fs.rmdir(&mut disk, "/active/moved-pkg/note.txt"),
        Err(K1fsErr::NotDir)
    ));
    assert!(matches!(fs.rmdir(&mut disk, "/"), Err(K1fsErr::Inval)));
    fs.unlink(&mut disk, "/active/moved-pkg/note.txt")
        .expect("unlink note");
    fs.rmdir(&mut disk, "/active/moved-pkg")
        .expect("rmdir empty moved-pkg");
    fs.rmdir(&mut disk, "/stage").expect("rmdir empty stage");
    assert!(matches!(
        fs.lookup(&mut disk, "/stage"),
        Err(K1fsErr::NoEnt)
    ));

    // Verify in-memory free_count matches a clean remount scan bit-for-bit!
    let live_free = fs.free_count();
    let remounted = K1fs::mount(&mut disk, blocks).expect("remount after slice 6");
    assert_eq!(
        live_free,
        remounted.free_count(),
        "post-commit reclamation must match a fresh mount scan exactly"
    );
    println!("k1fs: cross-dir rename, replace, rmdir and live reclamation: ok");

    // 24. Power cut at every single write of a cross-directory rename overwrite!
    K1fs::mkfs(&mut disk, blocks).expect("mkfs for cross-dir crash test");
    let mut fs = K1fs::mount(&mut disk, blocks).expect("mount for cross-dir crash test");
    fs.init_root(&mut disk).expect("init root");
    fs.mkdir(&mut disk, "/src").expect("mkdir src");
    fs.mkdir(&mut disk, "/dst").expect("mkdir dst");
    fs.create_file(&mut disk, "/src/pkg.new", b"fresh-bytes")
        .expect("seed src");
    fs.create_file(&mut disk, "/dst/pkg.cur", b"prior-bytes")
        .expect("seed dst");
    let gen_before = fs.sb.generation;
    disk.0
        .seek(SeekFrom::Start(0))
        .expect("rewind for cross-dir snapshot");
    let mut snap2 = Vec::new();
    disk.0.read_to_end(&mut snap2).expect("cross-dir snapshot");

    let xwrites = {
        let mut cd = CountingDisk {
            file: restore(&image, &snap2),
            writes: 0,
        };
        let mut fs = K1fs::mount(&mut cd, blocks).expect("counting mount");
        fs.rename(&mut cd, "/src/pkg.new", "/dst/pkg.cur")
            .expect("counting cross-dir rename");
        cd.writes
    };
    for cut in 0..xwrites {
        let mut fd = FaultDisk {
            file: restore(&image, &snap2),
            cut,
        };
        let mut fs = K1fs::mount(&mut fd, blocks).expect("fault mount");
        assert!(
            fs.rename(&mut fd, "/src/pkg.new", "/dst/pkg.cur").is_err(),
            "cut at write {cut} must abort cross-dir rename"
        );
        let mut chk = Disk(
            OpenOptions::new()
                .read(true)
                .write(true)
                .open(&image)
                .expect("reopen"),
        );
        let m = K1fs::mount(&mut chk, blocks).expect("mount after cross-dir cut");
        assert_eq!(m.sb.generation, gen_before);
        let s = m
            .lookup(&mut chk, "/src/pkg.new")
            .expect("src still exists");
        let d = m
            .lookup(&mut chk, "/dst/pkg.cur")
            .expect("dst still exists");
        let mut sb = [0u8; 11];
        let mut db = [0u8; 11];
        m.read_file(&mut chk, &s, 0, &mut sb).expect("read src");
        m.read_file(&mut chk, &d, 0, &mut db).expect("read dst");
        assert_eq!(&sb, b"fresh-bytes");
        assert_eq!(&db, b"prior-bytes");
    }
    println!(
        "k1fs: power cut at every write of cross-dir rename keeps old tree: ok ({xwrites} cuts)"
    );

    // 25. Multi-page directory: >1 page of entries (>4000 B of records) must
    //     all resolve via lookup() and survive remount.
    K1fs::mkfs(&mut disk, blocks).expect("mkfs for multipage dir");
    let mut fs = K1fs::mount(&mut disk, blocks).expect("mount for multipage dir");
    fs.init_root(&mut disk).expect("init root");
    fs.mkdir(&mut disk, "/many").expect("mkdir many");
    for i in 0..110u32 {
        let path = format!("/many/entry-long-utf8-name-{i:03}.txt");
        fs.create_file(&mut disk, &path, format!("v{i}").as_bytes())
            .expect("create many entry");
    }
    let fs = K1fs::mount(&mut disk, blocks).expect("remount multipage dir");
    let many = fs.lookup(&mut disk, "/many").expect("lookup /many");
    assert!(many.dir_pages >= 2, "must span at least two dir pages");
    let last = fs
        .lookup(&mut disk, "/many/entry-long-utf8-name-109.txt")
        .expect("lookup entry on page 2+");
    let mut vbuf = [0u8; 4];
    fs.read_file(&mut disk, &last, 0, &mut vbuf)
        .expect("read last entry");
    assert_eq!(&vbuf, b"v109");
    println!(
        "k1fs: multi-page directory lookup ({} pages, 110 entries): ok",
        many.dir_pages
    );

    // 26. The native WARP store on K1FS: long versioned names under
    //     /warp/store, a staged record under /warp/staging, the live one under
    //     /warp/active and the previous one under /warp/prev. Activation is a
    //     single atomic cross-directory rename.
    K1fs::mkfs(&mut disk, blocks).expect("mkfs for warp store");
    let mut fs = K1fs::mount(&mut disk, blocks).expect("mount for warp store");
    fs.init_root(&mut disk).expect("warp root");
    for dir in [
        "/warp",
        "/warp/store",
        "/warp/staging",
        "/warp/active",
        "/warp/prev",
    ] {
        fs.mkdir(&mut disk, dir).expect("mkdir warp layout");
    }
    warp_install(&mut fs, &mut disk, WARP_V1).expect("install 1.0.0");
    warp_activate(&mut fs, &mut disk, WARP_V1).expect("activate 1.0.0");
    assert_eq!(
        warp_read(&fs, &mut disk, WARP_ACTIVE).expect("active 1.0.0"),
        warp_record(WARP_V1)
    );
    assert!(
        warp_read(&fs, &mut disk, WARP_NEXT).is_none(),
        "activation must consume the staged record"
    );
    assert!(
        warp_read(&fs, &mut disk, "/warp/store/k1k-demo-1.0.0/manifest.json").is_some(),
        "the long-named store manifest must resolve"
    );
    warp_upgrade(&mut fs, &mut disk, WARP_V2).expect("upgrade to 2.0.0");
    assert_eq!(
        warp_read(&fs, &mut disk, WARP_ACTIVE).expect("active 2.0.0"),
        warp_record(WARP_V2)
    );
    assert_eq!(
        warp_read(&fs, &mut disk, WARP_PREV).expect("prev holds 1.0.0"),
        warp_record(WARP_V1)
    );
    warp_activate(&mut fs, &mut disk, WARP_V1).expect("rollback to 1.0.0");
    assert_eq!(
        warp_read(&fs, &mut disk, WARP_ACTIVE).expect("rolled back"),
        warp_record(WARP_V1)
    );
    warp_activate(&mut fs, &mut disk, WARP_V2).expect("re-activate 2.0.0");
    let remounted = K1fs::mount(&mut disk, blocks).expect("remount warp store");
    assert_eq!(
        warp_read(&remounted, &mut disk, WARP_ACTIVE).expect("active survives remount"),
        warp_record(WARP_V2)
    );
    println!("k1fs: warp store install/activate/upgrade/rollback lifecycle: ok");

    // 27. Power cut at every single block write of an atomic upgrade
    //     (1.0.0 -> 2.0.0) and of an atomic rollback (2.0.0 -> 1.0.0): after
    //     each cut the volume remounts with a clean scan and the active record
    //     is always one whole version.
    K1fs::mkfs(&mut disk, blocks).expect("mkfs for warp crash");
    let mut fs = K1fs::mount(&mut disk, blocks).expect("mount for warp crash");
    fs.init_root(&mut disk).expect("warp crash root");
    for dir in [
        "/warp",
        "/warp/store",
        "/warp/staging",
        "/warp/active",
        "/warp/prev",
    ] {
        fs.mkdir(&mut disk, dir).expect("mkdir warp crash layout");
    }
    warp_install(&mut fs, &mut disk, WARP_V1).expect("crash install 1.0.0");
    warp_activate(&mut fs, &mut disk, WARP_V1).expect("crash activate 1.0.0");
    disk.0
        .seek(SeekFrom::Start(0))
        .expect("rewind for upgrade snapshot");
    let mut snap3 = Vec::new();
    disk.0.read_to_end(&mut snap3).expect("upgrade snapshot");

    let up_writes = {
        let mut cd = CountingDisk {
            file: restore(&image, &snap3),
            writes: 0,
        };
        let mut fs = K1fs::mount(&mut cd, blocks).expect("counting upgrade mount");
        warp_upgrade(&mut fs, &mut cd, WARP_V2).expect("counting upgrade");
        cd.writes
    };
    for cut in 0..up_writes {
        let mut fd = FaultDisk {
            file: restore(&image, &snap3),
            cut,
        };
        let mut fs = K1fs::mount(&mut fd, blocks).expect("fault upgrade mount");
        let _ = warp_upgrade(&mut fs, &mut fd, WARP_V2);
        warp_check(&image, blocks);
    }
    println!(
        "k1fs: power cut at every write of a warp upgrade keeps one whole version: ok ({up_writes} cuts)"
    );

    let mut fs = K1fs::mount(&mut disk, blocks).expect("mount before rollback crash");
    warp_install(&mut fs, &mut disk, WARP_V2).expect("install 2.0.0");
    warp_activate(&mut fs, &mut disk, WARP_V2).expect("activate 2.0.0");
    disk.0
        .seek(SeekFrom::Start(0))
        .expect("rewind for rollback snapshot");
    let mut snap4 = Vec::new();
    disk.0.read_to_end(&mut snap4).expect("rollback snapshot");

    let rb_writes = {
        let mut cd = CountingDisk {
            file: restore(&image, &snap4),
            writes: 0,
        };
        let mut fs = K1fs::mount(&mut cd, blocks).expect("counting rollback mount");
        warp_activate(&mut fs, &mut cd, WARP_V1).expect("counting rollback");
        cd.writes
    };
    for cut in 0..rb_writes {
        let mut fd = FaultDisk {
            file: restore(&image, &snap4),
            cut,
        };
        let mut fs = K1fs::mount(&mut fd, blocks).expect("fault rollback mount");
        let _ = warp_activate(&mut fs, &mut fd, WARP_V1);
        warp_check(&image, blocks);
    }
    println!(
        "k1fs: power cut at every write of a warp rollback keeps one whole version: ok ({rb_writes} cuts)"
    );

    crypt_volume(&image, blocks);
    volume_lifecycle(&image, blocks);
    println!("k1fs: all superblock, allocator, metadata and mutation checks passed");
}

/// A disk that dies after `cut` writes: power cuts at a chosen point of a
/// commit. Flush models the barrier as atomic - it either completes (making
/// everything before it durable) or the machine is off, and cutting the
/// writes before the barrier is already covered by cutting them directly.
/// Reads still answer: a power cut stops writes, it does not erase the disk.
struct FaultDisk {
    file: std::fs::File,
    cut: usize,
}

impl fat::BlockDevice for FaultDisk {
    fn read(&mut self, lba: u64, count: usize, out: &mut [u8]) -> Result<(), ()> {
        let bytes = count.checked_mul(512).ok_or(())?;
        if out.len() < bytes {
            return Err(());
        }
        self.file
            .seek(SeekFrom::Start(lba.checked_mul(512).ok_or(())?))
            .map_err(|_| ())?;
        self.file.read_exact(&mut out[..bytes]).map_err(|_| ())
    }

    fn write(&mut self, lba: u64, count: usize, data: &[u8]) -> Result<(), ()> {
        if self.cut == 0 {
            return Err(());
        }
        self.cut -= 1;
        let bytes = count.checked_mul(512).ok_or(())?;
        if data.len() < bytes {
            return Err(());
        }
        self.file
            .seek(SeekFrom::Start(lba.checked_mul(512).ok_or(())?))
            .map_err(|_| ())?;
        self.file.write_all(&data[..bytes]).map_err(|_| ())
    }

    fn flush(&mut self) -> Result<(), ()> {
        Ok(())
    }
}

/// Counts writes without ever failing them.
struct CountingDisk {
    file: std::fs::File,
    writes: usize,
}

impl fat::BlockDevice for CountingDisk {
    fn read(&mut self, lba: u64, count: usize, out: &mut [u8]) -> Result<(), ()> {
        let bytes = count.checked_mul(512).ok_or(())?;
        if out.len() < bytes {
            return Err(());
        }
        self.file
            .seek(SeekFrom::Start(lba.checked_mul(512).ok_or(())?))
            .map_err(|_| ())?;
        self.file.read_exact(&mut out[..bytes]).map_err(|_| ())
    }

    fn write(&mut self, lba: u64, count: usize, data: &[u8]) -> Result<(), ()> {
        let bytes = count.checked_mul(512).ok_or(())?;
        if data.len() < bytes {
            return Err(());
        }
        self.file
            .seek(SeekFrom::Start(lba.checked_mul(512).ok_or(())?))
            .map_err(|_| ())?;
        self.file.write_all(&data[..bytes]).map_err(|_| ())?;
        self.writes += 1;
        Ok(())
    }

    fn flush(&mut self) -> Result<(), ()> {
        Ok(())
    }
}

/// Restore the image from a snapshot taken before the mutation under test.
fn restore(image: &str, snapshot: &[u8]) -> std::fs::File {
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(image)
        .expect("reopen image");
    file.seek(SeekFrom::Start(0)).expect("rewind");
    file.write_all(snapshot).expect("restore snapshot");
    file.set_len(snapshot.len() as u64).expect("truncate");
    file.seek(SeekFrom::Start(0)).expect("rewind 2");
    file
}

/// The old tree, exactly as before the mutation, must mount and answer after
/// a power cut at any point of the commit.
fn expect_old_state(image: &str, blocks: u64, generation: u64) {
    let mut disk = Disk(
        OpenOptions::new()
            .read(true)
            .write(true)
            .open(image)
            .expect("open for check"),
    );
    let fs = K1fs::mount(&mut disk, blocks).expect("mount after power cut");
    assert_eq!(
        fs.sb.generation, generation,
        "no cut may bump the generation"
    );
    let f = fs.lookup(&mut disk, "/A.TXT").expect("old file resolves");
    let mut buf = [0u8; 3];
    fs.read_file(&mut disk, &f, 0, &mut buf)
        .expect("read old file");
    assert_eq!(&buf, b"old", "old content intact");
    let doc = fs.lookup(&mut disk, "/DOC").expect("old dir resolves");
    assert!(
        fs.list_dir(&mut disk, &doc)
            .expect("list old dir")
            .is_empty()
    );
    assert!(
        matches!(fs.lookup(&mut disk, "/DOC/B.TXT"), Err(K1fsErr::NoEnt)),
        "the new name must not exist after any cut"
    );
}

fn hex(s: &str) -> Vec<u8> {
    s.split_whitespace()
        .collect::<String>()
        .as_bytes()
        .chunks_exact(2)
        .map(|p| u8::from_str_radix(std::str::from_utf8(p).unwrap(), 16).unwrap())
        .collect()
}
fn crypt_vectors() {
    use k1fs::crypt::*;
    assert_eq!(
        blake2b(b"abc", 64),
        hex(
            "ba80a53f981c4d0d6a2797b69f12f6e94c212f14685ac4b74b12bb6fdbffa2d17d87c5392aab792dc252d5de4533cc9518d38aa8dbf1925ab92386edd4009923"
        )
    );
    assert_eq!(
        argon2id(
            &[1; 32],
            &[2; 16],
            KdfParams {
                m_kib: 32,
                t_cost: 3,
                lanes: 4
            },
            &[3; 8],
            &[4; 12]
        )
        .unwrap()
        .as_slice(),
        hex("0d640df58d78766c08c037a34a8b53c9d01ef0452d75b65eb52520e96b01e659")
    );
    let key: [u8; 32] = hex("808182838485868788898a8b8c8d8e8f909192939495969798999a9b9c9d9e9f")
        .try_into()
        .unwrap();
    let nonce: [u8; 12] = hex("070000004041424344454647").try_into().unwrap();
    let aad = hex("50515253c0c1c2c3c4c5c6c7");
    let plaintext=b"Ladies and Gentlemen of the class of '99: If I could offer you only one tip for the future, sunscreen would be it.";
    let mut data = plaintext.to_vec();
    let tag = seal(&key, &nonce, &aad, &mut data);
    assert_eq!(
        data,
        hex(
            "d31a8d34648e60db7b86afbc53ef7ec2 a4aded51296e08fea9e2b5a736ee62d6 3dbea45e8ca9671282fafb69da92728b 1a71de0a9e060b2905d6a5b67ecd3b36 92ddbd7f2d778b8c9803aee328091b58 fab324e4fad675945585808b4831d7bc 3ff4def08e4b7a9de576d26586cec64b 6116"
        )
    );
    assert_eq!(tag.as_slice(), hex("1ae10b594f09e26a7e902ecbd0600691"));
    open(&key, &nonce, &aad, &mut data, &tag).unwrap();
    assert_eq!(data, plaintext);
    println!("k1fs-crypt: RFC 7693/9106/8439 vectors: ok");
}

fn crypt_volume(image: &str, physical: u64) {
    use fat::BlockDevice;
    use k1fs::crypt::{CryptDisk, KdfParams};
    let params = KdfParams {
        m_kib: 256,
        t_cost: 2,
        lanes: 1,
    };
    let password = b"test owner passphrase";
    let seed = core::array::from_fn(|i| i as u8);
    let fresh = || Disk(restore(image, &vec![0; physical as usize * BLOCK]));
    let mut disk = CryptDisk::format(fresh(), physical, password, &seed, params).unwrap();
    let blocks = disk.blocks();
    K1fs::mkfs(&mut disk, blocks).unwrap();
    let mut fs = K1fs::mount(&mut disk, blocks).unwrap();
    fs.init_root(&mut disk).unwrap();
    for dir in [
        "/warp",
        "/warp/store",
        "/warp/staging",
        "/warp/active",
        "/warp/prev",
    ] {
        fs.mkdir(&mut disk, dir).unwrap();
    }
    warp_install(&mut fs, &mut disk, WARP_V1).unwrap();
    warp_activate(&mut fs, &mut disk, WARP_V1).unwrap();
    let name = "/warp/store/secret-package.bin";
    let payload = b"private payload in encrypted extents".repeat(300);
    fs.create_file(&mut disk, name, &payload).unwrap();
    let slot = disk
        .add_passphrase(b"second password", &[77; 28], params)
        .unwrap();
    assert_eq!(slot, 1);
    let mut disk = CryptDisk::unlock(disk.lock(), b"second password").unwrap();
    disk.remove_slot(slot).unwrap();
    assert!(disk.remove_slot(0).is_err());
    drop(disk.lock());
    let snapshot = std::fs::read(image).unwrap();
    assert!(
        !snapshot
            .windows(b"secret-package.bin".len())
            .any(|w| w == b"secret-package.bin")
    );
    assert!(
        !snapshot
            .windows(b"private payload in encrypted extents".len())
            .any(|w| w == b"private payload in encrypted extents")
    );
    assert!(CryptDisk::unlock(Disk(restore(image, &snapshot)), b"wrong").is_err());
    assert!(CryptDisk::unlock(Disk(restore(image, &snapshot)), b"second password").is_err());
    let check = |disk: &mut CryptDisk<Disk>| {
        let fs = K1fs::mount(disk, blocks).unwrap();
        let inode = fs.lookup(disk, name).unwrap();
        let mut read = vec![0; payload.len()];
        assert_eq!(
            fs.read_file(disk, &inode, 0, &mut read).unwrap(),
            payload.len()
        );
        assert_eq!(read, payload);
        assert_eq!(
            warp_read(&fs, disk, WARP_ACTIVE).unwrap(),
            warp_record(WARP_V1)
        );
        fs
    };
    let mut disk = CryptDisk::unlock(Disk(restore(image, &snapshot)), password).unwrap();
    check(&mut disk);
    let start = (1 + blocks.div_ceil(128)) as usize * BLOCK;
    for offset in [start, BLOCK + 12, BLOCK + 28] {
        let mut damaged = snapshot.clone();
        damaged[offset] ^= 1;
        let mut disk = CryptDisk::unlock(Disk(restore(image, &damaged)), password).unwrap();
        assert!(disk.read(0, 8, &mut [0; BLOCK]).is_err());
    }
    let mut damaged = snapshot.clone();
    damaged[24] ^= 1;
    assert!(CryptDisk::unlock(Disk(restore(image, &damaged)), password).is_err());
    let mut damaged = snapshot.clone();
    damaged[start..start + BLOCK].copy_from_slice(&snapshot[start + BLOCK..start + 2 * BLOCK]);
    let mut disk = CryptDisk::unlock(Disk(restore(image, &damaged)), password).unwrap();
    assert!(disk.read(0, 8, &mut [0; BLOCK]).is_err());
    let writes = {
        let mut disk = CryptDisk::unlock(
            CountingDisk {
                file: restore(image, &snapshot),
                writes: 0,
            },
            password,
        )
        .unwrap();
        let mut fs = K1fs::mount(&mut disk, blocks).unwrap();
        fs.create_file(&mut disk, "/new-file", b"new data").unwrap();
        disk.lock().writes
    };
    for cut in 0..writes {
        let mut disk = CryptDisk::unlock(
            FaultDisk {
                file: restore(image, &snapshot),
                cut,
            },
            password,
        )
        .unwrap();
        let mut fs = K1fs::mount(&mut disk, blocks).unwrap();
        assert!(fs.create_file(&mut disk, "/new-file", b"new data").is_err());
        drop(disk.lock());
        let mut disk = CryptDisk::unlock(
            Disk(
                OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(image)
                    .unwrap(),
            ),
            password,
        )
        .unwrap();
        let fs = check(&mut disk);
        assert!(matches!(
            fs.lookup(&mut disk, "/new-file"),
            Err(K1fsErr::NoEnt)
        ));
    }
    println!("k1fs-crypt: slots, mount, ciphertext, tamper, power cuts: ok ({writes} cuts)");
}

fn volume_lifecycle(image: &str, physical: u64) {
    use fsproto::*;
    use k1fs::crypt::{CryptDisk, KdfParams};
    use k1fs_volume::K1fsVolume;

    use std::sync::atomic::{AtomicUsize, Ordering};
    static RNG_CALLS: AtomicUsize = AtomicUsize::new(0);

    fn rng(bytes: &mut [u8]) -> Result<(), ()> {
        RNG_CALLS.fetch_add(1, Ordering::Relaxed);
        bytes.fill(42);
        Ok(())
    }

    let fresh = || Disk(restore(image, &vec![0; physical as usize * BLOCK]));
    let mut disk = fresh();
    K1fs::mkfs(&mut disk, physical).unwrap();
    let mut volume = K1fsVolume::detect(disk, physical).unwrap();
    assert_eq!(volume.status(), (CRYPT_PLAIN, 0));
    let (fs, dev) = volume.mounted().unwrap();
    fs.create_file(dev, "/plain", b"plain data").unwrap();
    assert_eq!(fs.lookup(dev, "/plain").unwrap().size, 10);
    assert_eq!(volume.lock(), Err(INVAL));
    let mut rejected = *b"unused";
    assert_eq!(volume.unlock(&mut rejected, rng), Err(INVAL));
    assert_eq!(rejected, [0; 6]);
    drop(volume);

    let password = b"volume lifecycle";
    let mut disk = CryptDisk::format(
        fresh(),
        physical,
        password,
        &[31; 76],
        KdfParams {
            m_kib: 256,
            t_cost: 2,
            lanes: 1,
        },
    )
    .unwrap();
    let blocks = disk.blocks();
    K1fs::mkfs(&mut disk, blocks).unwrap();
    let mut disk = disk.lock();
    assert!(disk.read_block(0).starts_with(k1fs::crypt::MAGIC));
    let mut volume = K1fsVolume::detect(disk, physical).unwrap();
    assert_eq!(volume.status(), (CRYPT_LOCKED, 1));
    assert_eq!(volume.mounted().err(), Some(STATUS_LOCKED)); // read / create gate
    let mut wrong = *b"wrong";
    assert_eq!(volume.unlock(&mut wrong, rng), Err(EACCES));
    assert_eq!(wrong, [0; 5]);
    assert_eq!(volume.status(), (CRYPT_LOCKED, 1));
    assert_eq!(volume.mounted().err(), Some(STATUS_LOCKED));
    let mut pass = *password;
    volume.unlock(&mut pass, rng).unwrap();
    assert_eq!(pass, [0; 16]);
    assert_eq!(volume.status(), (CRYPT_UNLOCKED, 1));
    let payload = vec![0x7d; 9000];
    let (fs, dev) = volume.mounted().unwrap();
    let generation = fs.sb.generation;
    fs.create_file(dev, "/secret", &payload).unwrap();
    assert!(fs.sb.generation > generation);
    assert!(RNG_CALLS.load(Ordering::Relaxed) > 0);
    let inode = fs.lookup(dev, "/secret").unwrap();
    let mut out = vec![0; payload.len()];
    assert_eq!(
        fs.read_file(dev, &inode, 0, &mut out).unwrap(),
        payload.len()
    );
    assert_eq!(out, payload);
    volume.lock().unwrap();
    assert_eq!(volume.status(), (CRYPT_LOCKED, 1));
    assert_eq!(volume.mounted().err(), Some(STATUS_LOCKED));
    volume.lock().unwrap();
    let mut pass = *password;
    volume.unlock(&mut pass, rng).unwrap();
    assert_eq!(pass, [0; 16]);
    let (fs, dev) = volume.mounted().unwrap();
    let inode = fs.lookup(dev, "/secret").unwrap();
    out.fill(0);
    assert_eq!(
        fs.read_file(dev, &inode, 0, &mut out).unwrap(),
        payload.len()
    );
    assert_eq!(out, payload);
    volume.lock().unwrap();
    drop(volume);

    // A recognized but invalid encrypted header remains locked. A retry
    // must not fall through to plain K1FS or drop the underlying device.
    let mut disk = fresh();
    let mut raw = [0; BLOCK];
    raw[..4].copy_from_slice(b"K1CR");
    disk.write_block(0, &raw);
    let mut volume = K1fsVolume::detect(disk, physical).unwrap();
    assert_eq!(volume.status(), (CRYPT_LOCKED, 0));
    let mut pass = *password;
    assert_eq!(volume.unlock(&mut pass, rng), Err(EACCES));
    assert_eq!(pass, [0; 16]);
    assert_eq!(volume.mounted().err(), Some(STATUS_LOCKED));
    println!(
        "k1fs-volume: plain, locked, wrong password, unlock, commit, lock, DEK wipe, remount: ok"
    );
}
