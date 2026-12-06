//! The SPICE agent protocol, as `spice-vdagentd` speaks it on the `com.redhat.spice.0` port:
//! VirtualMachine plays the SPICE client's side, for the clipboard only (UTF-8 text, on demand).
//!
//! The stream is made of chunks (port, size, data); a message (protocol, type, opaque, size,
//! data) spans one or more chunks of the same port.

use std::sync::mpsc::Sender;

const CLIENT_PORT: u32 = 1;
const PROTOCOL: u32 = 1;
const CHUNK_HEADER: usize = 8;
const MESSAGE_HEADER: usize = 20;
/// The largest chunk the agent accepts.
const MAX_CHUNK: usize = 2048;
/// Larger clipboards are dropped rather than buffered.
const MAX_MESSAGE: usize = 64 << 20;

const CLIPBOARD: u32 = 4;
const ANNOUNCE_CAPABILITIES: u32 = 6;
const CLIPBOARD_GRAB: u32 = 7;
const CLIPBOARD_REQUEST: u32 = 8;
const CAP_CLIPBOARD_BY_DEMAND: u32 = 5;
const UTF8_TEXT: u32 = 1;

/// What the guest's clipboard did, for the host to act on.
#[derive(Debug, PartialEq, Eq)]
pub enum ClipboardEvent {
    /// The guest copied text: ask for it with `request` to get `Text`.
    Grab,
    /// A guest application pastes: answer with the host's text.
    Request,
    /// The guest's text, as asked.
    Text(String),
}

/// VirtualMachine's end of the agent protocol.
pub struct Agent {
    events: Sender<ClipboardEvent>,
    /// Stream bytes not yet a whole chunk.
    input: Vec<u8>,
    /// The message being gathered from chunks.
    message: Vec<u8>,
}

fn u32_at(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
}

/// A message in chunks, ready for the port.
fn encode(kind: u32, data: &[u8]) -> Vec<u8> {
    let mut message = Vec::with_capacity(MESSAGE_HEADER + data.len());
    message.extend(PROTOCOL.to_le_bytes());
    message.extend(kind.to_le_bytes());
    message.extend(0u64.to_le_bytes());
    message.extend((data.len() as u32).to_le_bytes());
    message.extend(data);
    let mut stream = Vec::with_capacity(message.len() + message.len() / MAX_CHUNK * CHUNK_HEADER + CHUNK_HEADER);
    for chunk in message.chunks(MAX_CHUNK) {
        stream.extend(CLIENT_PORT.to_le_bytes());
        stream.extend((chunk.len() as u32).to_le_bytes());
        stream.extend(chunk);
    }
    stream
}

impl Agent {
    pub fn new(events: Sender<ClipboardEvent>) -> Self {
        Self {
            events,
            input: Vec::new(),
            message: Vec::new(),
        }
    }

    /// The guest opened the port: tell it what VirtualMachine does, and ask what it does.
    pub fn opened(&mut self) -> Vec<u8> {
        self.input.clear();
        self.message.clear();
        Self::capabilities(true)
    }

    fn capabilities(request: bool) -> Vec<u8> {
        let mut data = u32::from(request).to_le_bytes().to_vec();
        data.extend((1u32 << CAP_CLIPBOARD_BY_DEMAND).to_le_bytes());
        encode(ANNOUNCE_CAPABILITIES, &data)
    }

    /// The host has new text: the guest may ask for it.
    pub fn grab() -> Vec<u8> {
        encode(CLIPBOARD_GRAB, &UTF8_TEXT.to_le_bytes())
    }

    /// Asks the guest for the text it grabbed.
    pub fn request() -> Vec<u8> {
        encode(CLIPBOARD_REQUEST, &UTF8_TEXT.to_le_bytes())
    }

    /// The host's text, as the guest asked.
    pub fn text(text: &str) -> Vec<u8> {
        let mut data = UTF8_TEXT.to_le_bytes().to_vec();
        data.extend(text.as_bytes());
        encode(CLIPBOARD, &data)
    }

    /// Bytes from the guest; returns bytes to send back.
    pub fn received(&mut self, bytes: &[u8]) -> Vec<u8> {
        self.input.extend_from_slice(bytes);
        let mut reply = Vec::new();
        while let Some(size) = u32_at(&self.input, 4) {
            let size = size as usize;
            if size > MAX_CHUNK * 64 {
                // Not the agent's stream: start over.
                self.input.clear();
                self.message.clear();
                break;
            }
            if self.input.len() < CHUNK_HEADER + size {
                break;
            }
            let chunk: Vec<u8> = self.input.drain(..CHUNK_HEADER + size).skip(CHUNK_HEADER).collect();
            self.message.extend(chunk);
            let Some(length) = u32_at(&self.message, 16) else {
                continue;
            };
            let total = MESSAGE_HEADER + length as usize;
            if total > MAX_MESSAGE {
                self.message.clear();
                continue;
            }
            if self.message.len() >= total {
                let message = std::mem::take(&mut self.message);
                reply.extend(self.dispatch(&message[..total]));
            }
        }
        reply
    }

    fn dispatch(&mut self, message: &[u8]) -> Vec<u8> {
        let kind = u32_at(message, 4).unwrap_or(0);
        let data = &message[MESSAGE_HEADER..];
        let send = |event| {
            self.events.send(event).ok();
        };
        match kind {
            ANNOUNCE_CAPABILITIES if u32_at(data, 0).unwrap_or(0) != 0 => return Self::capabilities(false),
            CLIPBOARD_GRAB => {
                let mut types = data.as_chunks::<4>().0.iter().map(|bytes| u32::from_le_bytes(*bytes));
                if types.any(|kind| kind == UTF8_TEXT) {
                    send(ClipboardEvent::Grab);
                }
            }
            CLIPBOARD_REQUEST if u32_at(data, 0) == Some(UTF8_TEXT) => send(ClipboardEvent::Request),
            CLIPBOARD if u32_at(data, 0) == Some(UTF8_TEXT) => {
                let text = String::from_utf8_lossy(&data[4..]);
                send(ClipboardEvent::Text(text.trim_end_matches('\0').to_owned()));
            }
            // A release, or what a clipboard does not need.
            _ => {}
        }
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    /// A message as the guest's agent sends it, split into chunks of `chunk` bytes.
    fn from_guest(kind: u32, data: &[u8], chunk: usize) -> Vec<u8> {
        let mut message = PROTOCOL.to_le_bytes().to_vec();
        message.extend(kind.to_le_bytes());
        message.extend(0u64.to_le_bytes());
        message.extend((data.len() as u32).to_le_bytes());
        message.extend(data);
        message
            .chunks(chunk)
            .flat_map(|part| {
                let mut bytes = CLIENT_PORT.to_le_bytes().to_vec();
                bytes.extend((part.len() as u32).to_le_bytes());
                bytes.extend(part);
                bytes
            })
            .collect()
    }

    #[test]
    fn answers_capabilities_and_reports_clipboard_events() {
        let (sender, events) = mpsc::channel();
        let mut agent = Agent::new(sender);
        let reply = agent.received(&from_guest(ANNOUNCE_CAPABILITIES, &[1, 0, 0, 0, 0xFF, 0, 0, 0], 64));
        assert_eq!(u32_at(&reply, 8 + 4), Some(ANNOUNCE_CAPABILITIES));
        assert_eq!(u32_at(&reply, 8 + 20), Some(0));
        assert_eq!(u32_at(&reply, 8 + 24), Some(1 << CAP_CLIPBOARD_BY_DEMAND));

        agent.received(&from_guest(CLIPBOARD_GRAB, &UTF8_TEXT.to_le_bytes(), 64));
        assert_eq!(events.try_recv(), Ok(ClipboardEvent::Grab));
        agent.received(&from_guest(CLIPBOARD_REQUEST, &UTF8_TEXT.to_le_bytes(), 64));
        assert_eq!(events.try_recv(), Ok(ClipboardEvent::Request));

        // A long text in small chunks, fed a few bytes at a time.
        let text = "héllo ".repeat(1000);
        let mut data = UTF8_TEXT.to_le_bytes().to_vec();
        data.extend(text.as_bytes());
        for piece in from_guest(CLIPBOARD, &data, 2048).chunks(333) {
            agent.received(piece);
        }
        assert_eq!(events.try_recv(), Ok(ClipboardEvent::Text(text)));
    }

    #[test]
    fn long_messages_go_out_in_chunks() {
        let stream = Agent::text(&"x".repeat(5000));
        let mut at = 0;
        let mut payload = Vec::new();
        while at < stream.len() {
            assert_eq!(u32_at(&stream, at), Some(CLIENT_PORT));
            let size = u32_at(&stream, at + 4).unwrap() as usize;
            assert!(size <= MAX_CHUNK);
            payload.extend(&stream[at + 8..at + 8 + size]);
            at += 8 + size;
        }
        assert_eq!(u32_at(&payload, 16), Some(5004));
        assert_eq!(payload.len(), MESSAGE_HEADER + 5004);
    }
}
