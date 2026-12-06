//! System control port A (0x92): the fast A20 gate and a reset bit. The A20 line is always
//! on in VirtualMachine, so the value is only kept for the guest to read back.

use crate::bus::Device;
use crate::devices::power::{Power, PowerEvent};

pub struct Port92 {
    value: u8,
    power: Power,
}

impl Port92 {
    pub fn new(power: Power) -> Self {
        Self { value: 0, power }
    }
}

impl Device for Port92 {
    fn io_read(&mut self, _: u16, _: u8) -> u32 {
        u32::from(self.value | 0x02)
    }

    fn io_write(&mut self, _: u16, _: u8, value: u32) {
        let value = value as u8;
        if value & 0x01 != 0 {
            self.power.request(PowerEvent::Reset);
        }
        self.value = value & !0x01;
    }
}
