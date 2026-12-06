//! Measures a live Linux desktop (Ubuntu's ISO) on the fast path: AHCI, virgl at 1920x1080,
//! NAT, a scratch qcow2 disk. Boots it, runs a benchmark in a terminal through the shared
//! folder (boot time, disc and disk reads and writes with `dd`, a download from the host
//! through NAT), its output in `bench.log`; then times GNOME's overview animation and a
//! scrolling terminal, as the `virgl` example does. `VIRTUALMACHINE_STATS=1` adds exit
//! tables to stderr.
//!
//! `cargo run --release -p virtualmachine-engine --example bench -- disc.iso out-dir [desktop-seconds]`

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use virtualmachine_engine::devices::virtio::gpu::Display;
use virtualmachine_engine::devices::{self, Console, Input};
use virtualmachine_engine::{Vm, firmware};

const LEFT_CONTROL: u8 = 0x1D;
const LEFT_ALT: u8 = 0x38;
/// What the host sends the guest through NAT.
const DOWNLOAD_MB: usize = 512;

/// The benchmark, `PORT` replaced by the host's download port.
const BENCH: &str = r#"
exec > bench.log 2>&1
systemd-analyze
# Ubuntu's dd (uutils) refuses iflag=direct: reads start from an empty page cache instead.
drop() { sync; echo 3 | sudo tee /proc/sys/vm/drop_caches > /dev/null; }
echo "--- disc read (AHCI, raw image)"
drop; sudo dd if=/dev/sr0 of=/dev/null bs=1M count=1024
echo "--- disk write, fresh clusters (qcow2)"
sudo dd if=/dev/urandom of=/tmp/data bs=1M count=512 status=none
sudo dd if=/tmp/data of=/dev/sda bs=1M oflag=direct
echo "--- disk rewrite (qcow2)"
sudo dd if=/tmp/data of=/dev/sda bs=1M oflag=direct
echo "--- disk read (qcow2)"
drop; sudo dd if=/dev/sda of=/dev/null bs=1M count=512
echo "--- disk read 4 KB (qcow2)"
drop; sudo dd if=/dev/sda of=/dev/null bs=4k count=50000
echo "--- download through NAT"
start=$(date +%s.%N)
bytes=$(cat < /dev/tcp/10.0.2.2/PORT | wc -c)
end=$(date +%s.%N)
awk "BEGIN { printf \"%d bytes in %.2f s, %.0f MB/s\n\", $bytes, $end - $start, $bytes / ($end - $start) / 1048576 }"
touch bench.done
"#;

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

/// The GPU's picture as a 32-bit top-down BMP.
fn shot(gpu: &Display, path: &Path) {
    let mut pixels = Vec::new();
    let Some(picture) = gpu.update(&mut pixels) else {
        return println!("no GPU picture");
    };
    let mut file = Vec::with_capacity(54 + pixels.len());
    file.extend(b"BM");
    file.extend((54 + pixels.len() as u32).to_le_bytes());
    file.extend([0; 4]);
    file.extend(54u32.to_le_bytes());
    file.extend(40u32.to_le_bytes());
    file.extend((picture.width as i32).to_le_bytes());
    file.extend((-(picture.height as i32)).to_le_bytes());
    file.extend(1u16.to_le_bytes());
    file.extend(32u16.to_le_bytes());
    file.extend([0; 24]);
    file.extend(&pixels);
    std::fs::write(path, file).ok();
}

/// When the picture changed; changes closer than 3 ms make one frame (a page flip's
/// SET_SCANOUT and RESOURCE_FLUSH).
type Changes = Arc<Mutex<Vec<Instant>>>;

fn frames(changes: &Changes) -> Vec<Instant> {
    let mut frames: Vec<Instant> = Vec::new();
    for change in std::mem::take(&mut *changes.lock().unwrap()) {
        if frames.last().is_none_or(|last| change - *last > Duration::from_millis(3)) {
            frames.push(change);
        }
    }
    frames
}

/// Toggles GNOME's overview with the Super key: the frames of its animation, per second.
fn animate(keyboard: &Input, changes: &Changes) -> String {
    frames(changes);
    keyboard.keys(&[0xE0, 0x5B, 0xE0, 0xDB]);
    pause(1500);
    let frames = frames(changes);
    match (frames.first(), frames.last()) {
        (Some(first), Some(last)) if frames.len() > 1 => {
            let span = *last - *first;
            format!("{} in {} ms ({:.0}/s)", frames.len(), span.as_millis(), (frames.len() - 1) as f64 / span.as_secs_f64())
        }
        _ => format!("{} frames", frames.len()),
    }
}

/// Sends `DOWNLOAD_MB` to whoever connects, once.
fn serve_download() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("listener");
    let port = listener.local_addr().expect("address").port();
    std::thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let block = vec![0x5Au8; 1 << 20];
            for _ in 0..DOWNLOAD_MB {
                if stream.write_all(&block).is_err() {
                    break;
                }
            }
        }
    });
    port
}

fn main() {
    let mut args = std::env::args().skip(1);
    let (Some(disc), Some(out)) = (args.next(), args.next()) else {
        return eprintln!("usage: bench disc.iso out-dir [desktop-seconds]");
    };
    let desktop: u64 = args.next().and_then(|text| text.parse().ok()).unwrap_or(120);
    let out = PathBuf::from(out);
    std::fs::create_dir_all(&out).expect("out");
    let _ = std::fs::remove_file(out.join("bench.done"));
    let port = serve_download();
    std::fs::write(out.join("bench.sh"), BENCH.replace("PORT", &port.to_string())).expect("bench.sh");
    let scratch = out.join("scratch.qcow2");
    let _ = std::fs::remove_file(&scratch);
    virtualmachine_engine::qcow2::create(&scratch, 4 << 30).expect("scratch disk");
    let (bios, video_bios) = (firmware::read(firmware::BIOS).expect("BIOS"), firmware::read(firmware::VIDEO_BIOS).expect("video BIOS"));
    let mut vm = Vm::new(4096, 4).expect("machine");
    let disc = virtualmachine_engine::storage::open(Path::new(&disc), true).expect("disc");
    let disk = virtualmachine_engine::storage::open(&scratch, false).expect("disk");
    let pc = devices::install_pc(
        &mut vm,
        devices::PcConfig {
            video_bios: Some(video_bios),
            serial: Some(Console::default()),
            network: true,
            drives: vec![(0, 0, devices::Media::Disk(disk)), (1, 0, devices::Media::Cdrom(Some(disc)))],
            storage: devices::StorageController::Ahci,
            graphics: devices::Graphics::VirtioGpu,
            virgl: true,
            resolution: Some((1920, 1080)),
            shared_folder: Some(("virtualmachine".into(), out.clone())),
            ..Default::default()
        },
    )
    .expect("devices");
    vm.load_bios(&bios).expect("BIOS");
    let gpu = pc.gpu.clone().expect("a virtio GPU");
    println!("3D acceleration: {:?}", gpu.acceleration());
    let changes: Changes = Arc::default();
    let listener = changes.clone();
    gpu.on_change(move || listener.lock().unwrap().push(Instant::now()));

    let (keyboard, canceller) = (pc.keyboard.clone(), vm.canceller());
    std::thread::spawn(move || {
        pause(7000);
        keyboard.keys(&[0x1C, 0x9C]); // Enter at GRUB.
        pause(desktop * 1000);
        for code in [LEFT_CONTROL, LEFT_ALT, 0x14, 0x94, 0xB8, 0x9D] {
            keyboard.keys(&[code]); // Ctrl+Alt+T.
            pause(40);
        }
        pause(8000);
        let started = Instant::now();
        type_text(
            &keyboard,
            "sudo mount -t 9p -o trans=virtio,version=9p2000.L virtualmachine /mnt; cd /mnt; bash bench.sh\n",
        );
        while !out.join("bench.done").exists() && started.elapsed() < Duration::from_secs(300) {
            pause(500);
        }
        println!("benchmark: {:?}", started.elapsed());
        print!("{}", std::fs::read_to_string(out.join("bench.log")).unwrap_or_default());
        shot(&gpu, &out.join("1-terminal.bmp"));
        type_text(&keyboard, "clear\n");
        pause(2000);
        for _ in 0..6 {
            println!("overview animation: {}", animate(&keyboard, &changes));
        }
        shot(&gpu, &out.join("2-overview.bmp"));
        // Escape leaves the overview whatever state the toggles left it in.
        for _ in 0..2 {
            keyboard.keys(&[0x01, 0x81]);
            pause(1000);
        }
        type_text(&keyboard, "clear; timeout 9 yes\n");
        pause(3000);
        frames(&changes);
        pause(4000);
        println!("scrolling terminal: {:.1} frames per second", frames(&changes).len() as f64 / 4.0);
        pause(3000);
        canceller.cancel();
    });
    let start = Instant::now();
    let stop = vm.run();
    println!("stopped: {stop:?}, {} exits in {:?}", vm.exits, start.elapsed());
}
