//! The shared clipboard's host side: Windows' clipboard (Unicode text) against the guest's
//! SPICE agent. Host copies are noticed through the clipboard's sequence number; the guest's
//! copies arrive as events from the engine.

use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::Duration;

use virtualmachine_engine::devices::virtio::vdagent::ClipboardEvent;

use crate::machine::Shared;

/// How often the host clipboard is checked for a new copy.
const POLL: Duration = Duration::from_millis(250);
const CF_UNICODETEXT: u32 = 13;

/// Which way text goes, as VirtualBox's setting.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mode {
    #[default]
    Disabled,
    HostToGuest,
    GuestToHost,
    Bidirectional,
}

impl Mode {
    pub const ALL: [Mode; 4] = [Mode::Disabled, Mode::HostToGuest, Mode::GuestToHost, Mode::Bidirectional];

    /// The command-line spelling.
    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|mode| mode.name() == text)
    }

    pub fn name(self) -> &'static str {
        match self {
            Mode::Disabled => "disabled",
            Mode::HostToGuest => "host-to-guest",
            Mode::GuestToHost => "guest-to-host",
            Mode::Bidirectional => "bidirectional",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Mode::Disabled => "Disabled",
            Mode::HostToGuest => "Host to guest",
            Mode::GuestToHost => "Guest to host",
            Mode::Bidirectional => "Bidirectional",
        }
    }

    fn host_to_guest(self) -> bool {
        matches!(self, Mode::HostToGuest | Mode::Bidirectional)
    }

    fn guest_to_host(self) -> bool {
        matches!(self, Mode::GuestToHost | Mode::Bidirectional)
    }
}

/// Relays between the two clipboards until the machine's window closes.
pub fn spawn(machine: Shared, events: Receiver<ClipboardEvent>) {
    std::thread::Builder::new()
        .name("virtualmachine-clipboard".into())
        .spawn(move || relay(&machine, &events))
        .expect("the clipboard thread starts");
}

fn relay(machine: &Shared, events: &Receiver<ClipboardEvent>) {
    let mut sequence = host::sequence();
    loop {
        let event = match events.recv_timeout(POLL) {
            Ok(event) => Some(event),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => return,
        };
        let (mode, guest) = {
            let state = machine.lock();
            (state.clipboard_mode, state.clipboard.clone())
        };
        let Some(guest) = guest else {
            continue;
        };
        match event {
            // The guest's agent waits for an answer: an empty one when sharing is off.
            Some(ClipboardEvent::Request) => {
                let text = mode.host_to_guest().then(host::read).flatten().unwrap_or_default();
                guest.text(&text.replace("\r\n", "\n"));
            }
            Some(ClipboardEvent::Grab) if mode.guest_to_host() => guest.request(),
            Some(ClipboardEvent::Text(text)) if mode.guest_to_host() => {
                host::write(&text.replace("\r\n", "\n").replace('\n', "\r\n"));
                // Our own copy is no news for the guest.
                sequence = host::sequence();
            }
            _ => {}
        }
        let now = host::sequence();
        if now != sequence {
            sequence = now;
            if mode.host_to_guest() && host::read().is_some() {
                guest.grab();
            }
        }
    }
}

mod host {
    use std::ptr::null_mut;

    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, GetClipboardData, GetClipboardSequenceNumber, OpenClipboard,
        SetClipboardData,
    };
    use windows_sys::Win32::Foundation::GlobalFree;
    use windows_sys::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock};
    use windows_sys::Win32::UI::WindowsAndMessaging::{CreateWindowExW, DestroyWindow, HWND_MESSAGE};

    use super::CF_UNICODETEXT;

    pub fn sequence() -> u32 {
        // SAFETY: no arguments.
        unsafe { GetClipboardSequenceNumber() }
    }

    /// Another program may hold the clipboard for a moment.
    fn open(window: *mut std::ffi::c_void) -> bool {
        for _ in 0..10 {
            // SAFETY: a window of this thread, or none.
            if unsafe { OpenClipboard(window) } != 0 {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        false
    }

    /// The clipboard's text, if it holds some.
    pub fn read() -> Option<String> {
        if !open(null_mut()) {
            return None;
        }
        // SAFETY: the clipboard is open; the handle is locked while read, within its size.
        let text = unsafe {
            let handle = GetClipboardData(CF_UNICODETEXT);
            let data = if handle.is_null() { null_mut() } else { GlobalLock(handle) };
            if data.is_null() {
                None
            } else {
                let units = std::slice::from_raw_parts(data as *const u16, GlobalSize(handle) / 2);
                let end = units.iter().position(|&unit| unit == 0).unwrap_or(units.len());
                let text = String::from_utf16_lossy(&units[..end]);
                GlobalUnlock(handle);
                Some(text)
            }
        };
        // SAFETY: opened above.
        unsafe { CloseClipboard() };
        text
    }

    /// Puts `text` on the clipboard. Setting data needs an owner window; a message-only
    /// one lives just for this, so no window has to answer clipboard messages after.
    pub fn write(text: &str) {
        let wide: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
        let class: Vec<u16> = "STATIC".encode_utf16().chain(Some(0)).collect();
        // SAFETY: plain Win32 calls; the memory handle goes to the clipboard on success and is
        // freed otherwise; the window is destroyed on this thread, which made it.
        unsafe {
            let window = CreateWindowExW(
                0,
                class.as_ptr(),
                null_mut(),
                0,
                0,
                0,
                0,
                0,
                HWND_MESSAGE,
                null_mut(),
                null_mut(),
                null_mut(),
            );
            if window.is_null() {
                return;
            }
            if open(window) {
                EmptyClipboard();
                let memory = GlobalAlloc(GMEM_MOVEABLE, wide.len() * 2);
                let data = if memory.is_null() { null_mut() } else { GlobalLock(memory) };
                if !data.is_null() {
                    std::ptr::copy_nonoverlapping(wide.as_ptr(), data.cast::<u16>(), wide.len());
                    GlobalUnlock(memory);
                    if SetClipboardData(CF_UNICODETEXT, memory).is_null() {
                        GlobalFree(memory);
                    }
                }
                CloseClipboard();
            }
            DestroyWindow(window);
        }
    }
}

/// Puts `text` on the host's clipboard.
pub fn copy(text: &str) {
    host::write(text);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Uses the real clipboard, so it runs on demand: `cargo test -p virtualmachine-vm -- --ignored`.
    #[test]
    #[ignore]
    fn host_clipboard_round_trip() {
        let saved = host::read();
        let before = host::sequence();
        copy("VirtualMachine clipboard test é\r\nline 2");
        assert_ne!(host::sequence(), before);
        assert_eq!(host::read().as_deref(), Some("VirtualMachine clipboard test é\r\nline 2"));
        if let Some(text) = saved {
            copy(&text);
        }
    }
}
