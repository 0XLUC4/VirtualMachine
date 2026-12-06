//! The CMOS: a real-time clock and 128 bytes of battery-backed memory, reached through an
//! index port (0x70) and a data port (0x71). Firmware reads the date and the memory size here.

use std::time::{SystemTime, UNIX_EPOCH};

use crate::bus::Device;

pub struct Cmos {
    index: u8,
    nvram: [u8; 128],
}

const SECONDS: u8 = 0x00;
const MINUTES: u8 = 0x02;
const HOURS: u8 = 0x04;
const WEEKDAY: u8 = 0x06;
const DAY: u8 = 0x07;
const MONTH: u8 = 0x08;
const YEAR: u8 = 0x09;
const STATUS_A: u8 = 0x0A;
const STATUS_B: u8 = 0x0B;
const STATUS_C: u8 = 0x0C;
const STATUS_D: u8 = 0x0D;
const CENTURY: u8 = 0x32;

impl Cmos {
    /// `memory` is the RAM below 4 GB and above it, in bytes, written where BIOSes look,
    /// with the number of processors.
    pub fn new((memory, high): (u64, u64), processors: u32) -> Self {
        let mut nvram = [0u8; 128];
        nvram[STATUS_A as usize] = 0x26; // 32.768 kHz base, 1024 Hz rate.
        nvram[STATUS_B as usize] = 0x02; // 24-hour clock, BCD.
        nvram[STATUS_D as usize] = 0x80; // Battery good.
        // Base memory: 640 KB.
        nvram[0x15] = 0x80;
        nvram[0x16] = 0x02;
        // Memory between 1 MB and 64 MB, in KB.
        let extended_kb = (memory.saturating_sub(1 << 20) >> 10).min(0xFFFF) as u16;
        for offset in [0x17, 0x30] {
            nvram[offset] = extended_kb as u8;
            nvram[offset + 1] = (extended_kb >> 8) as u8;
        }
        // Memory above 16 MB, in 64 KB blocks.
        let above_16mb = (memory.saturating_sub(16 << 20) >> 16).min(0xFFFF) as u16;
        nvram[0x34] = above_16mb as u8;
        nvram[0x35] = (above_16mb >> 8) as u8;
        // Memory above 4 GB, in 64 KB blocks, three bytes.
        let above_4gb = high >> 16;
        nvram[0x5B] = above_4gb as u8;
        nvram[0x5C] = (above_4gb >> 8) as u8;
        nvram[0x5D] = (above_4gb >> 16) as u8;
        // Processors besides the first, where Bochs BIOSes count them.
        nvram[0x5F] = processors.saturating_sub(1) as u8;
        Self { index: 0, nvram }
    }

    fn read(&mut self, index: u8) -> u8 {
        match index {
            SECONDS..=YEAR | CENTURY => {
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(0, |time| time.as_secs());
                clock(now, index)
            }
            // Reading C acknowledges the clock's interrupts.
            STATUS_C => std::mem::take(&mut self.nvram[STATUS_C as usize]),
            _ => self.nvram[usize::from(index & 0x7F)],
        }
    }
}

fn bcd(value: u64) -> u8 {
    (((value / 10) << 4) | (value % 10)) as u8
}

/// A clock register for the UTC time `seconds` after 1970, in BCD.
fn clock(seconds: u64, register: u8) -> u8 {
    let days = seconds / 86_400;
    let (year, month, day) = civil_from_days(days as i64);
    match register {
        SECONDS => bcd(seconds % 60),
        MINUTES => bcd(seconds / 60 % 60),
        HOURS => bcd(seconds / 3600 % 24),
        WEEKDAY => bcd((days + 4) % 7 + 1), // 1970-01-01 was a Thursday; Sunday is 1.
        DAY => bcd(day),
        MONTH => bcd(month),
        YEAR => bcd(year % 100),
        CENTURY => bcd(year / 100),
        _ => 0,
    }
}

/// Year, month and day of a day count since 1970-01-01 (Howard Hinnant's algorithm).
fn civil_from_days(days: i64) -> (u64, u64, u64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year as u64, month as u64, day as u64)
}

impl Device for Cmos {
    fn io_read(&mut self, port: u16, _: u8) -> u32 {
        if port == 0x71 {
            u32::from(self.read(self.index))
        } else {
            u32::from(self.index)
        }
    }

    fn io_write(&mut self, port: u16, _: u8, value: u32) {
        if port == 0x70 {
            // Bit 7 masks the NMI; the register is the rest.
            self.index = value as u8 & 0x7F;
        } else if !matches!(self.index, SECONDS..=YEAR | STATUS_C | STATUS_D) {
            self.nvram[usize::from(self.index)] = value as u8;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_from_unix_time() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        // 2026-12-06 is day 20_793.
        assert_eq!(civil_from_days(20_793), (2026, 12, 6));
        assert_eq!(civil_from_days(11_016), (2000, 2, 29));
    }

    #[test]
    fn clock_registers_are_bcd() {
        // 2026-12-06 09:31:54 UTC.
        let time = 20_793 * 86_400 + 9 * 3600 + 31 * 60 + 54;
        assert_eq!(clock(time, SECONDS), 0x54);
        assert_eq!(clock(time, MINUTES), 0x31);
        assert_eq!(clock(time, HOURS), 0x09);
        assert_eq!(clock(time, YEAR), 0x26);
        assert_eq!(clock(time, CENTURY), 0x20);
        assert_eq!(clock(time, WEEKDAY), 0x01); // A Sunday.
    }

    #[test]
    fn memory_size_for_the_bios() {
        let mut cmos = Cmos::new((256 << 20, 0), 1);
        cmos.io_write(0x70, 1, 0x34);
        let low = cmos.io_read(0x71, 1);
        cmos.io_write(0x70, 1, 0x35);
        let high = cmos.io_read(0x71, 1);
        assert_eq!(low | high << 8, (240 << 20) >> 16);
    }
}
