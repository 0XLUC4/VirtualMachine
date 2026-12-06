//! VirtualMachine's own virtual machine monitor.
//!
//! The processor runs on the Windows Hypervisor Platform (WHPX) at native speed. This crate
//! supplies everything around it: guest memory, the devices a PC has, and the loop that
//! answers the processor when it touches them. Instructions that touch devices are decoded
//! by Windows' own emulator (`WinHvEmulation.dll`), so no x86 decoder lives here.
//!
//! See `ROADMAP.md` for the road to installing Windows 11.
//!
//! Disk images and the firmware lookup build everywhere: the manager makes and snapshots
//! disks on every system, while machines run on Windows only.

pub mod firmware;
pub mod qcow2;
pub mod storage;

#[cfg(windows)]
pub mod acpi;
#[cfg(windows)]
pub mod bus;
#[cfg(windows)]
pub mod devices;
#[cfg(windows)]
mod emulator;
#[cfg(windows)]
mod error;
#[cfg(windows)]
mod kick;
#[cfg(windows)]
pub mod memory;
#[cfg(windows)]
pub mod net;
#[cfg(windows)]
pub mod stats;
#[cfg(windows)]
pub mod vm;
#[cfg(windows)]
mod whp;

#[cfg(windows)]
pub use bus::{Bus, Device};
#[cfg(windows)]
pub use error::{Error, Result};
#[cfg(windows)]
pub use kick::{Canceller, Doorbell};
#[cfg(windows)]
pub use vm::{Platform, Stop, Vm};
#[cfg(windows)]
pub use whp::available;
