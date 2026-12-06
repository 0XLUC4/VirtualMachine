//! The Bochs debug console: one byte written to the port is one character out. SeaBIOS
//! and OVMF print their boot log there, which makes it the first window into a guest.

use std::fs::File;
use std::io::{LineWriter, Write as _};
use std::path::Path;
use std::sync::{Arc, Mutex};

use crate::bus::Device;

/// What the guest printed, shared with whoever shows it, or written to a file.
#[derive(Clone, Default)]
pub struct Console(Arc<Mutex<Sink>>);

enum Sink {
    Memory(Vec<u8>),
    /// Flushed at each line: the file is readable while the machine runs.
    File(LineWriter<File>),
}

impl Default for Sink {
    fn default() -> Self {
        Sink::Memory(Vec::new())
    }
}

impl Console {
    /// A console that writes to `path`, made empty.
    pub fn to_file(path: &Path) -> std::io::Result<Self> {
        Ok(Self(Arc::new(Mutex::new(Sink::File(LineWriter::new(File::create(path)?))))))
    }

    /// What the guest printed; empty for a file console.
    pub fn text(&self) -> String {
        match &*self.0.lock().unwrap_or_else(|poison| poison.into_inner()) {
            Sink::Memory(bytes) => String::from_utf8_lossy(bytes).into_owned(),
            Sink::File(_) => String::new(),
        }
    }

    pub(crate) fn push(&self, byte: u8) {
        match &mut *self.0.lock().unwrap_or_else(|poison| poison.into_inner()) {
            Sink::Memory(bytes) => bytes.push(byte),
            // A full disk loses guest output, never the machine.
            Sink::File(file) => {
                let _ = file.write_all(&[byte]);
            }
        }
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
