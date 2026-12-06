//! A TPM 2.0 behind the Command Response Buffer (CRB) interface at 0xFED40000, as QEMU's
//! `tpm-crb`: the system takes locality 0, asks the TPM to get ready, writes a command to
//! the buffer at 0x80, writes 1 to START and reads the response from the same buffer.
//! Commands run at once, so START reads back 0 straight away.
//!
//! OVMF finds it there and measures the boot into it; Windows and Linux find it through the
//! ACPI TPM2 table and the MSFT0101 device.

mod soft;

use crate::bus::Device;

pub use soft::Tpm;

pub const BASE: u64 = 0xFED4_0000;
/// Five localities of 4 KB; all reach the same registers here.
pub const SIZE: u64 = 0x5000;
/// The command and response buffer, after the registers.
const BUFFER: u64 = 0x80;
pub const BUFFER_SIZE: usize = 0x1000 - BUFFER as usize;
/// The control area Windows reads through the TPM2 table: the registers from CTRL_REQ.
pub const CONTROL_AREA: u64 = BASE + 0x40;

const LOC_STATE: u64 = 0x00;
const LOC_CTRL: u64 = 0x08;
const LOC_STS: u64 = 0x0C;
const INTF_ID: u64 = 0x30;
const INTF_HIGH: u64 = 0x34;
const CTRL_REQ: u64 = 0x40;
const CTRL_STS: u64 = 0x44;
const CTRL_START: u64 = 0x4C;
const CMD_SIZE: u64 = 0x58;
const CMD_LOW: u64 = 0x5C;
const RSP_SIZE: u64 = 0x64;
const RSP_ADDRESS: u64 = 0x68;

/// CRB interface, version 1, 64-byte transfers, CRB capable and selected. Then IBM's
/// vendor id and device 1, as QEMU's.
const INTERFACE_ID: u64 = 0x1 | 0x1 << 4 | 0x3 << 11 | 1 << 14 | 1 << 17 | 0x0001_1014 << 32;

pub struct TpmCrb {
    tpm: Tpm,
    buffer: Vec<u8>,
    granted: bool,
    idle: bool,
}

impl Default for TpmCrb {
    fn default() -> Self {
        Self {
            tpm: Tpm::default(),
            buffer: vec![0; BUFFER_SIZE],
            granted: false,
            idle: true,
        }
    }
}

impl TpmCrb {
    /// The 32-bit register at `offset`; 64-bit ones read as two halves.
    fn dword(&self, offset: u64) -> u32 {
        let value = match offset {
            // Established, register valid; locality 0 assigned once granted.
            LOC_STATE => 0x81 | u64::from(self.granted) << 1,
            LOC_STS => u64::from(self.granted),
            INTF_ID => INTERFACE_ID,
            INTF_HIGH => INTERFACE_ID >> 32,
            CTRL_STS => u64::from(self.idle) << 1,
            CMD_SIZE | RSP_SIZE => BUFFER_SIZE as u64,
            CMD_LOW | RSP_ADDRESS => BASE + BUFFER,
            _ => 0,
        };
        value as u32
    }

    fn start(&mut self) {
        let size = u32::from_be_bytes(self.buffer[2..6].try_into().expect("4 bytes")) as usize;
        let command = &self.buffer[..size.clamp(10, BUFFER_SIZE)];
        let response = self.tpm.execute(command);
        let length = response.len().min(BUFFER_SIZE);
        self.buffer[..length].copy_from_slice(&response[..length]);
    }
}

impl Device for TpmCrb {
    fn mmio_read(&mut self, address: u64, data: &mut [u8]) {
        let offset = (address - BASE) & 0xFFF;
        if offset >= BUFFER {
            let start = (offset - BUFFER) as usize;
            for (index, byte) in data.iter_mut().enumerate() {
                *byte = self.buffer.get(start + index).copied().unwrap_or(0);
            }
            return;
        }
        // Reads may take any part of one or two registers.
        let base = offset & !3;
        let value = (u64::from(self.dword(base)) | u64::from(self.dword(base + 4)) << 32)
            >> (8 * (offset - base));
        let bytes = value.to_le_bytes();
        for (index, byte) in data.iter_mut().enumerate() {
            *byte = bytes.get(index).copied().unwrap_or(0);
        }
    }

    fn mmio_write(&mut self, address: u64, data: &[u8]) {
        let offset = (address - BASE) & 0xFFF;
        if offset >= BUFFER {
            let start = (offset - BUFFER) as usize;
            if let Some(target) = self.buffer.get_mut(start..start + data.len()) {
                target.copy_from_slice(data);
            }
            return;
        }
        let value = data.first().copied().unwrap_or(0);
        match offset {
            LOC_CTRL => {
                // Request access, or relinquish it.
                if value & 1 != 0 {
                    self.granted = true;
                } else if value & 2 != 0 {
                    self.granted = false;
                }
            }
            // Command ready, or go idle.
            CTRL_REQ => {
                if value & 1 != 0 {
                    self.idle = false;
                } else if value & 2 != 0 {
                    self.idle = true;
                }
            }
            CTRL_START if value & 1 != 0 => self.start(),
            // The buffer addresses and sizes are fixed; writes of the same values do nothing.
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read32(crb: &mut TpmCrb, offset: u64) -> u32 {
        let mut data = [0u8; 4];
        crb.mmio_read(BASE + offset, &mut data);
        u32::from_le_bytes(data)
    }

    #[test]
    fn identifies_as_crb() {
        let mut crb = TpmCrb::default();
        assert_eq!(read32(&mut crb, INTF_ID) & 0xF, 1);
        assert_eq!(read32(&mut crb, INTF_ID + 4), 0x0001_1014);
        assert_eq!(u64::from(read32(&mut crb, CMD_LOW)), BASE + BUFFER);
        assert_eq!(u64::from(read32(&mut crb, RSP_ADDRESS)), BASE + BUFFER);
        assert_eq!(read32(&mut crb, RSP_ADDRESS + 4), 0);
    }

    #[test]
    fn runs_a_command_through_the_buffer() {
        let mut crb = TpmCrb::default();
        crb.mmio_write(BASE + LOC_CTRL, &[1]);
        assert_eq!(read32(&mut crb, LOC_STS) & 1, 1);
        crb.mmio_write(BASE + CTRL_REQ, &[1]);
        // TPM2_Startup(CLEAR).
        let startup = [0x80, 0x01, 0, 0, 0, 12, 0, 0, 0x01, 0x44, 0, 0];
        crb.mmio_write(BASE + BUFFER, &startup);
        crb.mmio_write(BASE + CTRL_START, &[1]);
        assert_eq!(read32(&mut crb, CTRL_START), 0);
        let mut response = [0u8; 10];
        crb.mmio_read(BASE + BUFFER, &mut response);
        assert_eq!(response, [0x80, 0x01, 0, 0, 0, 10, 0, 0, 0, 0]);
    }
}
