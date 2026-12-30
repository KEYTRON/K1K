// Host utility to format and post-boot verify a K1FS disk image using the
// exact same K1FS implementation that runs in ring 3 (`user/svc/fs/src/k1fs.rs`).
//
// Usage:
//   mkfs-k1fs format <k1fs.img>
//   mkfs-k1fs verify <k1fs.img>
//   mkfs-k1fs format-crypt <k1fs.img> <passphrase>
//   mkfs-k1fs verify-crypt <k1fs.img> <passphrase>
extern crate alloc;

#[allow(dead_code)]
#[path = "../user/svc/fs/src/fat.rs"]
mod fat;
#[allow(dead_code)]
#[path = "../user/svc/fs/src/k1fs.rs"]
mod k1fs;

use std::env;
use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom, Write};

use k1fs::{BLOCK, K1fs, K1fsErr};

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

fn expected_payload() -> Vec<u8> {
    let mut buf = vec![0u8; 9000];
    for (i, b) in buf.iter_mut().enumerate() {
        *b = ((i * 37 + 13) & 0xff) as u8;
    }
    buf
}

fn main() {
    let cmd = env::args()
        .nth(1)
        .expect("usage: mkfs-k1fs <format|verify> <img.bin>");
    let path = env::args()
        .nth(2)
        .expect("usage: mkfs-k1fs <format|verify> <img.bin>");
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .expect("open k1fs image");
    let blocks = file.metadata().expect("stat").len() / BLOCK as u64;
    let mut disk = Disk(file);

    match cmd.as_str() {
        "format-crypt" => {
            use k1fs::crypt::{CryptDisk, KdfParams};
            let password = env::args().nth(3).expect("passphrase required");
            let mut entropy = [0; 76];
            std::fs::File::open("/dev/urandom")
                .unwrap()
                .read_exact(&mut entropy)
                .unwrap();
            let result = CryptDisk::format(
                disk,
                blocks,
                password.as_bytes(),
                &entropy,
                KdfParams::default(),
            );
            for byte in &mut entropy {
                unsafe { core::ptr::write_volatile(byte, 0) };
            }
            core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
            let mut encrypted = result.expect("crypt format");
            let blocks = encrypted.blocks();
            K1fs::mkfs(&mut encrypted, blocks).unwrap();
            let mut fs = K1fs::mount(&mut encrypted, blocks).unwrap();
            fs.init_root(&mut encrypted).unwrap();
            fs.create_file(&mut encrypted, "/README.k1fs", b"K1FS encrypted volume\n")
                .unwrap();
            encrypted.lock();
            println!("mkfs-k1fs: format-crypt: ok ({blocks} blocks)");
        }
        "verify-crypt" => {
            let password = env::args().nth(3).expect("passphrase required");
            let mut encrypted =
                k1fs::crypt::CryptDisk::unlock(disk, password.as_bytes()).expect("crypt unlock");
            let blocks = encrypted.blocks();
            let fs = K1fs::mount(&mut encrypted, blocks).unwrap();
            let inode = fs.lookup(&mut encrypted, "/README.k1fs").unwrap();
            let mut buf = vec![0; inode.size as usize];
            fs.read_file(&mut encrypted, &inode, 0, &mut buf).unwrap();
            assert_eq!(buf, b"K1FS encrypted volume\n");
            println!("mkfs-k1fs: verify-crypt: ok");
        }

        "format" => {
            K1fs::mkfs(&mut disk, blocks).expect("k1fs mkfs");
            let mut fs = K1fs::mount(&mut disk, blocks).expect("k1fs mount");
            fs.init_root(&mut disk).expect("k1fs init_root");
            fs.create_file(
                &mut disk,
                "/README.k1fs",
                b"K1FS v1 native crash-safe volume for K1K/K1OS\n",
            )
            .expect("create /README.k1fs");
            println!(
                "mkfs-k1fs: formatted {} ({} blocks, gen {}, {} free)",
                path,
                fs.sb.total_blocks,
                fs.sb.generation,
                fs.free_count()
            );
        }
        "verify" => {
            let fs = K1fs::mount(&mut disk, blocks).expect("remount k1fs after QEMU");
            assert!(
                fs.sb.generation > 3,
                "expected committed mutations from guest, got gen {}",
                fs.sb.generation
            );
            let readme = fs
                .lookup(&mut disk, "/README.k1fs")
                .expect("/README.k1fs must survive");
            let mut rbuf = vec![0u8; readme.size as usize];
            fs.read_file(&mut disk, &readme, 0, &mut rbuf)
                .expect("read /README.k1fs");
            assert!(rbuf.starts_with(b"K1FS v1"));

            let pkg = fs
                .lookup(&mut disk, "/warp/active/k1k-demo-пакет.bin")
                .expect("activated UTF-8 package must survive remount");
            let want = expected_payload();
            assert_eq!(pkg.size, want.len() as u64);
            let mut got = vec![0u8; want.len()];
            let n = fs
                .read_file(&mut disk, &pkg, 0, &mut got)
                .expect("read activated package");
            assert_eq!(n, want.len());
            assert_eq!(got, want, "persisted extent payload mismatch");

            assert!(
                matches!(fs.lookup(&mut disk, "/warp/stage"), Err(K1fsErr::NoEnt)),
                "/warp/stage must stay removed after rmdir"
            );
            // The WARP store the guest built: the 2.0.0 package manifest and
            // the activation record that survived the rollback round-trip.
            let manifest = fs
                .lookup(&mut disk, "/warp/store/k1k-demo-2.0.0/manifest.json")
                .expect("WARP store manifest must survive remount");
            let mut mbuf = vec![0u8; manifest.size as usize];
            fs.read_file(&mut disk, &manifest, 0, &mut mbuf)
                .expect("read store manifest");
            assert!(
                mbuf.windows(14).any(|w| w == b"k1k-demo-2.0.0"),
                "store manifest must name k1k-demo-2.0.0"
            );

            let active = fs
                .lookup(&mut disk, "/warp/active/k1k-demo")
                .expect("WARP activation record must survive remount");
            let mut abuf = vec![0u8; active.size as usize];
            fs.read_file(&mut disk, &active, 0, &mut abuf)
                .expect("read activation record");
            assert!(
                abuf.windows(14).any(|w| w == b"k1k-demo-2.0.0"),
                "active record must name k1k-demo-2.0.0"
            );
            assert!(
                matches!(
                    fs.lookup(&mut disk, "/warp/staging/k1k-demo.next"),
                    Err(K1fsErr::NoEnt)
                ),
                "the staged record must be consumed by activation"
            );

            println!(
                "mkfs-k1fs: verify: ok (slot {}, gen {}, {} free blocks)",
                fs.slot as char,
                fs.sb.generation,
                fs.free_count()
            );
        }
        "verify-warp" => {
            // The native WARP client (user/c/warp) must have left a real
            // extracted 2.0.0 package in the store plus its activation record.
            let fs = K1fs::mount(&mut disk, blocks).expect("k1fs mount");
            let manifest = fs
                .lookup(&mut disk, "/warp/store/k1k-pkg-2.0.0/manifest.json")
                .expect("/warp/store/k1k-pkg-2.0.0/manifest.json must exist");
            let mut mbuf = vec![0u8; manifest.size as usize];
            fs.read_file(&mut disk, &manifest, 0, &mut mbuf)
                .expect("read store manifest");
            assert!(
                mbuf.windows(5).any(|w| w == b"2.0.0"),
                "manifest must name version 2.0.0"
            );

            let hello = fs
                .lookup(&mut disk, "/warp/store/k1k-pkg-2.0.0/files/hello.txt")
                .expect("/warp/store/k1k-pkg-2.0.0/files/hello.txt must exist");
            let mut hbuf = vec![0u8; hello.size as usize];
            fs.read_file(&mut disk, &hello, 0, &mut hbuf)
                .expect("read extracted payload");
            assert_eq!(hbuf, b"hello from k1k-pkg 2.0.0\n");

            let active = fs
                .lookup(&mut disk, "/warp/active/k1k-pkg")
                .expect("/warp/active/k1k-pkg must exist");
            let mut abuf = vec![0u8; active.size as usize];
            fs.read_file(&mut disk, &active, 0, &mut abuf)
                .expect("read activation record");
            assert!(
                abuf.windows(b"k1k-pkg-2.0.0".len())
                    .any(|w| w == b"k1k-pkg-2.0.0"),
                "active record must reference k1k-pkg-2.0.0"
            );

            println!("mkfs-k1fs: verify-warp: ok");
        }
        other => panic!("unknown command: {other}"),
    }
}
