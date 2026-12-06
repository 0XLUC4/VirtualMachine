//! Virtio devices over PCI, the modern (1.x) interface only: the common configuration,
//! interrupt status, notifications and device configuration sit in one memory BAR that PCI
//! capabilities point at. Interrupts are INTx, read-to-clear through the ISR register, so
//! drivers need no MSI-X.
//!
//! A device implements `VirtioDevice`: its type, features, queue count, configuration bytes,
//! and what it does when the driver notifies a queue. `Virtio` does the rest.

pub mod console;
pub mod gpu;
pub mod p9;
pub mod queue;
pub mod vdagent;
pub mod virgl;

use std::sync::{Arc, Mutex, MutexGuard};

use crate::devices::Interrupts;
use crate::devices::pci::{Bar, Function, PciDevice};
use crate::memory::Dma;
pub use queue::{Chain, Queue};

const VENDOR: u16 = 0x1AF4;
/// Modern devices are 0x1040 plus their virtio type.
const DEVICE_BASE: u16 = 0x1040;
const VENDOR_CAPABILITY: u8 = 0x09;
const BAR: u8 = 4;
const BAR_SIZE: u64 = 0x4000;
// Where each structure sits in the BAR, and its capability type.
const COMMON: u64 = 0x0000;
const ISR: u64 = 0x1000;
const DEVICE: u64 = 0x2000;
const NOTIFY: u64 = 0x3000;
const COMMON_CFG: u8 = 1;
const NOTIFY_CFG: u8 = 2;
const ISR_CFG: u8 = 3;
const DEVICE_CFG: u8 = 4;
/// Queue `n` is notified by a write at `NOTIFY + n * NOTIFY_MULTIPLIER`.
const NOTIFY_MULTIPLIER: u32 = 4;
const COMMON_SIZE: usize = 0x40;

pub const VERSION_1: u64 = 1 << 32;
// Device status bits.
const FEATURES_OK: u8 = 0x08;
const DRIVER_OK: u8 = 0x04;
const NO_VECTOR: u16 = 0xFFFF;

/// What a virtio device does; the transport handles the rest.
pub trait VirtioDevice: Send {
    /// The virtio device type: 3 for a console, 9 for 9P.
    fn device_type(&self) -> u16;
    /// Device feature bits; `VERSION_1` is added by the transport.
    fn features(&self) -> u64;
    fn queue_count(&self) -> usize;
    /// The device-specific configuration structure.
    fn config(&self) -> Vec<u8>;
    /// The driver wrote `data` at `offset` of the configuration structure.
    fn write_config(&mut self, _offset: usize, _data: &[u8]) {}
    /// The driver made buffers available in `queue`.
    fn notify(&mut self, queue: usize, queues: &mut Queues);
    /// The driver reset the device.
    fn reset(&mut self) {}
}

/// The device's queues and its view of guest memory.
pub struct Queues {
    list: Vec<Queue>,
    dma: Dma,
    /// Some buffer went back to the driver: it wants an interrupt.
    used: bool,
}

impl Queues {
    pub fn pop(&mut self, queue: usize) -> Option<Chain> {
        self.list.get_mut(queue)?.pop(&self.dma)
    }

    /// Writes `answer` into `chain` and gives it back to the driver.
    pub fn answer(&mut self, queue: usize, chain: &Chain, answer: &[u8]) {
        let written = chain.write(&self.dma, answer);
        self.push(queue, chain, written);
    }

    pub fn push(&mut self, queue: usize, chain: &Chain, written: u32) {
        if let Some(entry) = self.list.get_mut(queue) {
            entry.push(&self.dma, chain.head, written);
            self.used = true;
        }
    }

    pub fn read(&self, chain: &Chain) -> Vec<u8> {
        chain.read(&self.dma)
    }

    pub fn ready(&self, queue: usize) -> bool {
        self.list.get(queue).is_some_and(|entry| entry.ready)
    }
}

/// A virtio device and its PCI transport state.
pub struct Virtio<D> {
    device: D,
    queues: Queues,
    device_feature_select: u32,
    driver_feature_select: u32,
    driver_features: u64,
    status: u8,
    queue_select: u16,
    generation: u8,
    isr: u8,
    interrupts: Interrupts,
    line: u8,
}

impl<D: VirtioDevice + 'static> Virtio<D> {
    pub fn new(device: D, dma: Dma, interrupts: Interrupts) -> Self {
        let queues = Queues {
            list: vec![Queue::default(); device.queue_count()],
            dma,
            used: false,
        };
        Self {
            device,
            queues,
            device_feature_select: 0,
            driver_feature_select: 0,
            driver_features: 0,
            status: 0,
            queue_select: 0,
            generation: 0,
            isr: 0,
            interrupts,
            line: 0,
        }
    }

    /// The device as PCI function 0 of `slot`, with PCI class `class`.
    pub fn function(slot: u8, class: u32, virtio: Arc<Mutex<Self>>) -> Function {
        let device_type = lock(&virtio).device.device_type();
        Self::transport(slot, class, device_type).with_device(Pci(virtio))
    }

    /// The PCI function's identity, virtio BAR and capabilities, without its device.
    fn transport(slot: u8, class: u32, device_type: u16) -> Function {
        let capability = |kind: u8, offset: u64, length: u64, extra: &[u8]| {
            let mut body = vec![(16 + extra.len()) as u8, kind, BAR, 0, 0, 0];
            body.extend((offset as u32).to_le_bytes());
            body.extend((length as u32).to_le_bytes());
            body.extend(extra);
            body
        };
        Function::new(slot, 0, VENDOR, DEVICE_BASE + device_type, class, false)
            .with_bar(
                usize::from(BAR),
                Bar {
                    size: BAR_SIZE,
                    io: false,
                    prefetchable: false,
                    backing: None,
                },
            )
            .with_interrupt_pin(1)
            .with_capability(VENDOR_CAPABILITY, &capability(COMMON_CFG, COMMON, 0x1000, &[]))
            .with_capability(VENDOR_CAPABILITY, &capability(ISR_CFG, ISR, 0x1000, &[]))
            .with_capability(VENDOR_CAPABILITY, &capability(DEVICE_CFG, DEVICE, 0x1000, &[]))
            .with_capability(
                VENDOR_CAPABILITY,
                &capability(NOTIFY_CFG, NOTIFY, 0x1000, &NOTIFY_MULTIPLIER.to_le_bytes()),
            )
    }

    pub fn device(&mut self) -> &mut D {
        &mut self.device
    }

    /// Runs `work` on the device and its queues, from any thread; the driver gets an
    /// interrupt if buffers went back to it. Nothing runs before the driver is ready.
    pub fn with<R>(&mut self, work: impl FnOnce(&mut D, &mut Queues) -> R) -> Option<R> {
        if self.status & DRIVER_OK == 0 {
            return None;
        }
        let result = work(&mut self.device, &mut self.queues);
        self.interrupt_if_used();
        Some(result)
    }

    /// The device's configuration changed (a display was plugged in, say): the driver gets
    /// an interrupt and reads it again.
    pub fn config_changed(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        if self.status & DRIVER_OK != 0 {
            self.isr |= 2;
            if (1..16).contains(&self.line) {
                self.interrupts.raise(self.line);
            }
        }
    }

    fn interrupt_if_used(&mut self) {
        if std::mem::take(&mut self.queues.used) {
            self.isr |= 1;
            if (1..16).contains(&self.line) {
                self.interrupts.raise(self.line);
            }
        }
    }

    fn offered(&self) -> u64 {
        self.device.features() | VERSION_1
    }

    fn reset(&mut self) {
        for queue in &mut self.queues.list {
            queue.reset();
        }
        self.queues.used = false;
        self.device_feature_select = 0;
        self.driver_feature_select = 0;
        self.driver_features = 0;
        self.status = 0;
        self.queue_select = 0;
        self.isr = 0;
        self.device.reset();
    }

    /// The common configuration as the driver reads it now.
    fn common(&self) -> [u8; COMMON_SIZE] {
        let mut image = [0u8; COMMON_SIZE];
        let mut put = |offset: usize, bytes: &[u8]| image[offset..offset + bytes.len()].copy_from_slice(bytes);
        let half = |features: u64, select: u32| match select {
            0 => features as u32,
            1 => (features >> 32) as u32,
            _ => 0,
        };
        put(0x00, &self.device_feature_select.to_le_bytes());
        put(0x04, &half(self.offered(), self.device_feature_select).to_le_bytes());
        put(0x08, &self.driver_feature_select.to_le_bytes());
        put(0x0C, &half(self.driver_features, self.driver_feature_select).to_le_bytes());
        put(0x10, &NO_VECTOR.to_le_bytes());
        put(0x12, &(self.queues.list.len() as u16).to_le_bytes());
        put(0x14, &[self.status, self.generation]);
        put(0x16, &self.queue_select.to_le_bytes());
        if let Some(queue) = self.queues.list.get(usize::from(self.queue_select)) {
            put(0x18, &queue.size.to_le_bytes());
            put(0x1A, &NO_VECTOR.to_le_bytes());
            put(0x1C, &u16::from(queue.ready).to_le_bytes());
            put(0x1E, &self.queue_select.to_le_bytes());
            put(0x20, &queue.desc.to_le_bytes());
            put(0x28, &queue.driver.to_le_bytes());
            put(0x30, &queue.device.to_le_bytes());
        }
        image
    }

    /// A write of any width into the common configuration: merged into its image, then the
    /// field it starts in is taken from there.
    fn write_common(&mut self, offset: usize, data: &[u8]) {
        let mut image = self.common();
        let Some(target) = image.get_mut(offset..offset + data.len()) else {
            return;
        };
        target.copy_from_slice(data);
        let u16_at = |at: usize| u16::from_le_bytes([image[at], image[at + 1]]);
        let u32_at = |at: usize| u32::from_le_bytes(image[at..at + 4].try_into().expect("4 bytes"));
        let u64_at = |at: usize| u64::from_le_bytes(image[at..at + 8].try_into().expect("8 bytes"));
        match offset {
            0x00..=0x03 => self.device_feature_select = u32_at(0x00),
            0x08..=0x0B => self.driver_feature_select = u32_at(0x08),
            0x0C..=0x0F => {
                let value = u64::from(u32_at(0x0C));
                match self.driver_feature_select {
                    0 => self.driver_features = self.driver_features & !0xFFFF_FFFF | value,
                    1 => self.driver_features = self.driver_features & 0xFFFF_FFFF | value << 32,
                    _ => {}
                }
            }
            0x14 => self.set_status(image[0x14]),
            0x16..=0x17 => self.queue_select = u16_at(0x16),
            0x18..=0x37 => {
                let select = usize::from(self.queue_select);
                let Some(queue) = self.queues.list.get_mut(select) else {
                    return;
                };
                match offset {
                    0x18..=0x19 => {
                        let size = u16_at(0x18);
                        if size.is_power_of_two() && size <= queue::MAX_SIZE {
                            queue.size = size;
                        }
                    }
                    0x1C..=0x1D => queue.ready = u16_at(0x1C) == 1,
                    0x20..=0x27 => queue.desc = u64_at(0x20),
                    0x28..=0x2F => queue.driver = u64_at(0x28),
                    0x30..=0x37 => queue.device = u64_at(0x30),
                    _ => {}
                }
            }
            _ => {}
        }
    }

    fn set_status(&mut self, status: u8) {
        if status == 0 {
            self.reset();
            return;
        }
        let mut status = status;
        // Features the device never offered fail the negotiation.
        if status & FEATURES_OK != 0 && self.driver_features & !self.offered() != 0 {
            status &= !FEATURES_OK;
        }
        self.status = status;
    }

    fn read(&mut self, offset: u64, data: &mut [u8]) {
        data.fill(0);
        let (region, at) = (offset & !0xFFF, (offset & 0xFFF) as usize);
        let source = match region {
            COMMON => self.common().to_vec(),
            ISR => {
                // Reading the status acknowledges the interrupt.
                vec![std::mem::take(&mut self.isr)]
            }
            DEVICE => self.device.config(),
            _ => Vec::new(),
        };
        for (index, byte) in data.iter_mut().enumerate() {
            *byte = source.get(at + index).copied().unwrap_or(0);
        }
    }

    fn write(&mut self, offset: u64, data: &[u8]) {
        let (region, at) = (offset & !0xFFF, (offset & 0xFFF) as usize);
        match region {
            COMMON => self.write_common(at, data),
            DEVICE => self.device.write_config(at, data),
            NOTIFY => {
                let queue = at / NOTIFY_MULTIPLIER as usize;
                if self.status & DRIVER_OK != 0 && self.queues.ready(queue) {
                    self.device.notify(queue, &mut self.queues);
                    self.interrupt_if_used();
                }
            }
            _ => {}
        }
    }
}

fn lock<T>(shared: &Mutex<T>) -> MutexGuard<'_, T> {
    shared.lock().unwrap_or_else(|poison| poison.into_inner())
}

/// The PCI side of a shared virtio device.
struct Pci<D>(Arc<Mutex<Virtio<D>>>);

impl<D: VirtioDevice + 'static> PciDevice for Pci<D> {
    fn bar_read(&mut self, bar: usize, offset: u64, data: &mut [u8]) {
        if bar == usize::from(BAR) {
            lock(&self.0).read(offset, data);
        } else {
            data.fill(0xFF);
        }
    }

    fn bar_write(&mut self, bar: usize, offset: u64, data: &[u8]) {
        if bar == usize::from(BAR) {
            lock(&self.0).write(offset, data);
        }
    }

    fn config_write(&mut self, offset: u8, value: u8) {
        if offset == 0x3C {
            lock(&self.0).line = value;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use queue::tests::{descriptor, offer, ram};

    /// Echoes what each chain of queue 0 holds.
    struct Echo;

    impl VirtioDevice for Echo {
        fn device_type(&self) -> u16 {
            9
        }
        fn features(&self) -> u64 {
            1
        }
        fn queue_count(&self) -> usize {
            1
        }
        fn config(&self) -> Vec<u8> {
            vec![0xAB, 0xCD]
        }
        fn notify(&mut self, queue: usize, queues: &mut Queues) {
            while let Some(chain) = queues.pop(queue) {
                let data = queues.read(&chain);
                queues.answer(queue, &chain, &data);
            }
        }
    }

    fn interrupts() -> Interrupts {
        let pic = Arc::new(Mutex::new(crate::devices::Pic::new()));
        let ioapic = Arc::new(Mutex::new(crate::devices::IoApic::new(|_| {})));
        Interrupts::new(pic, ioapic)
    }

    fn read32(virtio: &mut Virtio<Echo>, offset: u64) -> u32 {
        let mut data = [0u8; 4];
        virtio.read(offset, &mut data);
        u32::from_le_bytes(data)
    }

    #[test]
    fn negotiates_sets_up_a_queue_and_runs_it() {
        let (_memory, dma) = ram();
        let mut virtio = Virtio::new(Echo, dma.clone(), interrupts());
        assert_eq!(read32(&mut virtio, 0x04), 1);
        virtio.write(0x00, &1u32.to_le_bytes());
        assert_eq!(read32(&mut virtio, 0x04), 1); // VERSION_1, high half.
        virtio.write(0x08, &1u32.to_le_bytes());
        virtio.write(0x0C, &1u32.to_le_bytes());
        virtio.write(0x14, &[0x0B]);
        assert_eq!(virtio.status & FEATURES_OK, FEATURES_OK);
        virtio.write(0x16, &0u16.to_le_bytes());
        virtio.write(0x18, &8u16.to_le_bytes());
        // Addresses arrive as two 32-bit halves, as Linux writes them.
        virtio.write(0x20, &0x1000u32.to_le_bytes());
        virtio.write(0x24, &0u32.to_le_bytes());
        virtio.write(0x28, &0x2000u32.to_le_bytes());
        virtio.write(0x30, &0x3000u32.to_le_bytes());
        virtio.write(0x1C, &1u16.to_le_bytes());
        virtio.write(0x14, &[0x0F]);
        let mut config = [0u8; 2];
        virtio.read(DEVICE, &mut config);
        assert_eq!(config, [0xAB, 0xCD]);

        dma.write(0x4000, b"ping");
        descriptor(&dma, 0, 0x4000, 4, 1, 1);
        descriptor(&dma, 1, 0x5000, 16, 2, 0);
        offer(&dma, 0, 0);
        virtio.write(NOTIFY, &0u16.to_le_bytes());
        let mut answer = [0u8; 4];
        dma.read(0x5000, &mut answer);
        assert_eq!(&answer, b"ping");
        assert_eq!(dma.read_u32(0x3008), Some(4));
        let mut isr = [0u8; 1];
        virtio.read(ISR, &mut isr);
        assert_eq!(isr, [1]);
        virtio.read(ISR, &mut isr);
        assert_eq!(isr, [0]);
    }

    #[test]
    fn unknown_features_fail_negotiation() {
        let (_memory, dma) = ram();
        let mut virtio = Virtio::new(Echo, dma, interrupts());
        virtio.write(0x0C, &2u32.to_le_bytes());
        virtio.write(0x14, &[0x0B]);
        assert_eq!(virtio.status & FEATURES_OK, 0);
    }
}
