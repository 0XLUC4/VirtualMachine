//! The 8254 programmable interval timer (0x40-0x43) and the port 0x61 bits wired to it.
//!
//! Counters run on the host clock: their value is computed from the time elapsed since they
//! were loaded, so nothing ticks in the background. Channel 0 drives IRQ 0; channel 2 the
//! speaker, whose output firmware polls through port 0x61 to measure time.

use std::time::{Duration, Instant};

use crate::bus::Device;

pub const FREQUENCY: u64 = 1_193_182;

#[derive(Clone, Copy)]
struct Channel {
    mode: u8,
    /// 1 low byte, 2 high byte, 3 low then high.
    access: u8,
    reload: u32,
    /// When the count was loaded; none while waiting for its bytes.
    loaded: Option<Instant>,
    /// A low byte written, its high byte awaited.
    low: Option<u8>,
    latched: Option<u16>,
    /// The next read is the high byte of a 16-bit read.
    read_high: bool,
    /// Periods of channel 0 already signalled.
    fired: u64,
}

impl Default for Channel {
    fn default() -> Self {
        Self {
            mode: 0,
            access: 3,
            reload: 0x10000,
            loaded: None,
            low: None,
            latched: None,
            read_high: false,
            fired: 0,
        }
    }
}

impl Channel {
    fn periodic(&self) -> bool {
        matches!(self.mode, 2 | 3 | 6 | 7)
    }

    fn ticks(&self, now: Instant) -> Option<u64> {
        let elapsed = now.saturating_duration_since(self.loaded?);
        Some((elapsed.as_nanos() * u128::from(FREQUENCY) / 1_000_000_000) as u64)
    }

    fn count(&self, now: Instant) -> u16 {
        let reload = u64::from(self.reload);
        let Some(ticks) = self.ticks(now) else {
            return self.reload as u16;
        };
        let count = if self.periodic() {
            reload - ticks % reload
        } else {
            reload.wrapping_sub(ticks) & 0xFFFF
        };
        count as u16
    }

    /// The output line: high once a one-shot count ran out; for the periodic square wave,
    /// high in the first half of each period.
    fn output(&self, now: Instant) -> bool {
        let Some(ticks) = self.ticks(now) else {
            return false;
        };
        let reload = u64::from(self.reload);
        if self.periodic() {
            ticks % reload < reload / 2
        } else {
            ticks >= reload
        }
    }

    fn period(&self) -> Duration {
        Duration::from_nanos(u64::from(self.reload) * 1_000_000_000 / FREQUENCY)
    }

    fn load(&mut self, value: u16, now: Instant) {
        self.reload = if value == 0 {
            0x10000
        } else {
            u32::from(value)
        };
        self.loaded = Some(now);
        self.fired = 0;
    }

    fn write(&mut self, value: u8, now: Instant) {
        match (self.access, self.low) {
            (1, _) => self.load(u16::from(value), now),
            (2, _) => self.load(u16::from(value) << 8, now),
            (_, None) => {
                self.low = Some(value);
                self.loaded = None;
            }
            (_, Some(low)) => {
                self.low = None;
                self.load(u16::from(low) | u16::from(value) << 8, now);
            }
        }
    }

    fn read(&mut self, now: Instant) -> u8 {
        let value = self.latched.unwrap_or_else(|| self.count(now));
        let byte = match self.access {
            1 => value as u8,
            2 => (value >> 8) as u8,
            _ => {
                let high = self.read_high;
                self.read_high = !high;
                if high {
                    (value >> 8) as u8
                } else {
                    value as u8
                }
            }
        };
        if self.access != 3 || !self.read_high {
            self.latched = None;
        }
        byte
    }
}

pub struct Pit {
    channels: [Channel; 3],
    /// Port 0x61: bit 0 gates channel 2, bit 1 the speaker.
    control: u8,
    refresh: bool,
}

impl Default for Pit {
    fn default() -> Self {
        Self::new()
    }
}

impl Pit {
    pub fn new() -> Self {
        Self {
            channels: [Channel::default(); 3],
            control: 0,
            refresh: false,
        }
    }

    /// Whether channel 0 reached the end of a period (or its single count) since the last
    /// call: one IRQ 0 edge. Missed periods collapse into one, as on a slow real PC.
    pub fn fire(&mut self, now: Instant) -> bool {
        let channel = &mut self.channels[0];
        let Some(ticks) = channel.ticks(now) else {
            return false;
        };
        let periods = ticks / u64::from(channel.reload);
        let due = if channel.periodic() {
            periods
        } else {
            periods.min(1)
        };
        if due > channel.fired {
            channel.fired = due;
            true
        } else {
            false
        }
    }

    /// When channel 0 fires next, if it will.
    pub fn deadline(&self, now: Instant) -> Option<Instant> {
        let channel = &self.channels[0];
        let loaded = channel.loaded?;
        if !channel.periodic() && channel.fired > 0 {
            return None;
        }
        let next = loaded + channel.period() * (channel.fired as u32 + 1);
        Some(next.max(now))
    }

    fn command(&mut self, value: u8, now: Instant) {
        let select = usize::from(value >> 6);
        if select == 3 {
            // Read-back: latch the counts asked for.
            for (index, channel) in self.channels.iter_mut().enumerate() {
                if value & 0x20 == 0 && value & (2 << index) != 0 {
                    channel.latched = Some(channel.count(now));
                }
            }
            return;
        }
        let channel = &mut self.channels[select];
        let access = (value >> 4) & 3;
        if access == 0 {
            channel.latched = Some(channel.count(now));
            channel.read_high = false;
        } else {
            *channel = Channel {
                mode: (value >> 1) & 7,
                access,
                ..Channel::default()
            };
        }
    }
}

impl Device for Pit {
    fn io_read(&mut self, port: u16, _: u8) -> u32 {
        let now = Instant::now();
        u32::from(match port {
            0x40..=0x42 => self.channels[usize::from(port - 0x40)].read(now),
            0x61 => {
                // Bit 4 flips at every read, like the DRAM refresh signal that old code waits on.
                self.refresh = !self.refresh;
                let gate = self.control & 0x01 != 0;
                let out = gate && self.channels[2].output(now);
                (self.control & 0x0F) | u8::from(self.refresh) << 4 | u8::from(out) << 5
            }
            _ => 0xFF,
        })
    }

    fn io_write(&mut self, port: u16, _: u8, value: u32) {
        let now = Instant::now();
        let value = value as u8;
        match port {
            0x40..=0x42 => self.channels[usize::from(port - 0x40)].write(value, now),
            0x43 => self.command(value, now),
            0x61 => {
                // The gate rising restarts channel 2's count.
                let rising = value & 0x01 != 0 && self.control & 0x01 == 0;
                if rising && self.channels[2].loaded.is_some() {
                    self.channels[2].loaded = Some(now);
                }
                self.control = value & 0x0F;
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(start: Instant, micros: u64) -> Instant {
        start + Duration::from_micros(micros)
    }

    #[test]
    fn periodic_channel_fires_each_period() {
        let start = Instant::now();
        let mut pit = Pit::new();
        pit.command(0x34, start); // Channel 0, low then high, mode 2.
        pit.channels[0].write(0x9C, start);
        pit.channels[0].write(0x2E, start); // 11932: 10 ms.
        assert!(!pit.fire(at(start, 5_000)));
        assert!(pit.fire(at(start, 10_100)));
        assert!(!pit.fire(at(start, 12_000)));
        assert!(pit.fire(at(start, 20_100)));
        let next = pit.deadline(at(start, 20_100)).unwrap();
        assert!(next > at(start, 29_000) && next < at(start, 31_000));
    }

    #[test]
    fn counts_down_and_latches() {
        let start = Instant::now();
        let mut channel = Channel::default();
        channel.load(1000, start);
        // 1193 ticks per ms: the one-shot count wrapped below zero.
        assert_eq!(channel.count(at(start, 1000)), 1000u16.wrapping_sub(1193));
        channel.latched = Some(0x1234);
        assert_eq!(channel.read(at(start, 5000)), 0x34);
        assert_eq!(channel.read(at(start, 6000)), 0x12);
    }

    #[test]
    fn speaker_channel_output_through_port_61() {
        let start = Instant::now();
        let mut pit = Pit::new();
        pit.control = 0x01;
        pit.command(0xB0, start); // Channel 2, low then high, mode 0.
        pit.channels[2].write(0xE8, start);
        pit.channels[2].write(0x03, start); // 1000 ticks, about 0.84 ms.
        assert!(!pit.channels[2].output(at(start, 500)));
        assert!(pit.channels[2].output(at(start, 900)));
    }
}
