//! Checks 3D acceleration (virgl) on a live Linux desktop (Ubuntu's ISO): boots it on the
//! virtio GPU with virglrenderer, times the frames GNOME shows while its overview opens and
//! closes and while a terminal scrolls, and runs a check script in the guest through the
//! shared folder (GL renderer, virtio_gpu features, gnome-shell's log), its output in
//! `check.log`. Screenshots too.
//! `VIRTUALMACHINE_3D=0` runs the same in 2D (llvmpipe), for comparison.
//!
//! `cargo run --release -p virtualmachine-engine --example virgl -- disc.iso out-dir [desktop-seconds]`

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use virtualmachine_engine::{Vm, firmware};
use virtualmachine_engine::devices::virtio::gpu::Display;
use virtualmachine_engine::devices::{self, Console, Input};

const LEFT_CONTROL: u8 = 0x1D;
const LEFT_ALT: u8 = 0x38;

/// Asks EGL for an OpenGL context's renderer string, as glxinfo -B would (mesa-utils is not on
/// the live ISO), then what the kernel and gnome-shell say.
const CHECK: &str = r#"
cat > /tmp/renderer.py <<'EOF'
import ctypes as c
egl = c.CDLL("libEGL.so.1")
egl.eglGetDisplay.restype = c.c_void_p
egl.eglCreateContext.restype = c.c_void_p
egl.eglCreatePbufferSurface.restype = c.c_void_p
egl.eglGetProcAddress.restype = c.c_void_p
display = c.c_void_p(egl.eglGetDisplay(None))
egl.eglInitialize(display, None, None)
egl.eglBindAPI(0x30A2)
config, count = c.c_void_p(), c.c_int()
egl.eglChooseConfig(display, (c.c_int * 5)(0x3033, 1, 0x3040, 8, 0x3038), c.byref(config), 1, c.byref(count))
context = c.c_void_p(egl.eglCreateContext(display, config, None, None))
surface = c.c_void_p(egl.eglCreatePbufferSurface(display, config, (c.c_int * 5)(0x3057, 64, 0x3056, 64, 0x3038)))
egl.eglMakeCurrent(display, surface, surface, context)
get_string = c.CFUNCTYPE(c.c_char_p, c.c_uint)(egl.eglGetProcAddress(b"glGetString"))
for name, code in (("vendor", 0x1F00), ("renderer", 0x1F01), ("version", 0x1F02)):
    print("GL", name + ":", get_string(code))
EOF
python3 /tmp/renderer.py
echo; sudo dmesg | grep -i -e virtio_gpu -e virgl -e '\[drm\]'
echo; sudo cat /sys/kernel/debug/dri/*/virtio-gpu-features 2>/dev/null
echo; journalctl -b --no-pager | grep -i -e 'gnome-shell.*renderer' -e 'mutter' -e 'gbm' | tail -20
echo; sudo grep -o -e 'libgallium[^ ]*' -e 'virtio_gpu[^ ]*' -e 'swrast[^ ]*' /proc/$(pgrep -x gnome-shell | head -1)/maps | sort -u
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
    println!("saved {}x{} to {}", picture.width, picture.height, path.display());
}

/// When the picture changed: a page flip's SET_SCANOUT and RESOURCE_FLUSH come together,
/// so changes closer than 3 ms make one frame.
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

fn main() {
    let mut args = std::env::args().skip(1);
    let (Some(disc), Some(out)) = (args.next(), args.next()) else {
        return eprintln!("usage: virgl disc.iso out-dir [desktop-seconds]");
    };
    let desktop: u64 = args.next().and_then(|text| text.parse().ok()).unwrap_or(150);
    let out = PathBuf::from(out);
    std::fs::create_dir_all(&out).expect("out");
    std::fs::write(out.join("check.sh"), CHECK).expect("check.sh");
    let virgl = std::env::var("VIRTUALMACHINE_3D").map_or(true, |value| value != "0");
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
            network: true,
            drives: vec![(1, 0, devices::Media::Cdrom(Some(image)))],
            storage: devices::StorageController::Ahci,
            graphics: devices::Graphics::VirtioGpu,
            virgl,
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
        let start = Instant::now();
        let mut taken_over = false;
        while start.elapsed() < Duration::from_secs(desktop) {
            pause(500);
            if !taken_over && gpu.active() {
                taken_over = true;
                println!("virtio-gpu scanout active after {:?}", start.elapsed());
            }
        }
        shot(&gpu, &out.join("1-desktop.bmp"));
        for _ in 0..6 {
            println!("overview animation: {}", animate(&keyboard, &changes));
        }
        // GNOME opens the overview as Super goes up.
        keyboard.keys(&[0xE0, 0x5B, 0xE0, 0xDB]);
        pause(1500);
        shot(&gpu, &out.join("2-overview.bmp"));
        // Escape leaves the overview whatever state the toggles left it in.
        for _ in 0..2 {
            keyboard.keys(&[0x01, 0x81]);
            pause(1000);
        }

        for code in [LEFT_CONTROL, LEFT_ALT, 0x14, 0x94, 0xB8, 0x9D] {
            keyboard.keys(&[code]); // Ctrl+Alt+T.
            pause(40);
        }
        pause(8000);
        type_text(
            &keyboard,
            "sudo mount -t 9p -o trans=virtio,version=9p2000.L virtualmachine /mnt; cd /mnt; bash check.sh > check.log 2>&1\n",
        );
        pause(15_000);
        shot(&gpu, &out.join("3-terminal.bmp"));
        // A scrolling terminal (GTK 4, drawn with GL itself) gives the compositor a frame to
        // show as often as it can.
        type_text(&keyboard, "clear; timeout 9 yes
");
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
