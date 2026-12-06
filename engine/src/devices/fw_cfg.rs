//! fw_cfg: how the host hands configuration to the firmware. The guest writes an item key
//! to port 0x510, then reads the item byte by byte at 0x511. Named items ("files") are listed
//! in a directory. SeaBIOS and OVMF both read the memory map, the boot order and the ACPI
//! tables this way.

use std::collections::BTreeMap;

use crate::bus::Device;

pub const SELECTOR_PORT: u16 = 0x510;
pub const DATA_PORT: u16 = 0x511;

const SIGNATURE: u16 = 0x00;
const ID: u16 = 0x01;
const RAM_SIZE: u16 = 0x03;
const NB_CPUS: u16 = 0x05;
const BOOT_MENU: u16 = 0x0E;
const MAX_CPUS: u16 = 0x0F;
const FILE_DIR: u16 = 0x19;
const FIRST_FILE: u16 = 0x20;
const NAME_SIZE: usize = 56;

pub struct FwCfg {
    items: BTreeMap<u16, Vec<u8>>,
    files: Vec<(String, u16, usize)>,
    selected: u16,
    offset: usize,
}

impl FwCfg {
    pub fn new(memory: u64, cpus: u16) -> Self {
        let mut fw_cfg = Self {
            items: BTreeMap::new(),
            files: Vec::new(),
            selected: 0,
            offset: 0,
        };
        fw_cfg.items.insert(SIGNATURE, b"QEMU".to_vec());
        // Bit 0: the port interface; no DMA.
        fw_cfg.items.insert(ID, 1u32.to_le_bytes().to_vec());
        fw_cfg.items.insert(RAM_SIZE, memory.to_le_bytes().to_vec());
        fw_cfg.items.insert(NB_CPUS, cpus.to_le_bytes().to_vec());
        fw_cfg.items.insert(MAX_CPUS, cpus.to_le_bytes().to_vec());
        // "Press ESC for boot menu": firmware only offers it when this is 1.
        fw_cfg.items.insert(BOOT_MENU, 1u16.to_le_bytes().to_vec());
        fw_cfg.write_directory();
        fw_cfg
    }

    pub fn add_file(&mut self, name: &str, data: Vec<u8>) {
        assert!(
            name.len() < NAME_SIZE,
            "fw_cfg names are under {NAME_SIZE} bytes"
        );
        let key = FIRST_FILE + self.files.len() as u16;
        self.files.push((name.to_owned(), key, data.len()));
        self.items.insert(key, data);
        self.write_directory();
    }

    /// Count, then one entry per file; numbers big-endian.
    fn write_directory(&mut self) {
        let mut directory = (self.files.len() as u32).to_be_bytes().to_vec();
        for (name, key, size) in &self.files {
            directory.extend((*size as u32).to_be_bytes());
            directory.extend(key.to_be_bytes());
            directory.extend([0, 0]);
            let mut padded = [0u8; NAME_SIZE];
            padded[..name.len()].copy_from_slice(name.as_bytes());
            directory.extend(padded);
        }
        self.items.insert(FILE_DIR, directory);
    }
}

impl Device for FwCfg {
    fn io_read(&mut self, port: u16, _: u8) -> u32 {
        if port != DATA_PORT {
            return 0;
        }
        let byte = self
            .items
            .get(&self.selected)
            .and_then(|item| item.get(self.offset))
            .copied()
            .unwrap_or(0);
        self.offset += 1;
        u32::from(byte)
    }

    fn io_write(&mut self, port: u16, _: u8, value: u32) {
        if port == SELECTOR_PORT {
            self.selected = value as u16;
            self.offset = 0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(fw_cfg: &mut FwCfg, key: u16, len: usize) -> Vec<u8> {
        fw_cfg.io_write(SELECTOR_PORT, 2, u32::from(key));
        (0..len)
            .map(|_| fw_cfg.io_read(DATA_PORT, 1) as u8)
            .collect()
    }

    #[test]
    fn signature_and_memory() {
        let mut fw_cfg = FwCfg::new(256 << 20, 1);
        assert_eq!(read(&mut fw_cfg, SIGNATURE, 4), b"QEMU");
        assert_eq!(read(&mut fw_cfg, RAM_SIZE, 8), (256u64 << 20).to_le_bytes());
    }

    #[test]
    fn files_are_listed_and_readable() {
        let mut fw_cfg = FwCfg::new(0, 1);
        fw_cfg.add_file("etc/e820", vec![1, 2, 3]);
        let directory = read(&mut fw_cfg, FILE_DIR, 4 + 64);
        assert_eq!(&directory[..4], &[0, 0, 0, 1]);
        assert_eq!(&directory[4..8], &[0, 0, 0, 3]);
        assert_eq!(&directory[8..10], &[0, 0x20]);
        assert_eq!(&directory[12..20], b"etc/e820");
        assert_eq!(read(&mut fw_cfg, 0x20, 4), [1, 2, 3, 0]);
    }
}
