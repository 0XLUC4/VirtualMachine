//! ACPI power management registers of the PIIX4 at 0x600: PM1 status and enable (0x600),
//! PM1 control (0x604) and the ACPI timer (0x608), a 32-bit counter at 3.579545 MHz that
//! systems use as a steady clock.

use std::time::Instant;

use crate::bus::Device;
use crate::devices::Interrupts;
use crate::devices::power::{Power, PowerEvent};

pub const BASE: u16 = 0x600;
pub const TIMER_FREQUENCY: u64 = 3_579_545;

/// SCI_EN: ACPI mode, on from the start so no switch through SMI is needed.
const SCI_ENABLED: u16 = 0x0001;
const SLEEP_ENABLE: u16 = 1 << 13;
/// The power button, in PM1 status and enable.
const POWER_BUTTON: u16 = 1 << 8;
/// The interrupt ACPI events use (the FADT's SCI).
const SCI_IRQ: u8 = 9;

pub struct PowerManagement {
    status: u16,
    enable: u16,
    control: u16,
    start: Instant,
    power: Power,
    interrupts: Option<Interrupts>,
}

/// The sleep type of S5, soft off, as the DSDT's `_S5` package gives it.
const SOFT_OFF: u16 = 0;

impl PowerManagement {
    pub fn new(power: Power) -> Self {
        Self {
            status: 0,
            enable: 0,
            control: SCI_ENABLED,
            start: Instant::now(),
            power,
            interrupts: None,
        }
    }

    pub fn with_interrupts(mut self, interrupts: Interrupts) -> Self {
        self.interrupts = Some(interrupts);
        self
    }

    /// A press of the power button: the guest's ACPI asks the system to shut down.
    /// False when the guest does not listen to it (no ACPI yet, or turned off).
    pub fn press_power_button(&mut self) -> bool {
        self.status |= POWER_BUTTON;
        let listening = self.enable & POWER_BUTTON != 0;
        if let (true, Some(interrupts)) = (listening, &self.interrupts) {
            interrupts.raise(SCI_IRQ);
        }
        listening
    }

    fn timer(&self) -> u32 {
        let elapsed = self.start.elapsed().as_nanos();
        (elapsed * u128::from(TIMER_FREQUENCY) / 1_000_000_000) as u32
    }

    /// The 12 register bytes as they read now.
    fn registers(&self) -> [u8; 12] {
        let mut bytes = [0u8; 12];
        bytes[0..2].copy_from_slice(&self.status.to_le_bytes());
        bytes[2..4].copy_from_slice(&self.enable.to_le_bytes());
        bytes[4..6].copy_from_slice(&self.control.to_le_bytes());
        bytes[8..12].copy_from_slice(&self.timer().to_le_bytes());
        bytes
    }
}

impl Device for PowerManagement {
    fn io_read(&mut self, port: u16, size: u8) -> u32 {
        let registers = self.registers();
        let offset = usize::from(port - BASE);
        (0..usize::from(size))
            .filter_map(|byte| {
                registers
                    .get(offset + byte)
                    .map(|&value| u32::from(value) << (8 * byte))
            })
            .fold(0, |value, byte| value | byte)
    }

    fn io_write(&mut self, port: u16, size: u8, value: u32) {
        for byte in 0..u16::from(size) {
            let data = u16::from((value >> (8 * byte)) as u8);
            match port - BASE + byte {
                // Status bits clear when written with 1.
                0 => self.status &= !data,
                1 => self.status &= !(data << 8),
                2 => self.enable = self.enable & 0xFF00 | data,
                3 => self.enable = self.enable & 0x00FF | data << 8,
                4 => self.control = self.control & 0xFF00 | data | SCI_ENABLED,
                5 => {
                    let control = self.control & 0x00FF | data << 8;
                    // Other sleep states (S3 standby) are not offered yet.
                    if control & SLEEP_ENABLE != 0 && (control >> 10) & 7 == SOFT_OFF {
                        self.power.request(PowerEvent::Off);
                    }
                    self.control = control & !SLEEP_ENABLE;
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timer_counts_at_acpi_rate() {
        let mut pm = PowerManagement::new(Power::default());
        let first = pm.io_read(0x608, 4);
        std::thread::sleep(std::time::Duration::from_millis(20));
        let ticks = pm.io_read(0x608, 4).wrapping_sub(first);
        // 20 ms is about 71 600 ticks; sleeping may run long.
        assert!((70_000..200_000).contains(&ticks), "{ticks}");
    }

    #[test]
    fn power_button_sets_its_status_once_enabled() {
        let mut pm = PowerManagement::new(Power::default());
        assert!(!pm.press_power_button());
        pm.io_write(0x602, 2, u32::from(POWER_BUTTON));
        assert!(pm.press_power_button());
        assert_eq!(pm.io_read(0x600, 2) & u32::from(POWER_BUTTON), u32::from(POWER_BUTTON));
        pm.io_write(0x600, 2, u32::from(POWER_BUTTON));
        assert_eq!(pm.io_read(0x600, 2), 0);
    }

    #[test]
    fn acpi_mode_is_on_and_power_off_is_seen() {
        let power = Power::default();
        let mut pm = PowerManagement::new(power.clone());
        assert_eq!(pm.io_read(0x604, 2) & 1, 1);
        pm.io_write(0x604, 2, u32::from(SLEEP_ENABLE));
        assert_eq!(power.take(), Some(PowerEvent::Off));
    }
}
