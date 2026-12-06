//! The I/O APIC at 0xFEC00000: 24 interrupt pins, each with a redirection entry telling
//! which vector to send to which processor. Registers sit behind an index (0x00) and a
//! window (0x10).

use crate::bus::Device;
use crate::whp::Interrupter;

pub const BASE: u64 = 0xFEC0_0000;
pub const SIZE: u64 = 0x1000;
const PINS: usize = 24;
const MASKED: u64 = 1 << 16;

pub struct IoApic {
    id: u32,
    select: u32,
    redirection: [u64; PINS],
    /// Where messages go: a redirection entry, its vector, mode and destination.
    deliver: Box<dyn Fn(u64) + Send>,
}

impl IoApic {
    pub fn new(deliver: impl Fn(u64) + Send + 'static) -> Self {
        Self {
            id: 0,
            select: 0,
            redirection: [MASKED; PINS],
            deliver: Box::new(deliver),
        }
    }

    /// Messages to the processors' local APICs.
    pub fn to_processors(interrupter: Interrupter) -> Self {
        Self::new(move |entry| {
            let kind = (entry >> 8) as u8 & 0b111;
            let logical = entry & 1 << 11 != 0;
            interrupter.request(kind, logical, (entry >> 56) as u8, entry as u8);
        })
    }

    /// An edge on pin `gsi`: sent on if the pin is unmasked. Level-triggered pins come with
    /// PCI devices.
    pub fn raise(&mut self, gsi: u8) {
        let Some(&entry) = self.redirection.get(usize::from(gsi)) else {
            return;
        };
        let fixed_or_lowest = (entry >> 8) & 0b111 <= 1;
        if entry & MASKED == 0 && fixed_or_lowest {
            (self.deliver)(entry);
        }
    }

    fn read(&self) -> u32 {
        match self.select {
            0x00 => self.id << 24,
            0x01 => 0x0017_0011, // Version 0x11, 24 pins.
            0x02 => self.id << 24,
            index @ 0x10..=0x3F => {
                let entry = self.redirection[((index - 0x10) / 2) as usize];
                if index % 2 == 0 {
                    entry as u32
                } else {
                    (entry >> 32) as u32
                }
            }
            _ => 0,
        }
    }

    fn write(&mut self, value: u32) {
        match self.select {
            0x00 => self.id = (value >> 24) & 0x0F,
            index @ 0x10..=0x3F => {
                let entry = &mut self.redirection[((index - 0x10) / 2) as usize];
                *entry = if index % 2 == 0 {
                    // Delivery status and remote IRR (bits 12, 14) are read-only.
                    *entry & 0xFFFF_FFFF_0000_5000 | u64::from(value) & !0x5000
                } else {
                    *entry & 0xFFFF_FFFF | u64::from(value) << 32
                };
            }
            _ => {}
        }
    }
}

impl Device for IoApic {
    fn mmio_read(&mut self, address: u64, data: &mut [u8]) {
        let value = match (address - BASE) & 0xFF {
            0x00 => self.select,
            0x10 => self.read(),
            _ => 0,
        };
        let bytes = value.to_le_bytes();
        for (index, byte) in data.iter_mut().enumerate() {
            *byte = bytes.get(index).copied().unwrap_or(0);
        }
    }

    fn mmio_write(&mut self, address: u64, data: &[u8]) {
        let mut bytes = [0u8; 4];
        let len = data.len().min(4);
        bytes[..len].copy_from_slice(&data[..len]);
        let value = u32::from_le_bytes(bytes);
        match (address - BASE) & 0xFF {
            0x00 => self.select = value & 0xFF,
            0x10 => self.write(value),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;

    fn write(ioapic: &mut IoApic, register: u32, value: u32) {
        ioapic.mmio_write(BASE, &register.to_le_bytes());
        ioapic.mmio_write(BASE + 0x10, &value.to_le_bytes());
    }

    #[test]
    fn routes_an_unmasked_pin_to_the_processors() {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let log = sent.clone();
        let mut ioapic = IoApic::new(move |entry| log.lock().unwrap().push(entry as u8));
        ioapic.raise(1);
        assert!(sent.lock().unwrap().is_empty());
        write(&mut ioapic, 0x12, 0x31); // Pin 1: vector 0x31, unmasked.
        ioapic.raise(1);
        assert_eq!(*sent.lock().unwrap(), [0x31]);
    }

    #[test]
    fn reports_24_pins() {
        let mut ioapic = IoApic::new(|_| {});
        ioapic.mmio_write(BASE, &1u32.to_le_bytes());
        let mut data = [0u8; 4];
        ioapic.mmio_read(BASE + 0x10, &mut data);
        assert_eq!((u32::from_le_bytes(data) >> 16) & 0xFF, 23);
    }
}
