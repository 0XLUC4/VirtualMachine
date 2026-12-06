//! Where processor accesses to I/O ports and device memory go.

use std::collections::BTreeSet;
use std::ops::{Range, RangeInclusive};

/// A piece of emulated hardware. Defaults behave as an empty slot: reads float high,
/// writes vanish.
pub trait Device: Send {
    /// `size` is 1, 2 or 4 bytes.
    fn io_read(&mut self, _port: u16, _size: u8) -> u32 {
        u32::MAX
    }

    fn io_write(&mut self, _port: u16, _size: u8, _value: u32) {}

    fn mmio_read(&mut self, _address: u64, data: &mut [u8]) {
        data.fill(0xFF);
    }

    fn mmio_write(&mut self, _address: u64, _data: &[u8]) {}
}

pub type DeviceId = usize;

#[derive(Default)]
pub struct Bus {
    devices: Vec<Box<dyn Device>>,
    ports: Vec<(RangeInclusive<u16>, DeviceId)>,
    /// Who answers ports no range claims: the PCI bus, for I/O BARs placed by firmware.
    fallback_ports: Option<DeviceId>,
    mmio: Vec<(Range<u64>, DeviceId)>,
    /// Ports the guest used that no device answers: what to emulate next.
    pub unhandled_ports: BTreeSet<u16>,
    pub unhandled_mmio: BTreeSet<u64>,
}

fn mask(size: u8) -> u32 {
    match size {
        1 => 0xFF,
        2 => 0xFFFF,
        _ => u32::MAX,
    }
}

impl Bus {
    pub fn add(&mut self, device: impl Device + 'static) -> DeviceId {
        self.devices.push(Box::new(device));
        self.devices.len() - 1
    }

    pub fn map_ports(&mut self, device: DeviceId, ports: RangeInclusive<u16>) {
        self.ports.push((ports, device));
    }

    pub fn set_fallback_ports(&mut self, device: DeviceId) {
        self.fallback_ports = Some(device);
    }

    pub fn map_mmio(&mut self, device: DeviceId, range: Range<u64>) {
        self.mmio.push((range, device));
    }

    /// Adds a device answering on one range of ports.
    pub fn attach_ports(
        &mut self,
        ports: RangeInclusive<u16>,
        device: impl Device + 'static,
    ) -> DeviceId {
        let id = self.add(device);
        self.map_ports(id, ports);
        id
    }

    fn port_owner(&self, port: u16) -> Option<DeviceId> {
        self.ports
            .iter()
            .find(|(ports, _)| ports.contains(&port))
            .map(|(_, id)| *id)
            .or(self.fallback_ports)
    }

    fn mmio_owner(&self, address: u64) -> Option<DeviceId> {
        self.mmio
            .iter()
            .find(|(range, _)| range.contains(&address))
            .map(|(_, id)| *id)
    }

    pub fn io_read(&mut self, port: u16, size: u8) -> u32 {
        match self.port_owner(port) {
            Some(id) => self.devices[id].io_read(port, size) & mask(size),
            None => {
                self.unhandled_ports.insert(port);
                mask(size)
            }
        }
    }

    pub fn io_write(&mut self, port: u16, size: u8, value: u32) {
        match self.port_owner(port) {
            Some(id) => self.devices[id].io_write(port, size, value & mask(size)),
            None => {
                self.unhandled_ports.insert(port);
            }
        }
    }

    pub fn mmio_read(&mut self, address: u64, data: &mut [u8]) {
        match self.mmio_owner(address) {
            Some(id) => self.devices[id].mmio_read(address, data),
            None => {
                self.unhandled_mmio.insert(address);
                data.fill(0xFF);
            }
        }
    }

    pub fn mmio_write(&mut self, address: u64, data: &[u8]) {
        match self.mmio_owner(address) {
            Some(id) => self.devices[id].mmio_write(address, data),
            None => {
                self.unhandled_mmio.insert(address);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Echo(u32);

    impl Device for Echo {
        fn io_read(&mut self, _: u16, _: u8) -> u32 {
            self.0
        }
        fn io_write(&mut self, _: u16, _: u8, value: u32) {
            self.0 = value;
        }
    }

    #[test]
    fn routes_ports_and_masks_sizes() {
        let mut bus = Bus::default();
        bus.attach_ports(0x10..=0x11, Echo(0));
        bus.io_write(0x11, 4, 0x1234_5678);
        assert_eq!(bus.io_read(0x10, 1), 0x78);
        assert_eq!(bus.io_read(0x10, 2), 0x5678);
    }

    #[test]
    fn empty_ports_float_high_and_are_noted() {
        let mut bus = Bus::default();
        assert_eq!(bus.io_read(0x80, 1), 0xFF);
        bus.io_write(0x81, 1, 0);
        assert_eq!(
            bus.unhandled_ports.iter().copied().collect::<Vec<_>>(),
            vec![0x80, 0x81]
        );
    }
}
