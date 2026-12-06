//! The High Precision Event Timer at 0xFED00000: a 64-bit counter at 100 MHz and three
//! comparators raising interrupts. Windows prefers it to the PIT and the ACPI timer when the
//! ACPI HPET table lists it.
//!
//! In legacy replacement mode, as Linux uses it, timer 0 is the clock interrupt (IRQ 0) and
//! timer 1 the RTC's (IRQ 8); otherwise each timer sends to the I/O APIC pin it chose.
//! Level-triggered timers are sent as edges, as the I/O APIC here has no remote IRR.

use std::time::{Duration, Instant};

use crate::bus::Device;
use crate::devices::Interrupts;

pub const BASE: u64 = 0xFED0_0000;
pub const SIZE: u64 = 0x400;
/// Femtoseconds per tick: 100 MHz, as QEMU's.
const PERIOD_FS: u64 = 10_000_000;
const FREQUENCY: u64 = 1_000_000_000_000_000 / PERIOD_FS;
const TIMERS: usize = 3;
/// Revision 1, three timers, 64-bit counter, legacy replacement capable, Intel's vendor id.
pub const ID: u32 = 0x01 | (TIMERS as u32 - 1) << 8 | 1 << 13 | 1 << 15 | 0x8086 << 16;
/// I/O APIC pins timers may use: 2, 8 and 16-23, as QEMU's.
const ROUTES: u64 = 0x00FF_0104;

const ENABLE: u64 = 1 << 0;
const LEGACY: u64 = 1 << 1;

const LEVEL: u64 = 1 << 1;
const INTERRUPT_ENABLE: u64 = 1 << 2;
const PERIODIC: u64 = 1 << 3;
/// Periodic capable and 64 bits wide: read-only.
const CAPABILITIES: u64 = 1 << 4 | 1 << 5;
const VALUE_SET: u64 = 1 << 6;
const MODE_32: u64 = 1 << 8;
const ROUTE_SHIFT: u64 = 9;
const WRITABLE: u64 = LEVEL | INTERRUPT_ENABLE | PERIODIC | VALUE_SET | MODE_32 | 0x1F << ROUTE_SHIFT;

#[derive(Clone, Copy, Default)]
struct Timer {
    config: u64,
    comparator: u64,
    period: u64,
    /// A one-shot that fired, until its comparator is written again.
    fired: bool,
}

pub struct Hpet {
    config: u64,
    status: u64,
    /// The counter while stopped; while running, its value at `started`.
    counter: u64,
    started: Instant,
    timers: [Timer; TIMERS],
    interrupts: Option<Interrupts>,
}

impl Hpet {
    pub fn new(interrupts: Option<Interrupts>) -> Self {
        let mut timers = [Timer::default(); TIMERS];
        for timer in &mut timers {
            timer.config = CAPABILITIES | ROUTES << 32;
            timer.comparator = u64::MAX;
        }
        Self {
            config: 0,
            status: 0,
            counter: 0,
            started: Instant::now(),
            timers,
            interrupts,
        }
    }

    fn running(&self) -> bool {
        self.config & ENABLE != 0
    }

    fn counter_at(&self, now: Instant) -> u64 {
        if !self.running() {
            return self.counter;
        }
        let ticks = now.saturating_duration_since(self.started).as_nanos() * u128::from(FREQUENCY)
            / 1_000_000_000;
        self.counter.wrapping_add(ticks as u64)
    }

    fn instant_of(&self, counter: u64) -> Instant {
        let ticks = counter.wrapping_sub(self.counter);
        let nanos = u128::from(ticks) * 1_000_000_000 / u128::from(FREQUENCY);
        self.started + Duration::from_nanos(nanos.min(u128::from(u64::MAX)) as u64)
    }

    /// Whether timer `index` waits for the counter: its comparator is still ahead.
    fn armed(&self, index: usize) -> bool {
        let timer = &self.timers[index];
        self.running() && timer.config & INTERRUPT_ENABLE != 0 && !timer.fired
    }

    /// Raises the interrupts of timers whose comparator the counter passed.
    pub fn fire(&mut self, now: Instant) {
        let counter = self.counter_at(now);
        for index in 0..TIMERS {
            if !self.armed(index) || counter < self.timers[index].comparator {
                continue;
            }
            let timer = &mut self.timers[index];
            if timer.config & PERIODIC != 0 && timer.period > 0 {
                // Missed periods are dropped, as a late guest would not want them all.
                let behind = (counter - timer.comparator) / timer.period + 1;
                timer.comparator = timer.comparator.wrapping_add(behind * timer.period);
            } else {
                timer.fired = true;
            }
            if timer.config & LEVEL != 0 {
                self.status |= 1 << index;
            }
            self.raise(index);
        }
    }

    fn raise(&self, index: usize) {
        let Some(interrupts) = &self.interrupts else {
            return;
        };
        match (self.config & LEGACY != 0, index) {
            (true, 0) => interrupts.raise(0),
            (true, 1) => interrupts.raise(8),
            _ => interrupts.raise_gsi(((self.timers[index].config >> ROUTE_SHIFT) & 0x1F) as u8),
        }
    }

    /// When the next armed timer is due.
    pub fn deadline(&self) -> Option<Instant> {
        (0..TIMERS)
            .filter(|&index| self.armed(index))
            .map(|index| self.instant_of(self.timers[index].comparator))
            .min()
    }

    fn read(&self, offset: u64) -> u64 {
        match offset {
            0x000 => u64::from(ID) | PERIOD_FS << 32,
            0x010 => self.config,
            0x020 => self.status,
            0x0F0 => self.counter_at(Instant::now()),
            0x100..=0x15F => {
                let timer = &self.timers[((offset - 0x100) / 0x20) as usize];
                match offset % 0x20 {
                    0x00 => timer.config,
                    0x08 if timer.config & MODE_32 != 0 => timer.comparator & 0xFFFF_FFFF,
                    0x08 => timer.comparator,
                    _ => 0,
                }
            }
            _ => 0,
        }
    }

    fn write(&mut self, offset: u64, value: u64, mask: u64) {
        let merge = |old: u64| old & !mask | value & mask;
        match offset {
            0x010 => {
                let now = Instant::now();
                let counter = self.counter_at(now);
                self.config = merge(self.config) & (ENABLE | LEGACY);
                self.counter = counter;
                self.started = now;
            }
            // Level-triggered status bits clear when written with ones.
            0x020 => self.status &= !(value & mask),
            0x0F0 => {
                self.counter = merge(self.counter_at(Instant::now()));
                self.started = Instant::now();
            }
            0x100..=0x15F => {
                let index = ((offset - 0x100) / 0x20) as usize;
                let counter = self.counter_at(Instant::now());
                let timer = &mut self.timers[index];
                match offset % 0x20 {
                    0x00 => {
                        timer.config = timer.config & !WRITABLE | merge(timer.config) & WRITABLE;
                    }
                    0x08 => {
                        let written = merge(timer.comparator);
                        // The comparator is kept as the 64-bit count it matches; a 32-bit
                        // timer (as Linux sets them) matches the next time the low half
                        // of the counter wraps to the value.
                        let (comparator, period) = if timer.config & MODE_32 != 0 {
                            let ahead = (written as u32).wrapping_sub(counter as u32);
                            (counter + u64::from(ahead), written & 0xFFFF_FFFF)
                        } else {
                            (written, written)
                        };
                        // A periodic timer takes its period from every write and its next
                        // match only after VALUE_SET, as on QEMU (Linux writes both in turn).
                        let periodic = timer.config & PERIODIC != 0;
                        if !periodic || timer.config & VALUE_SET != 0 {
                            timer.comparator = comparator;
                        }
                        if periodic {
                            timer.period = period;
                        }
                        timer.config &= !VALUE_SET;
                        timer.fired = false;
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }
}

impl Device for Hpet {
    fn mmio_read(&mut self, address: u64, data: &mut [u8]) {
        let offset = address - BASE;
        let register = offset & !7;
        let bytes = self.read(register).to_le_bytes();
        let start = (offset & 7) as usize;
        for (index, byte) in data.iter_mut().enumerate() {
            *byte = bytes.get(start + index).copied().unwrap_or(0);
        }
    }

    fn mmio_write(&mut self, address: u64, data: &[u8]) {
        let offset = address - BASE;
        let shift = 8 * (offset & 7);
        let mut bytes = [0u8; 8];
        let len = data.len().min(8);
        bytes[..len].copy_from_slice(&data[..len]);
        let value = u64::from_le_bytes(bytes) << shift;
        let mask = if len >= 8 { u64::MAX } else { ((1u64 << (8 * len)) - 1) << shift };
        self.write(offset & !7, value, mask);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(hpet: &mut Hpet, offset: u64, value: u64) {
        hpet.mmio_write(BASE + offset, &value.to_le_bytes());
    }

    fn read(hpet: &mut Hpet, offset: u64) -> u64 {
        let mut data = [0u8; 8];
        hpet.mmio_read(BASE + offset, &mut data);
        u64::from_le_bytes(data)
    }

    #[test]
    fn counts_when_enabled() {
        let mut hpet = Hpet::new(None);
        assert_eq!(read(&mut hpet, 0) >> 32, PERIOD_FS);
        assert_eq!(read(&mut hpet, 0xF0), 0);
        write(&mut hpet, 0x10, ENABLE);
        std::thread::sleep(Duration::from_millis(2));
        assert!(read(&mut hpet, 0xF0) > 100_000);
    }

    #[test]
    fn a_32_bit_comparator_matches_after_the_wrap() {
        let mut hpet = Hpet::new(None);
        write(&mut hpet, 0xF0, 0xFFFF_FFF0);
        write(&mut hpet, 0x100, INTERRUPT_ENABLE | MODE_32);
        write(&mut hpet, 0x108, 0x10);
        assert_eq!(read(&mut hpet, 0x108), 0x10);
        assert_eq!(hpet.timers[0].comparator, 0x1_0000_0010);
        hpet.fire(Instant::now());
        assert!(!hpet.timers[0].fired);
    }

    #[test]
    fn periodic_timer_rearms() {
        let mut hpet = Hpet::new(None);
        write(&mut hpet, 0x100, INTERRUPT_ENABLE | PERIODIC | VALUE_SET);
        write(&mut hpet, 0x108, 1000);
        write(&mut hpet, 0x108, 1000);
        write(&mut hpet, 0x10, ENABLE);
        assert!(hpet.deadline().is_some());
        hpet.fire(Instant::now() + Duration::from_micros(25));
        // 2500 ticks later: the comparator moved past the counter, by whole periods.
        assert_eq!(read(&mut hpet, 0x108) % 1000, 0);
        assert!(read(&mut hpet, 0x108) > 2000);
        // The config register keeps its capabilities and routes.
        assert_eq!(read(&mut hpet, 0x100) & CAPABILITIES, CAPABILITIES);
        assert_eq!(read(&mut hpet, 0x100) >> 32, ROUTES);
    }
}
