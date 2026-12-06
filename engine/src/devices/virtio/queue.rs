//! Split virtqueues (virtio 1.x, 2.7): a descriptor table, the ring of buffers the driver
//! makes available, and the ring of buffers the device hands back as used.

use std::sync::atomic::{Ordering, fence};

use crate::memory::Dma;

/// The largest queue a device offers; drivers may pick less.
pub const MAX_SIZE: u16 = 256;

const DESCRIPTOR_SIZE: u64 = 16;
const NEXT: u16 = 1;
const WRITE: u16 = 2;

/// One queue, as the driver set it up through the common configuration.
#[derive(Clone, Debug)]
pub struct Queue {
    pub size: u16,
    pub ready: bool,
    /// Guest addresses of the descriptor table, available ring and used ring.
    pub desc: u64,
    pub driver: u64,
    pub device: u64,
    next_available: u16,
    next_used: u16,
}

impl Default for Queue {
    fn default() -> Self {
        Self {
            size: MAX_SIZE,
            ready: false,
            desc: 0,
            driver: 0,
            device: 0,
            next_available: 0,
            next_used: 0,
        }
    }
}

/// A chain of descriptors: the bytes the driver gives the device, then room for its answer.
#[derive(Debug, Default)]
pub struct Chain {
    pub head: u16,
    pub readable: Vec<(u64, u32)>,
    pub writable: Vec<(u64, u32)>,
}

impl Chain {
    /// The bytes the driver wrote, all buffers joined.
    pub fn read(&self, dma: &Dma) -> Vec<u8> {
        let total = self.readable.iter().map(|&(_, length)| length as usize).sum();
        let mut bytes = vec![0u8; total];
        let mut at = 0;
        for &(address, length) in &self.readable {
            let length = length as usize;
            if !dma.read(address, &mut bytes[at..at + length]) {
                bytes.truncate(at);
                break;
            }
            at += length;
        }
        bytes
    }

    /// Room for the device's answer.
    pub fn capacity(&self) -> usize {
        self.writable.iter().map(|&(_, length)| length as usize).sum()
    }

    /// Fills the writable buffers with as much of `data` as fits; returns how much.
    pub fn write(&self, dma: &Dma, mut data: &[u8]) -> u32 {
        let mut written = 0;
        for &(address, length) in &self.writable {
            if data.is_empty() {
                break;
            }
            let take = data.len().min(length as usize);
            if !dma.write(address, &data[..take]) {
                break;
            }
            written += take as u32;
            data = &data[take..];
        }
        written
    }
}

impl Queue {
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// The next chain the driver made available, if any.
    pub fn pop(&mut self, dma: &Dma) -> Option<Chain> {
        if !self.ready || self.size == 0 {
            return None;
        }
        let mut index = [0u8; 2];
        dma.read(self.driver + 2, &mut index).then_some(())?;
        if u16::from_le_bytes(index) == self.next_available {
            return None;
        }
        // The ring entry is read after the index that published it.
        fence(Ordering::Acquire);
        let slot = u64::from(self.next_available % self.size);
        let mut head = [0u8; 2];
        dma.read(self.driver + 4 + 2 * slot, &mut head).then_some(())?;
        self.next_available = self.next_available.wrapping_add(1);
        let head = u16::from_le_bytes(head);
        let mut chain = Chain {
            head,
            ..Chain::default()
        };
        let mut index = head;
        // A malicious ring may loop: a chain never holds more descriptors than the table.
        for _ in 0..self.size {
            if index >= self.size {
                break;
            }
            let mut entry = [0u8; 16];
            if !dma.read(self.desc + u64::from(index) * DESCRIPTOR_SIZE, &mut entry) {
                break;
            }
            let address = u64::from_le_bytes(entry[0..8].try_into().expect("8 bytes"));
            let length = u32::from_le_bytes(entry[8..12].try_into().expect("4 bytes"));
            let flags = u16::from_le_bytes([entry[12], entry[13]]);
            if flags & WRITE != 0 {
                chain.writable.push((address, length));
            } else {
                chain.readable.push((address, length));
            }
            if flags & NEXT == 0 {
                break;
            }
            index = u16::from_le_bytes([entry[14], entry[15]]);
        }
        Some(chain)
    }

    /// Hands chain `head` back to the driver with `written` bytes of answer.
    pub fn push(&mut self, dma: &Dma, head: u16, written: u32) {
        if self.size == 0 {
            return;
        }
        let slot = u64::from(self.next_used % self.size);
        let mut element = [0u8; 8];
        element[0..4].copy_from_slice(&u32::from(head).to_le_bytes());
        element[4..8].copy_from_slice(&written.to_le_bytes());
        dma.write(self.device + 4 + 8 * slot, &element);
        self.next_used = self.next_used.wrapping_add(1);
        // The element is visible before the index that publishes it.
        fence(Ordering::Release);
        dma.write(self.device + 2, &self.next_used.to_le_bytes());
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::memory::{GuestMemory, HostPages, Region};

    /// 64 KB of guest RAM at address 0.
    pub(crate) fn ram() -> (GuestMemory, Dma) {
        let mut memory = GuestMemory::default();
        memory.add(Region {
            start: 0,
            pages: HostPages::new(0x10000).expect("memory"),
            writable: true,
        });
        let dma = memory.dma();
        (memory, dma)
    }

    /// A queue of 8 at 0x1000 (table), 0x2000 (available), 0x3000 (used).
    pub(crate) fn queue() -> Queue {
        Queue {
            size: 8,
            ready: true,
            desc: 0x1000,
            driver: 0x2000,
            device: 0x3000,
            ..Queue::default()
        }
    }

    pub(crate) fn descriptor(dma: &Dma, index: u16, address: u64, length: u32, flags: u16, next: u16) {
        let mut entry = [0u8; 16];
        entry[0..8].copy_from_slice(&address.to_le_bytes());
        entry[8..12].copy_from_slice(&length.to_le_bytes());
        entry[12..14].copy_from_slice(&flags.to_le_bytes());
        entry[14..16].copy_from_slice(&next.to_le_bytes());
        dma.write(0x1000 + u64::from(index) * 16, &entry);
    }

    /// Makes chain `head` available as the driver's `count`th buffer.
    pub(crate) fn offer(dma: &Dma, slot: u16, head: u16) {
        dma.write(0x2000 + 4 + 2 * u64::from(slot), &head.to_le_bytes());
        dma.write(0x2000 + 2, &(slot + 1).to_le_bytes());
    }

    #[test]
    fn pops_a_chain_and_pushes_the_answer() {
        let (_memory, dma) = ram();
        let mut queue = queue();
        assert!(queue.pop(&dma).is_none());
        dma.write(0x4000, b"hello");
        descriptor(&dma, 3, 0x4000, 5, NEXT, 5);
        descriptor(&dma, 5, 0x5000, 4, NEXT | WRITE, 6);
        descriptor(&dma, 6, 0x6000, 4, WRITE, 0);
        offer(&dma, 0, 3);
        let chain = queue.pop(&dma).expect("a chain");
        assert_eq!(chain.head, 3);
        assert_eq!(chain.read(&dma), b"hello");
        assert_eq!(chain.capacity(), 8);
        assert_eq!(chain.write(&dma, b"abcdefghij"), 8);
        let mut answer = [0u8; 4];
        dma.read(0x6000, &mut answer);
        assert_eq!(&answer, b"efgh");
        assert!(queue.pop(&dma).is_none());
        queue.push(&dma, chain.head, 8);
        assert_eq!(dma.read_u32(0x3004), Some(3));
        assert_eq!(dma.read_u32(0x3008), Some(8));
        let mut index = [0u8; 2];
        dma.read(0x3002, &mut index);
        assert_eq!(u16::from_le_bytes(index), 1);
    }

    #[test]
    fn a_looping_chain_ends() {
        let (_memory, dma) = ram();
        let mut queue = queue();
        descriptor(&dma, 0, 0x4000, 1, NEXT, 1);
        descriptor(&dma, 1, 0x4000, 1, NEXT, 0);
        offer(&dma, 0, 0);
        let chain = queue.pop(&dma).expect("a chain");
        assert_eq!(chain.readable.len(), 8);
    }
}
