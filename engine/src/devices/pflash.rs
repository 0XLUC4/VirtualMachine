//! The flash chip holding UEFI variables, as QEMU's `cfi.pflash01` (Intel command set):
//! reads return the array until a command switches them to the status register; programming
//! a byte takes 0x10 then the byte, erasing a block 0x20 then 0xD0. OVMF probes it with a
//! status read, then keeps its variables there. Every change goes straight to the image file.
//!
//! The whole chip traps to the monitor, so status reads come right after any command; OVMF
//! reads its variables once at boot into a cache, which keeps the cost small.

use crate::bus::Device;
use crate::storage::Backend;

/// OVMF erases 4 KB blocks.
pub const BLOCK_SIZE: usize = 0x1000;

const PROGRAM: u8 = 0x10;
const PROGRAM_ALTERNATE: u8 = 0x40;
const BLOCK_ERASE: u8 = 0x20;
const ERASE_CONFIRM: u8 = 0xD0;
const CLEAR_STATUS: u8 = 0x50;
const READ_STATUS: u8 = 0x70;
const READ_ARRAY: u8 = 0xFF;
/// Status: the chip is ready.
const READY: u8 = 0x80;
/// Status: a program or erase failed (the image could not be written).
const FAILED: u8 = 0x30;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Array,
    Status,
    /// The next write is the data to program.
    Program,
    /// The next write must confirm the erase.
    Erase,
}

pub struct Pflash {
    base: u64,
    data: Vec<u8>,
    image: Box<dyn Backend>,
    mode: Mode,
    status: u8,
}

impl Pflash {
    /// The chip at `base`, its contents read from `image`.
    pub fn new(base: u64, mut image: Box<dyn Backend>) -> std::io::Result<Self> {
        let mut data = vec![0u8; image.len() as usize];
        image.read_at(0, &mut data)?;
        Ok(Self {
            base,
            data,
            image,
            mode: Mode::Array,
            status: 0,
        })
    }

    pub fn len(&self) -> u64 {
        self.data.len() as u64
    }

    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }

    /// Copies `bytes` to the array and the image; a failed write shows in the status.
    fn store(&mut self, offset: usize, bytes: &[u8]) {
        let Some(target) = self.data.get_mut(offset..offset + bytes.len()) else {
            return;
        };
        target.copy_from_slice(bytes);
        if self.image.write_at(offset as u64, bytes).is_err() {
            self.status |= FAILED;
        }
    }
}

impl Device for Pflash {
    fn mmio_read(&mut self, address: u64, out: &mut [u8]) {
        let offset = (address - self.base) as usize;
        match self.mode {
            Mode::Array => {
                for (index, byte) in out.iter_mut().enumerate() {
                    *byte = self.data.get(offset + index).copied().unwrap_or(0xFF);
                }
            }
            _ => out.fill(self.status),
        }
    }

    fn mmio_write(&mut self, address: u64, data: &[u8]) {
        let offset = (address - self.base) as usize;
        let command = data.first().copied().unwrap_or(0);
        self.mode = match (self.mode, command) {
            (Mode::Program, _) => {
                self.store(offset, data);
                self.status |= READY;
                Mode::Status
            }
            (Mode::Erase, ERASE_CONFIRM) => {
                let start = offset / BLOCK_SIZE * BLOCK_SIZE;
                self.store(start, &[0xFF; BLOCK_SIZE]);
                self.status |= READY;
                Mode::Status
            }
            (_, PROGRAM | PROGRAM_ALTERNATE) => Mode::Program,
            (_, BLOCK_ERASE) => Mode::Erase,
            (_, CLEAR_STATUS) => {
                self.status = 0;
                Mode::Array
            }
            (_, READ_STATUS) => Mode::Status,
            // Read array (0xFF), an unconfirmed erase, or commands VirtualMachine does not know.
            _ => {
                if command != READ_ARRAY {
                    self.status |= READY;
                }
                Mode::Array
            }
        };
    }
}

impl Drop for Pflash {
    fn drop(&mut self) {
        let _ = self.image.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::MemoryImage;

    const BASE: u64 = 0xFFC0_0000;

    fn flash() -> Pflash {
        let image = MemoryImage {
            data: vec![0x5A; 2 * BLOCK_SIZE],
            read_only: false,
        };
        Pflash::new(BASE, Box::new(image)).unwrap()
    }

    fn read(flash: &mut Pflash, offset: u64) -> u8 {
        let mut byte = [0];
        flash.mmio_read(BASE + offset, &mut byte);
        byte[0]
    }

    /// OVMF's probe: clear status, read back the array, then a status read gives 0.
    #[test]
    fn detected_as_flash() {
        let mut flash = flash();
        flash.mmio_write(BASE, &[CLEAR_STATUS]);
        assert_eq!(read(&mut flash, 0), 0x5A);
        flash.mmio_write(BASE, &[READ_STATUS]);
        assert_eq!(read(&mut flash, 0), 0);
        flash.mmio_write(BASE, &[READ_ARRAY]);
        assert_eq!(read(&mut flash, 0), 0x5A);
    }

    #[test]
    fn programs_and_erases() {
        let mut flash = flash();
        flash.mmio_write(BASE + 5, &[PROGRAM]);
        flash.mmio_write(BASE + 5, &[0x12]);
        assert_eq!(read(&mut flash, 5), READY);
        flash.mmio_write(BASE + 5, &[READ_ARRAY]);
        assert_eq!(read(&mut flash, 5), 0x12);
        flash.mmio_write(BASE + BLOCK_SIZE as u64 + 7, &[BLOCK_ERASE]);
        flash.mmio_write(BASE + BLOCK_SIZE as u64 + 7, &[ERASE_CONFIRM]);
        flash.mmio_write(BASE, &[READ_ARRAY]);
        assert_eq!(read(&mut flash, BLOCK_SIZE as u64), 0xFF);
        assert_eq!(read(&mut flash, 5), 0x12);
        let mut saved = [0u8; 1];
        flash.image.read_at(5, &mut saved).unwrap();
        assert_eq!(saved, [0x12]);
    }
}
