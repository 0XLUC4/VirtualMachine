//! Boots SeaBIOS with the bochs-display card, waits, then saves the screen as a BMP and
//! prints the boot log.
//!
//! `cargo run -p virtualmachine-engine --example screenshot -- out.bmp [seconds] [disc.iso]`

use std::time::Duration;

use virtualmachine_engine::{Vm, firmware};
use virtualmachine_engine::devices::{self, Console};


/// A 32-bit top-down BMP of BGRA pixels.
fn bmp(width: u32, height: u32, pixels: &[u8]) -> Vec<u8> {
    let mut file = Vec::with_capacity(54 + pixels.len());
    file.extend(b"BM");
    file.extend((54 + pixels.len() as u32).to_le_bytes());
    file.extend([0; 4]);
    file.extend(54u32.to_le_bytes());
    file.extend(40u32.to_le_bytes());
    file.extend((width as i32).to_le_bytes());
    file.extend((-(height as i32)).to_le_bytes());
    file.extend(1u16.to_le_bytes());
    file.extend(32u16.to_le_bytes());
    file.extend([0; 24]);
    file.extend(pixels);
    file
}

fn main() {
    let mut args = std::env::args().skip(1);
    let output = args.next().unwrap_or_else(|| "screen.bmp".into());
    let seconds: f64 = args
        .next()
        .and_then(|text| text.parse().ok())
        .unwrap_or(1.0);
    let disc = args.next();
    let (bios, video_bios) = match (firmware::read(firmware::BIOS), firmware::read(firmware::VIDEO_BIOS)) {
        (Ok(bios), Ok(video)) => (bios, video),
        (Err(err), _) | (_, Err(err)) => return eprintln!("{err}"),
    };
    // VIRTUALMACHINE_DISK: a disk image on the primary master; VIRTUALMACHINE_STORAGE=ahci: drives on AHCI.
    let mut drives = Vec::new();
    if let Ok(path) = std::env::var("VIRTUALMACHINE_DISK") {
        let image = virtualmachine_engine::storage::open(std::path::Path::new(&path), false).expect("disk");
        drives.push((0, 0, devices::Media::Disk(image)));
    }
    if let Some(path) = disc {
        let image = virtualmachine_engine::storage::open(std::path::Path::new(&path), true).expect("disc");
        drives.push((1, 0, devices::Media::Cdrom(Some(image))));
    }
    let storage = match std::env::var("VIRTUALMACHINE_STORAGE").as_deref() {
        Ok("ahci") => devices::StorageController::Ahci,
        _ => devices::StorageController::Ide,
    };
    let mut vm = Vm::new(4096, std::env::var("VIRTUALMACHINE_CPUS").ok().and_then(|cpus| cpus.parse().ok()).unwrap_or(4)).expect("machine");
    let console = Console::default();
    let serial = Console::default();
    let pc = devices::install_pc(
        &mut vm,
        devices::PcConfig {
            console: console.clone(),
            video_bios: Some(video_bios),
            serial: Some(serial.clone()),
            network: true,
            drives,
            storage,
            ..Default::default()
        },
    )
    .expect("devices");
    vm.load_bios(&bios).expect("BIOS");
    // GRUB_APPEND: open the default GRUB entry, add these words to the kernel line, boot.
    if let Ok(words) = std::env::var("GRUB_APPEND") {
        let keyboard = pc.keyboard.clone();
        std::thread::spawn(move || {
            let tap = |codes: &[u8]| {
                keyboard.keys(codes);
                std::thread::sleep(Duration::from_millis(60));
            };
            std::thread::sleep(Duration::from_secs(7));
            tap(&[0x12, 0x92]); // e
            // The editor may still be reading from the disc: the BIOS keeps only 15 keys.
            std::thread::sleep(Duration::from_secs(3));
            for _ in 0..3 {
                tap(&[0xE0, 0x50, 0xE0, 0xD0]); // Down.
            }
            tap(&[0xE0, 0x4F, 0xE0, 0xCF]); // End.
            for c in format!(" {words}").chars() {
                let code: u8 = match c {
                    ' ' => 0x39,
                    '=' => 0x0D,
                    ',' => 0x33,
                    '0' => 0x0B,
                    '1'..='9' => c as u8 - b'1' + 0x02,
                    _ => {
                        const LETTERS: &[u8; 26] = &[
                            0x1E, 0x30, 0x2E, 0x20, 0x12, 0x21, 0x22, 0x23, 0x17, 0x24, 0x25, 0x26, 0x32,
                            0x31, 0x18, 0x19, 0x10, 0x13, 0x1F, 0x14, 0x16, 0x2F, 0x11, 0x2D, 0x15, 0x2C,
                        ];
                        LETTERS[(c.to_ascii_lowercase() as u8 - b'a') as usize]
                    }
                };
                if c.is_ascii_uppercase() {
                    tap(&[0x2A, code, code | 0x80, 0xAA]);
                } else {
                    tap(&[code, code | 0x80]);
                }
            }
            tap(&[0x1D, 0x2D, 0xAD, 0x9D]); // Ctrl+X boots.
        });
    }
    let canceller = vm.canceller();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs_f64(seconds));
        canceller.cancel();
    });
    let stop = vm.run();
    println!("{}", console.text());
    std::fs::write("serial.log", serial.text()).ok();
    println!("stopped: {stop:?} after {} exits", vm.exits);
    println!("{}", vm.processor_state().unwrap_or_else(|err| err.to_string()));
    println!("display {:?}", pc.screen.diagnose());
    let mut frame = Vec::new();
    match pc.screen.copy_frame(&mut frame) {
        Some(mode) => {
            std::fs::write(&output, bmp(mode.width, mode.height, &frame)).expect("write");
            println!("screen {}x{} saved to {output}", mode.width, mode.height);
        }
        None => println!("the screen is off: {:?}", pc.screen.mode()),
    }
}
