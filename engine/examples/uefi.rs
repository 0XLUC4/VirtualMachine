//! Boots OVMF (UEFI) with the bochs-display card, waits, then saves the screen as a BMP and
//! prints the firmware's debug log.
//!
//! `cargo run -p virtualmachine-engine --example uefi -- out.bmp [seconds] [disc.iso]`
//!
//! `VIRTUALMACHINE_VARS=vars.fd` keeps the variables in that file (a copy of the firmware's template is made
//! when it does not exist); otherwise they live in memory. `VIRTUALMACHINE_KEYS=secs:hex,hex;...`
//! types scan codes after that many seconds, as the window would. `VIRTUALMACHINE_AHCI=1` puts the
//! drives on AHCI rather than IDE. `VIRTUALMACHINE_GRAPHICS=virtio-gpu` gives it virtio-vga.

use std::time::Duration;

use virtualmachine_engine::{Vm, firmware};
use virtualmachine_engine::devices::{self, Console};
use virtualmachine_engine::storage::{self, Backend, MemoryImage};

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

fn vars() -> Box<dyn Backend> {
    let template = firmware::read(firmware::UEFI_VARS).expect("the UEFI variable template");
    match std::env::var("VIRTUALMACHINE_VARS") {
        Ok(path) => {
            let path = std::path::Path::new(&path);
            if !path.exists() {
                std::fs::write(path, &template).expect("a copy of the variables");
            }
            storage::open(path, false).expect("the variables")
        }
        Err(_) => Box::new(MemoryImage {
            data: template,
            read_only: false,
        }),
    }
}

/// `secs:hex,hex;secs:hex` into timed scan code batches.
fn key_script(script: &str) -> Vec<(f64, Vec<u8>)> {
    script
        .split(';')
        .filter_map(|step| {
            let (at, codes) = step.split_once(':')?;
            let codes = codes
                .split(',')
                .filter_map(|code| u8::from_str_radix(code.trim(), 16).ok())
                .collect();
            Some((at.trim().parse().ok()?, codes))
        })
        .collect()
}

fn main() {
    let mut args = std::env::args().skip(1);
    let output = args.next().unwrap_or_else(|| "uefi.bmp".into());
    let seconds: f64 = args.next().and_then(|text| text.parse().ok()).unwrap_or(10.0);
    let disc = args.next();
    let code = match std::env::var("VIRTUALMACHINE_UEFI_CODE") {
        Ok(path) => std::fs::read(path),
        Err(_) => firmware::read(firmware::UEFI_CODE),
    }
    .expect("OVMF");
    let cpus = std::env::var("VIRTUALMACHINE_CPUS").ok().and_then(|cpus| cpus.parse().ok()).unwrap_or(2);
    let mut vm = Vm::new(4096, cpus).expect("machine");
    let console = Console::default();
    let serial = Console::default();
    let pc = devices::install_pc(
        &mut vm,
        devices::PcConfig {
            console: console.clone(),
            serial: Some(serial.clone()),
            network: true,
            tpm: true,
            storage: if std::env::var_os("VIRTUALMACHINE_AHCI").is_some() {
                devices::StorageController::Ahci
            } else {
                devices::StorageController::Ide
            },
            drives: disc
                .map(|path| {
                    let image = storage::open(std::path::Path::new(&path), true).expect("disc");
                    vec![(1, 0, devices::Media::Cdrom(Some(image)))]
                })
                .unwrap_or_default(),
            // VIRTUALMACHINE_GRAPHICS=virtio-gpu: virtio-vga instead of bochs-display.
            graphics: match std::env::var("VIRTUALMACHINE_GRAPHICS").as_deref() {
                Ok("virtio-gpu") => devices::Graphics::VirtioGpu,
                _ => devices::Graphics::Bochs,
            },
            ..Default::default()
        },
    )
    .expect("devices");
    vm.load_uefi(&code, vars()).expect("UEFI");
    if let Ok(script) = std::env::var("VIRTUALMACHINE_KEYS") {
        let keyboard = pc.keyboard.clone();
        std::thread::spawn(move || {
            let start = std::time::Instant::now();
            for (at, codes) in key_script(&script) {
                let due = Duration::from_secs_f64(at).saturating_sub(start.elapsed());
                std::thread::sleep(due);
                keyboard.keys(&codes);
            }
        });
    }
    let canceller = vm.canceller();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs_f64(seconds));
        canceller.cancel();
    });
    let stop = vm.run();
    std::fs::write("uefi-debug.log", console.text()).ok();
    std::fs::write("uefi-serial.log", serial.text()).ok();
    let log = console.text();
    let tail: Vec<&str> = log.lines().rev().take(40).collect();
    for line in tail.iter().rev() {
        println!("{line}");
    }
    println!("stopped: {stop:?} after {} exits", vm.exits);
    println!("{}", vm.processor_state().unwrap_or_else(|err| err.to_string()));
    let ports: Vec<String> = vm.bus.unhandled_ports.iter().map(|port| format!("0x{port:X}")).collect();
    println!("ports with no device: {}", ports.join(" "));
    let mmio: Vec<String> = vm.bus.unhandled_mmio.iter().take(20).map(|address| format!("0x{address:X}")).collect();
    println!("memory with no device: {}", mmio.join(" "));
    let mut frame = Vec::new();
    if let Some(picture) = pc.gpu.as_ref().and_then(|gpu| gpu.update(&mut frame)) {
        std::fs::write(&output, bmp(picture.width, picture.height, &frame)).expect("write");
        return println!("virtio-gpu screen {}x{} saved to {output}", picture.width, picture.height);
    }
    match pc.screen.copy_frame(&mut frame) {
        Some(mode) => {
            std::fs::write(&output, bmp(mode.width, mode.height, &frame)).expect("write");
            println!("screen {}x{} saved to {output}", mode.width, mode.height);
        }
        None => println!("the screen is off: {:?}", pc.screen.mode()),
    }
}
