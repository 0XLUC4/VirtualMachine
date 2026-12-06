//! Where the files a machine loads live: SeaBIOS, its video BIOS, OVMF and the 3D renderer's
//! libraries (see `firmware/README.md`).

use std::io;
use std::path::PathBuf;

/// The folders searched, in order: `VIRTUALMACHINE_FIRMWARE`, `firmware` next to the program,
/// then the source tree's (development runs). On Windows the program also carries the files
/// itself (a release is one .exe) and unpacks them when none of these has them.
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
    folders()
        .into_iter()
        .map(|folder| folder.join(name))
        .find(|path| path.is_file())
        .or_else(|| embedded::unpacked(name))
}

#[cfg(windows)]
mod embedded {
    use std::path::{Path, PathBuf};
    use std::sync::OnceLock;

    macro_rules! files {
        ($($name:literal),* $(,)?) => {
            &[$(($name, include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/../firmware/", $name)))),*]
        };
    }

    /// Everything in `firmware/`, licenses included: the DLLs must be files to be loaded.
    const FILES: &[(&str, &[u8])] = files![
        "bios-256k.bin",
        "vgabios-bochs-display.bin",
        "vgabios-stdvga.bin",
        "edk2-x86_64-code.fd",
        "edk2-i386-vars.fd",
        "libvirglrenderer-1.dll",
        "libepoxy-0.dll",
        "libgcc_s_seh-1.dll",
        "libwinpthread-1.dll",
        "README.md",
        "licenses/LGPL-3.0.txt",
        "licenses/GPL-3.0.txt",
        "licenses/GCC-exception-3.1.txt",
        "licenses/edk2.txt",
        "licenses/libepoxy.txt",
        "licenses/virglrenderer.txt",
        "licenses/winpthreads.txt",
    ];

    /// `%LOCALAPPDATA%\VirtualMachine\firmware`, filled once per run; a file is rewritten when
    /// its size differs, so an update replaces older firmware.
    fn folder() -> Option<&'static Path> {
        static FOLDER: OnceLock<Option<PathBuf>> = OnceLock::new();
        FOLDER
            .get_or_init(|| {
                let folder = PathBuf::from(std::env::var_os("LOCALAPPDATA")?)
                    .join("VirtualMachine")
                    .join("firmware");
                for (name, bytes) in FILES {
                    let path = folder.join(name);
                    let current = std::fs::metadata(&path).map(|meta| meta.len()).ok();
                    if current != Some(bytes.len() as u64) {
                        std::fs::create_dir_all(path.parent()?).ok()?;
                        std::fs::write(&path, bytes).ok()?;
                    }
                }
                Some(folder)
            })
            .as_deref()
    }

    pub fn unpacked(name: &str) -> Option<PathBuf> {
        Some(folder()?.join(name)).filter(|path| path.is_file())
    }
}

#[cfg(not(windows))]
mod embedded {
    pub fn unpacked(_: &str) -> Option<std::path::PathBuf> {
        None
    }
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
/// SeaVGABIOS for the standard VGA card: legacy VGA modes and VBE.
pub const VGA_BIOS: &str = "vgabios-stdvga.bin";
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

    #[cfg(windows)]
    #[test]
    fn unpacks_the_files_it_carries() {
        let bios = embedded::unpacked(BIOS).expect("unpacked");
        assert_eq!(std::fs::read(bios).unwrap().len(), 256 << 10);
        assert!(embedded::unpacked(VIRGL).is_some());
    }
}
