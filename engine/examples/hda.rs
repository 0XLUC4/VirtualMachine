//! Boots an Ubuntu live disc with the HDA sound card, has it play a test tone, and saves
//! what the card played as a WAV file. The kernel log goes to `serial.log`.
//!
//! `cargo run -p virtualmachine-engine --example hda -- ubuntu.iso [seconds] [out.wav]`
//!
//! The GRUB entry gets a serial console, a verbose log (after "quiet", so it wins), and a
//! `systemd.run` of speaker-test straight on the card, whose output journald copies to the
//! console. The last screen goes to `screen.bmp`.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use virtualmachine_engine::{Vm, firmware};
use virtualmachine_engine::devices::{self, Console, hda::AudioOut};

/// Two spaces lead: GRUB may drop the first key after End.
const KERNEL_ARGUMENTS: &str = r#"  console=ttyS0 loglevel=7 systemd.journald.forward_to_console=1 systemd.run="speaker-test -D plughw:0 -c 2 -t sine -l 1""#;

/// The rate and frames the card played.
#[derive(Clone, Default)]
struct Recorder(Arc<Mutex<(u32, Vec<[i16; 2]>)>>);

impl AudioOut for Recorder {
    fn play(&mut self, frames: &[[i16; 2]], rate: u32) {
        let mut recording = self.0.lock().unwrap();
        recording.0 = rate;
        recording.1.extend_from_slice(frames);
    }
}

/// A 16-bit stereo WAV file.
fn wav(rate: u32, frames: &[[i16; 2]]) -> Vec<u8> {
    let data = (frames.len() * 4) as u32;
    let mut file = Vec::with_capacity(44 + data as usize);
    file.extend(b"RIFF");
    file.extend((36 + data).to_le_bytes());
    file.extend(b"WAVEfmt ");
    file.extend(16u32.to_le_bytes());
    file.extend([1, 0, 2, 0]); // PCM, two channels.
    file.extend(rate.to_le_bytes());
    file.extend((rate * 4).to_le_bytes());
    file.extend([4, 0, 16, 0]);
    file.extend(b"data");
    file.extend(data.to_le_bytes());
    file.extend(frames.iter().flatten().flat_map(|sample| sample.to_le_bytes()));
    file
}

/// A 32-bit top-down BMP of BGRA pixels, to see where the guest stands.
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

/// Scan code set 1 for the characters of `KERNEL_ARGUMENTS`, and whether Shift is down.
fn scan_code(c: char) -> Option<(u8, bool)> {
    const LETTERS: &[u8; 26] = &[
        0x1E, 0x30, 0x2E, 0x20, 0x12, 0x21, 0x22, 0x23, 0x17, 0x24, 0x25, 0x26, 0x32, 0x31, 0x18,
        0x19, 0x10, 0x13, 0x1F, 0x14, 0x16, 0x2F, 0x11, 0x2D, 0x15, 0x2C,
    ];
    Some(match c {
        'a'..='z' => (LETTERS[(c as u8 - b'a') as usize], false),
        'A'..='Z' => (LETTERS[(c as u8 - b'A') as usize], true),
        '1'..='9' => (c as u8 - b'1' + 0x02, false),
        '0' => (0x0B, false),
        ' ' => (0x39, false),
        '-' => (0x0C, false),
        '=' => (0x0D, false),
        '.' => (0x34, false),
        ':' => (0x27, true),
        '"' => (0x28, true),
        '_' => (0x0C, true),
        _ => return None,
    })
}

fn main() {
    let mut args = std::env::args().skip(1);
    let Some(disc) = args.next() else {
        return eprintln!("usage: hda ubuntu.iso [seconds] [out.wav]");
    };
    let seconds: f64 = args.next().and_then(|text| text.parse().ok()).unwrap_or(150.0);
    let output = args.next().unwrap_or_else(|| "sound.wav".into());
    let (bios, video_bios) = match (firmware::read(firmware::BIOS), firmware::read(firmware::VIDEO_BIOS)) {
        (Ok(bios), Ok(video)) => (bios, video),
        (Err(err), _) | (_, Err(err)) => return eprintln!("{err}"),
    };
    let image = virtualmachine_engine::storage::open(std::path::Path::new(&disc), true).expect("disc");
    let mut vm = Vm::new(4096, 4).expect("machine");
    let serial = Console::default();
    let recorder = Recorder::default();
    let pc = devices::install_pc(
        &mut vm,
        devices::PcConfig {
            video_bios: Some(video_bios),
            serial: Some(serial.clone()),
            drives: vec![(1, 0, devices::Media::Cdrom(Some(image)))],
            sound: Some(Box::new(recorder.clone())),
            ..Default::default()
        },
    )
    .expect("devices");
    vm.load_bios(&bios).expect("BIOS");
    let keyboard = pc.keyboard.clone();
    std::thread::spawn(move || {
        // Slowly: GRUB redraws the whole entry at each key once the line wraps.
        let tap = |codes: &[u8]| {
            keyboard.keys(codes);
            std::thread::sleep(Duration::from_millis(250));
        };
        std::thread::sleep(Duration::from_secs(7));
        tap(&[0x12, 0x92]); // e
        std::thread::sleep(Duration::from_millis(500));
        for _ in 0..3 {
            tap(&[0xE0, 0x50, 0xE0, 0xD0]); // Down.
        }
        tap(&[0xE0, 0x4F, 0xE0, 0xCF]); // End.
        for (code, shifted) in KERNEL_ARGUMENTS.chars().filter_map(scan_code) {
            if shifted {
                tap(&[0x2A, code, code | 0x80, 0xAA]);
            } else {
                tap(&[code, code | 0x80]);
            }
        }
        tap(&[0x1D, 0x2D, 0xAD, 0x9D]); // Ctrl+X boots.
    });
    let canceller = vm.canceller();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs_f64(seconds));
        canceller.cancel();
    });
    let stop = vm.run();
    std::fs::write("serial.log", serial.text()).ok();
    let mut frame = Vec::new();
    if let Some(mode) = pc.screen.copy_frame(&mut frame) {
        std::fs::write("screen.bmp", bmp(mode.width, mode.height, &frame)).ok();
    }
    let recording = recorder.0.lock().unwrap();
    let (rate, frames) = (recording.0, &recording.1);
    let loud = frames.iter().filter(|frame| frame[0] != 0 || frame[1] != 0).count();
    std::fs::write(&output, wav(rate.max(1), frames)).ok();
    println!("stopped: {stop:?}");
    println!("sound: {} frames at {rate} Hz, {loud} not silent, saved to {output}", frames.len());
}
