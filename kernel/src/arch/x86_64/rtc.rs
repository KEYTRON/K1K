//! CMOS RTC wall clock.
//!
//! The RTC is read once during boot. After that the monotonic clock supplies
//! the sub-second and elapsed-time part, so reading the wall clock never touches
//! the CMOS ports from a syscall or an interrupt.

use core::sync::atomic::{AtomicU64, Ordering};
use x86_64::instructions::port::Port;

use super::interrupts;
use crate::klog;

pub static BOOT_EPOCH_SECS: AtomicU64 = AtomicU64::new(0);

const CMOS_INDEX: u16 = 0x70;
const CMOS_DATA: u16 = 0x71;
const STATUS_A: u8 = 0x0A;
const STATUS_B: u8 = 0x0B;
const UIP: u8 = 1 << 7;
const UIP_POLLS: usize = 100_000;
const READ_ATTEMPTS: usize = 16;

#[derive(Clone, Copy)]
struct RtcTime {
    year: i32,
    month: u8,
    day: u8,
    hour: u8,
    minute: u8,
    second: u8,
}

fn cmos_read(register: u8) -> u8 {
    unsafe {
        let mut index = Port::<u8>::new(CMOS_INDEX);
        let mut data = Port::<u8>::new(CMOS_DATA);
        // Keep the NMI bit clear and select only the CMOS register number.
        index.write(register & 0x7F);
        data.read()
    }
}

/// Read one snapshot after the update-in-progress bit clears. A bounded wait
/// keeps a missing or broken RTC from hanging the entire boot.
fn read_snapshot() -> Option<[u8; 8]> {
    for _ in 0..UIP_POLLS {
        if cmos_read(STATUS_A) & UIP == 0 {
            return Some([
                cmos_read(0x00), // seconds
                cmos_read(0x02), // minutes
                cmos_read(0x04), // hours (bit 7 is PM in 12-hour mode)
                cmos_read(0x07), // day
                cmos_read(0x08), // month
                cmos_read(0x09), // year within the century
                cmos_read(0x32), // century, when the chipset provides it
                cmos_read(STATUS_B),
            ]);
        }
        core::hint::spin_loop();
    }
    None
}

/// Two equal consecutive snapshots avoid combining fields from opposite sides
/// of an RTC update. Status B and the century register participate in the
/// comparison because they control how every other field is decoded.
fn read_stable() -> Option<[u8; 8]> {
    let mut previous = read_snapshot()?;
    for _ in 0..READ_ATTEMPTS {
        let current = read_snapshot()?;
        if current == previous {
            return Some(current);
        }
        previous = current;
    }
    None
}

fn from_bcd(value: u8) -> Option<u8> {
    let high = value >> 4;
    let low = value & 0x0F;
    (high <= 9 && low <= 9).then_some(high * 10 + low)
}

fn decode(raw: [u8; 8]) -> Option<RtcTime> {
    let status_b = raw[7];
    let binary = status_b & (1 << 2) != 0;
    let convert = |value: u8| {
        if binary { Some(value) } else { from_bcd(value) }
    };

    let second = convert(raw[0])?;
    let minute = convert(raw[1])?;
    let pm = raw[2] & (1 << 7) != 0;
    let mut hour = convert(raw[2] & 0x7F)?;
    let day = convert(raw[3])?;
    let month = convert(raw[4])?;
    let year = convert(raw[5])?;
    if year > 99 {
        return None;
    }

    // Status B bit 1 clear selects 12-hour mode. 12 AM is 00:00 and 12 PM is
    // 12:00; the other PM hours need twelve added.
    if status_b & (1 << 1) == 0 {
        if hour == 0 || hour > 12 {
            return None;
        }
        hour %= 12;
        if pm {
            hour += 12;
        }
    }

    let century = if raw[6] == 0 {
        20
    } else {
        match convert(raw[6]) {
            Some(value) if (19..=21).contains(&value) => value,
            _ => 20,
        }
    };

    Some(RtcTime {
        year: i32::from(century) * 100 + i32::from(year),
        month,
        day,
        hour,
        minute,
        second,
    })
}

const fn is_leap_year(year: i32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

const fn days_in_month(year: i32, month: u8) -> u8 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(year) => 29,
        2 => 28,
        _ => 0,
    }
}

/// Days since 1970-01-01, using the proleptic Gregorian calendar.
fn days_from_civil(year: i32, month: u8, day: u8) -> i64 {
    let mut y = i64::from(year);
    let m = i64::from(month);
    let d = i64::from(day);
    if month <= 2 {
        y -= 1;
    }
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let shifted_month = m + if m > 2 { -3 } else { 9 };
    let doy = (153 * shifted_month + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

impl RtcTime {
    fn epoch_secs(self) -> Option<u64> {
        if self.month == 0
            || self.month > 12
            || self.day == 0
            || self.day > days_in_month(self.year, self.month)
            || self.hour > 23
            || self.minute > 59
            || self.second > 59
        {
            return None;
        }
        let seconds = days_from_civil(self.year, self.month, self.day) * 86_400
            + i64::from(self.hour) * 3_600
            + i64::from(self.minute) * 60
            + i64::from(self.second);
        (seconds >= 0).then_some(seconds as u64)
    }
}

/// Latch the RTC at boot and report it on the serial console.
pub fn init() {
    let Some(time) = read_stable().and_then(decode) else {
        klog!("rtc", "CMOS clock unavailable or unstable");
        return;
    };
    let Some(epoch) = time.epoch_secs() else {
        klog!(
            "rtc",
            "invalid CMOS date {:04}-{:02}-{:02}",
            time.year,
            time.month,
            time.day
        );
        return;
    };
    BOOT_EPOCH_SECS.store(epoch, Ordering::Release);
    klog!(
        "rtc",
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02} UTC (epoch {})",
        time.year,
        time.month,
        time.day,
        time.hour,
        time.minute,
        time.second,
        epoch
    );
}

/// Current UTC Unix timestamp in seconds.
pub fn now_secs() -> u64 {
    BOOT_EPOCH_SECS.load(Ordering::Acquire) + interrupts::uptime_ms() / 1_000
}
