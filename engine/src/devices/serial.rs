//! A 16550 serial port (COM1 at 0x3F8, IRQ 4). What the guest sends goes to a console;
//! systems write their boot log there with `console=ttyS0`.

use crate::bus::Device;
use crate::devices::{Console, Interrupts};

pub const COM1: u16 = 0x3F8;
pub const COM1_IRQ: u8 = 4;

const DIVISOR_LATCH: u8 = 0x80;
const TRANSMIT_EMPTY: u8 = 0x20 | 0x40;
const INTERRUPT_TRANSMIT: u8 = 0x02;

pub struct Serial {
    console: Console,
    interrupts: Option<Interrupts>,
    interrupt_enable: u8,
    line_control: u8,
    modem_control: u8,
    scratch: u8,
    divisor: u16,
    /// A "transmitter empty" interrupt is waiting to be read from the identification register.
    transmit_pending: bool,
}

impl Serial {
    pub fn new(console: Console, interrupts: Option<Interrupts>) -> Self {
        Self {
            console,
            interrupts,
            interrupt_enable: 0,
            line_control: 0x03,
            modem_control: 0,
            scratch: 0,
            divisor: 1,
            transmit_pending: false,
        }
    }

    fn raise(&self) {
        if let Some(interrupts) = &self.interrupts {
            interrupts.raise(COM1_IRQ);
        }
    }

    fn transmitted(&mut self) {
        if self.interrupt_enable & INTERRUPT_TRANSMIT != 0 {
            self.transmit_pending = true;
            self.raise();
        }
    }
}

impl Device for Serial {
    fn io_read(&mut self, port: u16, _: u8) -> u32 {
        let latch = self.line_control & DIVISOR_LATCH != 0;
        u32::from(match port - COM1 {
            0 if latch => self.divisor as u8,
            1 if latch => (self.divisor >> 8) as u8,
            0 => 0, // Nothing received.
            1 => self.interrupt_enable,
            2 => {
                // Identification: FIFOs on, then the pending interrupt, read once.
                if std::mem::take(&mut self.transmit_pending) { 0xC2 } else { 0xC1 }
            }
            3 => self.line_control,
            4 => self.modem_control,
            5 => TRANSMIT_EMPTY,
            6 => 0xB0, // Clear to send, data set ready, carrier detect.
            _ => self.scratch,
        })
    }

    fn io_write(&mut self, port: u16, _: u8, value: u32) {
        let value = value as u8;
        let latch = self.line_control & DIVISOR_LATCH != 0;
        match port - COM1 {
            0 if latch => self.divisor = self.divisor & 0xFF00 | u16::from(value),
            1 if latch => self.divisor = self.divisor & 0x00FF | u16::from(value) << 8,
            0 => {
                // Loopback sends nothing out.
                if self.modem_control & 0x10 == 0 {
                    self.console.push(value);
                }
                self.transmitted();
            }
            1 => {
                let was_off = self.interrupt_enable & INTERRUPT_TRANSMIT == 0;
                self.interrupt_enable = value & 0x0F;
                // Enabling the transmit interrupt with an empty transmitter fires it at once.
                if was_off {
                    self.transmitted();
                }
            }
            3 => self.line_control = value,
            4 => self.modem_control = value & 0x1F,
            7 => self.scratch = value,
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sends_bytes_to_the_console() {
        let console = Console::default();
        let mut serial = Serial::new(console.clone(), None);
        for byte in b"ok\n" {
            serial.io_write(COM1, 1, u32::from(*byte));
        }
        assert_eq!(console.text(), "ok\n");
        assert_eq!(serial.io_read(COM1 + 5, 1), u32::from(TRANSMIT_EMPTY));
    }

    #[test]
    fn divisor_latch_hides_the_data_register() {
        let console = Console::default();
        let mut serial = Serial::new(console.clone(), None);
        serial.io_write(COM1 + 3, 1, 0x83);
        serial.io_write(COM1, 1, 0x01);
        serial.io_write(COM1 + 3, 1, 0x03);
        assert_eq!(console.text(), "");
    }

    #[test]
    fn a_file_console_writes_each_line() {
        let path = std::env::temp_dir().join(format!("virtualmachine-serial-{}.log", std::process::id()));
        let console = Console::to_file(&path).unwrap();
        let mut serial = Serial::new(console.clone(), None);
        for byte in b"boot\n" {
            serial.io_write(COM1, 1, u32::from(*byte));
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "boot\n", "flushed at the line's end");
        drop((serial, console));
        let _ = std::fs::remove_file(path);
    }
}
