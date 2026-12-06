//! Boots SeaBIOS on the engine and prints what it says, then what it touched that no device
//! answers yet: the to-do list of the next devices.
//!
//! `cargo run -p virtualmachine-engine --example seabios -- [bios.bin] [seconds] [disc.iso]`

use std::time::Duration;

use virtualmachine_engine::{Vm, firmware};
use virtualmachine_engine::devices::{self, Console};

const MEMORY_MB: u64 = 256;

fn main() {
    let mut args = std::env::args().skip(1);
    let bios_path = args.next();
    let seconds: u64 = args.next().and_then(|text| text.parse().ok()).unwrap_or(6);
    let disc = args.next();
    let bios = match bios_path.map_or_else(|| firmware::read(firmware::BIOS), std::fs::read) {
        Ok(bios) => bios,
        Err(err) => return eprintln!("cannot read the BIOS: {err}"),
    };
    let mut vm = match Vm::new(MEMORY_MB, 1) {
        Ok(vm) => vm,
        Err(err) => return eprintln!("cannot create the machine: {err}"),
    };
    let console = Console::default();
    let _pc = devices::install_pc(
        &mut vm,
        devices::PcConfig {
            console: console.clone(),
            drives: disc
                .map(|path| {
                    let image = virtualmachine_engine::storage::open(std::path::Path::new(&path), true)
                        .expect("disc");
                    vec![(1, 0, devices::Media::Cdrom(Some(image)))]
                })
                .unwrap_or_default(),
            ..Default::default()
        },
    )
    .unwrap();
    if let Err(err) = vm.load_bios(&bios) {
        return eprintln!("cannot load the BIOS: {err}");
    }
    let canceller = vm.canceller();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(seconds));
        canceller.cancel();
    });
    let stop = vm.run();
    println!("--- guest output ---\n{}\n--- end ---", console.text());
    println!("stopped: {stop:?} after {} exits", vm.exits);
    let ports: Vec<String> = vm
        .bus
        .unhandled_ports
        .iter()
        .map(|port| format!("0x{port:X}"))
        .collect();
    println!("ports with no device: {}", ports.join(" "));
    let mmio: Vec<String> = vm
        .bus
        .unhandled_mmio
        .iter()
        .take(20)
        .map(|a| format!("0x{a:X}"))
        .collect();
    println!("device memory with no device: {}", mmio.join(" "));
}
