//! Guest RAM and ROM: host pages the guest sees as its physical memory.

use std::ops::Range;

use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualFree,
};

use crate::error::{Error, Result};

/// Zeroed, page-aligned host memory, freed on drop.
pub struct HostPages {
    pointer: *mut u8,
    size: usize,
}

// SAFETY: plain memory, which the guest's processors share as host threads do.
unsafe impl Send for HostPages {}
unsafe impl Sync for HostPages {}

impl HostPages {
    pub fn new(size: usize) -> Result<Self> {
        // SAFETY: fresh anonymous allocation.
        let pointer = unsafe {
            VirtualAlloc(
                std::ptr::null(),
                size,
                MEM_COMMIT | MEM_RESERVE,
                PAGE_READWRITE,
            )
        };
        if pointer.is_null() {
            return Err(Error::Config(format!(
                "cannot allocate {} MB of guest memory",
                size >> 20
            )));
        }
        Ok(Self {
            pointer: pointer.cast(),
            size,
        })
    }

    pub fn as_ptr(&self) -> *mut u8 {
        self.pointer
    }

    pub fn len(&self) -> usize {
        self.size
    }

    pub fn is_empty(&self) -> bool {
        self.size == 0
    }

    fn bytes(&self) -> &[u8] {
        // SAFETY: the allocation is `size` bytes and lives as long as `self`.
        unsafe { std::slice::from_raw_parts(self.pointer, self.size) }
    }

    fn bytes_mut(&mut self) -> &mut [u8] {
        // SAFETY: as above, and `&mut self` makes it exclusive on the host side.
        unsafe { std::slice::from_raw_parts_mut(self.pointer, self.size) }
    }
}

impl Drop for HostPages {
    fn drop(&mut self) {
        // SAFETY: the pointer came from VirtualAlloc and is released once.
        unsafe { VirtualFree(self.pointer.cast(), 0, MEM_RELEASE) };
    }
}

/// One stretch of guest physical memory backed by host pages.
pub struct Region {
    pub start: u64,
    pub pages: HostPages,
    pub writable: bool,
}

impl Region {
    fn range(&self) -> Range<u64> {
        self.start..self.start + self.pages.len() as u64
    }
}

/// Devices' view of guest RAM, for direct memory access (USB schedules, disk buffers).
/// Cheap to clone; valid as long as the machine's memory, which outlives its devices' use.
#[derive(Clone, Default)]
pub struct Dma {
    /// Guest address, length and host address of each RAM region.
    regions: Vec<(u64, usize, usize)>,
}

// SAFETY: plain memory; the guest writes it concurrently, as real DMA races a CPU.
unsafe impl Send for Dma {}
unsafe impl Sync for Dma {}

impl Dma {
    fn place(&self, address: u64, len: usize) -> Option<*mut u8> {
        self.regions.iter().find_map(|&(start, size, host)| {
            let end = start + size as u64;
            (address >= start && address + len as u64 <= end).then(|| (host + (address - start) as usize) as *mut u8)
        })
    }

    /// The host address of `len` bytes of RAM at `address`, for a library that reads and
    /// writes guest memory itself (virglrenderer). None when the range is not RAM.
    pub fn host(&self, address: u64, len: usize) -> Option<*mut u8> {
        self.place(address, len)
    }

    /// False when the range is not RAM.
    pub fn read(&self, address: u64, out: &mut [u8]) -> bool {
        let Some(source) = self.place(address, out.len()) else {
            return false;
        };
        // SAFETY: inside a RAM region, checked above.
        unsafe { std::ptr::copy_nonoverlapping(source, out.as_mut_ptr(), out.len()) };
        true
    }

    pub fn write(&self, address: u64, data: &[u8]) -> bool {
        let Some(target) = self.place(address, data.len()) else {
            return false;
        };
        // SAFETY: inside a RAM region, checked above.
        unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), target, data.len()) };
        true
    }

    pub fn read_u32(&self, address: u64) -> Option<u32> {
        let mut bytes = [0u8; 4];
        self.read(address, &mut bytes).then(|| u32::from_le_bytes(bytes))
    }

    pub fn write_u32(&self, address: u64, value: u32) -> bool {
        self.write(address, &value.to_le_bytes())
    }
}

/// Guest physical memory: regions of RAM and ROM, with holes left to devices.
#[derive(Default)]
pub struct GuestMemory {
    regions: Vec<Region>,
    /// Addresses inside RAM that devices own instead (the VGA window).
    holes: Vec<Range<u64>>,
}

impl GuestMemory {
    pub(crate) fn add(&mut self, region: Region) {
        self.regions.push(region);
    }

    /// DMA over the writable regions (RAM, not ROM).
    pub fn dma(&self) -> Dma {
        Dma {
            regions: self
                .regions
                .iter()
                .filter(|region| region.writable)
                .map(|region| (region.start, region.pages.len(), region.pages.as_ptr() as usize))
                .collect(),
        }
    }

    pub(crate) fn add_hole(&mut self, hole: Range<u64>) {
        self.holes.push(hole);
    }

    /// The region holding `address..address + len` whole, unless a device owns part of it.
    fn find(&self, address: u64, len: usize) -> Option<(usize, usize)> {
        let end = address.checked_add(len as u64)?;
        if self
            .holes
            .iter()
            .any(|hole| address < hole.end && end > hole.start)
        {
            return None;
        }
        self.regions.iter().enumerate().find_map(|(index, region)| {
            let range = region.range();
            (address >= range.start && end <= range.end)
                .then(|| (index, (address - range.start) as usize))
        })
    }

    /// Copies guest memory out; false when it is not memory (a device, or nothing).
    pub fn read(&self, address: u64, out: &mut [u8]) -> bool {
        let Some((index, offset)) = self.find(address, out.len()) else {
            return false;
        };
        out.copy_from_slice(&self.regions[index].pages.bytes()[offset..offset + out.len()]);
        true
    }

    /// Copies into guest memory. Writes to ROM are ignored, as real ROM does, but still count
    /// as memory. Processors write concurrently, as they do on real RAM.
    pub fn write(&self, address: u64, data: &[u8]) -> bool {
        let Some((index, offset)) = self.find(address, data.len()) else {
            return false;
        };
        let region = &self.regions[index];
        if region.writable {
            // SAFETY: inside the region, checked by `find`.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    data.as_ptr(),
                    region.pages.as_ptr().add(offset),
                    data.len(),
                )
            };
        }
        true
    }

    /// Loads an image into memory at boot, ROM included.
    pub fn load(&mut self, address: u64, data: &[u8]) -> Result<()> {
        let (index, offset) = self.find(address, data.len()).ok_or_else(|| {
            Error::Config(format!(
                "nothing at 0x{address:X} to load {} bytes into",
                data.len()
            ))
        })?;
        self.regions[index].pages.bytes_mut()[offset..offset + data.len()].copy_from_slice(data);
        Ok(())
    }
}
