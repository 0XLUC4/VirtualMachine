//! The two cascaded 8259 interrupt controllers of a PC: IRQ 0-7 on the master (0x20), 8-15
//! on the slave (0xA0), the slave wired to the master's IRQ 2. Plus the edge/level control
//! registers (ELCR, 0x4D0-0x4D1) of the PIIX chipset, kept for the firmware to read back.
//!
//! Interrupts are edge-triggered: raising a line sets its request bit until the processor
//! takes it.

use std::sync::{Arc, Mutex};

use crate::bus::Device;

const CASCADE: u8 = 2;

#[derive(Default)]
struct Chip {
    /// Interrupt request, in service, and mask registers.
    irr: u8,
    isr: u8,
    imr: u8,
    /// Interrupt vector of line 0.
    base: u8,
    /// Initialization words still expected (ICW2, ICW3, ICW4).
    init_step: u8,
    expect_icw4: bool,
    single: bool,
    auto_eoi: bool,
    read_isr: bool,
}

impl Chip {
    /// The line to serve next: requested, not masked, and of higher priority than any
    /// line in service (line 0 first).
    fn next(&self) -> Option<u8> {
        let ready = self.irr & !self.imr;
        let line = (0..8).find(|line| ready & (1 << line) != 0)?;
        let blocked = (0..=line).any(|higher| self.isr & (1 << higher) != 0);
        (!blocked).then_some(line)
    }

    fn take(&mut self, line: u8) {
        self.irr &= !(1 << line);
        if !self.auto_eoi {
            self.isr |= 1 << line;
        }
    }

    fn command(&mut self, value: u8) {
        if value & 0x10 != 0 {
            // ICW1: start over.
            *self = Chip {
                init_step: 1,
                expect_icw4: value & 0x01 != 0,
                single: value & 0x02 != 0,
                ..Chip::default()
            };
        } else if value & 0x08 != 0 {
            // OCW3: what the command port reads.
            if value & 0x02 != 0 {
                self.read_isr = value & 0x01 != 0;
            }
        } else {
            // OCW2: end of interrupt, specific (line in bits 0-2) or the highest in service.
            match value >> 5 {
                0b011 | 0b111 => self.isr &= !(1 << (value & 7)),
                0b001 | 0b101 => {
                    if let Some(line) = (0..8).find(|line| self.isr & (1 << line) != 0) {
                        self.isr &= !(1 << line);
                    }
                }
                _ => {}
            }
        }
    }

    fn data(&mut self, value: u8) {
        match self.init_step {
            1 => {
                self.base = value & 0xF8;
                self.init_step = if !self.single {
                    2
                } else if self.expect_icw4 {
                    3
                } else {
                    0
                };
            }
            2 => self.init_step = if self.expect_icw4 { 3 } else { 0 },
            3 => {
                self.auto_eoi = value & 0x02 != 0;
                self.init_step = 0;
            }
            _ => self.imr = value,
        }
    }
}

#[derive(Default)]
pub struct Pic {
    master: Chip,
    slave: Chip,
    elcr: [u8; 2],
}

impl Pic {
    pub fn new() -> Self {
        // As firmware leaves it if it never touches the chips: everything masked.
        let mut pic = Self::default();
        pic.master.imr = 0xFF;
        pic.slave.imr = 0xFF;
        pic.master.base = 0x08;
        pic.slave.base = 0x70;
        pic
    }

    /// An edge on line `irq` (0-15).
    pub fn raise(&mut self, irq: u8) {
        if irq < 8 {
            self.master.irr |= 1 << irq;
        } else {
            self.slave.irr |= 1 << (irq - 8);
        }
        self.cascade();
    }

    /// The slave's output drives the master's line 2.
    fn cascade(&mut self) {
        if self.slave.next().is_some() {
            self.master.irr |= 1 << CASCADE;
        }
    }

    pub fn pending(&self) -> bool {
        self.master.next().is_some()
    }

    /// The processor takes the next interrupt: its vector.
    pub fn acknowledge(&mut self) -> Option<u8> {
        let line = self.master.next()?;
        self.master.take(line);
        if line != CASCADE {
            return Some(self.master.base + line);
        }
        match self.slave.next() {
            Some(slave_line) => {
                self.slave.take(slave_line);
                self.cascade();
                Some(self.slave.base + slave_line)
            }
            // The slave's request went away: a spurious interrupt, line 7 of the slave.
            None => Some(self.slave.base + 7),
        }
    }
}

impl Device for Pic {
    fn io_read(&mut self, port: u16, _: u8) -> u32 {
        let chip = if port & 0x80 != 0 {
            &self.slave
        } else {
            &self.master
        };
        u32::from(match port {
            0x4D0 => self.elcr[0],
            0x4D1 => self.elcr[1],
            _ if port & 1 == 1 => chip.imr,
            _ if chip.read_isr => chip.isr,
            _ => chip.irr,
        })
    }

    fn io_write(&mut self, port: u16, _: u8, value: u32) {
        let value = value as u8;
        match port {
            0x4D0 => self.elcr[0] = value,
            0x4D1 => self.elcr[1] = value,
            _ => {
                let chip = if port & 0x80 != 0 {
                    &mut self.slave
                } else {
                    &mut self.master
                };
                if port & 1 == 1 {
                    chip.data(value);
                } else {
                    chip.command(value);
                }
                self.cascade();
            }
        }
    }
}

/// A device shared between the bus and the machine's run loop.
pub struct Shared<T>(pub Arc<Mutex<T>>);

impl<T> Shared<T> {
    pub fn new(device: T) -> (Self, Arc<Mutex<T>>) {
        let shared = Arc::new(Mutex::new(device));
        (Self(shared.clone()), shared)
    }
}

impl<T: Device> Device for Shared<T> {
    fn io_read(&mut self, port: u16, size: u8) -> u32 {
        self.0
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .io_read(port, size)
    }

    fn io_write(&mut self, port: u16, size: u8, value: u32) {
        self.0
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .io_write(port, size, value);
    }

    fn mmio_read(&mut self, address: u64, data: &mut [u8]) {
        self.0
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .mmio_read(address, data);
    }

    fn mmio_write(&mut self, address: u64, data: &[u8]) {
        self.0
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .mmio_write(address, data);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The sequence BIOSes use: vectors 0x08 and 0x70, cascade on line 2, 8086 mode.
    fn initialized() -> Pic {
        let mut pic = Pic::new();
        for (port, value) in [
            (0x20, 0x11),
            (0x21, 0x08),
            (0x21, 0x04),
            (0x21, 0x01),
            (0xA0, 0x11),
            (0xA1, 0x70),
            (0xA1, 0x02),
            (0xA1, 0x01),
            (0x21, 0x00),
            (0xA1, 0x00),
        ] {
            pic.io_write(port, 1, value);
        }
        pic
    }

    #[test]
    fn delivers_the_timer_vector_once() {
        let mut pic = initialized();
        pic.raise(0);
        assert_eq!(pic.acknowledge(), Some(0x08));
        assert!(!pic.pending());
        // In service until the end of interrupt.
        pic.raise(0);
        assert!(!pic.pending());
        pic.io_write(0x20, 1, 0x20);
        assert_eq!(pic.acknowledge(), Some(0x08));
    }

    #[test]
    fn slave_lines_go_through_the_cascade() {
        let mut pic = initialized();
        pic.raise(14);
        assert_eq!(pic.acknowledge(), Some(0x76));
    }

    #[test]
    fn masked_lines_wait() {
        let mut pic = initialized();
        pic.io_write(0x21, 1, 0x01);
        pic.raise(0);
        assert!(!pic.pending());
        pic.io_write(0x21, 1, 0x00);
        assert!(pic.pending());
    }

    #[test]
    fn higher_priority_first() {
        let mut pic = initialized();
        pic.raise(3);
        pic.raise(1);
        assert_eq!(pic.acknowledge(), Some(0x09));
    }
}
