//! Checks NAT port forwarding and the MAC address end to end on a live Linux desktop
//! (Ubuntu's ISO): the guest serves a folder with Python on port 8000, forwarded from a free
//! host port; the host fetches a file listing the guest's network cards through it.
//!
//! `cargo run --release -p virtualmachine-engine --example forward -- disc.iso [desktop-seconds]`

use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddrV4, TcpStream};
use std::path::Path;
use std::time::{Duration, Instant};

use virtualmachine_engine::devices::{self, Input};
use virtualmachine_engine::net::nat::{PortForward, Protocol};
use virtualmachine_engine::{Vm, firmware};

const MAC: [u8; 6] = [0x52, 0x54, 0x00, 0xAB, 0xCD, 0xEF];
const GUEST_PORT: u16 = 8000;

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

/// An HTTP GET of `path` on the host port; the whole answer, or none while nothing answers.
fn get(port: u16, path: &str) -> Option<String> {
    let mut stream = TcpStream::connect_timeout(&(Ipv4Addr::LOCALHOST, port).into(), Duration::from_secs(2)).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    write!(stream, "GET {path} HTTP/1.0\r\nHost: localhost\r\n\r\n").ok()?;
    let mut answer = String::new();
    stream.read_to_string(&mut answer).ok()?;
    (!answer.is_empty()).then_some(answer)
}

fn main() {
    let mut args = std::env::args().skip(1);
    let Some(disc) = args.next() else {
        return eprintln!("usage: forward disc.iso [desktop-seconds]");
    };
    let desktop: u64 = args.next().and_then(|text| text.parse().ok()).unwrap_or(90);
    // A free host port: bound, then released for the NAT.
    let host_port = std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|listener| listener.local_addr())
        .expect("a free port")
        .port();
    let (bios, video_bios) = (firmware::read(firmware::BIOS).expect("BIOS"), firmware::read(firmware::VIDEO_BIOS).expect("video BIOS"));
    let mut vm = Vm::new(4096, 4).expect("machine");
    let disc = virtualmachine_engine::storage::open(Path::new(&disc), true).expect("disc");
    let pc = devices::install_pc(
        &mut vm,
        devices::PcConfig {
            video_bios: Some(video_bios),
            network: true,
            mac: Some(MAC),
            port_forwards: vec![PortForward {
                protocol: Protocol::Tcp,
                host: SocketAddrV4::new(Ipv4Addr::LOCALHOST, host_port),
                guest_port: GUEST_PORT,
            }],
            drives: vec![(1, 0, devices::Media::Cdrom(Some(disc)))],
            storage: devices::StorageController::Ahci,
            graphics: devices::Graphics::VirtioGpu,
            resolution: Some((1280, 800)),
            ..Default::default()
        },
    )
    .expect("devices");
    vm.load_bios(&bios).expect("BIOS");

    let (keyboard, canceller) = (pc.keyboard.clone(), vm.canceller());
    let checker = std::thread::spawn(move || {
        pause(7000);
        keyboard.keys(&[0x1C, 0x9C]); // Enter at GRUB.
        pause(desktop * 1000);
        for code in [0x1D, 0x38, 0x14, 0x94, 0xB8, 0x9D] {
            keyboard.keys(&[code]); // Ctrl+Alt+T.
            pause(40);
        }
        pause(8000);
        type_text(&keyboard, &format!("mkdir -p /tmp/w; cd /tmp/w; ip -br link > cards.txt; python3 -m http.server {GUEST_PORT}\n"));
        let started = Instant::now();
        let answer = loop {
            if let Some(answer) = get(host_port, "/cards.txt") {
                break Some(answer);
            }
            if started.elapsed() > Duration::from_secs(60) {
                break None;
            }
            pause(1000);
        };
        canceller.cancel();
        answer
    });
    let start = Instant::now();
    let stop = vm.run();
    println!("stopped: {stop:?} after {:?}", start.elapsed());
    match checker.join().expect("checker") {
        Some(answer) => {
            println!("host 127.0.0.1:{host_port} -> guest :{GUEST_PORT} answered:\n{answer}");
            let ok = answer.contains("200") && answer.to_lowercase().contains("52:54:00:ab:cd:ef");
            println!("{}", if ok { "PASS: forwarded, and the guest has the chosen MAC" } else { "FAIL: unexpected answer" });
        }
        None => println!("FAIL: nothing answered on 127.0.0.1:{host_port}"),
    }
}
