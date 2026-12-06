//! Checks the shared folder and clipboard on a live Linux desktop (Ubuntu's ISO): boots it,
//! opens a terminal with Ctrl+Alt+T, mounts the share, works in it, then pastes host text and
//! copies guest text. What the guest did lands in the shared folder; screenshots too. A
//! `check.sh` put in the folder beforehand runs in the guest, its output in `check.log`
//! (`CHECK_SECONDS` gives it time, 8 by default).
//!
//! `cargo run --release -p virtualmachine-engine --example shared -- disc.iso share-dir [desktop-seconds]`

use std::path::PathBuf;
use std::sync::mpsc;
use std::time::Duration;

use virtualmachine_engine::{Vm, firmware};
use virtualmachine_engine::devices::virtio::vdagent::ClipboardEvent;
use virtualmachine_engine::devices::{self, Console, Input, Screen};

const HOST_TEXT: &str = "pasted-from-host-42";
const LEFT_CONTROL: u8 = 0x1D;
const LEFT_SHIFT: u8 = 0x2A;
const LEFT_ALT: u8 = 0x38;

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

fn pause(milliseconds: u64) {
    std::thread::sleep(Duration::from_millis(milliseconds));
}

/// Presses `keys` together, then lets them go.
fn chord(keyboard: &Input, keys: &[u8]) {
    for &key in keys {
        keyboard.keys(&[key]);
        pause(30);
    }
    for &key in keys.iter().rev() {
        keyboard.keys(&[key | 0x80]);
        pause(30);
    }
    pause(100);
}

fn type_text(keyboard: &Input, text: &str) {
    for c in text.chars() {
        let Some((code, shift)) = scan_code(c) else {
            continue;
        };
        if shift {
            chord(keyboard, &[LEFT_SHIFT, code]);
        } else {
            keyboard.keys(&[code]);
            pause(25);
            keyboard.keys(&[code | 0x80]);
            pause(25);
        }
    }
}

/// A 32-bit top-down BMP of BGRA pixels.
fn save(screen: &Screen, path: &PathBuf) {
    let mut pixels = Vec::new();
    let Some(mode) = screen.copy_frame(&mut pixels) else {
        return println!("the screen is off");
    };
    let mut file = Vec::with_capacity(54 + pixels.len());
    file.extend(b"BM");
    file.extend((54 + pixels.len() as u32).to_le_bytes());
    file.extend([0; 4]);
    file.extend(54u32.to_le_bytes());
    file.extend(40u32.to_le_bytes());
    file.extend((mode.width as i32).to_le_bytes());
    file.extend((-(mode.height as i32)).to_le_bytes());
    file.extend(1u16.to_le_bytes());
    file.extend(32u16.to_le_bytes());
    file.extend([0; 24]);
    file.extend(&pixels);
    std::fs::write(path, file).ok();
    println!("screen saved to {}", path.display());
}

fn main() {
    let mut args = std::env::args().skip(1);
    let (Some(disc), Some(share)) = (args.next(), args.next()) else {
        return eprintln!("usage: shared disc.iso share-dir [desktop-seconds]");
    };
    let desktop: u64 = args.next().and_then(|text| text.parse().ok()).unwrap_or(150);
    let share = PathBuf::from(share);
    std::fs::create_dir_all(&share).expect("share");
    std::fs::write(share.join("hello.txt"), "hello from the host\n").expect("hello");
    let (bios, video_bios) = (firmware::read(firmware::BIOS).expect("BIOS"), firmware::read(firmware::VIDEO_BIOS).expect("video BIOS"));
    let mut vm = Vm::new(4096, 4).expect("machine");
    let serial = Console::default();
    let (events, guest_clipboard) = mpsc::channel();
    let image = virtualmachine_engine::storage::open(std::path::Path::new(&disc), true).expect("disc");
    let pc = devices::install_pc(
        &mut vm,
        devices::PcConfig {
            video_bios: Some(video_bios),
            serial: Some(serial.clone()),
            network: true,
            drives: vec![(1, 0, devices::Media::Cdrom(Some(image)))],
            shared_folder: Some(("virtualmachine".into(), share.clone())),
            clipboard: Some(events),
            ..Default::default()
        },
    )
    .expect("devices");
    vm.load_bios(&bios).expect("BIOS");

    // The host's side of the clipboard: answers the guest's requests, fetches its copies.
    let clipboard = pc.clipboard.clone().expect("clipboard");
    let answering = clipboard.clone();
    let log = share.join("host-clipboard.txt");
    std::thread::spawn(move || {
        for event in guest_clipboard {
            println!("guest clipboard: {event:?}");
            match event {
                ClipboardEvent::Request => answering.text(HOST_TEXT),
                ClipboardEvent::Grab => answering.request(),
                ClipboardEvent::Text(text) => {
                    std::fs::write(&log, &text).ok();
                }
            }
        }
    });

    let (keyboard, screen, canceller) = (pc.keyboard.clone(), pc.screen.clone(), vm.canceller());
    let shots = share.clone();
    std::thread::spawn(move || {
        pause(7000);
        keyboard.keys(&[0x1C, 0x9C]); // Enter at GRUB.
        for step in 0..desktop / 30 {
            pause(30_000);
            save(&screen, &shots.join(format!("boot-{step}.bmp")));
        }
        chord(&keyboard, &[LEFT_CONTROL, LEFT_ALT, 0x14]); // Ctrl+Alt+T.
        pause(8000);
        type_text(
            &keyboard,
            "sudo mount -t 9p -o trans=virtio,version=9p2000.L virtualmachine /mnt; cd /mnt; \
             ls -la > guest-ls.txt 2>&1; cat hello.txt > copy.txt; echo edited >> hello.txt; \
             mkdir newdir; mv copy.txt newdir/moved.txt; df -h /mnt > df.txt; \
             ls -la /dev/virtio-ports > ports.txt 2>&1; pgrep -a vdagent > vdagent.txt; \
             systemctl status spice-vdagentd >> vdagent.txt 2>&1; \
             sudo dmesg | grep -i -e 9p -e virtio > dmesg.txt; [ -f check.sh ] && bash check.sh > check.log 2>&1\n",
        );
        pause(std::env::var("CHECK_SECONDS").ok().and_then(|text| text.parse().ok()).unwrap_or(8) * 1000);
        save(&screen, &shots.join("terminal.bmp"));
        // Host to guest: the host grabs, the terminal pastes with Ctrl+Shift+V.
        clipboard.grab();
        pause(2000);
        type_text(&keyboard, "echo ");
        chord(&keyboard, &[LEFT_CONTROL, LEFT_SHIFT, 0x2F]);
        pause(2000);
        type_text(&keyboard, " > pasted.txt\n");
        pause(3000);
        // Guest to host: select the terminal's text and copy it.
        type_text(&keyboard, "clear; echo copied-in-guest-7\n");
        pause(2000);
        chord(&keyboard, &[LEFT_CONTROL, LEFT_SHIFT, 0x1E]); // Select all.
        chord(&keyboard, &[LEFT_CONTROL, LEFT_SHIFT, 0x2E]); // Copy.
        pause(5000);
        save(&screen, &shots.join("clipboard.bmp"));
        canceller.cancel();
    });
    let stop = vm.run();
    std::fs::write(share.join("serial.log"), serial.text()).ok();
    println!("stopped: {stop:?}");
}
