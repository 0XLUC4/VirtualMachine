//! USB 1.1 through the PIIX3's UHCI controller (PCI 01.2: I/O BAR 4, interrupt pin D), with
//! one device on port 1: a HID tablet. A tablet reports absolute positions, so the guest
//! pointer sits under the host's without capturing it, and every system drives one without
//! extra drivers, as VirtualBox's and QEMU's.
//!
//! The guest lays its transfers out in RAM (a frame list of queue heads and transfer
//! descriptors); the controller walks them once per millisecond frame, here in batches when
//! the run loop's timer comes.

use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::devices::Interrupts;
use crate::devices::pci::{Bar, Function, PciDevice};
use crate::memory::Dma;

const FRAME: Duration = Duration::from_millis(1);
/// Frames walked per timer wake-up: the schedule runs every 4 ms instead of every 1.
const BATCH: u32 = 4;
/// Frames that may pile up while the machine was busy; older ones are skipped.
const MAX_LATE_FRAMES: u32 = 32;

// Command register.
const RUN: u16 = 0x01;
const HOST_RESET: u16 = 0x02;
const GLOBAL_RESET: u16 = 0x04;
// Status register.
const STATUS_INTERRUPT: u16 = 0x01;
const STATUS_ERROR: u16 = 0x02;
const STATUS_HALTED: u16 = 0x20;
// Port status.
const CONNECTED: u16 = 0x01;
const CONNECT_CHANGED: u16 = 0x02;
const ENABLED: u16 = 0x04;
const ENABLE_CHANGED: u16 = 0x08;
const PORT_ALWAYS_ONE: u16 = 0x80;
const PORT_RESET: u16 = 0x200;
const PORT_WRITABLE: u16 = ENABLED | 0x40 | PORT_RESET | 0x1000;
// Links.
const TERMINATE: u32 = 0x1;
const QUEUE: u32 = 0x2;
// Transfer descriptor control and status.
const ACTIVE: u32 = 1 << 23;
const STALLED: u32 = 1 << 22;
const NAK: u32 = 1 << 19;
const TIMEOUT: u32 = 1 << 18;
const INTERRUPT_ON_COMPLETE: u32 = 1 << 24;
/// Short packet detect: a short IN stops its queue, for the driver to sort out.
const SHORT_PACKET_DETECT: u32 = 1 << 29;
/// Interrupt enable bits: short packet.
const SHORT_PACKET_INTERRUPT: u16 = 0x08;
const STATUS_BITS: u32 = 0x00FF_0000;
const ACTUAL_LENGTH: u32 = 0x7FF;
// Packet ids.
const SETUP: u32 = 0x2D;
const IN: u32 = 0x69;
const OUT: u32 = 0xE1;

/// The USB tablet: descriptors, and the latest pointer state.
struct Tablet {
    address: u8,
    /// SET_ADDRESS takes effect after its status stage.
    pending_address: Option<u8>,
    configuration: u8,
    /// The data stage of the current control request, still to send.
    control: Vec<u8>,
    /// Buttons, X and Y (0..32767, little-endian), wheel.
    report: [u8; 6],
    changed: bool,
}

const DEVICE_DESCRIPTOR: [u8; 18] = [
    18, 0x01, 0x10, 0x01, // USB 1.1.
    0x00, 0x00, 0x00, 8, // Class from the interface, 8-byte control packets.
    0x09, 0x12, 0x1B, 0x7A, // Vendor 0x1209 (pid.codes), product 0x7A1B.
    0x00, 0x01, 1, 2, 0, 1, // Release 1.0, manufacturer and product strings, one configuration.
];

/// HID report: three buttons, X and Y absolute in 0..32767, a relative wheel.
const REPORT_DESCRIPTOR: [u8; 74] = [
    0x05, 0x01, 0x09, 0x02, 0xA1, 0x01, 0x09, 0x01, 0xA1, 0x00, 0x05, 0x09, 0x19, 0x01, 0x29,
    0x03, 0x15, 0x00, 0x25, 0x01, 0x95, 0x03, 0x75, 0x01, 0x81, 0x02, 0x95, 0x01, 0x75, 0x05,
    0x81, 0x01, 0x05, 0x01, 0x09, 0x30, 0x09, 0x31, 0x15, 0x00, 0x26, 0xFF, 0x7F, 0x35, 0x00,
    0x46, 0xFF, 0x7F, 0x75, 0x10, 0x95, 0x02, 0x81, 0x02, 0x05, 0x01, 0x09, 0x38, 0x15, 0x81,
    0x25, 0x7F, 0x35, 0x00, 0x45, 0x00, 0x75, 0x08, 0x95, 0x01, 0x81, 0x06, 0xC0, 0xC0,
];

fn configuration_descriptor() -> Vec<u8> {
    let report_length = REPORT_DESCRIPTOR.len() as u8;
    vec![
        9, 0x02, 34, 0, 1, 1, 0, 0xA0, 50, // One interface, remote wakeup, 100 mA.
        9, 0x04, 0, 0, 1, 0x03, 0, 0, 0, // HID, no boot protocol, one endpoint.
        9, 0x21, 0x11, 0x01, 0, 1, 0x22, report_length, 0, // HID 1.11, one report descriptor.
        7, 0x05, 0x81, 0x03, 8, 0, 10, // Endpoint 1 in, interrupt, 8 bytes, every 10 ms.
    ]
}

fn string_descriptor(index: u8) -> Option<Vec<u8>> {
    let text = match index {
        0 => return Some(vec![4, 0x03, 0x09, 0x04]), // US English.
        1 => "VirtualMachine",
        2 => "Virtual USB Tablet",
        _ => return None,
    };
    let mut out = vec![0, 0x03];
    out.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
    out[0] = out.len() as u8;
    Some(out)
}

enum Reply {
    Data(Vec<u8>),
    Nak,
    Stall,
}

impl Tablet {
    fn new() -> Self {
        Self {
            address: 0,
            pending_address: None,
            configuration: 0,
            control: Vec::new(),
            report: [0, 0, 0, 0, 0, 0],
            changed: false,
        }
    }

    fn reset(&mut self) {
        let report = self.report;
        *self = Self::new();
        self.report = report;
    }

    /// A control request: its data stage queued, or false to stall it.
    fn setup(&mut self, packet: [u8; 8]) -> bool {
        let (kind, request) = (packet[0], packet[1]);
        let value = u16::from_le_bytes([packet[2], packet[3]]);
        let length = usize::from(u16::from_le_bytes([packet[6], packet[7]]));
        let data = match (kind, request) {
            (0x80, 0x06) => match (value >> 8) as u8 {
                0x01 => DEVICE_DESCRIPTOR.to_vec(),
                0x02 => configuration_descriptor(),
                0x03 => match string_descriptor(value as u8) {
                    Some(text) => text,
                    None => return false,
                },
                _ => return false,
            },
            // The interface's HID and report descriptors.
            (0x81, 0x06) => match (value >> 8) as u8 {
                0x21 => configuration_descriptor()[18..27].to_vec(),
                0x22 => REPORT_DESCRIPTOR.to_vec(),
                _ => return false,
            },
            (0x00, 0x05) => {
                self.pending_address = Some(value as u8 & 0x7F);
                Vec::new()
            }
            (0x00, 0x09) => {
                self.configuration = value as u8;
                self.changed = true;
                Vec::new()
            }
            (0x80, 0x08) => vec![self.configuration],
            (0x80..=0x82, 0x00) => vec![0, 0],
            (0x81, 0x0A) => vec![0], // GET_INTERFACE.
            (0xA1, 0x01) => self.report.to_vec(), // GET_REPORT.
            (0xA1, 0x02) => vec![0], // GET_IDLE.
            (0xA1, 0x03) => vec![1], // GET_PROTOCOL: report protocol.
            // SET_IDLE, SET_PROTOCOL, SET_INTERFACE, CLEAR_FEATURE, SET_FEATURE.
            (0x21, 0x0A | 0x0B) | (0x01, 0x0B) | (0x00..=0x02, 0x01 | 0x03) => Vec::new(),
            _ => return false,
        };
        self.control = data;
        self.control.truncate(length);
        true
    }

    fn input(&mut self, endpoint: u32, max: usize) -> Reply {
        match endpoint {
            0 => {
                let take = self.control.len().min(max);
                let chunk: Vec<u8> = self.control.drain(..take).collect();
                // An empty IN is the status stage of a request without data: SET_ADDRESS
                // takes effect now.
                if chunk.is_empty()
                    && let Some(address) = self.pending_address.take()
                {
                    self.address = address;
                }
                Reply::Data(chunk)
            }
            1 if self.configuration != 0 && self.changed => {
                self.changed = false;
                let report = self.report.to_vec();
                self.report[5] = 0; // The wheel moved once.
                Reply::Data(report[..report.len().min(max)].to_vec())
            }
            1 => Reply::Nak,
            _ => Reply::Stall,
        }
    }

    fn pointer(&mut self, x: u16, y: u16, buttons: u8, wheel: i8) {
        let x = (x >> 1).to_le_bytes();
        let y = (y >> 1).to_le_bytes();
        let wheel = (self.report[5] as i8).saturating_add(wheel) as u8;
        self.report = [buttons & 7, x[0], x[1], y[0], y[1], wheel];
        self.changed = true;
    }
}

/// How a transfer descriptor ended.
enum Outcome {
    /// Done; the queue moves to the next one.
    Done,
    /// Done but short, with short packet detect on: the queue stays on it until the driver
    /// moves it (to a control transfer's status stage, say).
    Short,
    /// Not now (the device NAKed, or the descriptor is inactive): the queue stays there.
    Waiting,
    /// Stalled or no device: the queue stops there.
    Halted,
}

pub struct Uhci {
    command: u16,
    status: u16,
    interrupt_enable: u16,
    frame: u16,
    frame_base: u32,
    start_of_frame: u8,
    ports: [u16; 2],
    tablet: Tablet,
    dma: Dma,
    interrupts: Interrupts,
    /// The interrupt line firmware routed pin D to.
    line: u8,
    /// When the last frame walked was due.
    last_frame: Option<Instant>,
}

impl Uhci {
    pub fn new(dma: Dma, interrupts: Interrupts) -> Self {
        Self {
            command: 0,
            status: STATUS_HALTED,
            interrupt_enable: 0,
            frame: 0,
            frame_base: 0,
            start_of_frame: 64,
            ports: [CONNECTED | CONNECT_CHANGED, 0],
            tablet: Tablet::new(),
            dma,
            interrupts,
            line: 0,
            last_frame: None,
        }
    }

    /// The controller as PCI function 01.2, sharing its state with the run loop.
    pub fn function(uhci: Arc<Mutex<Uhci>>) -> Function {
        let bar = Bar {
            size: 32,
            io: true,
            prefetchable: false,
            backing: None,
        };
        Function::new(1, 2, 0x8086, 0x7020, 0x0C_03_00, false)
            .with_bar(4, bar)
            .with_interrupt_pin(4)
            .with_device(UhciDevice(uhci))
    }

    /// Whether the guest drives the tablet: absolute positions reach it then.
    pub fn tablet_active(&self) -> bool {
        self.ports[0] & ENABLED != 0 && self.tablet.configuration != 0 && self.command & RUN != 0
    }

    pub fn pointer(&mut self, x: u16, y: u16, buttons: u8, wheel: i8) {
        self.tablet.pointer(x, y, buttons, wheel);
    }

    fn reset(&mut self) {
        let dma = self.dma.clone();
        let interrupts = self.interrupts.clone();
        let line = self.line;
        *self = Self::new(dma, interrupts);
        self.line = line;
    }

    fn signal(&mut self, events: u16) {
        self.status |= events;
        if self.interrupt_enable != 0 && (1..16).contains(&self.line) {
            self.interrupts.raise(self.line);
        }
    }

    /// Walks the frames due by `now`; returns when to come back.
    pub fn run(&mut self, now: Instant) -> Option<Instant> {
        if self.command & RUN == 0 {
            self.last_frame = None;
            return None;
        }
        let last = *self.last_frame.get_or_insert(now);
        let due = (now.saturating_duration_since(last).as_micros() / FRAME.as_micros()) as u32;
        if due > 0 {
            for _ in 0..due.min(MAX_LATE_FRAMES) {
                self.process_frame();
                self.frame = (self.frame + 1) & 0x7FF;
            }
            self.last_frame = Some(last + FRAME * due);
        }
        Some(self.last_frame.unwrap_or(now) + FRAME * BATCH)
    }

    fn process_frame(&mut self) {
        let entry = u64::from(self.frame_base) + u64::from(self.frame & 0x3FF) * 4;
        let Some(mut link) = self.dma.read_u32(entry) else {
            return;
        };
        let (mut complete, mut error, mut short) = (false, false, false);
        // Bounded: a guest's broken list must not hang the machine.
        for _ in 0..1024 {
            if link & TERMINATE != 0 {
                break;
            }
            let address = u64::from(link & !0xF);
            if link & QUEUE == 0 {
                self.transfer(address, &mut complete, &mut error);
                let Some(next) = self.dma.read_u32(address) else { break };
                link = next;
                continue;
            }
            let (Some(head), Some(mut element)) =
                (self.dma.read_u32(address), self.dma.read_u32(address + 4))
            else {
                break;
            };
            for _ in 0..64 {
                if element & (TERMINATE | QUEUE) != 0 {
                    break;
                }
                let descriptor = u64::from(element & !0xF);
                match self.transfer(descriptor, &mut complete, &mut error) {
                    Outcome::Done => {
                        let Some(next) = self.dma.read_u32(descriptor) else { break };
                        element = next;
                        self.dma.write_u32(address + 4, element);
                    }
                    Outcome::Short => {
                        short = true;
                        break;
                    }
                    Outcome::Waiting | Outcome::Halted => break,
                }
            }
            link = head;
        }
        let mut events = 0;
        if complete || (short && self.interrupt_enable & SHORT_PACKET_INTERRUPT != 0) {
            events |= STATUS_INTERRUPT;
        }
        if error {
            events |= STATUS_ERROR;
        }
        if events != 0 {
            self.signal(events);
        }
    }

    /// Performs one transfer descriptor against the tablet.
    fn transfer(&mut self, descriptor: u64, complete: &mut bool, error: &mut bool) -> Outcome {
        let (Some(control), Some(token), Some(buffer)) = (
            self.dma.read_u32(descriptor + 4),
            self.dma.read_u32(descriptor + 8),
            self.dma.read_u32(descriptor + 12),
        ) else {
            return Outcome::Halted;
        };
        if control & ACTIVE == 0 {
            // Drivers ask for an interrupt at the next frame with an inactive descriptor
            // marked "interrupt on complete" (Linux does, to finish unlinking queues).
            if control & INTERRUPT_ON_COMPLETE != 0 {
                *complete = true;
            }
            return Outcome::Waiting;
        }
        let pid = token & 0xFF;
        let device = ((token >> 8) & 0x7F) as u8;
        let endpoint = (token >> 15) & 0xF;
        let max = match token >> 21 {
            0x7FF => 0,
            length => (length + 1) as usize,
        };
        let present = self.ports[0] & ENABLED != 0 && device == self.tablet.address;
        let finish = |control: u32, extra: u32, length: usize| {
            let actual = if length == 0 { ACTUAL_LENGTH } else { length as u32 - 1 };
            (control & !(ACTIVE | STATUS_BITS | ACTUAL_LENGTH)) | extra | actual
        };
        if !present {
            self.dma.write_u32(descriptor + 4, finish(control, TIMEOUT, 0) & !(3 << 27));
            *error = true;
            return Outcome::Halted;
        }
        let reply = match pid {
            SETUP => {
                let mut packet = [0u8; 8];
                if !self.dma.read(u64::from(buffer), &mut packet) {
                    return Outcome::Halted;
                }
                if self.tablet.setup(packet) { Reply::Data(vec![0; 8]) } else { Reply::Stall }
            }
            OUT => Reply::Data(vec![0; max]),
            IN => self.tablet.input(endpoint, max),
            _ => Reply::Stall,
        };
        match reply {
            Reply::Nak => {
                self.dma.write_u32(descriptor + 4, control | NAK);
                Outcome::Waiting
            }
            Reply::Stall => {
                self.dma.write_u32(descriptor + 4, finish(control, STALLED, 0));
                *error = true;
                Outcome::Halted
            }
            Reply::Data(data) => {
                if pid == IN && !data.is_empty() {
                    self.dma.write(u64::from(buffer), &data);
                }
                self.dma.write_u32(descriptor + 4, finish(control, 0, data.len()));
                if control & INTERRUPT_ON_COMPLETE != 0 {
                    *complete = true;
                }
                if pid == IN && data.len() < max && control & SHORT_PACKET_DETECT != 0 {
                    Outcome::Short
                } else {
                    Outcome::Done
                }
            }
        }
    }

    fn read_register(&self, offset: u64) -> u16 {
        match offset {
            0x00 => self.command,
            0x02 => self.status,
            0x04 => self.interrupt_enable,
            0x06 => self.frame,
            0x08 => self.frame_base as u16,
            0x0A => (self.frame_base >> 16) as u16,
            0x0C => u16::from(self.start_of_frame),
            0x10 => self.ports[0] | PORT_ALWAYS_ONE,
            0x12 => self.ports[1] | PORT_ALWAYS_ONE,
            _ => 0,
        }
    }

    fn write_register(&mut self, offset: u64, value: u16) {
        match offset {
            0x00 => {
                if value & (HOST_RESET | GLOBAL_RESET) != 0 {
                    self.reset();
                    return;
                }
                self.command = value;
                if value & RUN != 0 {
                    self.status &= !STATUS_HALTED;
                } else {
                    self.status |= STATUS_HALTED;
                }
            }
            // Status bits clear when written with 1; "halted" is the controller's own.
            0x02 => self.status &= !(value & 0x1F),
            0x04 => self.interrupt_enable = value & 0x0F,
            0x06 => self.frame = value & 0x7FF,
            0x08 => self.frame_base = (self.frame_base & 0xFFFF_0000) | u32::from(value & 0xF000),
            0x0A => self.frame_base = (self.frame_base & 0xFFFF) | u32::from(value) << 16,
            0x0C => self.start_of_frame = value as u8,
            0x10 | 0x12 => {
                let index = usize::from(offset == 0x12);
                let port = &mut self.ports[index];
                let was_resetting = *port & PORT_RESET != 0;
                let cleared = value & (CONNECT_CHANGED | ENABLE_CHANGED);
                let mut new = (*port & !PORT_WRITABLE & !cleared) | (value & PORT_WRITABLE);
                if new & CONNECTED == 0 {
                    new &= !ENABLED;
                }
                *port = new;
                if index == 0 && was_resetting && value & PORT_RESET == 0 {
                    self.tablet.reset();
                }
            }
            _ => {}
        }
    }
}

/// The controller behind its PCI function.
struct UhciDevice(Arc<Mutex<Uhci>>);

impl UhciDevice {
    fn lock(&self) -> MutexGuard<'_, Uhci> {
        self.0.lock().unwrap_or_else(|poison| poison.into_inner())
    }
}

impl PciDevice for UhciDevice {
    fn bar_read(&mut self, _: usize, offset: u64, data: &mut [u8]) {
        let uhci = self.lock();
        // Registers are 16-bit; the frame list base is read as one 32-bit value too.
        let low = uhci.read_register(offset & !1).to_le_bytes();
        let high = uhci.read_register((offset & !1) + 2).to_le_bytes();
        let bytes = [low[0], low[1], high[0], high[1]];
        let start = (offset & 1) as usize;
        for (index, byte) in data.iter_mut().enumerate() {
            *byte = bytes.get(start + index).copied().unwrap_or(0);
        }
    }

    fn bar_write(&mut self, _: usize, offset: u64, data: &[u8]) {
        let mut uhci = self.lock();
        match data.len() {
            4 => {
                uhci.write_register(offset, u16::from_le_bytes([data[0], data[1]]));
                uhci.write_register(offset + 2, u16::from_le_bytes([data[2], data[3]]));
            }
            2 => uhci.write_register(offset, u16::from_le_bytes([data[0], data[1]])),
            1 if offset == 0x0C => uhci.write_register(offset, u16::from(data[0])),
            1 => {
                let current = uhci.read_register(offset & !1).to_le_bytes();
                let mut bytes = current;
                bytes[(offset & 1) as usize] = data[0];
                uhci.write_register(offset & !1, u16::from_le_bytes(bytes));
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

    fn setup(tablet: &mut Tablet, packet: [u8; 8]) -> Vec<u8> {
        assert!(tablet.setup(packet));
        let mut data = Vec::new();
        while let Reply::Data(chunk) = tablet.input(0, 8) {
            if chunk.is_empty() {
                break;
            }
            data.extend(chunk);
        }
        data
    }

    #[test]
    fn enumeration_as_a_host_does_it() {
        let mut tablet = Tablet::new();
        let device = setup(&mut tablet, [0x80, 0x06, 0, 1, 0, 0, 64, 0]);
        assert_eq!(device.len(), 18);
        assert!(tablet.setup([0x00, 0x05, 3, 0, 0, 0, 0, 0]));
        assert_eq!(tablet.address, 0, "the address waits for the status stage");
        let _ = tablet.input(0, 8);
        assert_eq!(tablet.address, 3);
        let configuration = setup(&mut tablet, [0x80, 0x06, 0, 2, 0, 0, 255, 0]);
        assert_eq!(configuration.len(), 34);
        let report = setup(&mut tablet, [0x81, 0x06, 0, 0x22, 0, 0, 255, 0]);
        assert_eq!(report.len(), REPORT_DESCRIPTOR.len());
        assert!(tablet.setup([0x00, 0x09, 1, 0, 0, 0, 0, 0]));
        assert!(!tablet.setup([0x80, 0x06, 0, 0x07, 0, 0, 8, 0]), "unknown descriptors stall");
    }

    #[test]
    fn reports_follow_the_pointer() {
        let mut tablet = Tablet::new();
        assert!(tablet.setup([0x00, 0x09, 1, 0, 0, 0, 0, 0]));
        let _ = tablet.input(1, 8); // The report after configuration.
        assert!(matches!(tablet.input(1, 8), Reply::Nak));
        tablet.pointer(65535, 0, 1, 1);
        match tablet.input(1, 8) {
            Reply::Data(report) => assert_eq!(report, [1, 0xFF, 0x7F, 0, 0, 1]),
            _ => panic!("no report"),
        }
        assert!(matches!(tablet.input(1, 8), Reply::Nak));
    }

    #[test]
    fn strings_are_utf16() {
        let text = string_descriptor(2).unwrap();
        assert_eq!(text[0] as usize, text.len());
        assert_eq!(&text[2..6], &[b'V', 0, b'i', 0]);
    }
}
