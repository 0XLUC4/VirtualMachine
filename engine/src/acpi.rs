//! ACPI tables written by VirtualMachine: how the guest system learns the machine's processors,
//! interrupt controllers, power registers and devices.
//!
//! The tables go to the firmware through fw_cfg as one blob, with a "table loader" script:
//! the firmware places the blob in guest memory, patches the pointers between tables with
//! their final addresses, then fixes the checksums. SeaBIOS and OVMF both run that script.

use crate::devices::{hpet, pm, tpm};

pub const TABLES_FILE: &str = "etc/acpi/tables";
pub const RSDP_FILE: &str = "etc/acpi/rsdp";
pub const LOADER_FILE: &str = "etc/table-loader";

const OEM_ID: &[u8; 6] = b"VMACH ";
const OEM_TABLE_ID: &[u8; 8] = b"VMACHINE";
const HEADER_SIZE: usize = 36;
const LOCAL_APIC: u32 = 0xFEE0_0000;
const IO_APIC: u32 = 0xFEC0_0000;
/// The interrupt ACPI events use (SCI), as on every PIIX4 board.
const SCI_IRQ: u8 = 9;

pub struct Tables {
    pub tables: Vec<u8>,
    pub rsdp: Vec<u8>,
    pub loader: Vec<u8>,
}

/// The tables of an i440FX PC with `processors`, and a TPM 2.0 when `tpm`.
pub fn build(processors: u32, tpm: bool) -> Tables {
    let mut blob = Vec::new();
    let mut loader = Loader::default();

    // FACS first: it must sit on a 64-byte boundary, and the blob is allocated so.
    let facs = place(&mut blob, &facs());
    let dsdt = place(&mut blob, &table(b"DSDT", 1, &dsdt(processors, tpm)));
    let fadt = place(
        &mut blob,
        &table(b"FACP", 1, &fadt(facs as u32, dsdt as u32)),
    );
    let madt = place(&mut blob, &table(b"APIC", 1, &madt(processors)));
    let hpet = place(&mut blob, &table(b"HPET", 1, &hpet()));
    let mut entries = vec![fadt as u32, madt as u32, hpet as u32];
    if tpm {
        entries.push(place(&mut blob, &table(b"TPM2", 4, &tpm2())) as u32);
    }
    let rsdt_body: Vec<u8> = entries
        .iter()
        .flat_map(|entry| entry.to_le_bytes())
        .collect();
    let rsdt = place(&mut blob, &table(b"RSDT", 1, &rsdt_body));

    loader.allocate(TABLES_FILE, 64, Zone::High);
    loader.allocate(RSDP_FILE, 16, Zone::FSeg);
    loader.pointer(TABLES_FILE, fadt + 36, TABLES_FILE, 4);
    loader.pointer(TABLES_FILE, fadt + 40, TABLES_FILE, 4);
    for index in 0..entries.len() {
        loader.pointer(TABLES_FILE, rsdt + HEADER_SIZE + 4 * index, TABLES_FILE, 4);
    }
    let listed = entries.iter().map(|&entry| entry as usize);
    for start in [dsdt, rsdt].into_iter().chain(listed) {
        let length = u32::from_le_bytes(blob[start + 4..start + 8].try_into().expect("4 bytes"));
        loader.checksum(TABLES_FILE, start + 9, start, length as usize);
    }

    let rsdp = rsdp(rsdt as u32);
    loader.pointer(RSDP_FILE, 16, TABLES_FILE, 4);
    loader.checksum(RSDP_FILE, 8, 0, 20);

    Tables {
        tables: blob,
        rsdp,
        loader: loader.commands,
    }
}

/// Appends `data` on an 8-byte boundary; returns where it starts.
fn place(blob: &mut Vec<u8>, data: &[u8]) -> usize {
    blob.resize(blob.len().next_multiple_of(8), 0);
    let start = blob.len();
    blob.extend_from_slice(data);
    start
}

/// A table: the standard header, then `body`. The checksum is left to the loader.
fn table(signature: &[u8; 4], revision: u8, body: &[u8]) -> Vec<u8> {
    let mut table = Vec::with_capacity(HEADER_SIZE + body.len());
    table.extend(signature);
    table.extend(((HEADER_SIZE + body.len()) as u32).to_le_bytes());
    table.push(revision);
    table.push(0); // Checksum.
    table.extend(OEM_ID);
    table.extend(OEM_TABLE_ID);
    table.extend(1u32.to_le_bytes()); // OEM revision.
    table.extend(b"GVM ");
    table.extend(1u32.to_le_bytes()); // Creator revision.
    table.extend(body);
    table
}

/// Firmware ACPI Control Structure: where the OS and firmware share wake state.
fn facs() -> Vec<u8> {
    let mut facs = vec![0u8; 64];
    facs[0..4].copy_from_slice(b"FACS");
    facs[4..8].copy_from_slice(&64u32.to_le_bytes());
    facs
}

/// Fixed ACPI Description Table, revision 1: the power management registers.
fn fadt(facs: u32, dsdt: u32) -> Vec<u8> {
    let mut body = vec![0u8; 116 - HEADER_SIZE];
    let mut put = |offset: usize, bytes: &[u8]| {
        body[offset - HEADER_SIZE..offset - HEADER_SIZE + bytes.len()].copy_from_slice(bytes);
    };
    put(36, &facs.to_le_bytes());
    put(40, &dsdt.to_le_bytes());
    put(46, &u16::from(SCI_IRQ).to_le_bytes());
    // SMI_CMD stays 0: ACPI mode is on from power-up.
    put(56, &u32::from(pm::BASE).to_le_bytes()); // PM1a event block.
    put(64, &u32::from(pm::BASE + 4).to_le_bytes()); // PM1a control block.
    put(76, &u32::from(pm::BASE + 8).to_le_bytes()); // PM timer.
    put(88, &[4, 2, 0, 4]); // Event, control, PM2 and timer block lengths.
    put(96, &0x0FFFu16.to_le_bytes()); // No C2 state.
    put(98, &0x0FFFu16.to_le_bytes()); // No C3 state.
    put(106, &[0x0D, 0x00, 0x32]); // CMOS day alarm, month alarm, century.
    // WBINVD works, C1 on all processors, no sleep button, RTC wakes from S4, 32-bit timer.
    put(
        112,
        &(1u32 | 1 << 2 | 1 << 5 | 1 << 7 | 1 << 8).to_le_bytes(),
    );
    body
}

/// Multiple APIC Description Table: the processors' local APICs and the I/O APIC.
fn madt(processors: u32) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend(LOCAL_APIC.to_le_bytes());
    body.extend(1u32.to_le_bytes()); // PC-AT compatible: 8259s present too.
    for id in 0..processors as u8 {
        body.extend([0, 8, id, id]); // Local APIC: processor id, APIC id,
        body.extend(1u32.to_le_bytes()); // enabled.
    }
    body.extend([1, 12, 0, 0]); // I/O APIC id 0,
    body.extend(IO_APIC.to_le_bytes());
    body.extend(0u32.to_le_bytes()); // interrupts from 0.
    // The timer (IRQ 0) is pin 2 of the I/O APIC.
    body.extend([2, 10, 0, 0]);
    body.extend(2u32.to_le_bytes());
    body.extend(0u16.to_le_bytes());
    // The SCI is level-triggered, active high.
    body.extend([2, 10, 0, SCI_IRQ]);
    body.extend(u32::from(SCI_IRQ).to_le_bytes());
    body.extend(0x000Du16.to_le_bytes());
    // NMI on LINT1 of every processor.
    body.extend([4, 6, 0xFF, 0, 0, 1]);
    body
}

/// High Precision Event Timer table: where the timer block is, and its capabilities.
fn hpet() -> Vec<u8> {
    let mut body = hpet::ID.to_le_bytes().to_vec();
    // Generic address: system memory, 64-bit registers.
    body.extend([0, 64, 0, 0]);
    body.extend(hpet::BASE.to_le_bytes());
    body.push(0); // HPET number.
    body.extend(0x80u16.to_le_bytes()); // Minimum periodic tick, in counter ticks.
    body.push(0); // No page protection.
    body
}

/// TPM 2.0 table: a client TPM started through its Command Response Buffer, whose control
/// area Windows reads for the buffer's address.
fn tpm2() -> Vec<u8> {
    let mut body = 0u16.to_le_bytes().to_vec(); // Client platform.
    body.extend(0u16.to_le_bytes());
    body.extend(tpm::CONTROL_AREA.to_le_bytes());
    body.extend(7u32.to_le_bytes()); // Start method: CRB.
    body.extend([0; 12]); // No start method parameters.
    body
}

/// What the PCI root bridge decodes: every bus, the I/O ports but its own configuration
/// ports, the VGA window and the PCI memory window. Without it systems refuse to enable
/// devices, legacy IDE ports included.
fn root_bridge_resources() -> Vec<u8> {
    use aml::resource;
    let window = crate::devices::pci::MEMORY_WINDOW;
    resource::template(&[
        resource::bus_numbers(0x00, 0xFF),
        resource::io(0x0CF8, 8),
        resource::io_range(0x0000, 0x0CF7),
        resource::io_range(0x0D00, 0xFFFF),
        resource::memory_range(0x000A_0000, 0x000B_FFFF),
        resource::memory_range(window.start as u32, (window.end - 1) as u32),
    ])
}

/// Differentiated System Description Table: the devices, in AML.
fn dsdt(processors: u32, tpm: bool) -> Vec<u8> {
    let hid = |id| aml::name("_HID", &aml::eisa_id(id));
    // The legacy chips behind the PIIX3 (slot 1, function 0).
    let isa = aml::device(
        "ISA_",
        &[
            aml::name("_ADR", &aml::integer(0x0001_0000)),
            aml::device("KBD_", &hid("PNP0303")),
            aml::device("MOU_", &hid("PNP0F13")),
            aml::device("RTC_", &hid("PNP0B00")),
            aml::device("COM1", &hid("PNP0501")),
        ]
        .concat(),
    );
    let timer = aml::device(
        "HPET",
        &[
            hid("PNP0103"),
            aml::name("_UID", &aml::integer(0)),
            aml::name(
                "_CRS",
                &aml::resource::template(&[aml::resource::memory_fixed(
                    hpet::BASE as u32,
                    hpet::SIZE as u32,
                )]),
            ),
        ]
        .concat(),
    );
    // Windows and Linux find the TPM by its id, at the CRB's registers.
    let tpm = if tpm {
        aml::device(
            "TPM_",
            &[
                aml::name("_HID", &aml::string("MSFT0101")),
                aml::name("_STA", &aml::integer(0x0F)),
                aml::name(
                    "_CRS",
                    &aml::resource::template(&[aml::resource::memory_fixed(
                        tpm::BASE as u32,
                        tpm::SIZE as u32,
                    )]),
                ),
            ]
            .concat(),
        )
    } else {
        Vec::new()
    };
    let pci = aml::device(
        "PCI0",
        &[
            hid("PNP0A03"),
            aml::name("_ADR", &aml::integer(0)),
            aml::name("_UID", &aml::integer(0)),
            aml::name("_CRS", &root_bridge_resources()),
            isa,
        ]
        .concat(),
    );
    // One processor device per MADT entry, matched by its UID: Windows requires them.
    let cpus: Vec<u8> = (0..processors)
        .flat_map(|id| {
            aml::device(
                &format!("C{id:03X}"),
                &[
                    aml::name("_HID", &aml::string("ACPI0007")),
                    aml::name("_UID", &aml::integer(u64::from(id))),
                ]
                .concat(),
            )
        })
        .collect();
    [
        aml::scope(r"\_SB_", &[pci, timer, tpm, cpus].concat()),
        // S5, soft off: sleep type 0 on the PIIX4.
        aml::name(
            r"\_S5_",
            &aml::package(&[
                aml::integer(0),
                aml::integer(0),
                aml::integer(0),
                aml::integer(0),
            ]),
        ),
    ]
    .concat()
}

/// Root System Description Pointer, ACPI 1.0: where the firmware tells the OS to look.
fn rsdp(rsdt: u32) -> Vec<u8> {
    let mut rsdp = Vec::with_capacity(20);
    rsdp.extend(b"RSD PTR ");
    rsdp.push(0); // Checksum.
    rsdp.extend(OEM_ID);
    rsdp.push(0); // Revision: ACPI 1.0.
    rsdp.extend(rsdt.to_le_bytes());
    rsdp
}

#[derive(Clone, Copy)]
enum Zone {
    /// Anywhere in RAM.
    High = 1,
    /// The F segment below 1 MB, where systems search for the RSDP.
    FSeg = 2,
}

/// Commands of the firmware's table loader, 128 bytes each.
#[derive(Default)]
struct Loader {
    commands: Vec<u8>,
}

impl Loader {
    fn command(&mut self, kind: u32, fields: &[&[u8]]) {
        let mut command = kind.to_le_bytes().to_vec();
        for field in fields {
            command.extend(*field);
        }
        command.resize(128, 0);
        self.commands.extend(command);
    }

    fn allocate(&mut self, file: &str, align: u32, zone: Zone) {
        self.command(1, &[&name(file), &align.to_le_bytes(), &[zone as u8]]);
    }

    /// Adds the address `source` got to the `size`-byte value at `offset` in `destination`.
    fn pointer(&mut self, destination: &str, offset: usize, source: &str, size: u8) {
        self.command(
            2,
            &[
                &name(destination),
                &name(source),
                &(offset as u32).to_le_bytes(),
                &[size],
            ],
        );
    }

    /// Sets the byte at `offset` so that `start..start + length` sums to zero.
    fn checksum(&mut self, file: &str, offset: usize, start: usize, length: usize) {
        self.command(
            3,
            &[
                &name(file),
                &(offset as u32).to_le_bytes(),
                &(start as u32).to_le_bytes(),
                &(length as u32).to_le_bytes(),
            ],
        );
    }
}

fn name(file: &str) -> [u8; 56] {
    let mut padded = [0u8; 56];
    padded[..file.len()].copy_from_slice(file.as_bytes());
    padded
}

/// Just enough ACPI Machine Language to describe devices.
pub mod aml {
    const NAME: u8 = 0x08;
    const SCOPE: u8 = 0x10;
    const PACKAGE: u8 = 0x12;
    const BUFFER: u8 = 0x11;
    const EXT: u8 = 0x5B;
    const DEVICE: u8 = 0x82;

    /// A name of four characters, rooted (`\_SB_`) or relative (`PCI0`).
    fn name_string(path: &str) -> Vec<u8> {
        let bytes = path.as_bytes();
        let (root, segment) = match bytes.first() {
            Some(b'\\') => (true, &bytes[1..]),
            _ => (false, bytes),
        };
        assert_eq!(segment.len(), 4, "AML names have four characters: {path}");
        let mut out = Vec::with_capacity(5);
        if root {
            out.push(b'\\');
        }
        out.extend(segment);
        out
    }

    /// The length of a package, itself included, in one to four bytes.
    pub fn package_length(content: usize) -> Vec<u8> {
        if content + 1 < 0x40 {
            return vec![(content + 1) as u8];
        }
        for extra in 1..=3usize {
            let total = content + 1 + extra;
            if total < 1 << (4 + 8 * extra) {
                let mut out = vec![(extra << 6) as u8 | (total & 0x0F) as u8];
                out.extend((0..extra).map(|byte| (total >> (4 + 8 * byte)) as u8));
                return out;
            }
        }
        panic!("an AML package of {content} bytes is too big");
    }

    fn with_length(opcode: &[u8], content: Vec<u8>) -> Vec<u8> {
        let mut out = opcode.to_vec();
        out.extend(package_length(content.len()));
        out.extend(content);
        out
    }

    pub fn integer(value: u64) -> Vec<u8> {
        match value {
            0 => vec![0x00],
            1 => vec![0x01],
            2..=0xFF => vec![0x0A, value as u8],
            0x100..=0xFFFF => [&[0x0B][..], &(value as u16).to_le_bytes()].concat(),
            0x1_0000..=0xFFFF_FFFF => [&[0x0C][..], &(value as u32).to_le_bytes()].concat(),
            _ => [&[0x0E][..], &value.to_le_bytes()].concat(),
        }
    }

    /// A compressed EISA id, as in `_HID`: "PNP0A03" for a PCI root bridge.
    pub fn eisa_id(id: &str) -> Vec<u8> {
        let bytes = id.as_bytes();
        assert_eq!(bytes.len(), 7, "EISA ids have seven characters: {id}");
        let letter = |c: u8| u32::from(c - 0x40) & 0x1F;
        let vendor = letter(bytes[0]) << 10 | letter(bytes[1]) << 5 | letter(bytes[2]);
        let product = u32::from_str_radix(&id[3..], 16).expect("hex product number");
        // Stored big-endian, vendor first.
        let bytes = [
            (vendor >> 8) as u8,
            vendor as u8,
            (product >> 8) as u8,
            product as u8,
        ];
        integer(u64::from(u32::from_le_bytes(bytes)))
    }

    pub fn string(text: &str) -> Vec<u8> {
        [&[0x0D], text.as_bytes(), &[0]].concat()
    }

    pub fn name(path: &str, value: &[u8]) -> Vec<u8> {
        [&[NAME][..], &name_string(path), value].concat()
    }

    pub fn scope(path: &str, body: &[u8]) -> Vec<u8> {
        with_length(&[SCOPE], [name_string(path), body.to_vec()].concat())
    }

    pub fn device(path: &str, body: &[u8]) -> Vec<u8> {
        with_length(&[EXT, DEVICE], [name_string(path), body.to_vec()].concat())
    }

    pub fn package(elements: &[Vec<u8>]) -> Vec<u8> {
        let mut content = vec![elements.len() as u8];
        for element in elements {
            content.extend(element);
        }
        with_length(&[PACKAGE], content)
    }

    pub fn buffer(bytes: &[u8]) -> Vec<u8> {
        let mut content = integer(bytes.len() as u64);
        content.extend(bytes);
        with_length(&[BUFFER], content)
    }

    /// Resource descriptors, as in a `_CRS` ResourceTemplate.
    pub mod resource {
        /// Minimum and maximum fixed: the range is exactly this.
        const FIXED: u8 = 0x0C;

        /// A 16-bit range of bus numbers (kind 2) or I/O ports (kind 1) a bridge decodes.
        fn word(kind: u8, specific: u8, min: u16, max: u16) -> Vec<u8> {
            let mut out = vec![0x88, 0x0D, 0x00, kind, FIXED, specific];
            for value in [0, min, max, 0, max - min + 1] {
                out.extend(value.to_le_bytes());
            }
            out
        }

        pub fn bus_numbers(min: u16, max: u16) -> Vec<u8> {
            word(2, 0, min, max)
        }

        /// I/O ports a bridge passes on, ISA and non-ISA ranges alike.
        pub fn io_range(min: u16, max: u16) -> Vec<u8> {
            word(1, 0x03, min, max)
        }

        /// I/O ports a device decodes itself.
        pub fn io(base: u16, length: u8) -> Vec<u8> {
            let mut out = vec![0x47, 0x01];
            out.extend(base.to_le_bytes());
            out.extend(base.to_le_bytes());
            out.extend([0x01, length]);
            out
        }

        /// A 32-bit memory range a bridge passes on: cacheable, read-write.
        pub fn memory_range(min: u32, max: u32) -> Vec<u8> {
            let mut out = vec![0x87, 0x17, 0x00, 0, FIXED, 0x03];
            for value in [0, min, max, 0, max - min + 1] {
                out.extend(value.to_le_bytes());
            }
            out
        }

        /// Memory a device decodes itself: Memory32Fixed, read-write.
        pub fn memory_fixed(base: u32, length: u32) -> Vec<u8> {
            let mut out = vec![0x86, 0x09, 0x00, 0x01];
            out.extend(base.to_le_bytes());
            out.extend(length.to_le_bytes());
            out
        }

        /// A ResourceTemplate: the descriptors, then the end tag (checksum 0: none).
        pub fn template(descriptors: &[Vec<u8>]) -> Vec<u8> {
            let mut bytes = descriptors.concat();
            bytes.extend([0x79, 0x00]);
            super::buffer(&bytes)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sum(bytes: &[u8]) -> u8 {
        bytes
            .iter()
            .fold(0u8, |total, byte| total.wrapping_add(*byte))
    }

    /// Runs the loader script as firmware does, with the blobs at the given addresses.
    fn load(tables: &Tables, tables_base: u64, rsdp_base: u64) -> (Vec<u8>, Vec<u8>) {
        let mut files = [tables.tables.clone(), tables.rsdp.clone()];
        let base = |file: &[u8]| {
            if file.starts_with(b"etc/acpi/tables") {
                tables_base
            } else {
                rsdp_base
            }
        };
        let index = |file: &[u8]| usize::from(!file.starts_with(b"etc/acpi/tables"));
        for command in tables.loader.chunks(128) {
            let kind = u32::from_le_bytes(command[0..4].try_into().unwrap());
            let u32_at =
                |at: usize| u32::from_le_bytes(command[at..at + 4].try_into().unwrap()) as usize;
            match kind {
                2 => {
                    let (destination, source) = (&command[4..60], &command[60..116]);
                    let (offset, size) = (u32_at(116), usize::from(command[120]));
                    let file = &mut files[index(destination)];
                    let mut value = [0u8; 8];
                    value[..size].copy_from_slice(&file[offset..offset + size]);
                    let patched = u64::from_le_bytes(value) + base(source);
                    file[offset..offset + size].copy_from_slice(&patched.to_le_bytes()[..size]);
                }
                3 => {
                    let file = &mut files[index(&command[4..60])];
                    let (offset, start, length) = (u32_at(60), u32_at(64), u32_at(68));
                    file[offset] = 0;
                    file[offset] = 0u8.wrapping_sub(sum(&file[start..start + length]));
                }
                _ => {}
            }
        }
        let [blob, rsdp] = files;
        (blob, rsdp)
    }

    #[test]
    fn loaded_tables_point_at_each_other_with_good_checksums() {
        let tables = build(2, true);
        let base = 0x0FFF_0000;
        let (blob, rsdp) = load(&tables, base, 0xF5000);
        assert_eq!(&rsdp[0..8], b"RSD PTR ");
        assert_eq!(sum(&rsdp[..20]), 0);
        let rsdt = u32::from_le_bytes(rsdp[16..20].try_into().unwrap()) as u64 - base;
        let rsdt = &blob[rsdt as usize..];
        assert_eq!(&rsdt[0..4], b"RSDT");
        let length = u32::from_le_bytes(rsdt[4..8].try_into().unwrap()) as usize;
        assert_eq!(sum(&rsdt[..length]), 0);
        let mut signatures = Vec::new();
        for entry in rsdt[HEADER_SIZE..length].chunks(4) {
            let at = (u32::from_le_bytes(entry.try_into().unwrap()) as u64 - base) as usize;
            let table = &blob[at..];
            let length = u32::from_le_bytes(table[4..8].try_into().unwrap()) as usize;
            assert_eq!(sum(&table[..length]), 0);
            signatures.push(String::from_utf8_lossy(&table[0..4]).into_owned());
            if &table[0..4] == b"FACP" {
                let facs = u32::from_le_bytes(table[36..40].try_into().unwrap()) as u64;
                let dsdt = u32::from_le_bytes(table[40..44].try_into().unwrap()) as u64;
                assert_eq!(&blob[(facs - base) as usize..][..4], b"FACS");
                assert_eq!(&blob[(dsdt - base) as usize..][..4], b"DSDT");
                assert_eq!((facs - base) % 64, 0);
            }
        }
        assert_eq!(signatures, ["FACP", "APIC", "HPET", "TPM2"]);
        // Firmware looks for the keyboard's id in the DSDT before setting up PS/2.
        let keyboard = aml::eisa_id("PNP0303");
        assert!(
            blob.windows(keyboard.len())
                .any(|window| window == keyboard)
        );
    }

    #[test]
    fn resource_templates() {
        use aml::resource;
        // WordIO(ResourceProducer, MinFixed, MaxFixed, PosDecode, EntireRange, 0, 0, 0xCF7, 0, 0xCF8)
        assert_eq!(
            resource::io_range(0, 0x0CF7),
            [0x88, 0x0D, 0x00, 0x01, 0x0C, 0x03, 0, 0, 0, 0, 0xF7, 0x0C, 0, 0, 0xF8, 0x0C]
        );
        assert_eq!(resource::io(0x0CF8, 8), [0x47, 0x01, 0xF8, 0x0C, 0xF8, 0x0C, 0x01, 0x08]);
        assert_eq!(resource::memory_range(0xA0000, 0xBFFFF).len(), 26);
        // Buffer: opcode, length, size, then the bytes and the end tag.
        let template = resource::template(&[resource::io(0x60, 1)]);
        assert_eq!(&template[..3], &[0x11, 0x0D, 0x0A]);
        assert_eq!(template[2 + 1], 10);
        assert_eq!(&template[template.len() - 2..], &[0x79, 0x00]);
    }

    #[test]
    fn aml_encodings() {
        assert_eq!(aml::eisa_id("PNP0A03"), [0x0C, 0x41, 0xD0, 0x0A, 0x03]);
        assert_eq!(aml::package_length(10), [11]);
        assert_eq!(aml::package_length(62), [63]);
        assert_eq!(aml::package_length(63), [0x41, 0x04]); // 65, in two bytes.
        assert_eq!(aml::integer(0x1234), [0x0B, 0x34, 0x12]);
        assert_eq!(
            aml::name("_UID", &aml::integer(0)),
            [0x08, b'_', b'U', b'I', b'D', 0x00]
        );
        assert_eq!(
            aml::package(&[aml::integer(5), aml::integer(1)]),
            [0x12, 0x05, 0x02, 0x0A, 0x05, 0x01]
        );
    }
}
