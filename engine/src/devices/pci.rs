//! The PCI bus, through configuration mechanism #1: the guest writes a bus/device/function/
//! register address to port 0xCF8, then reads or writes it at 0xCFC-0xCFF.
//!
//! Functions have base address registers (BARs) that firmware sizes and places, and may
//! carry an expansion ROM (how a graphics card brings its video BIOS). A BAR backed by host
//! memory (video memory) is mapped straight into the guest wherever firmware puts it, so the
//! guest reaches it without exits; other BARs reach their device through `PciDevice`.

use std::sync::{Arc, Mutex};

use crate::bus::Device;

pub const ADDRESS_PORT: u16 = 0xCF8;
pub const DATA_PORTS: std::ops::RangeInclusive<u16> = 0xCFC..=0xCFF;
/// Where firmware places memory BARs: above RAM, below the I/O APIC.
pub const MEMORY_WINDOW: std::ops::Range<u64> = 0x8000_0000..0xFEC0_0000;

const COMMAND: u8 = 0x04;
const IO_DECODE: u16 = 0x01;
const MEMORY_DECODE: u16 = 0x02;
const INTERRUPT_PIN: u8 = 0x3D;
const STATUS: usize = 0x06;
const STATUS_CAPABILITIES: u8 = 0x10;
const CAPABILITIES: u8 = 0x34;
const FIRST_CAPABILITY: usize = 0x40;
const BAR0: u8 = 0x10;
const ROM_BAR: u8 = 0x30;

/// The device behind a function's BARs.
pub trait PciDevice: Send {
    fn bar_read(&mut self, _bar: usize, _offset: u64, data: &mut [u8]) {
        data.fill(0xFF);
    }

    fn bar_write(&mut self, _bar: usize, _offset: u64, _data: &[u8]) {}

    /// A byte of the function's configuration space changed (the interrupt line, say).
    fn config_write(&mut self, _offset: u8, _value: u8) {}
}

/// One BAR: memory, or I/O ports. Sizes are powers of two.
pub struct Bar {
    pub size: u64,
    /// I/O ports rather than memory.
    pub io: bool,
    pub prefetchable: bool,
    /// Host memory shown at the BAR's address, as `(address, size)`.
    pub backing: Option<(usize, u64)>,
}

/// Mappings the run loop applies to the partition: host memory moved to a new guest address
/// (or removed when `to` is none).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MapRequest {
    pub host: usize,
    pub size: u64,
    pub from: Option<u64>,
    pub to: Option<u64>,
}

pub type MapRequests = Arc<Mutex<Vec<MapRequest>>>;

/// The 256-byte configuration space of one function, and what it decodes.
pub struct Function {
    pub slot: u8,
    pub function: u8,
    config: [u8; 256],
    bars: [Option<Bar>; 6],
    /// Where each backed BAR is mapped now.
    mapped: [Option<u64>; 6],
    rom: Vec<u8>,
    device: Option<Box<dyn PciDevice>>,
    /// Where the capability list ends; the list is read-only.
    capabilities_end: usize,
}

impl Function {
    pub fn new(
        slot: u8,
        function: u8,
        vendor: u16,
        device: u16,
        class: u32,
        multifunction: bool,
    ) -> Self {
        let mut config = [0u8; 256];
        config[0..2].copy_from_slice(&vendor.to_le_bytes());
        config[2..4].copy_from_slice(&device.to_le_bytes());
        // Revision, then programming interface, subclass, class.
        config[9] = class as u8;
        config[10] = (class >> 8) as u8;
        config[11] = (class >> 16) as u8;
        config[0x0E] = if multifunction { 0x80 } else { 0x00 };
        Self {
            slot,
            function,
            config,
            bars: Default::default(),
            mapped: [None; 6],
            rom: Vec::new(),
            device: None,
            capabilities_end: FIRST_CAPABILITY,
        }
    }

    /// The i440FX host bridge (PMC). Its PAM registers at 0x59-0x5F say which BIOS areas
    /// are writable; VirtualMachine keeps them as RAM throughout, so it only stores them.
    pub fn i440fx_host_bridge() -> Self {
        Self::new(0, 0, 0x8086, 0x1237, 0x06_00_00, false)
    }

    /// The PIIX3 PCI-to-ISA bridge: the legacy PC chips sit behind it.
    pub fn piix3_isa_bridge() -> Self {
        Self::new(1, 0, 0x8086, 0x7000, 0x06_01_00, true)
    }

    /// The PIIX3 IDE controller, in legacy mode: fixed ports, IRQ 14 and 15.
    pub fn piix3_ide() -> Self {
        Self::new(1, 1, 0x8086, 0x7010, 0x01_01_80, false)
    }

    /// The PIIX4 power management function: its registers sit at 0x600 whatever the
    /// firmware writes to its base register.
    ///
    /// VirtualMachine has no SMM. Setting APMC_EN in DEVACTB (0x58, bit 25) tells firmware the SMM
    /// setup already ran, so it does not wait for an SMI that never comes.
    ///
    /// The base (PMBA, 0x40) reads 0x600 and is already enabled (PMREGMISC, 0x80): OVMF then
    /// keeps it, and finds its ACPI timer where the registers really are.
    pub fn piix4_power_management() -> Self {
        let mut function = Self::new(1, 3, 0x8086, 0x7113, 0x06_80_00, false);
        function.config[0x5B] |= 0x02;
        function.set_dword(0x40, u32::from(super::pm::BASE) | 1);
        function.config[0x80] = 0x01;
        function
    }

    pub fn with_bar(mut self, index: usize, bar: Bar) -> Self {
        assert!(
            bar.size.is_power_of_two() && bar.size >= 4,
            "BAR sizes are powers of two"
        );
        self.config[usize::from(BAR0) + 4 * index] = Self::bar_flags(&bar) as u8;
        self.bars[index] = Some(bar);
        self
    }

    /// The low bits a BAR always reads with: I/O, or memory and prefetchable.
    fn bar_flags(bar: &Bar) -> u32 {
        if bar.io { 0x1 } else { u32::from(bar.prefetchable) << 3 }
    }

    /// The interrupt pin the function uses: 1 is INTA, 4 INTD.
    pub fn with_interrupt_pin(mut self, pin: u8) -> Self {
        self.config[usize::from(INTERRUPT_PIN)] = pin;
        self
    }

    /// A capability (`id`, then `body`) at the head of the capability list.
    pub fn with_capability(mut self, id: u8, body: &[u8]) -> Self {
        let start = self.capabilities_end;
        let end = start + 2 + body.len();
        assert!(end <= 256, "capabilities fit in the configuration space");
        self.config[start] = id;
        self.config[start + 1] = self.config[usize::from(CAPABILITIES)];
        self.config[start + 2..end].copy_from_slice(body);
        self.config[usize::from(CAPABILITIES)] = start as u8;
        self.config[STATUS] |= STATUS_CAPABILITIES;
        self.capabilities_end = end.next_multiple_of(4);
        self
    }

    /// An expansion ROM, padded to a power of two.
    pub fn with_rom(mut self, mut rom: Vec<u8>) -> Self {
        rom.resize(rom.len().next_power_of_two().max(2048), 0);
        self.rom = rom;
        self
    }

    pub fn with_device(mut self, device: impl PciDevice + 'static) -> Self {
        self.device = Some(Box::new(device));
        self
    }

    fn read(&self, offset: u8) -> u8 {
        self.config[usize::from(offset)]
    }

    fn dword(&self, offset: u8) -> u32 {
        let start = usize::from(offset);
        u32::from_le_bytes(self.config[start..start + 4].try_into().expect("4 bytes"))
    }

    fn set_dword(&mut self, offset: u8, value: u32) {
        let start = usize::from(offset);
        self.config[start..start + 4].copy_from_slice(&value.to_le_bytes());
    }

    fn write(&mut self, offset: u8, value: u8) {
        // Identity, revision, class and header type are read-only.
        if matches!(offset, 0x00..=0x03 | 0x08..=0x0B | 0x0E) {
            return;
        }
        let capability = usize::from(offset) == STATUS
            || offset == CAPABILITIES
            || (FIRST_CAPABILITY..self.capabilities_end).contains(&usize::from(offset));
        if capability && self.capabilities_end > FIRST_CAPABILITY {
            return;
        }
        self.config[usize::from(offset)] = value;
        match offset {
            BAR0..=0x27 => {
                let index = usize::from((offset - BAR0) / 4);
                let register = BAR0 + 4 * index as u8;
                let value = match &self.bars[index] {
                    // Only the bits above the size stick: writing all ones reads back the size.
                    Some(bar) => self.dword(register) & !(bar.size as u32 - 1) | Self::bar_flags(bar),
                    None => 0,
                };
                self.set_dword(register, value);
            }
            ROM_BAR..=0x33 => {
                let value = if self.rom.is_empty() {
                    0
                } else {
                    let raw = self.dword(ROM_BAR);
                    raw & !(self.rom.len() as u32 - 1) | raw & 1
                };
                self.set_dword(ROM_BAR, value);
            }
            _ => {}
        }
        if let Some(device) = &mut self.device {
            device.config_write(offset, value);
        }
    }

    fn command(&self) -> u16 {
        u16::from_le_bytes([
            self.config[usize::from(COMMAND)],
            self.config[usize::from(COMMAND) + 1],
        ])
    }

    /// Where I/O BAR `index` decodes now: I/O decode on, placed past the legacy ports.
    fn io_address(&self, index: usize) -> Option<u16> {
        let bar = self.bars[index].as_ref().filter(|bar| bar.io)?;
        let base = u64::from(self.dword(BAR0 + 4 * index as u8) & !0x3);
        let inside = base >= 0x1000 && base + bar.size <= 0x1_0000;
        (self.command() & IO_DECODE != 0 && inside).then_some(base as u16)
    }

    /// The I/O BAR holding `port`, and the offset in it.
    fn decode_port(&self, port: u16) -> Option<(usize, u64)> {
        (0..6).find_map(|index| {
            let base = self.io_address(index)?;
            let size = self.bars[index].as_ref()?.size;
            let port = u64::from(port);
            let base = u64::from(base);
            (port >= base && port < base + size).then(|| (index, port - base))
        })
    }

    fn memory_decode(&self) -> bool {
        let command = u16::from_le_bytes([
            self.config[usize::from(COMMAND)],
            self.config[usize::from(COMMAND) + 1],
        ]);
        command & MEMORY_DECODE != 0
    }

    /// Where BAR `index` decodes now, if it does: decode on, and placed inside the window
    /// (firmware writes all ones while sizing, which must not map anything).
    fn bar_address(&self, index: usize) -> Option<u64> {
        let bar = self.bars[index].as_ref().filter(|bar| !bar.io)?;
        let base = u64::from(self.dword(BAR0 + 4 * index as u8) & !0xF);
        let inside = base >= MEMORY_WINDOW.start && base + bar.size <= MEMORY_WINDOW.end;
        (self.memory_decode() && inside).then_some(base)
    }

    fn rom_address(&self) -> Option<u64> {
        let value = self.dword(ROM_BAR);
        let base = u64::from(value & !0x7FF);
        let inside =
            base >= MEMORY_WINDOW.start && base + self.rom.len() as u64 <= MEMORY_WINDOW.end;
        (!self.rom.is_empty() && value & 1 != 0 && self.memory_decode() && inside).then_some(base)
    }

    /// Mapping changes of the BARs backed by host memory.
    fn remaps(&mut self) -> Vec<MapRequest> {
        let mut requests = Vec::new();
        for index in 0..6 {
            let Some((host, size)) = self.bars[index].as_ref().and_then(|bar| bar.backing) else {
                continue;
            };
            let address = self.bar_address(index);
            if address != self.mapped[index] {
                requests.push(MapRequest {
                    host,
                    size,
                    from: self.mapped[index],
                    to: address,
                });
                self.mapped[index] = address;
            }
        }
        requests
    }

    /// The BAR (or the ROM, as index 6) holding `address`, and the offset in it.
    fn decode(&self, address: u64) -> Option<(usize, u64)> {
        let bars = (0..6).filter_map(|index| {
            let base = self.bar_address(index)?;
            let size = self.bars[index].as_ref()?.size;
            (address >= base && address < base + size).then(|| (index, address - base))
        });
        let rom = self
            .rom_address()
            .filter(|&base| address >= base && address < base + self.rom.len() as u64)
            .map(|base| (6, address - base));
        bars.chain(rom).next()
    }
}

pub struct PciBus {
    address: u32,
    functions: Vec<Function>,
    maps: MapRequests,
}

impl PciBus {
    pub fn i440fx(maps: MapRequests) -> Self {
        Self {
            address: 0,
            functions: vec![
                Function::i440fx_host_bridge(),
                Function::piix3_isa_bridge(),
                Function::piix4_power_management(),
            ],
            maps,
        }
    }

    pub fn add(&mut self, function: Function) {
        self.functions.push(function);
    }

    /// A port inside an I/O BAR; ports nobody decodes float high.
    fn bar_io_read(&mut self, port: u16, size: u8) -> u32 {
        for function in &mut self.functions {
            if let (Some((bar, offset)), Some(device)) = (function.decode_port(port), function.device.as_mut()) {
                let mut data = [0u8; 4];
                device.bar_read(bar, offset, &mut data[..usize::from(size)]);
                return u32::from_le_bytes(data);
            }
        }
        u32::MAX
    }

    fn bar_io_write(&mut self, port: u16, size: u8, value: u32) {
        for function in &mut self.functions {
            if let (Some((bar, offset)), Some(device)) = (function.decode_port(port), function.device.as_mut()) {
                device.bar_write(bar, offset, &value.to_le_bytes()[..usize::from(size)]);
                return;
            }
        }
    }

    /// The function the address register points at, and the register offset.
    fn target(&mut self, port: u16) -> Option<(&mut Function, u8)> {
        let enabled = self.address & 0x8000_0000 != 0;
        let bus = (self.address >> 16) & 0xFF;
        let slot = ((self.address >> 11) & 0x1F) as u8;
        let function = ((self.address >> 8) & 0x07) as u8;
        let offset = (self.address & 0xFC) as u8 + (port - DATA_PORTS.start()) as u8;
        if !enabled || bus != 0 {
            return None;
        }
        self.functions
            .iter_mut()
            .find(|f| f.slot == slot && f.function == function)
            .map(|f| (f, offset))
    }
}

impl Device for PciBus {
    fn io_read(&mut self, port: u16, size: u8) -> u32 {
        if port == ADDRESS_PORT {
            return self.address;
        }
        if !DATA_PORTS.contains(&port) {
            return self.bar_io_read(port, size);
        }
        match self.target(port) {
            Some((function, offset)) => (0..size).fold(0, |value, byte| {
                value | u32::from(function.read(offset.wrapping_add(byte))) << (8 * byte)
            }),
            // No device there: all ones, which firmware reads as an empty slot.
            None => u32::MAX,
        }
    }

    fn io_write(&mut self, port: u16, size: u8, value: u32) {
        if port == ADDRESS_PORT {
            if size == 4 {
                self.address = value;
            }
            return;
        }
        if !DATA_PORTS.contains(&port) {
            return self.bar_io_write(port, size, value);
        }
        let maps = self.maps.clone();
        if let Some((function, offset)) = self.target(port) {
            for byte in 0..size {
                function.write(offset.wrapping_add(byte), (value >> (8 * byte)) as u8);
            }
            let requests = function.remaps();
            if !requests.is_empty() {
                maps.lock()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .extend(requests);
            }
        }
    }

    fn mmio_read(&mut self, address: u64, data: &mut [u8]) {
        for function in &mut self.functions {
            match function.decode(address) {
                Some((6, offset)) => {
                    for (index, byte) in data.iter_mut().enumerate() {
                        *byte = function
                            .rom
                            .get(offset as usize + index)
                            .copied()
                            .unwrap_or(0xFF);
                    }
                    return;
                }
                Some((bar, offset)) => {
                    match &mut function.device {
                        Some(device) => device.bar_read(bar, offset, data),
                        None => data.fill(0xFF),
                    }
                    return;
                }
                None => {}
            }
        }
        data.fill(0xFF);
    }

    fn mmio_write(&mut self, address: u64, data: &[u8]) {
        for function in &mut self.functions {
            if let Some((bar, offset)) = function.decode(address) {
                if let (true, Some(device)) = (bar < 6, &mut function.device) {
                    device.bar_write(bar, offset, data);
                }
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bus() -> PciBus {
        PciBus::i440fx(MapRequests::default())
    }

    fn select(bus: &mut PciBus, slot: u32, offset: u32) {
        bus.io_write(ADDRESS_PORT, 4, 0x8000_0000 | slot << 11 | offset);
    }

    fn write(bus: &mut PciBus, slot: u32, offset: u32, value: u32) {
        select(bus, slot, offset);
        bus.io_write(0xCFC, 4, value);
    }

    fn read(bus: &mut PciBus, slot: u32, offset: u32) -> u32 {
        select(bus, slot, offset);
        bus.io_read(0xCFC, 4)
    }

    #[test]
    fn finds_the_host_bridge() {
        let mut bus = bus();
        assert_eq!(read(&mut bus, 0, 0), 0x1237_8086);
        select(&mut bus, 0, 0);
        assert_eq!(bus.io_read(0xCFE, 2), 0x1237);
    }

    #[test]
    fn empty_slots_read_all_ones() {
        let mut bus = bus();
        assert_eq!(read(&mut bus, 5, 0), u32::MAX);
    }

    #[test]
    fn ids_are_read_only_but_registers_are_not() {
        let mut bus = bus();
        write(&mut bus, 0, 0, 0);
        assert_eq!(read(&mut bus, 0, 0), 0x1237_8086);
        select(&mut bus, 0, 0x58);
        bus.io_write(0xCFD, 1, 0x30); // PAM0 at 0x59.
        assert_eq!(bus.io_read(0xCFD, 1), 0x30);
    }

    #[test]
    fn functions_without_bars_size_to_nothing() {
        let mut bus = bus();
        write(&mut bus, 0, 0x10, u32::MAX);
        assert_eq!(read(&mut bus, 0, 0x10), 0);
    }

    struct Registers;

    impl PciDevice for Registers {
        fn bar_read(&mut self, bar: usize, offset: u64, data: &mut [u8]) {
            data.fill(bar as u8 * 0x10 + offset as u8);
        }
    }

    fn with_card() -> (PciBus, MapRequests) {
        let maps = MapRequests::default();
        let mut bus = PciBus::i440fx(maps.clone());
        let video = Bar {
            size: 16 << 20,
            io: false,
            prefetchable: true,
            backing: Some((0x1000, 16 << 20)),
        };
        let registers = Bar {
            size: 0x1000,
            io: false,
            prefetchable: false,
            backing: None,
        };
        let card = Function::new(2, 0, 0x1234, 0x1111, 0x03_80_00, false)
            .with_bar(0, video)
            .with_bar(2, registers)
            .with_rom(vec![0x55, 0xAA, 0x40])
            .with_device(Registers);
        bus.add(card);
        (bus, maps)
    }

    #[test]
    fn bars_size_place_and_map() {
        let (mut bus, maps) = with_card();
        write(&mut bus, 2, 0x10, u32::MAX);
        assert_eq!(read(&mut bus, 2, 0x10), 0xFF00_0008); // 16 MB, prefetchable.
        write(&mut bus, 2, 0x18, u32::MAX);
        assert_eq!(read(&mut bus, 2, 0x18), 0xFFFF_F000);
        write(&mut bus, 2, 0x30, u32::MAX);
        assert_eq!(read(&mut bus, 2, 0x30), 0xFFFF_F801); // 2 KB ROM.
        // Sizing with decode on must not map at 0xFF000000.
        write(&mut bus, 2, 0x04, 0x0002);
        assert!(maps.lock().unwrap().is_empty());
        write(&mut bus, 2, 0x10, 0xFD00_0000);
        let request = maps.lock().unwrap().pop().unwrap();
        assert_eq!((request.from, request.to), (None, Some(0xFD00_0000)));
        // Moving it unmaps the old place.
        write(&mut bus, 2, 0x10, 0xFC00_0000);
        let request = maps.lock().unwrap().pop().unwrap();
        assert_eq!(
            (request.from, request.to),
            (Some(0xFD00_0000), Some(0xFC00_0000))
        );
    }

    #[test]
    fn bar_and_rom_accesses_reach_their_device() {
        let (mut bus, _) = with_card();
        write(&mut bus, 2, 0x18, 0xFEBF_0000);
        write(&mut bus, 2, 0x30, 0xFEB0_0001);
        write(&mut bus, 2, 0x04, 0x0002);
        let mut data = [0u8; 1];
        bus.mmio_read(0xFEBF_0005, &mut data);
        assert_eq!(data, [0x25]); // BAR 2, offset 5.
        let mut rom = [0u8; 2];
        bus.mmio_read(0xFEB0_0000, &mut rom);
        assert_eq!(rom, [0x55, 0xAA]);
    }
}
