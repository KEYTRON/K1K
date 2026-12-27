//! Kernel random bytes from RDRAND, with an explicit non-hardware fallback.

use core::arch::asm;
use core::arch::x86_64::__cpuid;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use super::{clock, interrupts, rtc};
use crate::klog;

static RDRAND_SUPPORTED: AtomicBool = AtomicBool::new(false);
static FALLBACK_SEQUENCE: AtomicU64 = AtomicU64::new(0);

const RDRAND_RETRIES: usize = 16;
const SPLITMIX_GAMMA: u64 = 0x9E37_79B9_7F4A_7C15;

/// Detect RDRAND once, while the boot CPU is initializing the platform.
pub fn init() {
    let supported = __cpuid(1).ecx & (1 << 30) != 0;
    RDRAND_SUPPORTED.store(supported, Ordering::Release);
    if supported {
        klog!("rng", "source: RDRAND");
    } else {
        klog!("rng", "source: fallback (TSC+RTC mix)");
    }
}

/// Execute RDRAND once. The carry flag, rather than the destination value,
/// reports whether the hardware produced entropy.
fn rdrand64() -> Option<u64> {
    let value: u64;
    let carry: u8;
    unsafe {
        asm!(
            "rdrand {value}",
            "setc {carry}",
            value = out(reg) value,
            carry = out(reg_byte) carry,
            options(nomem, nostack),
        );
    }
    (carry != 0).then_some(value)
}

fn hardware_word() -> Option<u64> {
    for _ in 0..RDRAND_RETRIES {
        if let Some(value) = rdrand64() {
            return Some(value);
        }
        core::hint::spin_loop();
    }
    None
}

fn splitmix64(seed: u64) -> u64 {
    let mut z = seed.wrapping_add(SPLITMIX_GAMMA);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// Last-resort output for a CPU without RDRAND or a transient RDRAND failure.
/// The changing TSC, monotonic time, RTC and atomic sequence all feed the seed;
/// this keeps the fallback functional, but it is not a hardware entropy source.
fn fallback_word() -> u64 {
    let sequence = FALLBACK_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let seed = clock::rdtsc()
        .wrapping_add(interrupts::uptime_ns().rotate_left(17))
        .wrapping_add(rtc::now_secs().rotate_left(31))
        .wrapping_add(sequence.wrapping_mul(SPLITMIX_GAMMA));
    splitmix64(seed)
}

/// Fill the entire buffer, using little-endian words so tails need no special
/// case. Every hardware word gets sixteen attempts before the fallback is used.
pub fn fill_bytes(out: &mut [u8]) {
    let hardware = RDRAND_SUPPORTED.load(Ordering::Acquire);
    for chunk in out.chunks_mut(8) {
        let word = if hardware {
            hardware_word().unwrap_or_else(fallback_word)
        } else {
            fallback_word()
        };
        let bytes = word.to_le_bytes();
        chunk.copy_from_slice(&bytes[..chunk.len()]);
    }
}
