//! Disk images: where a drive's sectors live on the host.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;

/// The contents of a drive.
pub trait Backend: Send {
    fn len(&self) -> u64;

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn read_only(&self) -> bool;

    fn read_at(&mut self, offset: u64, buffer: &mut [u8]) -> io::Result<()>;

    fn write_at(&mut self, offset: u64, data: &[u8]) -> io::Result<()>;

    fn flush(&mut self) -> io::Result<()>;
}

/// Opens a disk image, qcow2 or raw by its content.
pub fn open(path: &Path, read_only: bool) -> io::Result<Box<dyn Backend>> {
    if crate::qcow2::Qcow2::detect(path) {
        Ok(Box::new(crate::qcow2::Qcow2::open(path, read_only)?))
    } else {
        Ok(Box::new(RawImage::open(path, read_only)?))
    }
}

/// A raw image: sector N at byte N * 512 of the file.
pub struct RawImage {
    file: File,
    len: u64,
    read_only: bool,
}

impl RawImage {
    pub fn open(path: &Path, read_only: bool) -> io::Result<Self> {
        let file = OpenOptions::new().read(true).write(!read_only).open(path)?;
        let len = file.metadata()?.len();
        Ok(Self {
            file,
            len,
            read_only,
        })
    }
}

impl Backend for RawImage {
    fn len(&self) -> u64 {
        self.len
    }

    fn read_only(&self) -> bool {
        self.read_only
    }

    fn read_at(&mut self, offset: u64, buffer: &mut [u8]) -> io::Result<()> {
        // Past the end reads as zeros, as an image shorter than its last sector would.
        let available = self.len.saturating_sub(offset).min(buffer.len() as u64) as usize;
        self.file.seek(SeekFrom::Start(offset))?;
        self.file.read_exact(&mut buffer[..available])?;
        buffer[available..].fill(0);
        Ok(())
    }

    fn write_at(&mut self, offset: u64, data: &[u8]) -> io::Result<()> {
        if self.read_only {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "read-only image",
            ));
        }
        self.file.seek(SeekFrom::Start(offset))?;
        self.file.write_all(data)?;
        self.len = self.len.max(offset + data.len() as u64);
        Ok(())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.sync_data()
    }
}

/// An image in memory, for tests.
pub struct MemoryImage {
    pub data: Vec<u8>,
    pub read_only: bool,
}

impl Backend for MemoryImage {
    fn len(&self) -> u64 {
        self.data.len() as u64
    }

    fn read_only(&self) -> bool {
        self.read_only
    }

    fn read_at(&mut self, offset: u64, buffer: &mut [u8]) -> io::Result<()> {
        let start = (offset as usize).min(self.data.len());
        let available = (self.data.len() - start).min(buffer.len());
        buffer[..available].copy_from_slice(&self.data[start..start + available]);
        buffer[available..].fill(0);
        Ok(())
    }

    fn write_at(&mut self, offset: u64, data: &[u8]) -> io::Result<()> {
        if self.read_only {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "read-only image",
            ));
        }
        let end = offset as usize + data.len();
        if end > self.data.len() {
            self.data.resize(end, 0);
        }
        self.data[offset as usize..end].copy_from_slice(data);
        Ok(())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
