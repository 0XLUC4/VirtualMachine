//! What IDE and AHCI drives share: the media, IDENTIFY data, and the ATAPI (SCSI) command
//! set of the CD/DVD drive. The controllers only differ in how bytes reach the guest.

use crate::storage::Backend;

pub const SECTOR: usize = 512;
pub const CD_BLOCK: usize = 2048;
/// Sectors per interrupt with READ/WRITE MULTIPLE.
pub const MAX_MULTIPLE: u8 = 16;

pub enum Media {
    Disk(Box<dyn Backend>),
    /// A CD/DVD drive, with or without a disc.
    Cdrom(Option<Box<dyn Backend>>),
}

pub struct Drive {
    pub media: Media,
    pub multiple: u8,
    /// The SCSI sense of the last ATAPI command: key, code, qualifier.
    pub sense: (u8, u8, u8),
}

impl Drive {
    pub fn new(media: Media) -> Self {
        Self {
            media,
            multiple: 0,
            sense: (0, 0, 0),
        }
    }

    pub fn atapi(&self) -> bool {
        matches!(self.media, Media::Cdrom(_))
    }

    pub fn sectors(&self) -> u64 {
        match &self.media {
            Media::Disk(disk) => disk.len() / SECTOR as u64,
            Media::Cdrom(disc) => disc.as_ref().map_or(0, |disc| disc.len() / CD_BLOCK as u64),
        }
    }

    /// Puts a disc in (or takes it out): the guest learns it from the next command, as
    /// with a real tray, "medium may have changed". False when this is not a CD/DVD drive.
    pub fn change_disc(&mut self, disc: Option<Box<dyn Backend>>) -> bool {
        if !self.atapi() {
            return false;
        }
        self.media = Media::Cdrom(disc);
        self.sense = (0x06, 0x28, 0x00);
        true
    }

    /// `blocks` CD blocks from `lba`.
    pub fn read_cd(&mut self, lba: u64, blocks: u64) -> std::io::Result<Vec<u8>> {
        let mut data = vec![0; blocks as usize * CD_BLOCK];
        match &mut self.media {
            Media::Cdrom(Some(disc)) => disc.read_at(lba * CD_BLOCK as u64, &mut data)?,
            _ => return Err(std::io::Error::other("no disc")),
        }
        Ok(data)
    }
}

/// The outcome of an ATAPI packet, for the controller to carry out.
#[derive(Debug, PartialEq, Eq)]
pub enum Reply {
    /// Done, no data.
    Done,
    /// Data for the host, already cut to the length the command allows.
    Data(Vec<u8>),
    /// CD blocks to read and send.
    Read { lba: u64, blocks: u64 },
    /// CHECK CONDITION with this sense: key, code, qualifier.
    Fail(u8, u8, u8),
}

/// Runs the SCSI command in a 12-byte ATAPI packet.
pub fn packet(drive: &Drive, packet: &[u8; 12]) -> Reply {
    let blocks = drive.sectors();
    let has_disc = matches!(drive.media, Media::Cdrom(Some(_)));
    let sense = drive.sense;
    let be16 = |at: usize| usize::from(u16::from_be_bytes([packet[at], packet[at + 1]]));
    let be32 =
        |at: usize| u32::from_be_bytes([packet[at], packet[at + 1], packet[at + 2], packet[at + 3]]);
    let reply = |mut data: Vec<u8>, allocation: usize| {
        data.truncate(allocation);
        Reply::Data(data)
    };
    let needs_disc = matches!(packet[0], 0x00 | 0x25 | 0x28 | 0xA8 | 0x43 | 0x51);
    if needs_disc && !has_disc {
        return Reply::Fail(0x02, 0x3A, 0x00); // Not ready: no medium.
    }
    match packet[0] {
        // TEST UNIT READY, PREVENT/ALLOW REMOVAL, START STOP, SET CD SPEED, SYNCHRONIZE.
        0x00 | 0x1E | 0x1B | 0xBB | 0x35 => Reply::Done,
        0x03 => {
            let mut data = vec![0u8; 18];
            data[0] = 0x70;
            data[2] = sense.0;
            data[7] = 10;
            data[12] = sense.1;
            data[13] = sense.2;
            reply(data, usize::from(packet[4]))
        }
        0x12 => {
            let mut data = vec![0x05, 0x80, 0x00, 0x21, 31, 0, 0, 0];
            data.extend(b"VIRTUAL ");
            data.extend(b"DVD-ROM         ");
            data.extend(b"1.0 ");
            reply(data, be16(3))
        }
        0x25 => {
            let mut data = (blocks.saturating_sub(1) as u32).to_be_bytes().to_vec();
            data.extend((CD_BLOCK as u32).to_be_bytes());
            reply(data, 8)
        }
        0x28 | 0xA8 => {
            let lba = u64::from(be32(2));
            let count = if packet[0] == 0x28 {
                be16(7) as u64
            } else {
                u64::from(be32(6))
            };
            if lba + count > blocks {
                return Reply::Fail(0x05, 0x21, 0x00); // Address out of range.
            }
            if count == 0 {
                return Reply::Done;
            }
            Reply::Read { lba, blocks: count }
        }
        0x43 => {
            let data = table_of_contents(blocks, packet[1] & 0x02 != 0, packet[2] & 0x0F | packet[9] >> 6);
            match data {
                Some(data) => reply(data, be16(7)),
                None => Reply::Fail(0x05, 0x24, 0x00),
            }
        }
        0x46 => {
            // GET CONFIGURATION: a DVD (or CD, for small images) with its profile list.
            let profile: u16 = if blocks * CD_BLOCK as u64 > 700 << 20 {
                0x0010
            } else {
                0x0008
            };
            let mut data = vec![0u8; 8];
            data[6..8].copy_from_slice(&profile.to_be_bytes());
            data.extend([0x00, 0x00, 0x03, 0x08]); // Feature 0: profile list.
            data.extend(0x0010u16.to_be_bytes());
            data.extend([u8::from(profile == 0x0010), 0]);
            data.extend(0x0008u16.to_be_bytes());
            data.extend([u8::from(profile == 0x0008), 0]);
            let length = (data.len() - 4) as u32;
            data[0..4].copy_from_slice(&length.to_be_bytes());
            reply(data, be16(7))
        }
        0x4A => {
            // GET EVENT STATUS NOTIFICATION: the media class, nothing changed.
            let data = vec![0x00, 0x06, 0x04, 0x10, 0x00, if has_disc { 0x02 } else { 0x00 }, 0x00, 0x00];
            reply(data, be16(7))
        }
        0x51 => {
            // READ DISC INFORMATION: one complete session.
            let mut data = vec![0u8; 34];
            data[1] = 32;
            data[2] = 0x0E; // Last session complete, disc complete.
            data[3] = 1;
            data[4] = 1;
            data[5] = 1;
            data[6] = 1;
            reply(data, be16(7))
        }
        0x5A => {
            let page = packet[2] & 0x3F;
            let mut data = vec![0u8; 8];
            if matches!(page, 0x2A | 0x3F) {
                // Capabilities: reads CD and DVD, ejectable tray.
                data.extend([0x2A, 0x12, 0x3B, 0x00, 0x71, 0x60, 0x29, 0x00, 0x02, 0xC2, 0x00, 0x02]);
                data.extend([0x02, 0x00, 0x02, 0xC2, 0x00, 0x00, 0x00, 0x00]);
            } else if page != 0x01 && page != 0x0D {
                return Reply::Fail(0x05, 0x24, 0x00);
            } else {
                data.extend([page, 0x06, 0, 0, 0, 0, 0, 0]);
            }
            let length = (data.len() - 2) as u16;
            data[0..2].copy_from_slice(&length.to_be_bytes());
            reply(data, be16(7))
        }
        0xBD => reply(vec![0u8; 8], be16(8)),
        _ => Reply::Fail(0x05, 0x20, 0x00), // Invalid command.
    }
}

/// The table of contents of a single-track data disc. Format 0 lists track 1 and the
/// lead-out, format 1 the last session.
fn table_of_contents(blocks: u64, msf: bool, format: u8) -> Option<Vec<u8>> {
    let address = |lba: u64| -> [u8; 4] {
        if msf {
            let frames = lba + 150;
            [0, (frames / 4500) as u8, (frames / 75 % 60) as u8, (frames % 75) as u8]
        } else {
            (lba as u32).to_be_bytes()
        }
    };
    let mut data = vec![0, 0, 1, 1];
    match format {
        0 => {
            data.extend([0, 0x14, 1, 0]);
            data.extend(address(0));
            data.extend([0, 0x14, 0xAA, 0]);
            data.extend(address(blocks));
        }
        1 => {
            data.extend([0, 0x14, 1, 0]);
            data.extend(address(0));
        }
        _ => return None,
    }
    let length = (data.len() - 2) as u16;
    data[0..2].copy_from_slice(&length.to_be_bytes());
    Some(data)
}

/// ATA strings: space padded, two characters a word, the first in the high byte.
fn put_string(words: &mut [u16], text: &str) {
    let mut bytes = text.as_bytes().to_vec();
    bytes.resize(words.len() * 2, b' ');
    for (word, pair) in words.iter_mut().zip(bytes.chunks(2)) {
        *word = u16::from(pair[0]) << 8 | u16::from(pair[1]);
    }
}

pub fn identify_disk(drive: &Drive) -> [u16; 256] {
    let sectors = drive.sectors();
    let cylinders = (sectors / (16 * 63)).clamp(1, 16383) as u16;
    let lba28 = sectors.min(0x0FFF_FFFF) as u32;
    let mut words = [0u16; 256];
    words[0] = 0x0040; // Fixed disk.
    words[1] = cylinders;
    words[3] = 16;
    words[6] = 63;
    put_string(&mut words[10..20], "VM0001");
    put_string(&mut words[23..27], "1.0");
    put_string(&mut words[27..47], "VIRTUAL HARDDISK");
    words[47] = 0x8000 | u16::from(MAX_MULTIPLE);
    words[49] = 0x0300; // LBA and DMA.
    words[50] = 0x4000;
    words[53] = 0x0003; // Words 54-58 and 64-70 valid.
    words[54] = cylinders;
    words[55] = 16;
    words[56] = 63;
    let chs = u32::from(cylinders) * 16 * 63;
    words[57] = chs as u16;
    words[58] = (chs >> 16) as u16;
    words[59] = if drive.multiple > 0 {
        0x0100 | u16::from(drive.multiple)
    } else {
        0
    };
    words[60] = lba28 as u16;
    words[61] = (lba28 >> 16) as u16;
    words[63] = 0x0407; // Multiword DMA modes 0-2, mode 2 in use.
    words[64] = 0x0003; // PIO modes 3 and 4.
    words[65..69].copy_from_slice(&[120; 4]);
    words[80] = 0x00F0; // ATA/ATAPI-4 to -7.
    words[82] = 0x4000;
    words[83] = 0x7400; // 48-bit addressing, FLUSH CACHE and its EXT form.
    words[84] = 0x4000;
    words[85] = 0x4000;
    words[86] = 0x3400;
    words[87] = 0x4000;
    for (index, word) in words[100..104].iter_mut().enumerate() {
        *word = (sectors >> (16 * index)) as u16;
    }
    words
}

pub fn identify_cdrom() -> [u16; 256] {
    let mut words = [0u16; 256];
    // ATAPI, CD-ROM device type, removable, 12-byte packets.
    words[0] = 0x85C0;
    put_string(&mut words[10..20], "VM0002");
    put_string(&mut words[23..27], "1.0");
    put_string(&mut words[27..47], "VIRTUAL DVD-ROM");
    words[49] = 0x0300; // LBA and DMA.
    words[53] = 0x0003;
    words[63] = 0x0407;
    words[64] = 0x0003;
    words[65..69].copy_from_slice(&[120; 4]);
    words[80] = 0x00F0;
    words
}

/// IDENTIFY data as the 512 bytes the guest reads.
pub fn identify_bytes(words: &[u16; 256]) -> Vec<u8> {
    words.iter().flat_map(|word| word.to_le_bytes()).collect()
}
