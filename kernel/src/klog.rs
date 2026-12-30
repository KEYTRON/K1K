//! Best-effort kernel log retained even when no serial reader is attached.

use spin::Mutex;

pub const CAPACITY: usize = 32 * 1024;

struct Ring {
    bytes: [u8; CAPACITY],
    next: usize,
    len: usize,
}

static LOG: Mutex<Ring> = Mutex::new(Ring {
    bytes: [0; CAPACITY],
    next: 0,
    len: 0,
});

/// Record serial output, dropping bytes if the log is already locked (e.g.
/// during a recursive panic). Serial output must always be able to proceed.
pub fn push_bytes(bytes: &[u8]) {
    crate::arch::without_interrupts(|| {
        if let Some(mut log) = LOG.try_lock() {
            for &byte in bytes {
                let next = log.next;
                log.bytes[next] = byte;
                log.next = (next + 1) % CAPACITY;
                log.len = (log.len + 1).min(CAPACITY);
            }
        }
    });
}

/// Copy the most recent bytes in chronological order into a kernel buffer.
pub fn read_tail(out: &mut [u8]) -> usize {
    crate::arch::without_interrupts(|| {
        let log = LOG.lock();
        let count = out.len().min(log.len);
        let start = (log.next + CAPACITY - count) % CAPACITY;
        let first = count.min(CAPACITY - start);
        out[..first].copy_from_slice(&log.bytes[start..start + first]);
        out[first..count].copy_from_slice(&log.bytes[..count - first]);
        count
    })
}
