//! Where the files a machine loads live: SeaBIOS, its video BIOS, OVMF and the 3D renderer's
//! libraries (see `firmware/README.md`).

use std::io;
use std::path::PathBuf;

/// The folders searched, in order: `VIRTUALMACHINE_FIRMWARE`, `firmware` next to the program
/// (releases), then the source tree's (development runs).
fn folders() -> Vec<PathBuf> {
    let from_env = std::env::var_os("VIRTUALMACHINE_FIRMWARE").map(PathBuf::from);
    let next_to_exe = std::env::current_exe()
        .ok()
        .and_then(|exe| Some(exe.parent()?.join("firmware")));
    let source_tree = PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../firmware"));
    from_env.into_iter().chain(next_to_exe).chain([source_tree]).collect()
}

/// The first copy of `name` found.
pub fn path(name: &str) -> Option<PathBuf> {
    folders().into_iter().map(|folder| folder.join(name)).find(|path| path.is_file())
}

pub fn read(name: &str) -> io::Result<Vec<u8>> {
    let path = path(name).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            format!("{name} not found: keep the firmware folder next to the program, or set VIRTUALMACHINE_FIRMWARE"),
        )
    })?;
    std::fs::read(&path).map_err(|err| io::Error::new(err.kind(), format!("cannot read {}: {err}", path.display())))
}

/// SeaBIOS, for BIOS machines.
pub const BIOS: &str = "bios-256k.bin";
/// SeaVGABIOS for the bochs-display card.
pub const VIDEO_BIOS: &str = "vgabios-bochs-display.bin";
/// OVMF's code, for UEFI machines.
pub const UEFI_CODE: &str = "edk2-x86_64-code.fd";
/// The empty UEFI variable store each UEFI machine starts from.
pub const UEFI_VARS: &str = "edk2-i386-vars.fd";
/// virglrenderer, for 3D acceleration.
pub const VIRGL: &str = "libvirglrenderer-1.dll";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_source_tree_firmware() {
        assert!(path(BIOS).is_some());
        assert!(path("no-such-file.bin").is_none());
    }
}
