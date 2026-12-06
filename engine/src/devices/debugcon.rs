//! The Bochs debug console: one byte written to the port is one character out. SeaBIOS
//! and OVMF print their boot log there, which makes it the first window into a guest.

use std::sync::{Arc, Mutex};

use crate::bus::Device;

/// What the guest printed, shared with whoever shows it.
#[derive(Clone, Default)]
pub struct Console(Arc<Mutex<Vec<u8>>>);

impl Console {
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap_or_else(|poison| poison.into_inner()))
            .into_owned()
    }

    pub(crate) fn push(&self, byte: u8) {
        self.0
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .push(byte);
    }
}

pub struct DebugCon {
    console: Console,
}

impl DebugCon {
    /// Where QEMU, SeaBIOS and OVMF expect it.
    pub const PORT: u16 = 0x402;

    pub fn new(console: Console) -> Self {
        Self { console }
    }
}

impl Device for DebugCon {
    /// Guests detect the console by reading back 0xE9.
    fn io_read(&mut self, _: u16, _: u8) -> u32 {
        0xE9
    }

    fn io_write(&mut self, _: u16, _: u8, value: u32) {
        self.console.push(value as u8);
    }
}
