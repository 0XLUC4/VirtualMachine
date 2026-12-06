# VirtualMachine

Virtual machines in a native Rust window (GPUI), on EngineVM: the app's own engine
(`engine/`), a virtual machine monitor on the Windows Hypervisor Platform with its own devices.

Releases for Windows, Linux and macOS are built by `.github/workflows/release.yml` (push a
`v*` tag, or run the workflow by hand). Machines run on Windows only for now: the Linux and
macOS builds are the manager (create, set up, snapshot machines), and Start says so.

## Requirements

- Windows 11 with "Windows Hypervisor Platform" enabled in Windows features.
- Nothing else: the firmware and libraries machines need (`firmware/`, see
  `firmware/README.md`) are built into `VirtualMachine.exe`, which unpacks them to
  `%LOCALAPPDATA%\VirtualMachine\firmware` on first use. Releases are one file per system:
  `.exe` (Windows), `.AppImage` (Linux), `.dmg` (macOS).

## Run

```sh
cargo run --release
cargo test
```

## EngineVM

Each machine runs in its own window, as VirtualBoxVM: the same program started as
`virtualmachine --machine`, one process per machine (see `engine/ROADMAP.md`):

```sh
cargo run -- --machine --name Test --memory 4096 --cpus 4 --disk disk.qcow2 --cdrom ubuntu.iso
cargo run -p virtualmachine-engine --example screenshot -- screen.bmp
```

It runs several processors, a USB tablet (no mouse capture needed), SATA (AHCI) or IDE
disks on qcow2 images, an Intel PRO/1000 card behind a built-in NAT, Intel HD Audio,
VirtIO-GPU (3D through virglrenderer), a Bochs display or a standard VGA card (text mode and
VGA graphics for DOS, old Windows, TempleOS), and RAM above 4 GB. The "Legacy" system type
picks the VGA card and IDE. Machines set to UEFI boot OVMF (`--uefi --vars vars.fd`) with an
HPET and a TPM 2.0; Windows Setup is still to be tried there.

Settings follow VirtualBox's classic dialog: a description, boot order (automatic, optical
or disk first), USB tablet or PS/2 mouse, a new disk (dynamically allocated or fixed size)
or an existing qcow2/raw image, a second hard disk, the network card's MAC address and
cable, NAT port forwarding (host IP and port to a guest port, TCP or UDP), and COM1 to a
log file (`serial.log`). On the command line: `--disk2`, `--boot auto|cdrom|disk`,
`--pointing tablet|ps2`, `--mac`, `--cable-disconnected`,
`--forward tcp:127.0.0.1:2222:22` (repeatable), `--serial FILE`.

The window has VirtualBox's menus and host key (Right Ctrl): pause, reset, ACPI shutdown,
screenshots, full screen, scaling, resolution, disc changes, mouse capture. SeaBIOS, its
video BIOS, OVMF and virglrenderer come from `firmware/` (`VIRTUALMACHINE_FIRMWARE` to point
elsewhere).

## How it works

- Each machine is a folder in the default machine folder, `~/VirtualMachine VMs` unless
  changed in Preferences (title bar): `machine.json`, `disk.qcow2`, `vars.fd` (UEFI
  variables, a raw copy of OVMF's template made at the first start; `vars.qcow2` from
  earlier versions keeps working), `machine.log`, and `run.json` while running. Machines
  elsewhere (an earlier folder, another drive) are listed again with "Add existing
  machine" (pick its `machine.json`). `settings.json` stays in `~/VirtualMachine VMs`.
- Machines run detached: they keep running when VirtualMachine closes and are found again at
  the next start through their process.
- A thread polls each running machine once a second (CPU, memory); a machine runs while its
  process lives. Pause, reset and shutdown are in the machine's window; the manager starts
  and powers off.
- Disks are made, grown and snapshotted by the engine's qcow2 code (`engine/src/qcow2.rs`),
  without qemu-img. Snapshots are internal qcow2 snapshots of the disk, taken, restored and
  deleted while the machine is off.
