//! An Intel 82540EM gigabit network card ("e1000"), which Linux and Windows drive without
//! extra drivers, as VirtualBox's and QEMU's default card. Registers in BAR 0 (memory) and
//! BAR 1 (I/O, an address and data window); packets move through rings of descriptors in
//! guest RAM. Checksum offload and TCP segmentation are done here, as the card would.

use std::collections::VecDeque;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, MutexGuard};

use crate::devices::Interrupts;
use crate::devices::pci::{Bar, Function, PciDevice};
use crate::memory::Dma;
use crate::net::packet;

const REGISTERS: usize = 0x20000;

const CTRL: usize = 0x0000;
const STATUS: usize = 0x0008;
const EECD: usize = 0x0010;
const EERD: usize = 0x0014;
const MDIC: usize = 0x0020;
const ICR: usize = 0x00C0;
const ICS: usize = 0x00C8;
const IMS: usize = 0x00D0;
const IMC: usize = 0x00D8;
const RCTL: usize = 0x0100;
const TCTL: usize = 0x0400;
const RDBAL: usize = 0x2800;
const RDBAH: usize = 0x2804;
const RDLEN: usize = 0x2808;
const RDH: usize = 0x2810;
const RDT: usize = 0x2818;
const TDBAL: usize = 0x3800;
const TDBAH: usize = 0x3804;
const TDLEN: usize = 0x3808;
const TDH: usize = 0x3810;
const TDT: usize = 0x3818;
const RAL0: usize = 0x5400;
const RAH0: usize = 0x5404;

const CTRL_RESET: u32 = 1 << 26;
const STATUS_LU: u32 = 0x02;
// PHY status (register 1) and PHY specific status (register 17) link bits.
const PHY_LINK: u16 = 0x0004;
const PHY_SPECIFIC_LINK: u16 = 0x0400;
const CTRL_PHY_RESET: u32 = 1 << 31;
// Interrupt causes.
const ICR_TXDW: u32 = 0x01;
const ICR_LSC: u32 = 0x04;
const ICR_RXT0: u32 = 0x80;
const ICR_RXO: u32 = 0x40;
// Receive and transmit control.
const RCTL_EN: u32 = 0x02;
/// Strip the Ethernet CRC: unless the driver sets it, frames arrive with their 4 CRC bytes,
/// which drivers then remove.
const RCTL_SECRC: u32 = 1 << 26;
const TCTL_EN: u32 = 0x02;
// EEPROM, as Linux reads it for this model: bit-banged Microwire through EECD.
const EECD_SK: u32 = 0x01;
const EECD_CS: u32 = 0x02;
const EECD_DI: u32 = 0x04;
const EECD_DO: u32 = 0x08;
const EECD_GNT: u32 = 0x80;
const EECD_PRES: u32 = 0x100;
// Transmit descriptor command bits.
const TX_EOP: u8 = 0x01;
const TX_RS: u8 = 0x08;
const TX_DEXT: u8 = 0x20;
const TX_TSE: u8 = 0x04; // In a data descriptor's command, with DEXT.
// Context descriptor command: IP (IPv4) and TCP.
const CONTEXT_TCP: u8 = 0x01;
const CONTEXT_IP: u8 = 0x02;

/// The checksum and segmentation offsets the driver sets in a context descriptor.
#[derive(Default, Clone, Copy)]
struct Context {
    ip_start: usize,
    ip_offset: usize,
    tcp_start: usize,
    tcp_offset: usize,
    tcp_end: usize,
    header_length: usize,
    mss: usize,
    ipv4: bool,
    tcp: bool,
}

#[derive(Default)]
struct Eeprom {
    previous: u32,
    input: u32,
    bits_in: u32,
    bits_out: u32,
    reading: bool,
}

pub struct E1000 {
    registers: Vec<u32>,
    eeprom: [u16; 64],
    eeprom_state: Eeprom,
    phy: [u16; 32],
    io_address: u32,
    context: Context,
    /// The frame being gathered from data descriptors, and its offload options.
    pending: Vec<u8>,
    pending_checksums: u8,
    pending_segmentation: bool,
    dma: Dma,
    interrupts: Interrupts,
    line: u8,
    /// Frames for the guest, waiting for receive descriptors.
    incoming: VecDeque<Vec<u8>>,
    to_network: Sender<Vec<u8>>,
    /// The cable is plugged in: the link is up and frames pass.
    connected: bool,
}

impl E1000 {
    pub fn new(mac: [u8; 6], dma: Dma, interrupts: Interrupts, to_network: Sender<Vec<u8>>) -> Self {
        let mut eeprom = [0u16; 64];
        for (index, pair) in mac.chunks(2).enumerate() {
            eeprom[index] = u16::from_le_bytes([pair[0], pair[1]]);
        }
        eeprom[0x0A] = 0x4408; // Initialization control: valid, 82540EM defaults.
        eeprom[0x0D] = 0x100E; // Device id.
        eeprom[0x0E] = 0x8086;
        // The checksum word makes all 64 sum to 0xBABA.
        let sum = eeprom[..0x3F].iter().fold(0u16, |sum, word| sum.wrapping_add(*word));
        eeprom[0x3F] = 0xBABAu16.wrapping_sub(sum);
        let mut phy = [0u16; 32];
        phy[0] = 0x1140; // Auto-negotiation on, full duplex, 1000 Mb/s.
        phy[1] = 0x796D; // Link up, negotiation complete.
        phy[2] = 0x0141; // Marvell 88E1011.
        phy[3] = 0x0C20;
        phy[4] = 0x0DE1;
        phy[5] = 0x41E1;
        phy[9] = 0x0E00;
        phy[10] = 0x3C00;
        phy[17] = 0xAC00; // 1000 Mb/s, full duplex, resolved, link.
        let mut card = Self {
            registers: vec![0; REGISTERS / 4],
            eeprom,
            eeprom_state: Eeprom::default(),
            phy,
            io_address: 0,
            context: Context::default(),
            pending: Vec::new(),
            pending_checksums: 0,
            pending_segmentation: false,
            dma,
            interrupts,
            line: 0,
            incoming: VecDeque::new(),
            to_network,
            connected: true,
        };
        card.reset(mac);
        card
    }

    /// Plugs the cable in or pulls it: without one the link is down and no frame passes.
    pub fn with_cable(mut self, connected: bool) -> Self {
        self.connected = connected;
        let mac = self.mac();
        self.reset(mac);
        let link = |word: &mut u16, bit: u16| *word = if connected { *word | bit } else { *word & !bit };
        link(&mut self.phy[1], PHY_LINK);
        link(&mut self.phy[17], PHY_SPECIFIC_LINK);
        self
    }

    fn reset(&mut self, mac: [u8; 6]) {
        self.registers.fill(0);
        // Link up (when cabled), full duplex, 1000 Mb/s.
        self.registers[STATUS / 4] = if self.connected { 0x8008_0783 } else { 0x8008_0783 & !STATUS_LU };
        self.registers[RAL0 / 4] = u32::from_le_bytes([mac[0], mac[1], mac[2], mac[3]]);
        self.registers[RAH0 / 4] = u32::from(u16::from_le_bytes([mac[4], mac[5]])) | 0x8000_0000;
        self.pending.clear();
    }

    fn mac(&self) -> [u8; 6] {
        let low = self.registers[RAL0 / 4].to_le_bytes();
        let high = self.registers[RAH0 / 4].to_le_bytes();
        [low[0], low[1], low[2], low[3], high[0], high[1]]
    }

    /// The card as a PCI function in `slot`.
    pub fn function(slot: u8, card: Arc<Mutex<E1000>>) -> Function {
        let registers = Bar {
            size: REGISTERS as u64,
            io: false,
            prefetchable: false,
            backing: None,
        };
        let window = Bar {
            size: 64,
            io: true,
            prefetchable: false,
            backing: None,
        };
        Function::new(slot, 0, 0x8086, 0x100E, 0x02_00_00, false)
            .with_bar(0, registers)
            .with_bar(1, window)
            .with_interrupt_pin(1)
            .with_device(Card(card))
    }

    /// Frames from the network for the guest: one interrupt for the lot.
    pub fn receive(&mut self, frames: impl IntoIterator<Item = Vec<u8>>) {
        if !self.connected {
            return;
        }
        for frame in frames {
            if self.incoming.len() < 256 {
                self.incoming.push_back(frame);
            }
        }
        self.deliver();
    }

    fn cause(&mut self, causes: u32) {
        self.registers[ICR / 4] |= causes;
        if self.registers[ICR / 4] & self.registers[IMS / 4] != 0 && (1..16).contains(&self.line) {
            self.interrupts.raise(self.line);
        }
    }

    fn ring(&self, low: usize, high: usize, length: usize) -> (u64, u32) {
        let base = u64::from(self.registers[low / 4]) | u64::from(self.registers[high / 4]) << 32;
        (base, self.registers[length / 4] / 16)
    }

    /// Puts waiting frames into the guest's receive descriptors.
    fn deliver(&mut self) {
        if self.registers[RCTL / 4] & RCTL_EN == 0 {
            return;
        }
        let (base, count) = self.ring(RDBAL, RDBAH, RDLEN);
        if count == 0 {
            return;
        }
        let mut delivered = false;
        while !self.incoming.is_empty() {
            let head = self.registers[RDH / 4] % count;
            let tail = self.registers[RDT / 4] % count;
            if head == tail {
                // No free descriptor: the guest has not caught up.
                self.cause(ICR_RXO);
                break;
            }
            let descriptor = base + u64::from(head) * 16;
            let mut entry = [0u8; 16];
            if !self.dma.read(descriptor, &mut entry) {
                break;
            }
            let buffer = u64::from_le_bytes(entry[0..8].try_into().expect("8 bytes"));
            let Some(mut data) = self.incoming.pop_front() else { break };
            // Short frames are padded to Ethernet's minimum; the card strips nothing.
            if data.len() < 60 {
                data.resize(60, 0);
            }
            if self.registers[RCTL / 4] & RCTL_SECRC == 0 {
                data.extend(crc32(&data).to_le_bytes());
            }
            self.dma.write(buffer, &data);
            entry[8..10].copy_from_slice(&(data.len() as u16).to_le_bytes());
            entry[10..12].fill(0); // Checksum.
            entry[12] = 0x03; // Descriptor done, end of packet.
            entry[13] = 0; // No errors.
            self.dma.write(descriptor, &entry);
            self.registers[RDH / 4] = (head + 1) % count;
            delivered = true;
        }
        if delivered {
            self.cause(ICR_RXT0);
        }
    }

    /// Sends what the guest queued, from the head to the tail of the transmit ring.
    fn transmit(&mut self) {
        if self.registers[TCTL / 4] & TCTL_EN == 0 {
            return;
        }
        let (base, count) = self.ring(TDBAL, TDBAH, TDLEN);
        if count == 0 {
            return;
        }
        let mut done = false;
        while self.registers[TDH / 4] % count != self.registers[TDT / 4] % count {
            let head = self.registers[TDH / 4] % count;
            let descriptor = base + u64::from(head) * 16;
            let mut entry = [0u8; 16];
            if !self.dma.read(descriptor, &mut entry) {
                break;
            }
            self.descriptor(&entry);
            let command = entry[11];
            if command & TX_RS != 0 {
                entry[12] |= 0x01; // Descriptor done.
                self.dma.write(descriptor, &entry);
            }
            self.registers[TDH / 4] = (head + 1) % count;
            done = true;
        }
        if done {
            self.cause(ICR_TXDW);
        }
    }

    fn descriptor(&mut self, entry: &[u8; 16]) {
        let command = entry[11];
        let extended = command & TX_DEXT != 0;
        let kind = (entry[10] >> 4) & 0x0F;
        if extended && kind == 0 {
            // Context descriptor: where checksums go, and segmentation sizes.
            let mss = u16::from_le_bytes([entry[14], entry[15]]);
            self.context = Context {
                ip_start: usize::from(entry[0]),
                ip_offset: usize::from(entry[1]),
                tcp_start: usize::from(entry[4]),
                tcp_offset: usize::from(entry[5]),
                tcp_end: usize::from(u16::from_le_bytes([entry[6], entry[7]])),
                header_length: usize::from(entry[13]),
                mss: usize::from(mss),
                ipv4: entry[10] & CONTEXT_IP != 0,
                tcp: entry[10] & CONTEXT_TCP != 0,
            };
            return;
        }
        let address = u64::from_le_bytes(entry[0..8].try_into().expect("8 bytes"));
        let length = if extended {
            (u32::from_le_bytes([entry[8], entry[9], entry[10], 0]) & 0xF_FFFF) as usize
        } else {
            usize::from(u16::from_le_bytes([entry[8], entry[9]]))
        };
        let start = self.pending.len();
        self.pending.resize(start + length, 0);
        if !self.dma.read(address, &mut self.pending[start..]) {
            self.pending.truncate(start);
        }
        if extended {
            // Data descriptor: its options (insert IP / TCP checksums) and segmentation.
            self.pending_checksums |= entry[13];
            self.pending_segmentation |= command & TX_TSE != 0;
        }
        if command & TX_EOP != 0 {
            let frame = std::mem::take(&mut self.pending);
            let (checksums, segmented) = (self.pending_checksums, self.pending_segmentation);
            self.pending_checksums = 0;
            self.pending_segmentation = false;
            if segmented && self.context.mss > 0 {
                self.segment(&frame);
            } else {
                let mut frame = frame;
                self.offload(&mut frame, checksums);
                if self.connected {
                    let _ = self.to_network.send(frame);
                }
            }
        }
    }

    /// Inserts the checksums the driver left to the card.
    fn offload(&self, frame: &mut [u8], checksums: u8) {
        let context = self.context;
        if checksums & 0x01 != 0 {
            insert_checksum(frame, context.ip_start, context.ip_offset, frame.len().min(context.tcp_start.max(context.ip_start + 20)), 0);
        }
        if checksums & 0x02 != 0 {
            let end = if context.tcp_end == 0 { frame.len() } else { (context.tcp_end + 1).min(frame.len()) };
            insert_checksum(frame, context.tcp_start, context.tcp_offset, end, 0);
        }
    }

    /// TCP segmentation: one big frame into MSS-sized segments, headers fixed for each.
    fn segment(&self, frame: &[u8]) {
        let context = self.context;
        let header = context.header_length.min(frame.len());
        let payload = &frame[header..];
        let ip_start = context.ip_start;
        let tcp_start = context.tcp_start;
        if header < tcp_start + 20 || frame.len() < ip_start + 20 {
            return;
        }
        let base_sequence = packet::be32(frame, tcp_start + 4);
        let base_id = packet::be16(frame, ip_start + 4);
        let chunks: Vec<&[u8]> = payload.chunks(context.mss).collect();
        let last = chunks.len().saturating_sub(1);
        let mut offset = 0u32;
        for (index, chunk) in chunks.iter().enumerate() {
            let mut segment = frame[..header].to_vec();
            segment.extend_from_slice(chunk);
            if context.ipv4 {
                let total = (segment.len() - ip_start) as u16;
                segment[ip_start + 2..ip_start + 4].copy_from_slice(&total.to_be_bytes());
                let id = base_id.wrapping_add(index as u16);
                segment[ip_start + 4..ip_start + 6].copy_from_slice(&id.to_be_bytes());
                segment[ip_start + 10..ip_start + 12].fill(0);
                let ip_header = usize::from(segment[ip_start] & 0x0F) * 4;
                let sum = packet::checksum(&segment[ip_start..ip_start + ip_header], 0);
                segment[ip_start + 10..ip_start + 12].copy_from_slice(&sum.to_be_bytes());
            }
            if context.tcp {
                let sequence = base_sequence.wrapping_add(offset);
                segment[tcp_start + 4..tcp_start + 8].copy_from_slice(&sequence.to_be_bytes());
                if index != last {
                    // FIN and PSH only on the last segment.
                    segment[tcp_start + 13] &= !(packet::TCP_FIN | packet::TCP_PSH);
                }
                let length = segment.len() - tcp_start;
                let source = packet::ip(&segment, ip_start + 12);
                let destination = packet::ip(&segment, ip_start + 16);
                segment[tcp_start + 16..tcp_start + 18].fill(0);
                let sum = packet::checksum(
                    &segment[tcp_start..],
                    packet::pseudo_header(source, destination, packet::PROTOCOL_TCP, length),
                );
                segment[tcp_start + 16..tcp_start + 18].copy_from_slice(&sum.to_be_bytes());
            }
            offset = offset.wrapping_add(chunk.len() as u32);
            if self.connected {
                let _ = self.to_network.send(segment);
            }
        }
    }

    fn eeprom_control(&mut self, value: u32) {
        let state = &mut self.eeprom_state;
        let previous = state.previous;
        state.previous = value;
        if value & EECD_CS == 0 {
            return;
        }
        if (value ^ previous) & EECD_CS != 0 {
            // Chip select rising: a new command.
            *state = Eeprom {
                previous: value,
                ..Eeprom::default()
            };
        }
        if (value ^ previous) & EECD_SK == 0 {
            return;
        }
        if value & EECD_SK == 0 {
            state.bits_out = state.bits_out.wrapping_add(1);
            return;
        }
        state.input = state.input << 1 | u32::from(value & EECD_DI != 0);
        state.bits_in += 1;
        if state.bits_in == 9 && !state.reading {
            // Opcode 110 (read) and a 6-bit address.
            state.bits_out = ((state.input & 0x3F) << 4).wrapping_sub(1);
            state.reading = (state.input >> 6) & 7 == 6;
        }
    }

    fn eeprom_status(&self) -> u32 {
        let state = &self.eeprom_state;
        let mut value = EECD_PRES | EECD_GNT | state.previous;
        let word = self.eeprom[((state.bits_out >> 4) & 0x3F) as usize];
        let bit = (word >> ((state.bits_out & 0xF) ^ 0xF)) & 1;
        if !state.reading || bit != 0 {
            value |= EECD_DO;
        } else {
            value &= !EECD_DO;
        }
        value
    }

    fn read(&mut self, offset: usize) -> u32 {
        match offset {
            EECD => self.eeprom_status(),
            ICR => std::mem::take(&mut self.registers[ICR / 4]),
            0x4000..=0x40FF => std::mem::take(&mut self.registers[offset / 4]), // Statistics.
            _ => self.registers.get(offset / 4).copied().unwrap_or(0),
        }
    }

    fn write(&mut self, offset: usize, value: u32) {
        match offset {
            CTRL => {
                if value & CTRL_RESET != 0 {
                    let mac = self.mac();
                    self.reset(mac);
                    return;
                }
                // No interrupt: drivers write CTRL in the middle of their link checks, and a
                // link change signalled then makes them start over, forever.
                self.registers[CTRL / 4] = value & !(CTRL_RESET | CTRL_PHY_RESET);
            }
            EECD => self.eeprom_control(value),
            EERD => {
                // Newer EEPROM interface: start bit 0, address bits 8-15, done bit 4.
                let address = ((value >> 8) & 0xFF) as usize;
                let word = self.eeprom.get(address).copied().unwrap_or(0);
                self.registers[EERD / 4] = u32::from(word) << 16 | 0x10 | (value & 0xFF00);
            }
            MDIC => {
                let mut link_changed = false;
                let register = ((value >> 16) & 0x1F) as usize;
                let phy_address = (value >> 21) & 0x1F;
                let read = value & (1 << 27) != 0;
                let mut result = value & 0x0FFF_FFFF;
                if phy_address == 1 {
                    if read {
                        result = (result & !0xFFFF) | u32::from(self.phy[register]);
                    } else if register != 1 {
                        // Reset and restart-negotiation bits clear themselves.
                        self.phy[register] = if register == 0 { value as u16 & !0x8200 } else { value as u16 };
                        if register == 0 && value & 0x0200 != 0 {
                            // Negotiation restarted: it completes at once, link up.
                            link_changed = true;
                        }
                    }
                } else {
                    result |= 1 << 30; // Error: no such PHY.
                }
                self.registers[MDIC / 4] = result | 1 << 28; // Ready.
                if link_changed {
                    self.cause(ICR_LSC);
                }
            }
            ICR => self.registers[ICR / 4] &= !value,
            ICS => self.cause(value),
            IMS => {
                self.registers[IMS / 4] |= value;
                self.cause(0);
            }
            IMC => self.registers[IMS / 4] &= !value,
            RCTL => {
                self.registers[RCTL / 4] = value;
                self.deliver();
            }
            RDT => {
                self.registers[RDT / 4] = value & 0xFFFF;
                self.deliver();
            }
            TDT => {
                self.registers[TDT / 4] = value & 0xFFFF;
                self.transmit();
            }
            TCTL => {
                self.registers[TCTL / 4] = value;
                self.transmit();
            }
            STATUS => {}
            _ => {
                if let Some(register) = self.registers.get_mut(offset / 4) {
                    *register = value;
                }
            }
        }
    }
}

/// The Ethernet frame check sequence.
fn crc32(data: &[u8]) -> u32 {
    let mut crc = u32::MAX;
    for byte in data {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
        }
    }
    !crc
}

/// Writes at `at` the checksum of `frame[start..end]`; a TCP or UDP checksum there already
/// holds the pseudo header's sum, put by the driver.
fn insert_checksum(frame: &mut [u8], start: usize, at: usize, end: usize, initial: u32) {
    if at + 2 > frame.len() || start >= end || end > frame.len() {
        return;
    }
    let existing = u32::from(packet::be16(frame, at));
    frame[at..at + 2].fill(0);
    let sum = packet::checksum(&frame[start..end], initial + existing);
    frame[at..at + 2].copy_from_slice(&sum.to_be_bytes());
}

/// The card behind its PCI function.
struct Card(Arc<Mutex<E1000>>);

impl Card {
    fn lock(&self) -> MutexGuard<'_, E1000> {
        self.0.lock().unwrap_or_else(|poison| poison.into_inner())
    }
}

fn word(data: &[u8]) -> u32 {
    let mut bytes = [0u8; 4];
    let length = data.len().min(4);
    bytes[..length].copy_from_slice(&data[..length]);
    u32::from_le_bytes(bytes)
}

impl PciDevice for Card {
    fn bar_read(&mut self, bar: usize, offset: u64, data: &mut [u8]) {
        let mut card = self.lock();
        let value = match (bar, offset) {
            (0, _) => card.read((offset & !3) as usize) >> (8 * (offset & 3)),
            (1, 0..=3) => card.io_address,
            (1, 4..=7) => {
                let address = card.io_address as usize;
                card.read(address & (REGISTERS - 1) & !3)
            }
            _ => 0,
        };
        let bytes = value.to_le_bytes();
        for (index, byte) in data.iter_mut().enumerate() {
            *byte = bytes.get(index).copied().unwrap_or(0);
        }
    }

    fn bar_write(&mut self, bar: usize, offset: u64, data: &[u8]) {
        let mut card = self.lock();
        let value = word(data);
        match (bar, offset) {
            (0, _) => card.write((offset & !3) as usize, value),
            (1, 0..=3) => card.io_address = value,
            (1, 4..=7) => {
                let address = card.io_address as usize & (REGISTERS - 1) & !3;
                card.write(address, value);
            }
            _ => {}
        }
    }

    fn config_write(&mut self, offset: u8, value: u8) {
        if offset == 0x3C {
            self.lock().line = value;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn card() -> (E1000, mpsc::Receiver<Vec<u8>>) {
        let (sender, receiver) = mpsc::channel();
        let pic = Arc::new(Mutex::new(crate::devices::Pic::new()));
        let ioapic = Arc::new(Mutex::new(crate::devices::IoApic::new(|_| {})));
        let interrupts = Interrupts::new(pic, ioapic);
        (E1000::new([0x52, 0x54, 0, 0x12, 0x34, 0x56], Dma::default(), interrupts, sender), receiver)
    }

    #[test]
    fn eeprom_checksum_and_mac() {
        let (card, _) = card();
        let sum = card.eeprom.iter().fold(0u16, |sum, word| sum.wrapping_add(*word));
        assert_eq!(sum, 0xBABA);
        assert_eq!(card.mac(), [0x52, 0x54, 0, 0x12, 0x34, 0x56]);
    }

    /// Reads EEPROM word 1 the way Linux does on this model: Microwire, bit by bit.
    #[test]
    fn microwire_read() {
        let (mut card, _) = card();
        let clock = |card: &mut E1000, bit: u32| {
            let base = EECD_CS | if bit != 0 { EECD_DI } else { 0 };
            card.write(EECD, base);
            card.write(EECD, base | EECD_SK);
            card.write(EECD, base);
        };
        card.write(EECD, 0);
        card.write(EECD, EECD_CS);
        for bit in [1, 1, 0] {
            clock(&mut card, bit); // Read opcode.
        }
        for shift in (0..6).rev() {
            clock(&mut card, (1 >> shift) & 1); // Address 1.
        }
        let mut word = 0u16;
        for _ in 0..16 {
            card.write(EECD, EECD_CS | EECD_SK);
            word = word << 1 | u16::from(card.read(EECD) & EECD_DO != 0);
            card.write(EECD, EECD_CS);
        }
        assert_eq!(word, card.eeprom[1]);
    }

    #[test]
    fn phy_reports_link() {
        let (mut card, _) = card();
        card.write(MDIC, 1 << 27 | 1 << 21 | 1 << 16);
        assert_eq!(card.read(MDIC) & 0xFFFF, 0x796D);
        assert_ne!(card.read(MDIC) & 1 << 28, 0);
    }

    #[test]
    fn an_unplugged_cable_has_no_link() {
        let (card, receiver) = card();
        let mut card = card.with_cable(false);
        assert_eq!(card.read(STATUS) & STATUS_LU, 0);
        card.write(MDIC, 1 << 27 | 1 << 21 | 1 << 16);
        assert_eq!(card.read(MDIC) as u16 & PHY_LINK, 0);
        card.write(CTRL, CTRL_RESET);
        assert_eq!(card.read(STATUS) & STATUS_LU, 0, "a reset keeps the link down");
        card.receive([vec![0u8; 60]]);
        assert!(card.incoming.is_empty());
        assert!(receiver.try_recv().is_err());
        let card = card.with_cable(true);
        assert_ne!(card.registers[STATUS / 4] & STATUS_LU, 0);
    }

    /// A 3000-byte TCP payload split at an MSS of 1000, each segment with good checksums.
    #[test]
    fn tcp_segmentation() {
        let (mut card, receiver) = card();
        let payload = vec![7u8; 3000];
        let ip_packet = packet::tcp(
            (std::net::Ipv4Addr::new(10, 0, 2, 15), 5000),
            (std::net::Ipv4Addr::new(10, 0, 2, 2), 80),
            100,
            1,
            packet::TCP_ACK | packet::TCP_PSH,
            1000,
            None,
            &payload,
        );
        let frame = packet::ethernet([1; 6], [2; 6], packet::ETHERTYPE_IPV4, &ip_packet);
        card.context = Context {
            ip_start: 14,
            ip_offset: 24,
            tcp_start: 34,
            tcp_offset: 50,
            tcp_end: 0,
            header_length: 54,
            mss: 1000,
            ipv4: true,
            tcp: true,
        };
        card.segment(&frame);
        let segments: Vec<Vec<u8>> = receiver.try_iter().collect();
        assert_eq!(segments.len(), 3);
        for (index, segment) in segments.iter().enumerate() {
            assert_eq!(segment.len(), 54 + 1000);
            assert_eq!(packet::checksum(&segment[14..34], 0), 0);
            let tcp = &segment[34..];
            let sum = packet::pseudo_header(packet::ip(segment, 26), packet::ip(segment, 30), packet::PROTOCOL_TCP, tcp.len());
            assert_eq!(packet::checksum(tcp, sum), 0);
            assert_eq!(packet::be32(tcp, 4), 100 + 1000 * index as u32);
        }
    }
}
