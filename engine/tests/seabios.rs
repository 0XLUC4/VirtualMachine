//! SeaBIOS on the engine, end to end. Skipped without WHPX.

#![cfg(windows)]

use std::time::{Duration, Instant};

use virtualmachine_engine::devices::{self, Console};
use virtualmachine_engine::storage::MemoryImage;
use virtualmachine_engine::{Stop, Vm, firmware};

/// One machine per process at a time: WHPX maps a process's memory into one partition.
static ONE_MACHINE: std::sync::Mutex<()> = std::sync::Mutex::new(());

const MEMORY_MB: u64 = 128;

fn wait_for(console: &Console, text: &str, limit: Duration) -> bool {
    let start = Instant::now();
    while start.elapsed() < limit {
        if console.text().contains(text) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    false
}

/// Escape during "Press ESC for boot menu" opens the menu: keyboard, interrupts, ACPI and
/// fw_cfg all had to work for that.
#[test]
fn escape_opens_the_boot_menu() {
    let Ok(bios) = firmware::read(firmware::BIOS) else {
        eprintln!("skipped: no SeaBIOS");
        return;
    };
    if !virtualmachine_engine::available() {
        return;
    }
    let _guard = ONE_MACHINE.lock().unwrap_or_else(|poison| poison.into_inner());
    let mut vm = Vm::new(MEMORY_MB, 1).unwrap();
    let console = Console::default();
    let pc = devices::install_pc(
        &mut vm,
        devices::PcConfig {
            console: console.clone(),
            ..Default::default()
        },
    )
    .unwrap();
    vm.load_bios(&bios).unwrap();
    let canceller = vm.canceller();
    let watcher = {
        let console = console.clone();
        std::thread::spawn(move || {
            let prompted = wait_for(&console, "Press ESC for boot menu", Duration::from_secs(10));
            if prompted {
                pc.keyboard.keys(&[0x01, 0x81]); // Escape pressed, released.
            }
            let opened =
                prompted && wait_for(&console, "Select boot device", Duration::from_secs(10));
            canceller.cancel();
            (prompted, opened)
        })
    };
    assert_eq!(vm.run().unwrap(), Stop::Cancelled);
    let (prompted, opened) = watcher.join().unwrap();
    let log = console.text();
    assert!(prompted, "no boot menu prompt:\n{log}");
    assert!(opened, "Escape did not open the menu:\n{log}");
    assert!(log.contains("PS2 keyboard initialized"), "{log}");
    assert!(log.contains("Using pmtimer"), "{log}");
}

/// Boots SeaBIOS with `drives` until the console shows `expected` or 10 seconds pass.
fn boot_until(drives: Vec<(usize, usize, devices::Media)>, expected: &str) -> String {
    boot_until_on(devices::StorageController::Ide, drives, expected)
}

fn boot_until_on(
    storage: devices::StorageController,
    drives: Vec<(usize, usize, devices::Media)>,
    expected: &str,
) -> String {
    let _guard = ONE_MACHINE.lock().unwrap_or_else(|poison| poison.into_inner());
    let bios = firmware::read(firmware::BIOS).unwrap();
    let mut vm = Vm::new(MEMORY_MB, 1).unwrap();
    let console = Console::default();
    let config = devices::PcConfig {
        console: console.clone(),
        drives,
        storage,
        ..Default::default()
    };
    let _pc = devices::install_pc(&mut vm, config).unwrap();
    vm.load_bios(&bios).unwrap();
    let canceller = vm.canceller();
    let watcher = {
        let console = console.clone();
        let expected = expected.to_owned();
        std::thread::spawn(move || {
            wait_for(&console, &expected, Duration::from_secs(10));
            canceller.cancel();
        })
    };
    let stop = vm.run();
    watcher.join().unwrap();
    let log = console.text();
    assert!(stop.is_ok(), "{stop:?}\n{log}");
    log
}

fn ready() -> bool {
    firmware::path(firmware::BIOS).is_some() && virtualmachine_engine::available()
}

/// A boot sector that reads sector 1 through INT 13h (extended read, LBA 1 to 0x8000) and
/// prints the string found there:
///
/// ```text
///         xor ax, ax / mov ds, ax / mov si, packet / mov ah, 0x42 / int 0x13 / jc fail
///         mov si, 0x8000 / mov dx, 0x402
/// next:   lodsb / test al, al / jz done / out dx, al / jmp next
/// done:   cli / hlt
/// fail:   mov al, '!' / mov dx, 0x402 / out dx, al / cli / hlt
/// packet: size 16, 1 sector, to 0000:8000, LBA 1
/// ```
fn boot_disk() -> devices::Media {
    let mut code = vec![0x31, 0xC0, 0x8E, 0xD8, 0xBE, 0x25, 0x7C, 0xB4, 0x42, 0xCD, 0x13, 0x72, 0x10];
    code.extend([0xBE, 0x00, 0x80, 0xBA, 0x02, 0x04, 0xAC, 0x84, 0xC0, 0x74, 0x03, 0xEE, 0xEB, 0xF8]);
    code.extend([0xFA, 0xF4, 0xB0, b'!', 0xBA, 0x02, 0x04, 0xEE, 0xFA, 0xF4]);
    assert_eq!(code.len(), 0x25);
    code.extend([0x10, 0, 1, 0, 0x00, 0x80, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0]);
    let mut image = vec![0u8; 1 << 20];
    image[..code.len()].copy_from_slice(&code);
    image[510..512].copy_from_slice(&[0x55, 0xAA]);
    let message = b"Booted from the VirtualMachine disk";
    image[512..512 + message.len()].copy_from_slice(message);
    devices::Media::Disk(Box::new(MemoryImage { data: image, read_only: false }))
}

#[test]
fn boots_from_an_ide_disk() {
    if !ready() {
        return;
    }
    let log = boot_until(vec![(0, 0, boot_disk())], "Booted from the VirtualMachine disk");
    assert!(log.contains("Booted from the VirtualMachine disk"), "{log}");
}

#[test]
fn boots_from_an_ahci_disk() {
    if !ready() {
        return;
    }
    let ahci = devices::StorageController::Ahci;
    let log = boot_until_on(ahci, vec![(0, 0, boot_disk())], "Booted from the VirtualMachine disk");
    assert!(log.contains("AHCI/0: registering"), "{log}");
    assert!(log.contains("Booted from the VirtualMachine disk"), "{log}");
}

/// An El Torito CD: volume descriptors at 16-18, boot catalog at 19, and a no-emulation boot
/// image at 20 that prints a string found relative to its own address, wherever loaded:
/// push cs / pop ds / call next / next: pop si / add si, message - next / print / cli / hlt.
fn boot_cd() -> devices::Media {
    const BLOCK: usize = 2048;
    let mut iso = vec![0u8; 32 * BLOCK];
    let descriptor = |kind: u8| {
        let mut block = vec![0u8; BLOCK];
        block[0] = kind;
        block[1..6].copy_from_slice(b"CD001");
        block[6] = 1;
        block
    };
    iso[16 * BLOCK..17 * BLOCK].copy_from_slice(&descriptor(1));
    let mut boot_record = descriptor(0);
    boot_record[7..30].copy_from_slice(b"EL TORITO SPECIFICATION");
    boot_record[0x47..0x4B].copy_from_slice(&19u32.to_le_bytes());
    iso[17 * BLOCK..18 * BLOCK].copy_from_slice(&boot_record);
    iso[18 * BLOCK..19 * BLOCK].copy_from_slice(&descriptor(255));
    let mut catalog = vec![0u8; 64];
    catalog[0] = 1; // Validation entry, x86.
    catalog[30] = 0x55;
    catalog[31] = 0xAA;
    let sum = catalog[..32]
        .chunks(2)
        .fold(0u16, |sum, word| sum.wrapping_add(u16::from_le_bytes([word[0], word[1]])));
    catalog[28..30].copy_from_slice(&0u16.wrapping_sub(sum).to_le_bytes());
    catalog[32] = 0x88; // Bootable, no emulation, default segment 0x07C0.
    catalog[38..40].copy_from_slice(&1u16.to_le_bytes());
    catalog[40..44].copy_from_slice(&20u32.to_le_bytes());
    iso[19 * BLOCK..19 * BLOCK + 64].copy_from_slice(&catalog);
    let mut code = vec![0x0E, 0x1F, 0xE8, 0x00, 0x00, 0x5E, 0x83, 0xC6, 0x11];
    code.extend([0xBA, 0x02, 0x04, 0xAC, 0x84, 0xC0, 0x74, 0x03, 0xEE, 0xEB, 0xF8, 0xFA, 0xF4]);
    assert_eq!(code.len(), 0x16);
    code.extend(b"Booted from the VirtualMachine CD\0");
    iso[20 * BLOCK..20 * BLOCK + code.len()].copy_from_slice(&code);
    devices::Media::Cdrom(Some(Box::new(MemoryImage { data: iso, read_only: true })))
}

#[test]
fn boots_from_an_el_torito_cd() {
    if !ready() {
        return;
    }
    let log = boot_until(vec![(1, 0, boot_cd())], "Booted from the VirtualMachine CD");
    assert!(log.contains("Booted from the VirtualMachine CD"), "{log}");
}

/// With an empty disk on port 0, the CD on AHCI port 2 goes first: the installer starts, and
/// the boot order reached SeaBIOS with AHCI paths.
#[test]
fn boots_from_an_ahci_cd_before_an_empty_disk() {
    if !ready() {
        return;
    }
    let ahci = devices::StorageController::Ahci;
    let empty = devices::Media::Disk(Box::new(MemoryImage { data: vec![0u8; 1 << 20], read_only: false }));
    let drives = vec![(0, 0, empty), (1, 0, boot_cd())];
    let log = boot_until_on(ahci, drives, "Booted from the VirtualMachine");
    assert!(log.contains("Booted from the VirtualMachine CD"), "{log}");
}

/// Once the disk holds a system, it goes first even with the installer disc still in.
#[test]
fn boots_an_installed_ahci_disk_before_its_cd() {
    if !ready() {
        return;
    }
    let ahci = devices::StorageController::Ahci;
    let drives = vec![(0, 0, boot_disk()), (1, 0, boot_cd())];
    let log = boot_until_on(ahci, drives, "Booted from the VirtualMachine");
    assert!(log.contains("Booted from the VirtualMachine disk"), "{log}");
}

/// 6 GB: 2 GB below the PCI window, 4 GB from 4 GB up, as the firmware's memory map says.
#[test]
fn memory_above_4_gb_reaches_the_memory_map() {
    if !ready() {
        return;
    }
    let _guard = ONE_MACHINE.lock().unwrap_or_else(|poison| poison.into_inner());
    let bios = firmware::read(firmware::BIOS).unwrap();
    let mut vm = Vm::new(6 << 10, 2).unwrap();
    let console = Console::default();
    let config = devices::PcConfig {
        console: console.clone(),
        ..Default::default()
    };
    let _pc = devices::install_pc(&mut vm, config).unwrap();
    vm.load_bios(&bios).unwrap();
    let canceller = vm.canceller();
    let watcher = {
        let console = console.clone();
        std::thread::spawn(move || {
            wait_for(&console, "e820 map", Duration::from_secs(10));
            std::thread::sleep(Duration::from_millis(200));
            canceller.cancel();
        })
    };
    vm.run().unwrap();
    watcher.join().unwrap();
    let log = console.text();
    assert!(log.contains("0000000100000000 - 0000000200000000 = 1 RAM"), "{log}");
}
