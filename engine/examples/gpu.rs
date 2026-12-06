//! Checks the virtio GPU on a live Linux desktop (Ubuntu's ISO): the firmware draws on the
//! bochs side, then Linux's virtio_gpu driver takes over; the pointer moves through the USB
//! tablet and its image comes on the cursor queue; a new display size makes the desktop
//! follow. Prints what the window would pay per picture, saves screenshots, and the guest's
//! view of its DRM devices (through COM1).
//!
//! `cargo run --release -p virtualmachine-engine --example gpu -- disc.iso out-dir [desktop-seconds]`

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use virtualmachine_engine::{Vm, firmware};
use virtualmachine_engine::devices::virtio::gpu::Display;
use virtualmachine_engine::devices::{self, Console, Input, Screen};


fn pause(milliseconds: u64) {
    std::thread::sleep(Duration::from_millis(milliseconds));
}

/// The US-layout scan code (set 1) of `c`, and whether it needs Shift.
fn scan_code(c: char) -> Option<(u8, bool)> {
    const LETTERS: &[u8; 26] = &[
        0x1E, 0x30, 0x2E, 0x20, 0x12, 0x21, 0x22, 0x23, 0x17, 0x24, 0x25, 0x26, 0x32, 0x31, 0x18,
        0x19, 0x10, 0x13, 0x1F, 0x14, 0x16, 0x2F, 0x11, 0x2D, 0x15, 0x2C,
    ];
    const PLAIN: &str = "1234567890-=[];'`\\,./";
    const SHIFTED: &str = "!@#$%^&*()_+{}:\"~|<>?";
    const CODES: [u8; 21] = [
        0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0A, 0x0B, 0x0C, 0x0D, 0x1A, 0x1B, 0x27,
        0x28, 0x29, 0x2B, 0x33, 0x34, 0x35,
    ];
    match c {
        ' ' => Some((0x39, false)),
        '\n' => Some((0x1C, false)),
        'a'..='z' => Some((LETTERS[(c as u8 - b'a') as usize], false)),
        'A'..='Z' => Some((LETTERS[(c as u8 - b'A') as usize], true)),
        _ => PLAIN
            .chars()
            .position(|plain| plain == c)
            .map(|index| (CODES[index], false))
            .or_else(|| SHIFTED.chars().position(|shifted| shifted == c).map(|index| (CODES[index], true))),
    }
}

fn type_text(keyboard: &Input, text: &str) {
    for c in text.chars() {
        let Some((code, shift)) = scan_code(c) else {
            continue;
        };
        let keys: &[u8] = if shift { &[0x2A, code, code | 0x80, 0xAA] } else { &[code, code | 0x80] };
        for &key in keys {
            keyboard.keys(&[key]);
            pause(25);
        }
    }
}

/// A 32-bit top-down BMP of BGRA pixels.
fn save(width: u32, height: u32, pixels: &[u8], path: &Path) {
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
    std::fs::write(path, file).ok();
    println!("saved {width}x{height} to {}", path.display());
}

/// Whatever the window would show now: the GPU's scanout, else the bochs side.
fn shot(gpu: &Display, screen: &Screen, path: &Path) {
    let mut frame = Vec::new();
    match gpu.update(&mut frame) {
        Some(picture) => save(picture.width, picture.height, &frame, path),
        None => match screen.copy_frame(&mut frame) {
            Some(mode) => save(mode.width, mode.height, &frame, path),
            None => println!("no picture"),
        },
    }
}

/// What the window pays per picture for `seconds` while the pointer sweeps: the virtio-gpu
/// path (update from the damage, then the clone handed to the GPU), and the old bochs path
/// (copy, compare with the last picture, clone), timed on the same size.
fn measure(gpu: &Display, screen: &Screen, keyboard: &Input, seconds: u64) {
    let (mut frame, mut last, mut pictures, mut spent) = (Vec::new(), None, 0u32, Duration::ZERO);
    let cursor_before = gpu.cursor().0;
    let start = Instant::now();
    let mut step = 0u32;
    while start.elapsed() < Duration::from_secs(seconds) {
        let x = (step * 700 % 60000) as u16;
        keyboard.pointer((x + 2000, 30000 + (step % 50) as u16 * 200), (0, 0), 0, 0);
        step += 1;
        pause(16);
        let begin = Instant::now();
        if let Some(picture) = gpu.update(&mut frame)
            && Some(picture.serial) != last
        {
            last = Some(picture.serial);
            let upload = frame.clone();
            std::hint::black_box(&upload);
            pictures += 1;
            spent += begin.elapsed();
        }
    }
    let (serial, cursor) = gpu.cursor();
    println!(
        "virtio-gpu: {pictures} pictures in {seconds} s, {:?} each; {} cursor images, cursor {:?} at {:?}",
        spent / pictures.max(1),
        serial - cursor_before,
        cursor.map(|cursor| (cursor.width, cursor.height, cursor.hotspot)),
        gpu.cursor_position(),
    );
    let (mut previous, mut spent) = (Vec::new(), Duration::ZERO);
    for _ in 0..60 {
        let begin = Instant::now();
        let mut copy = Vec::with_capacity(previous.len());
        if screen.copy_frame(&mut copy).is_some() && copy != previous {
            std::hint::black_box(copy.clone());
        }
        previous = copy;
        spent += begin.elapsed();
    }
    println!("bochs path (copy, compare, clone): {:?} each", spent / 60);
}

fn main() {
    let mut args = std::env::args().skip(1);
    let (Some(disc), Some(out)) = (args.next(), args.next()) else {
        return eprintln!("usage: gpu disc.iso out-dir [desktop-seconds]");
    };
    let desktop: u64 = args.next().and_then(|text| text.parse().ok()).unwrap_or(150);
    let out = PathBuf::from(out);
    std::fs::create_dir_all(&out).expect("out");
    let (bios, video_bios) = (firmware::read(firmware::BIOS).expect("BIOS"), firmware::read(firmware::VIDEO_BIOS).expect("video BIOS"));
    let cpus = std::env::var("VIRTUALMACHINE_CPUS").ok().and_then(|cpus| cpus.parse().ok()).unwrap_or(4);
    let mut vm = Vm::new(4096, cpus).expect("machine");
    let serial = Console::default();
    let image = virtualmachine_engine::storage::open(Path::new(&disc), true).expect("disc");
    let pc = devices::install_pc(
        &mut vm,
        devices::PcConfig {
            video_bios: Some(video_bios),
            serial: Some(serial.clone()),
            drives: vec![(1, 0, devices::Media::Cdrom(Some(image)))],
            storage: devices::StorageController::Ahci,
            graphics: devices::Graphics::VirtioGpu,
            ..Default::default()
        },
    )
    .expect("devices");
    vm.load_bios(&bios).expect("BIOS");
    let gpu = pc.gpu.clone().expect("a virtio GPU");
    let changes = Arc::new(AtomicU64::new(0));
    let counter = changes.clone();
    gpu.on_change(move || {
        counter.fetch_add(1, Ordering::Relaxed);
    });

    let (keyboard, screen, canceller) = (pc.keyboard.clone(), pc.screen.clone(), vm.canceller());
    std::thread::spawn(move || {
        pause(7000);
        shot(&gpu, &screen, &out.join("0-firmware.bmp"));
        keyboard.keys(&[0x1C, 0x9C]); // Enter at GRUB.
        let start = Instant::now();
        let mut taken_over = false;
        while start.elapsed() < Duration::from_secs(desktop) {
            pause(500);
            if !taken_over && gpu.active() {
                taken_over = true;
                println!("virtio-gpu scanout active after {:?}", start.elapsed());
            }
        }
        println!("{} picture or pointer changes so far", changes.load(Ordering::Relaxed));
        shot(&gpu, &screen, &out.join("1-desktop.bmp"));
        measure(&gpu, &screen, &keyboard, 10);
        shot(&gpu, &screen, &out.join("2-pointer.bmp"));

        // The window grows: the guest gets a hotplug and picks the new preferred mode.
        gpu.request_size(1280, 800);
        let asked = Instant::now();
        let mut frame = Vec::new();
        while asked.elapsed() < Duration::from_secs(30) {
            pause(200);
            if let Some(picture) = gpu.update(&mut frame)
                && (picture.width, picture.height) == (1280, 800)
            {
                println!("desktop at 1280x800 after {:?}", asked.elapsed());
                break;
            }
        }
        pause(3000);
        shot(&gpu, &screen, &out.join("3-resized.bmp"));

        // The guest's side, through COM1.
        let ctrl_alt = |key: u8| {
            for code in [0x1D, 0x38, key, key | 0x80, 0xB8, 0x9D] {
                keyboard.keys(&[code]);
                pause(40);
            }
        };
        ctrl_alt(0x14); // Ctrl+Alt+T.
        pause(8000);
        type_text(
            &keyboard,
            "sudo sh -c '(ls /sys/class/drm; lspci -k; dmesg | grep -i -e drm -e virtio_gpu; \
             cat /sys/class/drm/card*-*/modes) > /dev/ttyS0 2>&1'\n",
        );
        pause(5000);
        shot(&gpu, &screen, &out.join("4-terminal.bmp"));
        gpu.request_size(1024, 768);
        pause(8000);
        shot(&gpu, &screen, &out.join("5-back.bmp"));
        canceller.cancel();
    });
    let start = Instant::now();
    let stop = vm.run();
    println!("{}", serial.text());
    println!("stopped: {stop:?}, {} exits in {:?}", vm.exits, start.elapsed());
}
