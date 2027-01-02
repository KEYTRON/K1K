//! Shared mount lifecycle for the ring-3 K1FS service and host tests.
use crate::fat::BlockDevice;
use crate::fsproto::*;
use crate::k1fs::{BLOCK, K1fs, K1fsErr, ROOT_NONE, SECTORS_PER_BLOCK, crypt};

enum Device<D: BlockDevice> {
    Plain(D),
    Locked(D, u64),
    Unlocked(crypt::CryptDisk<D>),
}

impl<D: BlockDevice> BlockDevice for Device<D> {
    fn read(&mut self, lba: u64, count: usize, out: &mut [u8]) -> Result<(), ()> {
        match self {
            Self::Plain(dev) => dev.read(lba, count, out),
            Self::Unlocked(dev) => dev.read(lba, count, out),
            Self::Locked(..) => Err(()),
        }
    }

    fn write(&mut self, lba: u64, count: usize, data: &[u8]) -> Result<(), ()> {
        match self {
            Self::Plain(dev) => dev.write(lba, count, data),
            Self::Unlocked(dev) => dev.write(lba, count, data),
            Self::Locked(..) => Err(()),
        }
    }

    fn flush(&mut self) -> Result<(), ()> {
        match self {
            Self::Plain(dev) => dev.flush(),
            Self::Unlocked(dev) => dev.flush(),
            Self::Locked(..) => Err(()),
        }
    }
}

pub struct K1fsVolume<D: BlockDevice> {
    device: Option<Device<D>>,
    fs: Option<K1fs>,
    physical_blocks: u64,
}

fn mount(dev: &mut impl BlockDevice, blocks: u64) -> Result<K1fs, K1fsErr> {
    let mut fs = K1fs::mount(dev, blocks)?;
    if fs.sb.root_block == ROOT_NONE {
        fs.init_root(dev)?;
    }
    Ok(fs)
}

impl<D: BlockDevice> K1fsVolume<D> {
    pub fn detect(mut dev: D, physical_blocks: u64) -> Result<Self, K1fsErr> {
        let mut raw = [0; BLOCK];
        // Let normal A/B mounting recover even if block zero is unreadable.
        let encrypted = dev.read(0, SECTORS_PER_BLOCK as usize, &mut raw).is_ok()
            && (raw.starts_with(crypt::MAGIC) || raw.starts_with(b"K1CR"));
        let (device, fs) = if encrypted {
            let slots = crypt::CryptHeader::read(&mut dev)
                .map(|header| header.active_slots())
                .unwrap_or(0);
            (Device::Locked(dev, slots), None)
        } else {
            let fs = mount(&mut dev, physical_blocks)?;
            (Device::Plain(dev), Some(fs))
        };
        Ok(Self {
            device: Some(device),
            fs,
            physical_blocks,
        })
    }

    pub fn status(&self) -> (u64, u64) {
        match self.device.as_ref().unwrap() {
            Device::Plain(_) => (CRYPT_PLAIN, 0),
            Device::Locked(_, slots) => (CRYPT_LOCKED, *slots),
            Device::Unlocked(dev) => (CRYPT_UNLOCKED, dev.active_slots()),
        }
    }

    pub fn mounted(&mut self) -> Result<(&mut K1fs, &mut impl BlockDevice), u64> {
        let fs = self.fs.as_mut().ok_or(STATUS_LOCKED)?;
        Ok((fs, self.device.as_mut().unwrap()))
    }

    /// Consume the password bytes on every outcome, before mounting.
    pub fn unlock(
        &mut self,
        password: &mut [u8],
        rng: fn(&mut [u8]) -> Result<(), ()>,
    ) -> Result<(), u64> {
        let device = self.device.take().unwrap();
        let Device::Locked(dev, slots) = device else {
            self.device = Some(device);
            wipe_password(password);
            return Err(INVAL);
        };
        let result = crypt::CryptDisk::unlock_recover(dev, password, Some(rng));
        wipe_password(password);
        let mut disk = match result {
            Ok(disk) => disk,
            Err(dev) => {
                self.device = Some(Device::Locked(dev, slots));
                return Err(EACCES);
            }
        };
        let blocks = disk.blocks();
        let result = if 1 + blocks.div_ceil(128) + blocks <= self.physical_blocks {
            mount(&mut disk, blocks)
        } else {
            Err(K1fsErr::Inval)
        };
        match result {
            Ok(fs) => {
                self.device = Some(Device::Unlocked(disk));
                self.fs = Some(fs);
                Ok(())
            }
            Err(_) => {
                self.device = Some(Device::Locked(disk.lock(), slots));
                Err(IO)
            }
        }
    }

    pub fn lock(&mut self) -> Result<(), u64> {
        match self.device.as_mut().unwrap() {
            Device::Plain(_) => return Err(INVAL),
            Device::Locked(..) => return Ok(()),
            Device::Unlocked(disk) => disk.flush().map_err(|_| IO)?,
        }
        // Each K1FS mutation commits synchronously. After flush, release the
        // mounted metadata and zero the DEK before returning to Locked.
        self.fs = None;
        let Some(Device::Unlocked(disk)) = self.device.take() else {
            unreachable!()
        };
        let slots = disk.active_slots();
        self.device = Some(Device::Locked(disk.lock(), slots));
        Ok(())
    }
}
