//! qcow2 disk images, as `qemu-img create -f qcow2` makes them: the guest disk is cut in
//! clusters, found through a two-level table (L1, then L2), and allocated on first write.
//! Clusters shared with internal snapshots are copied before they change, and reference
//! counts are kept, so `qemu-img check` stays happy and snapshots stay intact.
//!
//! Images are made, grown and snapshotted here too (disk-only internal snapshots, as
//! `qemu-img snapshot`). A cluster's reference count is the number of trees (the active L1
//! table and each snapshot's) that reach it.
//!
//! Not supported: compressed clusters, backing files, encryption, external data files.
//! Freed clusters are not reused: new ones always go at the end of the file.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::storage::Backend;

const MAGIC: &[u8; 4] = b"QFI\xfb";
/// L1 and L2 entries: the cluster's offset, and "used once" (no snapshot shares it).
const OFFSET_MASK: u64 = 0x00FF_FFFF_FFFF_FE00;
const COPIED: u64 = 1 << 63;
const COMPRESSED: u64 = 1 << 62;
/// L2 entries of version 3: the cluster reads as zeros.
const ZERO: u64 = 1;
/// Incompatible feature bits VirtualMachine cannot honour: dirty (lazy refcounts), corrupt, external
/// data file, compression type, extended L2.
const UNSUPPORTED_FEATURES: u64 = 0b1_1111;
/// 64 KiB, as `qemu-img create`.
const CLUSTER_BITS: u32 = 16;
/// Header fields written after creation.
const HEADER_SIZE: u64 = 24;
const HEADER_L1: u64 = 36;
const HEADER_SNAPSHOTS: u64 = 60;
/// A v3 header without optional fields; the zeros after it end the extension list.
const HEADER_LENGTH: u32 = 104;

/// An internal snapshot, as `qemu-img snapshot -l` lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Snapshot {
    pub name: String,
    /// Seconds since the Unix epoch.
    pub taken: u64,
    /// Bytes of machine state saved with it (QEMU's live snapshots); zero when disk-only.
    pub vm_state_size: u64,
}

/// A snapshot table entry, kept as read so entries written by QEMU go back unchanged.
struct Entry {
    l1_offset: u64,
    l1_size: usize,
    id: String,
    snapshot: Snapshot,
    /// The guest disk size when taken; unknown in version 2 images.
    disk_size: Option<u64>,
    raw: Vec<u8>,
}

impl Entry {
    fn parse(raw: Vec<u8>) -> io::Result<Self> {
        let extra = be32(&raw, 36) as usize;
        let id_len = usize::from(u16::from_be_bytes([raw[12], raw[13]]));
        let name_len = usize::from(u16::from_be_bytes([raw[14], raw[15]]));
        let text = |at: usize, len: usize| {
            raw.get(at..at + len)
                .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
                .ok_or_else(|| invalid("truncated qcow2 snapshot entry"))
        };
        let id = text(40 + extra, id_len)?;
        let name = text(40 + extra + id_len, name_len)?;
        let large_state = (extra >= 8).then(|| be64(&raw, 40));
        Ok(Self {
            l1_offset: be64(&raw, 0),
            l1_size: be32(&raw, 8) as usize,
            id,
            snapshot: Snapshot {
                name,
                taken: u64::from(be32(&raw, 16)),
                vm_state_size: large_state.unwrap_or(u64::from(be32(&raw, 32))),
            },
            disk_size: (extra >= 16).then(|| be64(&raw, 48)),
            raw,
        })
    }

    /// A disk-only entry: no machine state, no guest clock.
    fn new(id: String, name: &str, l1_offset: u64, l1_size: usize, disk_size: u64) -> io::Result<Self> {
        let too_long = || invalid("snapshot name too long");
        let taken = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
        let mut raw = Vec::new();
        raw.extend(l1_offset.to_be_bytes());
        raw.extend(u32::try_from(l1_size).map_err(|_| too_long())?.to_be_bytes());
        raw.extend(u16::try_from(id.len()).map_err(|_| too_long())?.to_be_bytes());
        raw.extend(u16::try_from(name.len()).map_err(|_| too_long())?.to_be_bytes());
        raw.extend((taken.as_secs() as u32).to_be_bytes());
        raw.extend(taken.subsec_nanos().to_be_bytes());
        raw.extend(0u64.to_be_bytes()); // guest clock
        raw.extend(0u32.to_be_bytes()); // machine state size
        raw.extend(16u32.to_be_bytes()); // extra data: large state size, disk size
        raw.extend(0u64.to_be_bytes());
        raw.extend(disk_size.to_be_bytes());
        raw.extend(id.as_bytes());
        raw.extend(name.as_bytes());
        raw.resize(raw.len().next_multiple_of(8), 0);
        Self::parse(raw)
    }
}

/// The snapshot table: where it is, its size in bytes, its entries.
struct Table {
    offset: u64,
    len: u64,
    entries: Vec<Entry>,
}

/// Makes an empty qcow2 image of `size` bytes (rounded up to a sector) at `path`, which must
/// not exist: version 3, 64 KiB clusters, 16-bit refcounts.
pub fn create(path: &Path, size: u64) -> io::Result<()> {
    create_with(path, size, CLUSTER_BITS)
}

/// The layout `qemu-img` uses: header, refcount table, one refcount block, then the L1 table.
fn create_with(path: &Path, size: u64, cluster_bits: u32) -> io::Result<()> {
    let size = size.next_multiple_of(512);
    let cluster = 1u64 << cluster_bits;
    let l1_size = l1_entries(size, cluster_bits);
    let l1_clusters = (l1_size as u64 * 8).div_ceil(cluster).max(1);
    let metadata = 3 + l1_clusters;
    // One refcount block of 16-bit entries counts all of it.
    if metadata > cluster / 2 {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "disk too large for a new qcow2 image"));
    }
    let mut image = vec![0u8; (metadata * cluster) as usize];
    let mut put = |at: u64, bytes: &[u8]| image[at as usize..at as usize + bytes.len()].copy_from_slice(bytes);
    put(0, MAGIC);
    put(4, &3u32.to_be_bytes());
    put(20, &cluster_bits.to_be_bytes());
    put(HEADER_SIZE, &size.to_be_bytes());
    put(HEADER_L1, &u32::try_from(l1_size).map_err(|_| invalid("disk too large"))?.to_be_bytes());
    put(40, &(3 * cluster).to_be_bytes());
    put(48, &cluster.to_be_bytes());
    put(56, &1u32.to_be_bytes());
    put(96, &4u32.to_be_bytes());
    put(100, &HEADER_LENGTH.to_be_bytes());
    put(cluster, &(2 * cluster).to_be_bytes());
    for index in 0..metadata {
        put(2 * cluster + index * 2, &1u16.to_be_bytes());
    }
    let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
    file.write_all(&image)?;
    file.sync_all()
}

/// Makes a qcow2 image of `size` bytes with every cluster allocated up front, as
/// `qemu-img create -o preallocation=falloc`: the host reserves the whole disk now, and the
/// guest's writes never grow the file. Clusters read as zeros (the file is extended, not
/// written). Layout: header, refcount table, refcount blocks, L1, L2 tables, data.
pub fn create_preallocated(path: &Path, size: u64) -> io::Result<()> {
    preallocate_with(path, size, CLUSTER_BITS)
}

fn preallocate_with(path: &Path, size: u64, cluster_bits: u32) -> io::Result<()> {
    let size = size.next_multiple_of(512);
    let cluster = 1u64 << cluster_bits;
    let l2_entries = cluster / 8;
    let data = size.div_ceil(cluster);
    let l2_tables = data.div_ceil(l2_entries);
    let l1_size = l1_entries(size, cluster_bits);
    let l1_clusters = (l1_size as u64 * 8).div_ceil(cluster).max(1);
    // 16-bit refcounts: a block counts cluster / 2 clusters, itself and the other blocks included.
    let per_block = cluster / 2;
    let mut blocks = 1;
    while (2 + blocks + l1_clusters + l2_tables + data).div_ceil(per_block) > blocks {
        blocks += 1;
    }
    if blocks > l2_entries {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "disk too large for a new qcow2 image"));
    }
    let total = 2 + blocks + l1_clusters + l2_tables + data;
    let l1_offset = (2 + blocks) * cluster;
    let l2_offset = l1_offset + l1_clusters * cluster;
    let data_offset = l2_offset + l2_tables * cluster;

    let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
    let made = (|| {
        file.set_len(total * cluster)?;
        let mut header = vec![0u8; cluster as usize];
        header[0..4].copy_from_slice(MAGIC);
        header[4..8].copy_from_slice(&3u32.to_be_bytes());
        header[20..24].copy_from_slice(&cluster_bits.to_be_bytes());
        header[24..32].copy_from_slice(&size.to_be_bytes());
        header[36..40].copy_from_slice(&u32::try_from(l1_size).map_err(|_| invalid("disk too large"))?.to_be_bytes());
        header[40..48].copy_from_slice(&l1_offset.to_be_bytes());
        header[48..56].copy_from_slice(&cluster.to_be_bytes());
        header[56..60].copy_from_slice(&1u32.to_be_bytes());
        header[96..100].copy_from_slice(&4u32.to_be_bytes());
        header[100..104].copy_from_slice(&HEADER_LENGTH.to_be_bytes());
        file.write_all(&header)?;
        let table: Vec<u8> = (0..l2_entries)
            .flat_map(|index| (if index < blocks { (2 + index) * cluster } else { 0 }).to_be_bytes())
            .collect();
        file.write_all(&table)?;
        // Every cluster of the file is used once.
        for block in 0..blocks {
            let counted = total.saturating_sub(block * per_block).min(per_block);
            let mut counts = vec![0u8; cluster as usize];
            for entry in counts.as_chunks_mut::<2>().0.iter_mut().take(counted as usize) {
                *entry = 1u16.to_be_bytes();
            }
            file.write_all(&counts)?;
        }
        let mut l1 = vec![0u8; (l1_clusters * cluster) as usize];
        for (index, entry) in l1.as_chunks_mut::<8>().0.iter_mut().take(l2_tables as usize).enumerate() {
            *entry = ((l2_offset + index as u64 * cluster) | COPIED).to_be_bytes();
        }
        file.write_all(&l1)?;
        for table in 0..l2_tables {
            let mut l2 = vec![0u8; cluster as usize];
            for (index, entry) in l2.as_chunks_mut::<8>().0.iter_mut().enumerate() {
                let guest = table * l2_entries + index as u64;
                if guest < data {
                    *entry = ((data_offset + guest * cluster) | COPIED).to_be_bytes();
                }
            }
            file.write_all(&l2)?;
        }
        file.sync_all()
    })();
    if made.is_err() {
        drop(file);
        let _ = std::fs::remove_file(path);
    }
    made
}

/// L1 entries covering `size` bytes: each holds one L2 table of cluster / 8 clusters.
fn l1_entries(size: u64, cluster_bits: u32) -> usize {
    size.div_ceil(1 << (2 * cluster_bits - 3)) as usize
}

pub struct Qcow2 {
    file: File,
    read_only: bool,
    cluster_bits: u32,
    size: u64,
    l1_offset: u64,
    l1: Vec<u64>,
    refcount_table: Vec<u64>,
    refcount_table_offset: u64,
    /// Refcount entries are 2^order bits wide; 16 bits for every image qemu-img makes.
    refcount_order: u32,
    /// Where the next new cluster goes: the end of the file.
    end: u64,
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

fn be32(bytes: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(bytes[at..at + 4].try_into().expect("4 bytes"))
}

fn be64(bytes: &[u8], at: usize) -> u64 {
    u64::from_be_bytes(bytes[at..at + 8].try_into().expect("8 bytes"))
}

impl Qcow2 {
    /// Whether `path` starts like a qcow2 image.
    pub fn detect(path: &Path) -> bool {
        let mut magic = [0u8; 4];
        File::open(path)
            .and_then(|mut file| file.read_exact(&mut magic))
            .is_ok_and(|()| &magic == MAGIC)
    }

    pub fn open(path: &Path, read_only: bool) -> io::Result<Self> {
        let mut file = OpenOptions::new().read(true).write(!read_only).open(path)?;
        let mut header = [0u8; 104];
        file.read_exact(&mut header[..72])?;
        if &header[0..4] != MAGIC {
            return Err(invalid("not a qcow2 image"));
        }
        let version = be32(&header, 4);
        if !(2..=3).contains(&version) {
            return Err(invalid(format!("qcow2 version {version} is not supported")));
        }
        if be64(&header, 8) != 0 {
            return Err(invalid("qcow2 images with a backing file are not supported yet"));
        }
        if be32(&header, 32) != 0 {
            return Err(invalid("encrypted qcow2 images are not supported"));
        }
        let mut refcount_order = 4;
        if version == 3 {
            file.read_exact(&mut header[72..104])?;
            if be64(&header, 72) & UNSUPPORTED_FEATURES != 0 {
                return Err(invalid("this qcow2 image needs repairing: run qemu-img check -r all"));
            }
            refcount_order = be32(&header, 96);
        }
        let cluster_bits = be32(&header, 20);
        if !(9..=21).contains(&cluster_bits) || refcount_order > 6 {
            return Err(invalid("unusual qcow2 layout"));
        }
        let size = be64(&header, 24);
        let l1_size = be32(&header, 36) as usize;
        let l1_offset = be64(&header, 40);
        let refcount_table_offset = be64(&header, 48);
        let refcount_clusters = be32(&header, 56) as usize;
        let mut image = Self {
            end: file.metadata()?.len().next_multiple_of(1 << cluster_bits),
            file,
            read_only,
            cluster_bits,
            size,
            l1_offset,
            l1: Vec::new(),
            refcount_table: Vec::new(),
            refcount_table_offset,
            refcount_order,
        };
        image.l1 = image.read_table(l1_offset, l1_size)?;
        let entries = (refcount_clusters << cluster_bits) / 8;
        image.refcount_table = image.read_table(refcount_table_offset, entries)?;
        Ok(image)
    }

    fn cluster_size(&self) -> u64 {
        1 << self.cluster_bits
    }

    fn l2_entries(&self) -> u64 {
        self.cluster_size() / 8
    }

    fn read_table(&mut self, offset: u64, entries: usize) -> io::Result<Vec<u64>> {
        let mut bytes = vec![0u8; entries * 8];
        self.file.seek(SeekFrom::Start(offset))?;
        self.file.read_exact(&mut bytes)?;
        Ok(bytes.as_chunks::<8>().0.iter().map(|entry| u64::from_be_bytes(*entry)).collect())
    }

    fn read_raw(&mut self, offset: u64, buffer: &mut [u8]) -> io::Result<()> {
        self.file.seek(SeekFrom::Start(offset))?;
        self.file.read_exact(buffer)
    }

    fn write_raw(&mut self, offset: u64, data: &[u8]) -> io::Result<()> {
        self.file.seek(SeekFrom::Start(offset))?;
        self.file.write_all(data)
    }

    fn write_u64(&mut self, offset: u64, value: u64) -> io::Result<()> {
        self.write_raw(offset, &value.to_be_bytes())
    }

    /// The L2 entry for a guest cluster, and where it sits in the file.
    fn l2_entry(&mut self, guest: u64) -> io::Result<(u64, Option<u64>)> {
        let cluster = guest >> self.cluster_bits;
        let l1_index = (cluster / self.l2_entries()) as usize;
        let table = self.l1.get(l1_index).copied().unwrap_or(0) & OFFSET_MASK;
        if table == 0 {
            return Ok((0, None));
        }
        let at = table + (cluster % self.l2_entries()) * 8;
        let mut entry = [0u8; 8];
        self.read_raw(at, &mut entry)?;
        Ok((u64::from_be_bytes(entry), Some(at)))
    }

    // --- Reference counts ---

    fn refcount_bits(&self) -> u64 {
        1 << self.refcount_order
    }

    /// Where the refcount of host cluster `cluster` lives: its block's file offset (0 when
    /// no block is allocated yet), and the entry's index in it.
    fn refcount_place(&self, cluster: u64) -> io::Result<(usize, u64, u64)> {
        let per_block = self.cluster_size() * 8 / self.refcount_bits();
        let table_index = (cluster / per_block) as usize;
        if table_index >= self.refcount_table.len() {
            return Err(invalid("the qcow2 refcount table is full"));
        }
        let block = self.refcount_table[table_index] & OFFSET_MASK;
        Ok((table_index, block, cluster % per_block))
    }

    fn refcount(&mut self, cluster: u64) -> io::Result<u64> {
        let (_, block, index) = self.refcount_place(cluster)?;
        if block == 0 {
            return Ok(0);
        }
        let bits = self.refcount_bits();
        let bit = index * bits;
        let mut bytes = [0u8; 8];
        let width = bits.div_ceil(8) as usize;
        self.read_raw(block + bit / 8, &mut bytes[..width])?;
        let value = match bits {
            1 | 2 | 4 => u64::from(bytes[0] >> (8 - bits - bit % 8)) & ((1 << bits) - 1),
            _ => bytes[..width].iter().fold(0u64, |value, byte| value << 8 | u64::from(*byte)),
        };
        Ok(value)
    }

    fn set_refcount(&mut self, cluster: u64, value: u64) -> io::Result<()> {
        let (table_index, mut block, index) = self.refcount_place(cluster)?;
        if block == 0 {
            // A new refcount block, placed at the end; it counts itself when it covers itself.
            block = self.end;
            self.end += self.cluster_size();
            self.write_raw(block, &vec![0u8; self.cluster_size() as usize])?;
            self.refcount_table[table_index] = block;
            self.write_u64(self.refcount_table_offset + table_index as u64 * 8, block)?;
            self.set_refcount(block >> self.cluster_bits, 1)?;
        }
        let bits = self.refcount_bits();
        if bits < 8 {
            return Err(invalid("sub-byte qcow2 refcounts are not supported for writing"));
        }
        let width = (bits / 8) as usize;
        let bytes = value.to_be_bytes();
        self.write_raw(block + index * bits / 8, &bytes[8 - width..])
    }

    /// A fresh cluster at the end of the file, counted once.
    fn allocate(&mut self) -> io::Result<u64> {
        self.allocate_many(1)
    }

    /// `count` fresh clusters in a row at the end of the file, each counted once. Refcount
    /// blocks this needs go after them, so the run stays whole.
    fn allocate_many(&mut self, count: u64) -> io::Result<u64> {
        let offset = self.end;
        self.end += count * self.cluster_size();
        self.write_raw(offset, &vec![0u8; (count * self.cluster_size()) as usize])?;
        for index in 0..count {
            self.set_refcount((offset >> self.cluster_bits) + index, 1)?;
        }
        Ok(offset)
    }

    /// Clusters `bytes` take.
    fn clusters_for(&self, bytes: u64) -> u64 {
        bytes.div_ceil(self.cluster_size())
    }

    /// One reference more or less to the cluster at `offset`.
    fn add_refcount(&mut self, offset: u64, delta: i64) -> io::Result<()> {
        let cluster = offset >> self.cluster_bits;
        let limit = if self.refcount_bits() >= 64 { u64::MAX } else { (1 << self.refcount_bits()) - 1 };
        let count = self
            .refcount(cluster)?
            .checked_add_signed(delta)
            .filter(|&count| count <= limit)
            .ok_or_else(|| invalid("qcow2 reference count out of range: run qemu-img check -r all"))?;
        self.set_refcount(cluster, count)
    }

    /// One reference less: the cluster stays with the snapshots that still use it.
    fn release(&mut self, offset: u64) -> io::Result<()> {
        let cluster = offset >> self.cluster_bits;
        let count = self.refcount(cluster)?;
        self.set_refcount(cluster, count.saturating_sub(1))
    }

    /// The L2 table of `guest`, writable: made if missing, copied if a snapshot shares it.
    fn writable_l2(&mut self, guest: u64) -> io::Result<u64> {
        let l1_index = ((guest >> self.cluster_bits) / self.l2_entries()) as usize;
        let entry = *self
            .l1
            .get(l1_index)
            .ok_or_else(|| invalid("write past the end of the qcow2 image"))?;
        let table = entry & OFFSET_MASK;
        if table != 0 && entry & COPIED != 0 {
            return Ok(table);
        }
        let new = self.allocate()?;
        if table != 0 {
            // The data clusters already count the snapshot's use: taking the snapshot counted
            // them again, and cleared their "used once" bits.
            let mut contents = vec![0u8; self.cluster_size() as usize];
            self.read_raw(table, &mut contents)?;
            self.write_raw(new, &contents)?;
            self.release(table)?;
        }
        self.l1[l1_index] = new | COPIED;
        self.write_u64(self.l1_offset + l1_index as u64 * 8, new | COPIED)?;
        Ok(new)
    }

    /// Writes within one guest cluster.
    fn write_cluster(&mut self, guest: u64, data: &[u8]) -> io::Result<()> {
        let within = guest & (self.cluster_size() - 1);
        let (entry, _) = self.l2_entry(guest)?;
        if entry & COMPRESSED != 0 {
            return Err(invalid("compressed qcow2 clusters are not supported"));
        }
        let current = entry & OFFSET_MASK;
        if current != 0 && entry & COPIED != 0 && entry & ZERO == 0 {
            return self.write_raw(current + within, data);
        }
        // A new cluster: copy of the old one (shared with a snapshot) or zeros.
        let table = self.writable_l2(guest)?;
        let mut contents = vec![0u8; self.cluster_size() as usize];
        if current != 0 && entry & ZERO == 0 {
            self.read_raw(current, &mut contents)?;
        }
        contents[within as usize..within as usize + data.len()].copy_from_slice(data);
        let new = self.allocate()?;
        self.write_raw(new, &contents)?;
        // Copying the L2 table may have moved it: the entry is in `table` now.
        let at = table + ((guest >> self.cluster_bits) % self.l2_entries()) * 8;
        self.write_u64(at, new | COPIED)?;
        if current != 0 {
            self.release(current)?;
        }
        Ok(())
    }

    fn writable(&self) -> io::Result<()> {
        match self.read_only {
            true => Err(io::Error::new(io::ErrorKind::PermissionDenied, "read-only image")),
            false => Ok(()),
        }
    }

    fn write_table(&mut self, offset: u64, entries: &[u64]) -> io::Result<()> {
        let bytes: Vec<u8> = entries.iter().flat_map(|entry| entry.to_be_bytes()).collect();
        self.write_raw(offset, &bytes)
    }

    /// Grows the guest disk to `size` bytes (rounded up to a sector). The L1 table moves to
    /// the end of the file when its clusters cannot hold the new entries.
    pub fn resize(&mut self, size: u64) -> io::Result<()> {
        self.writable()?;
        let size = size.next_multiple_of(512);
        if size < self.size {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "a disk image cannot shrink"));
        }
        let needed = l1_entries(size, self.cluster_bits);
        if needed > self.l1.len() {
            let old_clusters = self.clusters_for(self.l1.len() as u64 * 8).max(1);
            let mut l1 = self.l1.clone();
            l1.resize(needed, 0);
            let count = u32::try_from(needed).map_err(|_| invalid("disk too large"))?;
            if self.clusters_for(needed as u64 * 8) <= old_clusters && self.l1_offset != 0 {
                // The new entries fit in the table's last cluster: zero them in place.
                self.write_table(self.l1_offset, &l1)?;
                self.write_raw(HEADER_L1, &count.to_be_bytes())?;
            } else {
                let offset = self.allocate_many(self.clusters_for(needed as u64 * 8))?;
                self.write_table(offset, &l1)?;
                let mut header = count.to_be_bytes().to_vec();
                header.extend(offset.to_be_bytes());
                self.write_raw(HEADER_L1, &header)?;
                if self.l1_offset != 0 {
                    for index in 0..old_clusters {
                        self.add_refcount(self.l1_offset + index * self.cluster_size(), -1)?;
                    }
                }
                self.l1_offset = offset;
            }
            self.l1 = l1;
        }
        self.write_u64(HEADER_SIZE, size)?;
        self.size = size;
        self.file.sync_data()
    }

    /// Every cluster a tree reaches below `l1`: its L2 tables and their data clusters.
    fn tree(&mut self, l1: &[u64]) -> io::Result<Vec<u64>> {
        let mut clusters = Vec::new();
        for &entry in l1 {
            let table = entry & OFFSET_MASK;
            if table == 0 {
                continue;
            }
            clusters.push(table);
            for data in self.read_table(table, self.l2_entries() as usize)? {
                if data & COMPRESSED != 0 {
                    return Err(invalid("compressed qcow2 clusters are not supported"));
                }
                if data & OFFSET_MASK != 0 {
                    clusters.push(data & OFFSET_MASK);
                }
            }
        }
        Ok(clusters)
    }

    fn add_tree_refcounts(&mut self, clusters: &[u64], delta: i64) -> io::Result<()> {
        clusters.iter().try_for_each(|&cluster| self.add_refcount(cluster, delta))
    }

    /// Sets the "used once" bits of the active tables from the reference counts, as only
    /// those clusters may be written in place.
    fn mark_copied(&mut self) -> io::Result<()> {
        let with_flag = |entry: u64, count: u64| if count == 1 { entry | COPIED } else { entry & !COPIED };
        for index in 0..self.l1.len() {
            let table = self.l1[index] & OFFSET_MASK;
            if table == 0 {
                continue;
            }
            let entry = with_flag(self.l1[index], self.refcount(table >> self.cluster_bits)?);
            if entry != self.l1[index] {
                self.l1[index] = entry;
                self.write_u64(self.l1_offset + index as u64 * 8, entry)?;
            }
            let mut l2 = self.read_table(table, self.l2_entries() as usize)?;
            let mut changed = false;
            for data in &mut l2 {
                let host = *data & OFFSET_MASK;
                if host == 0 || *data & COMPRESSED != 0 {
                    continue;
                }
                let flagged = with_flag(*data, self.refcount(host >> self.cluster_bits)?);
                changed |= flagged != *data;
                *data = flagged;
            }
            if changed {
                self.write_table(table, &l2)?;
            }
        }
        Ok(())
    }

    fn snapshot_table(&mut self) -> io::Result<Table> {
        let mut header = [0u8; 12];
        self.read_raw(HEADER_SNAPSHOTS, &mut header)?;
        let (count, offset) = (be32(&header, 0), be64(&header, 4));
        let mut entries = Vec::new();
        let mut at = offset;
        for _ in 0..count {
            let mut fixed = [0u8; 40];
            self.read_raw(at, &mut fixed)?;
            let variable = be32(&fixed, 36) as u64
                + u64::from(u16::from_be_bytes([fixed[12], fixed[13]]))
                + u64::from(u16::from_be_bytes([fixed[14], fixed[15]]));
            let mut raw = vec![0u8; (40 + variable).next_multiple_of(8) as usize];
            self.read_raw(at, &mut raw)?;
            at += raw.len() as u64;
            entries.push(Entry::parse(raw)?);
        }
        Ok(Table {
            offset,
            len: at - offset,
            entries,
        })
    }

    /// Writes `entries` (raw) as the new snapshot table, then frees the old one.
    fn write_snapshot_table(&mut self, old: &Table, entries: &[&[u8]]) -> io::Result<()> {
        let bytes = entries.concat();
        let offset = match bytes.is_empty() {
            true => 0,
            false => self.allocate_many(self.clusters_for(bytes.len() as u64))?,
        };
        if offset != 0 {
            self.write_raw(offset, &bytes)?;
        }
        let count = u32::try_from(entries.len()).map_err(|_| invalid("too many snapshots"))?;
        let mut header = count.to_be_bytes().to_vec();
        header.extend(offset.to_be_bytes());
        self.write_raw(HEADER_SNAPSHOTS, &header)?;
        if old.offset != 0 {
            for index in 0..self.clusters_for(old.len) {
                self.add_refcount(old.offset + index * self.cluster_size(), -1)?;
            }
        }
        Ok(())
    }

    /// The internal snapshots, oldest first.
    pub fn snapshots(&mut self) -> io::Result<Vec<Snapshot>> {
        Ok(self.snapshot_table()?.entries.into_iter().map(|entry| entry.snapshot).collect())
    }

    /// Takes a snapshot of the disk as it is: a copy of the L1 table, sharing every cluster.
    pub fn create_snapshot(&mut self, name: &str) -> io::Result<()> {
        self.writable()?;
        let table = self.snapshot_table()?;
        if table.entries.iter().any(|entry| entry.snapshot.name == name) {
            return Err(io::Error::new(io::ErrorKind::AlreadyExists, format!("a snapshot is already named {name}")));
        }
        let shared = self.tree(&self.l1.clone())?;
        self.add_tree_refcounts(&shared, 1)?;
        let l1_offset = self.allocate_many(self.clusters_for(self.l1.len() as u64 * 8).max(1))?;
        let copy: Vec<u64> = self.l1.iter().map(|entry| entry & !COPIED).collect();
        self.write_table(l1_offset, &copy)?;
        let id = table.entries.iter().filter_map(|entry| entry.id.parse::<u64>().ok()).max().unwrap_or(0) + 1;
        let entry = Entry::new(id.to_string(), name, l1_offset, self.l1.len(), self.size)?;
        let mut entries: Vec<&[u8]> = table.entries.iter().map(|old| old.raw.as_slice()).collect();
        entries.push(&entry.raw);
        self.write_snapshot_table(&table, &entries)?;
        self.mark_copied()?;
        self.file.sync_data()
    }

    fn find_snapshot(table: &Table, name: &str) -> io::Result<usize> {
        table
            .entries
            .iter()
            .position(|entry| entry.snapshot.name == name)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("no snapshot named {name}")))
    }

    /// Puts the disk back as it was when `name` was taken; the snapshot stays. Machine state
    /// a live snapshot holds is left out: only the disk comes back.
    pub fn apply_snapshot(&mut self, name: &str) -> io::Result<()> {
        self.writable()?;
        let table = self.snapshot_table()?;
        let entry = &table.entries[Self::find_snapshot(&table, name)?];
        let disk_size = entry.disk_size.unwrap_or(self.size);
        if disk_size > self.size {
            self.resize(disk_size)?;
        }
        // QEMU keeps machine state in the L1 entries past the disk's end: those stay out.
        let count = entry.l1_size.min(l1_entries(disk_size, self.cluster_bits)).min(self.l1.len());
        let mut l1: Vec<u64> = self.read_table(entry.l1_offset, count)?.into_iter().map(|e| e & !COPIED).collect();
        l1.resize(self.l1.len(), 0);
        let restored = self.tree(&l1)?;
        let current = self.tree(&self.l1.clone())?;
        // Counting the snapshot's clusters first keeps the ones both trees share above zero.
        self.add_tree_refcounts(&restored, 1)?;
        self.add_tree_refcounts(&current, -1)?;
        self.write_table(self.l1_offset, &l1)?;
        self.l1 = l1;
        self.mark_copied()?;
        self.file.sync_data()
    }

    /// Deletes a snapshot; clusters only it used become free.
    pub fn delete_snapshot(&mut self, name: &str) -> io::Result<()> {
        self.writable()?;
        let table = self.snapshot_table()?;
        let index = Self::find_snapshot(&table, name)?;
        let entry = &table.entries[index];
        let (l1_offset, l1_size) = (entry.l1_offset, entry.l1_size);
        let l1 = self.read_table(l1_offset, l1_size)?;
        let released = self.tree(&l1)?;
        let entries: Vec<&[u8]> = table
            .entries
            .iter()
            .enumerate()
            .filter(|(at, _)| *at != index)
            .map(|(_, old)| old.raw.as_slice())
            .collect();
        self.write_snapshot_table(&table, &entries)?;
        self.add_tree_refcounts(&released, -1)?;
        if l1_offset != 0 {
            for cluster in 0..self.clusters_for(l1_size as u64 * 8).max(1) {
                self.add_refcount(l1_offset + cluster * self.cluster_size(), -1)?;
            }
        }
        self.mark_copied()?;
        self.file.sync_data()
    }
}

impl Backend for Qcow2 {
    fn len(&self) -> u64 {
        self.size
    }

    fn read_only(&self) -> bool {
        self.read_only
    }

    fn read_at(&mut self, offset: u64, buffer: &mut [u8]) -> io::Result<()> {
        let mut done = 0;
        while done < buffer.len() {
            let guest = offset + done as u64;
            let within = guest & (self.cluster_size() - 1);
            let chunk = ((self.cluster_size() - within) as usize).min(buffer.len() - done);
            let part = &mut buffer[done..done + chunk];
            let (entry, _) = if guest < self.size { self.l2_entry(guest)? } else { (0, None) };
            let host = entry & OFFSET_MASK;
            if entry & COMPRESSED != 0 {
                return Err(invalid("compressed qcow2 clusters are not supported"));
            }
            if host == 0 || entry & ZERO != 0 {
                part.fill(0);
            } else {
                self.read_raw(host + within, part)?;
            }
            done += chunk;
        }
        Ok(())
    }

    fn write_at(&mut self, offset: u64, data: &[u8]) -> io::Result<()> {
        if self.read_only {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "read-only image"));
        }
        let mut done = 0;
        while done < data.len() {
            let guest = offset + done as u64;
            let within = guest & (self.cluster_size() - 1);
            let chunk = ((self.cluster_size() - within) as usize).min(data.len() - done);
            self.write_cluster(guest, &data[done..done + chunk])?;
            done += chunk;
        }
        Ok(())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.sync_data()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::process::Command;

    const QEMU_IMG: &str = r"C:\Program Files\qemu\qemu-img.exe";

    fn qemu_img(args: &[&str]) -> Option<String> {
        let output = Command::new(QEMU_IMG).args(args).output().ok()?;
        Some(String::from_utf8_lossy(&output.stdout).into_owned() + &String::from_utf8_lossy(&output.stderr))
    }

    fn scratch(name: &str) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!("virtualmachine-qcow2-{}-{name}.qcow2", std::process::id()));
        let _ = std::fs::remove_file(&path);
        path
    }

    fn pattern(seed: u8, len: usize) -> Vec<u8> {
        (0..len).map(|index| seed.wrapping_add((index / 512) as u8)).collect()
    }

    fn read(image: &mut Qcow2, offset: u64, len: usize) -> Vec<u8> {
        let mut bytes = vec![0u8; len];
        image.read_at(offset, &mut bytes).unwrap();
        bytes
    }

    /// Counts every reference from the tables again and compares with the stored counts and
    /// the "used once" bits, as `qemu-img check` does, for machines without qemu-img.
    fn assert_consistent(path: &Path) {
        let mut image = Qcow2::open(path, true).unwrap();
        let cluster_size = image.cluster_size();
        let mut expected: HashMap<u64, u64> = HashMap::new();
        let mut count = |offset: u64, clusters: u64| {
            for index in 0..clusters {
                *expected.entry(offset / cluster_size + index).or_default() += 1;
            }
        };
        count(0, 1);
        count(image.refcount_table_offset, image.clusters_for(image.refcount_table.len() as u64 * 8));
        for block in image.refcount_table.clone() {
            if block & OFFSET_MASK != 0 {
                count(block & OFFSET_MASK, 1);
            }
        }
        count(image.l1_offset, image.clusters_for(image.l1.len() as u64 * 8).max(1));
        for cluster in image.tree(&image.l1.clone()).unwrap() {
            count(cluster, 1);
        }
        let table = image.snapshot_table().unwrap();
        if table.offset != 0 {
            count(table.offset, image.clusters_for(table.len));
        }
        for entry in &table.entries {
            count(entry.l1_offset, image.clusters_for(entry.l1_size as u64 * 8).max(1));
            let l1 = image.read_table(entry.l1_offset, entry.l1_size).unwrap();
            for cluster in image.tree(&l1).unwrap() {
                count(cluster, 1);
            }
        }
        for cluster in 0..image.end / cluster_size {
            let want = expected.get(&cluster).copied().unwrap_or(0);
            assert_eq!(image.refcount(cluster).unwrap(), want, "refcount of cluster {cluster}");
        }
        for entry in image.l1.clone() {
            let table = entry & OFFSET_MASK;
            if table == 0 {
                continue;
            }
            assert_eq!(entry & COPIED != 0, image.refcount(table >> image.cluster_bits).unwrap() == 1);
            for data in image.read_table(table, image.l2_entries() as usize).unwrap() {
                let host = data & OFFSET_MASK;
                if host != 0 {
                    assert_eq!(data & COPIED != 0, image.refcount(host >> image.cluster_bits).unwrap() == 1);
                }
            }
        }
    }

    /// `qemu-img check` agrees, where qemu-img is installed.
    fn assert_qemu_img_check(path: &Path) {
        if let Some(check) = qemu_img(&["check", path.to_str().unwrap()]) {
            assert!(check.contains("No errors"), "{check}");
        }
    }

    #[test]
    fn created_images_read_back_what_was_written() {
        let path = scratch("created");
        create(&path, 1 << 30).unwrap();
        assert!(create(&path, 1 << 30).is_err(), "an existing file stays");
        {
            let mut image = Qcow2::open(&path, false).unwrap();
            assert_eq!(image.len(), 1 << 30);
            assert!(image.snapshots().unwrap().is_empty());
            image.write_at(65_000, &pattern(3, 200_000)).unwrap();
            image.write_at(900 << 20, &pattern(4, 4096)).unwrap();
            assert_eq!(read(&mut image, 65_000, 200_000), pattern(3, 200_000));
        }
        let mut image = Qcow2::open(&path, false).unwrap();
        assert_eq!(read(&mut image, 65_000, 200_000), pattern(3, 200_000));
        assert_eq!(read(&mut image, 900 << 20, 4096), pattern(4, 4096));
        assert!(read(&mut image, 500 << 20, 4096).iter().all(|&byte| byte == 0));
        drop(image);
        assert_consistent(&path);
        assert_qemu_img_check(&path);
        let _ = std::fs::remove_file(path);
    }

    /// Preallocated images have every cluster in place and count them right, across several
    /// refcount blocks (small clusters make many), and work as any image.
    #[test]
    fn preallocated_images_reserve_every_cluster() {
        let path = scratch("preallocated");
        preallocate_with(&path, 300 << 10, 9).unwrap();
        let file_size = std::fs::metadata(&path).unwrap().len();
        assert!(file_size > 300 << 10, "the data clusters are in the file");
        {
            let mut image = Qcow2::open(&path, false).unwrap();
            assert_eq!(image.len(), 300 << 10);
            assert!(read(&mut image, 0, 300 << 10).iter().all(|&byte| byte == 0));
            image.write_at(1000, &pattern(7, 5000)).unwrap();
            image.write_at((300 << 10) - 512, &pattern(8, 512)).unwrap();
            assert_eq!(read(&mut image, 1000, 5000), pattern(7, 5000));
        }
        assert_eq!(std::fs::metadata(&path).unwrap().len(), file_size, "writes do not grow the file");
        assert_consistent(&path);
        assert_qemu_img_check(&path);
        let _ = std::fs::remove_file(&path);

        create_preallocated(&path, 64 << 20).unwrap();
        assert!(std::fs::metadata(&path).unwrap().len() > 64 << 20);
        assert_consistent(&path);
        assert_qemu_img_check(&path);
        let _ = std::fs::remove_file(path);
    }

    /// Small clusters make the L1 table outgrow its cluster quickly: it grows in place, then
    /// moves to the end of the file.
    #[test]
    fn grows_in_place_then_by_moving_the_l1_table() {
        let path = scratch("grow");
        create_with(&path, 1 << 20, 9).unwrap();
        let mut image = Qcow2::open(&path, false).unwrap();
        image.write_at(1000, &pattern(5, 3000)).unwrap();
        let first = image.l1_offset;
        image.resize(3 << 19).unwrap();
        assert_eq!((image.len(), image.l1_offset), (3 << 19, first));
        image.resize(8 << 20).unwrap();
        assert_ne!(image.l1_offset, first);
        assert!(image.resize(1 << 20).is_err(), "never shrinks");
        image.write_at(7 << 20, &pattern(6, 2048)).unwrap();
        drop(image);
        let mut image = Qcow2::open(&path, false).unwrap();
        assert_eq!(image.len(), 8 << 20);
        assert_eq!(read(&mut image, 1000, 3000), pattern(5, 3000));
        assert_eq!(read(&mut image, 7 << 20, 2048), pattern(6, 2048));
        drop(image);
        assert_consistent(&path);
        assert_qemu_img_check(&path);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn snapshots_are_taken_applied_and_deleted() {
        let path = scratch("own-snapshots");
        create(&path, 64 << 20).unwrap();
        let mut image = Qcow2::open(&path, false).unwrap();
        image.write_at(0, &pattern(1, 131_072)).unwrap();
        image.write_at(40 << 20, &pattern(2, 4096)).unwrap();
        image.create_snapshot("one").unwrap();
        image.write_at(1024, &pattern(10, 2048)).unwrap();
        image.create_snapshot("two").unwrap();
        assert!(image.create_snapshot("two").is_err(), "names are unique");
        image.write_at(1024, &pattern(20, 2048)).unwrap();
        let names: Vec<String> = image.snapshots().unwrap().into_iter().map(|snapshot| snapshot.name).collect();
        assert_eq!(names, ["one", "two"]);
        drop(image);
        assert_consistent(&path);
        assert_qemu_img_check(&path);
        let file = path.to_str().unwrap();
        if let Some(list) = qemu_img(&["snapshot", "-l", file]) {
            assert!(list.contains("one") && list.contains("two"), "{list}");
            let old = path.with_extension("one.raw");
            qemu_img(&["convert", "-l", "snapshot.name=one", "-O", "raw", file, old.to_str().unwrap()]).unwrap();
            assert_eq!(&std::fs::read(&old).unwrap()[..131_072], &pattern(1, 131_072)[..]);
            let _ = std::fs::remove_file(old);
        }

        let mut image = Qcow2::open(&path, false).unwrap();
        image.apply_snapshot("one").unwrap();
        assert_eq!(read(&mut image, 0, 131_072), pattern(1, 131_072));
        image.write_at(0, &pattern(30, 512)).unwrap();
        image.apply_snapshot("two").unwrap();
        assert_eq!(read(&mut image, 1024, 2048), pattern(10, 2048));
        assert_eq!(read(&mut image, 0, 512), pattern(1, 512));
        assert!(image.apply_snapshot("three").is_err());
        drop(image);
        assert_consistent(&path);

        let mut image = Qcow2::open(&path, false).unwrap();
        image.delete_snapshot("one").unwrap();
        image.delete_snapshot("two").unwrap();
        assert!(image.snapshots().unwrap().is_empty());
        assert_eq!(read(&mut image, 1024, 2048), pattern(10, 2048));
        assert_eq!(read(&mut image, 40 << 20, 4096), pattern(2, 4096));
        // Nothing is shared any more: writes go in place.
        image.write_at(1024, &pattern(40, 512)).unwrap();
        drop(image);
        assert_consistent(&path);
        assert_qemu_img_check(&path);
        let _ = std::fs::remove_file(path);
    }

    /// Writes across cluster edges, reads them back, then asks qemu-img whether the image
    /// is sound and holds the same bytes.
    #[test]
    fn writes_read_back_and_pass_qemu_img_check() {
        let path = scratch("plain");
        if qemu_img(&["create", "-q", "-f", "qcow2", path.to_str().unwrap(), "256M"]).is_none() {
            eprintln!("skipped: no qemu-img");
            return;
        }
        {
            let mut image = Qcow2::open(&path, false).unwrap();
            assert_eq!(image.len(), 256 << 20);
            let data = pattern(7, 200_000);
            image.write_at(65_000, &data).unwrap();
            image.write_at(100 << 20, &pattern(9, 4096)).unwrap();
            let mut back = vec![0u8; data.len()];
            image.read_at(65_000, &mut back).unwrap();
            assert_eq!(back, data);
            let mut untouched = vec![1u8; 4096];
            image.read_at(50 << 20, &mut untouched).unwrap();
            assert!(untouched.iter().all(|&byte| byte == 0));
            image.flush().unwrap();
        }
        let check = qemu_img(&["check", path.to_str().unwrap()]).unwrap();
        assert!(check.contains("No errors"), "{check}");
        // qemu-img reads the same bytes.
        let raw = path.with_extension("raw");
        qemu_img(&["convert", "-O", "raw", path.to_str().unwrap(), raw.to_str().unwrap()]).unwrap();
        let bytes = std::fs::read(&raw).unwrap();
        assert_eq!(&bytes[65_000..265_000], &pattern(7, 200_000)[..]);
        assert_eq!(&bytes[(100 << 20)..(100 << 20) + 4096], &pattern(9, 4096)[..]);
        let _ = std::fs::remove_file(raw);
        let _ = std::fs::remove_file(path);
    }

    /// Writing after an internal snapshot copies the shared clusters: the snapshot keeps the
    /// old bytes, the disk gets the new ones, and the image stays sound.
    #[test]
    fn snapshots_keep_their_data() {
        let path = scratch("snapshot");
        if qemu_img(&["create", "-q", "-f", "qcow2", path.to_str().unwrap(), "64M"]).is_none() {
            return;
        }
        let file = path.to_str().unwrap();
        {
            let mut image = Qcow2::open(&path, false).unwrap();
            image.write_at(0, &pattern(1, 131_072)).unwrap();
        }
        qemu_img(&["snapshot", "-c", "before", file]).unwrap();
        {
            let mut image = Qcow2::open(&path, false).unwrap();
            image.write_at(1024, &pattern(50, 2048)).unwrap();
            let mut back = vec![0u8; 2048];
            image.read_at(1024, &mut back).unwrap();
            assert_eq!(back, pattern(50, 2048));
        }
        let check = qemu_img(&["check", file]).unwrap();
        assert!(check.contains("No errors"), "{check}");
        let old = path.with_extension("old.raw");
        qemu_img(&["convert", "-l", "snapshot.name=before", "-O", "raw", file, old.to_str().unwrap()]).unwrap();
        let bytes = std::fs::read(&old).unwrap();
        assert_eq!(&bytes[..131_072], &pattern(1, 131_072)[..]);
        let _ = std::fs::remove_file(old);
        // A snapshot qemu-img took applies and deletes here too.
        {
            let mut image = Qcow2::open(&path, false).unwrap();
            image.apply_snapshot("before").unwrap();
            assert_eq!(read(&mut image, 0, 131_072), pattern(1, 131_072));
            image.delete_snapshot("before").unwrap();
        }
        assert_consistent(&path);
        assert_qemu_img_check(&path);
        let _ = std::fs::remove_file(path);
    }
}
