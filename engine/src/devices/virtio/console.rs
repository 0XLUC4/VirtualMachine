//! A virtio console (type 3) with multiple ports ("virtio-serial"), carrying one named port:
//! `com.redhat.spice.0`, where the guest's `spice-vdagentd` finds its SPICE agent channel.
//! VirtualMachine answers on it for the shared clipboard (`vdagent`).
//!
//! Queues: port 0 receive and transmit (0, 1, unused, as QEMU keeps port 0 for consoles),
//! control receive and transmit (2, 3), then port 1 (4, 5).

use std::collections::VecDeque;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};

use super::vdagent::{Agent, ClipboardEvent};
use super::{Queues, Virtio, VirtioDevice, lock};
use crate::kick::Doorbell;

pub const PORT_NAME: &str = "com.redhat.spice.0";
const MULTIPORT: u64 = 1 << 1;
const PORTS: u32 = 2;
const PORT: u32 = 1;
const CONTROL_RECEIVE: usize = 2;
const CONTROL_TRANSMIT: usize = 3;
const PORT_RECEIVE: usize = 4;
const PORT_TRANSMIT: usize = 5;
// Control events.
const DEVICE_READY: u16 = 0;
const DEVICE_ADD: u16 = 1;
const PORT_READY: u16 = 3;
const PORT_OPEN: u16 = 6;
const PORT_NAME_EVENT: u16 = 7;

/// The serial device and the agent behind its port.
pub struct Console {
    agent: Agent,
    /// Control messages and port bytes for the guest, waiting for its buffers.
    control: VecDeque<Vec<u8>>,
    output: VecDeque<u8>,
    /// The guest has the port open.
    open: bool,
}

fn control(id: u32, event: u16, value: u16, data: &[u8]) -> Vec<u8> {
    let mut message = id.to_le_bytes().to_vec();
    message.extend(event.to_le_bytes());
    message.extend(value.to_le_bytes());
    message.extend(data);
    message
}

impl Console {
    pub fn new(events: Sender<ClipboardEvent>) -> Self {
        Self {
            agent: Agent::new(events),
            control: VecDeque::new(),
            output: VecDeque::new(),
            open: false,
        }
    }

    /// Bytes for the guest's port; dropped while it is closed, as a guest discards them.
    fn send(&mut self, bytes: &[u8], queues: &mut Queues) {
        if self.open {
            self.output.extend(bytes);
            self.flush(queues);
        }
    }

    fn flush(&mut self, queues: &mut Queues) {
        while !self.control.is_empty() {
            let Some(chain) = queues.pop(CONTROL_RECEIVE) else {
                break;
            };
            let message = self.control.pop_front().expect("not empty");
            queues.answer(CONTROL_RECEIVE, &chain, &message);
        }
        while !self.output.is_empty() {
            let Some(chain) = queues.pop(PORT_RECEIVE) else {
                break;
            };
            let take = chain.capacity().min(self.output.len());
            let bytes: Vec<u8> = self.output.drain(..take).collect();
            queues.answer(PORT_RECEIVE, &chain, &bytes);
        }
    }

    fn on_control(&mut self, message: &[u8], queues: &mut Queues) {
        if message.len() < 8 {
            return;
        }
        let id = u32::from_le_bytes(message[0..4].try_into().expect("4 bytes"));
        let event = u16::from_le_bytes([message[4], message[5]]);
        let value = u16::from_le_bytes([message[6], message[7]]);
        match event {
            DEVICE_READY if value == 1 => self.control.push_back(control(PORT, DEVICE_ADD, 0, &[])),
            PORT_READY if id == PORT && value == 1 => {
                let mut name = PORT_NAME.as_bytes().to_vec();
                name.push(0);
                self.control.push_back(control(PORT, PORT_NAME_EVENT, 1, &name));
                // The host end is connected, as a SPICE client would be.
                self.control.push_back(control(PORT, PORT_OPEN, 1, &[]));
            }
            PORT_OPEN if id == PORT => {
                self.open = value == 1;
                self.output.clear();
                if self.open {
                    let hello = self.agent.opened();
                    self.send(&hello, queues);
                }
            }
            _ => {}
        }
    }
}

impl VirtioDevice for Console {
    fn device_type(&self) -> u16 {
        3
    }

    fn features(&self) -> u64 {
        MULTIPORT
    }

    fn queue_count(&self) -> usize {
        (PORTS as usize + 1) * 2
    }

    fn config(&self) -> Vec<u8> {
        // Columns, rows, port count, emergency write.
        let mut config = vec![0u8; 4];
        config.extend(PORTS.to_le_bytes());
        config.extend(0u32.to_le_bytes());
        config
    }

    fn notify(&mut self, queue: usize, queues: &mut Queues) {
        match queue {
            CONTROL_TRANSMIT => {
                while let Some(chain) = queues.pop(queue) {
                    let message = queues.read(&chain);
                    queues.push(queue, &chain, 0);
                    self.on_control(&message, queues);
                }
            }
            PORT_TRANSMIT => {
                while let Some(chain) = queues.pop(queue) {
                    let bytes = queues.read(&chain);
                    queues.push(queue, &chain, 0);
                    let reply = self.agent.received(&bytes);
                    self.send(&reply, queues);
                }
            }
            _ => {}
        }
        self.flush(queues);
    }

    fn reset(&mut self) {
        self.control.clear();
        self.output.clear();
        self.open = false;
    }
}

/// The host's side of the shared clipboard, for the machine window.
#[derive(Clone)]
pub struct Clipboard {
    console: Arc<Mutex<Virtio<Console>>>,
    doorbell: Doorbell,
}

impl Clipboard {
    pub fn new(console: Arc<Mutex<Virtio<Console>>>, doorbell: Doorbell) -> Self {
        Self { console, doorbell }
    }

    fn send(&self, bytes: &[u8]) {
        lock(&self.console).with(|console, queues| console.send(bytes, queues));
        self.doorbell.ring();
    }

    /// The host copied text: the guest may paste it.
    pub fn grab(&self) {
        self.send(&Agent::grab());
    }

    /// Asks the guest for the text it copied; it comes back as `ClipboardEvent::Text`.
    pub fn request(&self) {
        self.send(&Agent::request());
    }

    /// Answers `ClipboardEvent::Request` with the host's text.
    pub fn text(&self, text: &str) {
        self.send(&Agent::text(text));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devices::virtio::queue::Queue;
    use crate::devices::virtio::queue::tests::ram;
    use std::sync::mpsc;

    #[test]
    fn announces_the_port_and_relays_the_agent() {
        let (_memory, dma) = ram();
        // Queues of 4 at 0x1000 + 0x1000 * n: table, then rings 0x200 and 0x400 past it.
        let list = (0..6u64)
            .map(|n| {
                let base = 0x1000 * (n + 1);
                let mut queue = Queue::default();
                (queue.size, queue.ready) = (4, true);
                (queue.desc, queue.driver, queue.device) = (base, base + 0x200, base + 0x400);
                queue
            })
            .collect();
        let mut queues = Queues { list, dma: dma.clone(), used: false };
        let (sender, _events) = mpsc::channel();
        let mut console = Console::new(sender);
        // The guest offers one control buffer at 0x8000, and sends DEVICE_READY from 0x9000.
        let offer = |queue: u64, slot: u16, address: u64, length: u32, writable: bool| {
            let base = 0x1000 * (queue + 1);
            let mut entry = [0u8; 16];
            entry[0..8].copy_from_slice(&address.to_le_bytes());
            entry[8..12].copy_from_slice(&length.to_le_bytes());
            entry[12..14].copy_from_slice(&(if writable { 2u16 } else { 0 }).to_le_bytes());
            dma.write(base + 16 * u64::from(slot), &entry);
            dma.write(base + 0x200 + 4 + 2 * u64::from(slot), &slot.to_le_bytes());
            dma.write(base + 0x200 + 2, &(slot + 1).to_le_bytes());
        };
        offer(2, 0, 0x8000, 64, true);
        dma.write(0x9000, &control(0, DEVICE_READY, 1, &[]));
        offer(3, 0, 0x9000, 8, false);
        console.notify(CONTROL_TRANSMIT, &mut queues);
        let mut added = [0u8; 8];
        dma.read(0x8000, &mut added);
        assert_eq!(added.to_vec(), control(PORT, DEVICE_ADD, 0, &[]));
        // PORT_READY brings the name, once the guest offers buffers for it.
        offer(2, 1, 0x8100, 64, true);
        offer(2, 2, 0x8200, 64, true);
        dma.write(0x9100, &control(PORT, PORT_READY, 1, &[]));
        offer(3, 1, 0x9100, 8, false);
        console.notify(CONTROL_TRANSMIT, &mut queues);
        let mut named = vec![0u8; 8 + PORT_NAME.len()];
        dma.read(0x8100, &mut named);
        assert_eq!(&named[8..], PORT_NAME.as_bytes());
        // Opening the port: the agent says hello on port 1's receive queue.
        offer(4, 0, 0xA000, 256, true);
        dma.write(0x9200, &control(PORT, PORT_OPEN, 1, &[]));
        offer(3, 2, 0x9200, 8, false);
        console.notify(CONTROL_TRANSMIT, &mut queues);
        assert!(console.open);
        let mut chunk = [0u8; 12];
        dma.read(0xA000, &mut chunk);
        assert_eq!(u32::from_le_bytes(chunk[0..4].try_into().unwrap()), 1); // Client port.
    }
}
