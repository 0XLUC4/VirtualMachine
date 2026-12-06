//! Power off and reset requests. Several chips can ask (ACPI sleep, the reset control
//! register, the keyboard controller, port 0x92); the run loop acts on them after the exit
//! that made the request.

use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};

use crate::bus::Device;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PowerEvent {
    Off,
    Reset,
}

const NONE: u8 = 0;
const OFF: u8 = 1;
const RESET: u8 = 2;

/// Shared by the chips that can power off or reset the machine.
#[derive(Clone, Default)]
pub struct Power(Arc<AtomicU8>);

impl Power {
    pub fn request(&self, event: PowerEvent) {
        let value = match event {
            PowerEvent::Off => OFF,
            PowerEvent::Reset => RESET,
        };
        self.0.store(value, Ordering::SeqCst);
    }

    pub fn take(&self) -> Option<PowerEvent> {
        match self.0.swap(NONE, Ordering::SeqCst) {
            OFF => Some(PowerEvent::Off),
            RESET => Some(PowerEvent::Reset),
            _ => None,
        }
    }
}

/// The reset control register of the PIIX3 (0xCF9): writing bit 2 resets the machine.
pub struct ResetControl {
    value: u8,
    power: Power,
}

impl ResetControl {
    pub const PORT: u16 = 0xCF9;

    pub fn new(power: Power) -> Self {
        Self { value: 0, power }
    }
}

impl Device for ResetControl {
    fn io_read(&mut self, _: u16, _: u8) -> u32 {
        u32::from(self.value)
    }

    fn io_write(&mut self, _: u16, _: u8, value: u32) {
        let value = value as u8;
        if value & 0x04 != 0 {
            self.power.request(PowerEvent::Reset);
        }
        self.value = value & !0x04;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reset_control_requests_once() {
        let power = Power::default();
        let mut reset = ResetControl::new(power.clone());
        reset.io_write(ResetControl::PORT, 1, 0x02);
        assert_eq!(power.take(), None);
        reset.io_write(ResetControl::PORT, 1, 0x06);
        assert_eq!(power.take(), Some(PowerEvent::Reset));
        assert_eq!(power.take(), None);
    }
}
