//! The 8042 PS/2 controller (data 0x60, status and commands 0x64), with a keyboard and a
//! mouse behind it. Bytes for the guest wait in one queue; the keyboard raises IRQ 1, the
//! mouse IRQ 12.
//!
//! Keys arrive as scan code set 1, what guests see with the controller's translation on,
//! as every PC firmware leaves it.

use crate::bus::Device;
use crate::devices::Interrupts;
use crate::devices::power::{Power, PowerEvent};
use std::collections::VecDeque;

const KEYBOARD_IRQ: u8 = 1;
const MOUSE_IRQ: u8 = 12;

const ACK: u8 = 0xFA;
const SELF_TEST_PASSED: u8 = 0xAA;

// Configuration byte.
const KEYBOARD_INTERRUPT: u8 = 0x01;
const MOUSE_INTERRUPT: u8 = 0x02;
const SYSTEM_FLAG: u8 = 0x04;
const KEYBOARD_DISABLED: u8 = 0x10;
const MOUSE_DISABLED: u8 = 0x20;
const TRANSLATION: u8 = 0x40;

// Status register.
const OUTPUT_FULL: u8 = 0x01;
const STATUS_SYSTEM: u8 = 0x04;
const LAST_WAS_COMMAND: u8 = 0x08;
const MOUSE_DATA: u8 = 0x20;

/// What the next byte written to 0x60 is for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Pending {
    None,
    Config,
    OutputPort,
    KeyboardEcho,
    MouseEcho,
    ToMouse,
    /// A keyboard command whose argument comes next (LEDs, rate, scan code set).
    KeyboardArgument,
}

pub struct I8042 {
    config: u8,
    status_command: bool,
    pending: Pending,
    queue: VecDeque<(u8, bool)>,
    keyboard_on: bool,
    mouse_on: bool,
    output_port: u8,
    /// The last three sample rates set: 200, 100, 80 switches the mouse to IntelliMouse,
    /// with a wheel and 4-byte packets.
    rates: [u8; 3],
    wheel: bool,
    /// A mouse command (resolution 0xE8, sample rate 0xF3) waiting for its argument, which
    /// comes through 0xD4 like any byte for the mouse.
    mouse_argument: Option<u8>,
    interrupts: Interrupts,
    power: Power,
}

impl I8042 {
    pub fn new(interrupts: Interrupts, power: Power) -> Self {
        Self {
            config: KEYBOARD_INTERRUPT | MOUSE_INTERRUPT | SYSTEM_FLAG | TRANSLATION,
            status_command: false,
            pending: Pending::None,
            queue: VecDeque::new(),
            keyboard_on: true,
            mouse_on: false,
            output_port: 0x03,
            rates: [0; 3],
            wheel: false,
            mouse_argument: None,
            interrupts,
            power,
        }
    }

    /// Scan codes (set 1) of keys pressed or released in the VirtualMachine window.
    pub fn keys(&mut self, scancodes: &[u8]) {
        if self.config & KEYBOARD_DISABLED != 0 || !self.keyboard_on {
            return;
        }
        for &code in scancodes {
            self.push(code, false);
        }
    }

    /// A mouse movement, its buttons (bit 0 left, 1 right, 2 middle) and wheel clicks (up is
    /// positive): a 3-byte PS/2 packet, or 4 bytes with the wheel once the guest asked.
    pub fn mouse(&mut self, dx: i16, dy: i16, buttons: u8, wheel: i8) {
        if self.config & MOUSE_DISABLED != 0 || !self.mouse_on {
            return;
        }
        let dx = dx.clamp(-255, 255);
        let dy = (-dy).clamp(-255, 255); // PS/2 counts up as positive.
        let flags = 0x08 | (buttons & 7) | u8::from(dx < 0) << 4 | u8::from(dy < 0) << 5;
        for byte in [flags, dx as u8, dy as u8] {
            self.push(byte, true);
        }
        if self.wheel {
            // Down is positive for PS/2, in four bits.
            self.push((-wheel).clamp(-8, 7) as u8 & 0x0F, true);
        }
    }

    fn push(&mut self, byte: u8, mouse: bool) {
        let was_empty = self.queue.is_empty();
        self.queue.push_back((byte, mouse));
        if was_empty {
            self.signal();
        }
    }

    /// Raises the interrupt for the byte at the head of the queue.
    fn signal(&self) {
        let Some(&(_, mouse)) = self.queue.front() else {
            return;
        };
        let (enabled, irq) = if mouse {
            (self.config & MOUSE_INTERRUPT != 0, MOUSE_IRQ)
        } else {
            (self.config & KEYBOARD_INTERRUPT != 0, KEYBOARD_IRQ)
        };
        if enabled {
            self.interrupts.raise(irq);
        }
    }

    fn reply(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.push(byte, false);
        }
    }

    fn mouse_reply(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.push(byte, true);
        }
    }

    fn controller_command(&mut self, command: u8) {
        match command {
            0x20 => self.reply(&[self.config]),
            0x60 => self.pending = Pending::Config,
            0xA7 => self.config |= MOUSE_DISABLED,
            0xA8 => self.config &= !MOUSE_DISABLED,
            0xA9 | 0xAB => self.reply(&[0x00]), // Port tests pass.
            0xAA => self.reply(&[0x55]),        // Controller self-test passes.
            0xAD => self.config |= KEYBOARD_DISABLED,
            0xAE => self.config &= !KEYBOARD_DISABLED,
            0xC0 => self.reply(&[0x80]), // Input port: keyboard not inhibited.
            0xD0 => self.reply(&[self.output_port]),
            0xD1 => self.pending = Pending::OutputPort,
            0xD2 => self.pending = Pending::KeyboardEcho,
            0xD3 => self.pending = Pending::MouseEcho,
            0xD4 => self.pending = Pending::ToMouse,
            // Pulse the reset line: how many systems restart the machine.
            0xFE => self.power.request(PowerEvent::Reset),
            _ => {}
        }
    }

    fn keyboard_command(&mut self, command: u8) {
        match command {
            0xFF => {
                self.keyboard_on = true;
                self.reply(&[ACK, SELF_TEST_PASSED]);
            }
            0xF2 => self.reply(&[ACK, 0xAB, 0x83]), // A standard MF2 keyboard.
            0xF4 => {
                self.keyboard_on = true;
                self.reply(&[ACK]);
            }
            0xF5 => {
                self.keyboard_on = false;
                self.reply(&[ACK]);
            }
            0xED | 0xF0 | 0xF3 => {
                self.pending = Pending::KeyboardArgument;
                self.reply(&[ACK]);
            }
            0xEE => self.reply(&[0xEE]),
            _ => self.reply(&[ACK]),
        }
    }

    fn mouse_command(&mut self, command: u8) {
        match command {
            0xFF => {
                self.mouse_on = false;
                self.wheel = false;
                self.mouse_reply(&[ACK, SELF_TEST_PASSED, 0x00]);
            }
            // Device id: 3 is an IntelliMouse, 0 a standard mouse.
            0xF2 => self.mouse_reply(&[ACK, if self.wheel { 0x03 } else { 0x00 }]),
            0xF4 => {
                self.mouse_on = true;
                self.mouse_reply(&[ACK]);
            }
            0xF5 => {
                self.mouse_on = false;
                self.mouse_reply(&[ACK]);
            }
            0xE9 => self.mouse_reply(&[ACK, 0x00, 0x02, 0x64]),
            0xE8 | 0xF3 => {
                self.mouse_argument = Some(command);
                self.mouse_reply(&[ACK]);
            }
            _ => self.mouse_reply(&[ACK]),
        }
    }

    fn data(&mut self, value: u8) {
        let pending = std::mem::replace(&mut self.pending, Pending::None);
        match pending {
            Pending::Config => self.config = value,
            Pending::OutputPort => self.output_port = value,
            Pending::KeyboardEcho => self.reply(&[value]),
            Pending::MouseEcho => self.mouse_reply(&[value]),
            Pending::ToMouse => match self.mouse_argument.take() {
                Some(command) => {
                    // The sample rates 200, 100, 80 in a row are the IntelliMouse knock.
                    if command == 0xF3 {
                        self.rates = [self.rates[1], self.rates[2], value];
                        if self.rates == [200, 100, 80] {
                            self.wheel = true;
                        }
                    }
                    self.mouse_reply(&[ACK]);
                }
                None => self.mouse_command(value),
            },
            Pending::KeyboardArgument => self.reply(&[ACK]),
            Pending::None => self.keyboard_command(value),
        }
    }

    fn status(&self) -> u8 {
        let mut status = STATUS_SYSTEM;
        if let Some(&(_, mouse)) = self.queue.front() {
            status |= OUTPUT_FULL;
            if mouse {
                status |= MOUSE_DATA;
            }
        }
        if self.status_command {
            status |= LAST_WAS_COMMAND;
        }
        status
    }
}

impl Device for I8042 {
    fn io_read(&mut self, port: u16, _: u8) -> u32 {
        if port == 0x64 {
            return u32::from(self.status());
        }
        let byte = self.queue.pop_front().map_or(0, |(byte, _)| byte);
        self.signal();
        u32::from(byte)
    }

    fn io_write(&mut self, port: u16, _: u8, value: u32) {
        let value = value as u8;
        self.status_command = port == 0x64;
        if port == 0x64 {
            self.controller_command(value);
        } else {
            self.data(value);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::{Arc, Mutex};

    use crate::devices::{IoApic, Pic};

    fn controller() -> (I8042, Arc<Mutex<Pic>>) {
        let pic = Arc::new(Mutex::new(Pic::new()));
        let ioapic = Arc::new(Mutex::new(IoApic::new(|_| {})));
        // Unmask everything, vectors 0x08 and 0x70.
        {
            let mut pic = pic.lock().unwrap();
            for (port, value) in [
                (0x20, 0x11),
                (0x21, 0x08),
                (0x21, 0x04),
                (0x21, 0x01),
                (0x21, 0x00),
            ] {
                pic.io_write(port, 1, value);
            }
            for (port, value) in [
                (0xA0, 0x11),
                (0xA1, 0x70),
                (0xA1, 0x02),
                (0xA1, 0x01),
                (0xA1, 0x00),
            ] {
                pic.io_write(port, 1, value);
            }
        }
        (
            I8042::new(Interrupts::new(pic.clone(), ioapic), Power::default()),
            pic,
        )
    }

    fn read_all(i8042: &mut I8042) -> Vec<u8> {
        let mut bytes = Vec::new();
        while i8042.io_read(0x64, 1) & u32::from(OUTPUT_FULL) != 0 {
            bytes.push(i8042.io_read(0x60, 1) as u8);
        }
        bytes
    }

    #[test]
    fn self_test_and_config() {
        let (mut i8042, _) = controller();
        i8042.io_write(0x64, 1, 0xAA);
        assert_eq!(read_all(&mut i8042), [0x55]);
        i8042.io_write(0x64, 1, 0x60);
        i8042.io_write(0x60, 1, 0x45);
        i8042.io_write(0x64, 1, 0x20);
        assert_eq!(read_all(&mut i8042), [0x45]);
    }

    #[test]
    fn keyboard_reset_and_identify() {
        let (mut i8042, _) = controller();
        i8042.io_write(0x60, 1, 0xFF);
        assert_eq!(read_all(&mut i8042), [ACK, SELF_TEST_PASSED]);
        i8042.io_write(0x60, 1, 0xF2);
        assert_eq!(read_all(&mut i8042), [ACK, 0xAB, 0x83]);
        // Set LEDs takes an argument, acknowledged too.
        i8042.io_write(0x60, 1, 0xED);
        i8042.io_write(0x60, 1, 0x02);
        assert_eq!(read_all(&mut i8042), [ACK, ACK]);
    }

    #[test]
    fn keys_raise_irq_1() {
        let (mut i8042, pic) = controller();
        i8042.keys(&[0x1E, 0x9E]); // A pressed, released.
        assert_eq!(pic.lock().unwrap().acknowledge(), Some(0x09));
        assert_eq!(read_all(&mut i8042), [0x1E, 0x9E]);
    }

    #[test]
    fn intellimouse_knock_turns_the_wheel_on() {
        let (mut i8042, _) = controller();
        let mut send = |byte: u8| {
            i8042.io_write(0x64, 1, 0xD4);
            i8042.io_write(0x60, 1, u32::from(byte));
        };
        for rate in [200, 100, 80] {
            send(0xF3);
            send(rate);
        }
        send(0xF2);
        send(0xF4);
        let replies = read_all(&mut i8042);
        assert_eq!(&replies[replies.len() - 3..], &[ACK, 0x03, ACK]);
        i8042.mouse(0, 0, 0, 1); // One click up.
        assert_eq!(read_all(&mut i8042), [0x08, 0, 0, 0x0F]);
    }

    #[test]
    fn reset_command_resets_the_machine() {
        let (mut i8042, _) = controller();
        let power = i8042.power.clone();
        i8042.io_write(0x64, 1, 0xFE);
        assert_eq!(power.take(), Some(PowerEvent::Reset));
    }

    #[test]
    fn mouse_packets_raise_irq_12() {
        let (mut i8042, pic) = controller();
        i8042.io_write(0x64, 1, 0xD4);
        i8042.io_write(0x60, 1, 0xF4);
        assert_eq!(read_all(&mut i8042), [ACK]);
        pic.lock().unwrap().acknowledge();
        pic.lock().unwrap().io_write(0xA0, 1, 0x20);
        pic.lock().unwrap().io_write(0x20, 1, 0x20);
        i8042.mouse(5, 3, 1, 0);
        assert_eq!(
            i8042.io_read(0x64, 1) & u32::from(MOUSE_DATA),
            u32::from(MOUSE_DATA)
        );
        assert_eq!(pic.lock().unwrap().acknowledge(), Some(0x74));
        // Down 3 is -3 for PS/2.
        assert_eq!(read_all(&mut i8042), [0x29, 5, 0xFD]);
    }
}
