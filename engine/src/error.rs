use std::fmt;

#[derive(Debug)]
pub enum Error {
    /// A Windows Hypervisor Platform call failed.
    Hypervisor { call: &'static str, code: i32 },
    /// The instruction emulator could not complete an access.
    Emulation { what: &'static str, rip: u64 },
    /// The processor stopped for a reason the monitor does not handle yet.
    UnhandledExit { reason: i32, rip: u64 },
    /// The machine was set up wrong.
    Config(String),
}

pub type Result<T> = std::result::Result<T, Error>;

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Hypervisor { call, code } => write!(f, "{call} failed: HRESULT 0x{code:08X}"),
            Error::Emulation { what, rip } => write!(f, "cannot emulate {what} at RIP 0x{rip:X}"),
            Error::UnhandledExit { reason, rip } => {
                write!(f, "unhandled processor exit {reason} at RIP 0x{rip:X}")
            }
            Error::Config(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for Error {}

pub(crate) fn check(call: &'static str, code: i32) -> Result<()> {
    if code >= 0 {
        Ok(())
    } else {
        Err(Error::Hypervisor { call, code })
    }
}
