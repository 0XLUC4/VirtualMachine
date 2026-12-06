# Firmware and libraries

What EngineVM (`engine/`) loads at run time, unmodified, as separate files. The app
looks for them in `VIRTUALMACHINE_FIRMWARE`, then in `firmware/` next to `VirtualMachine.exe`,
then in this folder (development runs). Release packages ship this folder next to the program.

All files were taken from the QEMU 10.2.0 for Windows installer (qemu.weilnetz.de,
`C:\Program Files\qemu`), which ships prebuilt upstream binaries.

| File | Project, version | License |
|------|------------------|---------|
| `bios-256k.bin` | SeaBIOS `rel-1.17.0` (prebuilt by qemu.org) | LGPL-3.0-only (`licenses/LGPL-3.0.txt`, `licenses/GPL-3.0.txt`) |
| `vgabios-bochs-display.bin` | SeaVGABIOS `rel-1.17.0`, bochs-display build | LGPL-3.0-only |
| `vgabios-stdvga.bin` | SeaVGABIOS `rel-1.17.0`, standard VGA build (QEMU's `-vga std`) | LGPL-3.0-only |
| `edk2-x86_64-code.fd` | edk2 OVMF (x86_64), as built by QEMU 10.2.0 | BSD-2-Clause-Patent and bundled components (`licenses/edk2.txt`) |
| `edk2-i386-vars.fd` | edk2 OVMF variable store template | BSD-2-Clause-Patent (`licenses/edk2.txt`) |
| `libvirglrenderer-1.dll` | virglrenderer (MSYS2 build) | MIT (`licenses/virglrenderer.txt`) |
| `libepoxy-0.dll` | libepoxy 1.5.10 (MSYS2 build) | MIT (`licenses/libepoxy.txt`) |
| `libgcc_s_seh-1.dll` | GCC 15 runtime (MSYS2), imported by virglrenderer | GPL-3.0 with the GCC Runtime Library Exception 3.1 (`licenses/GPL-3.0.txt`, `licenses/GCC-exception-3.1.txt`) |
| `libwinpthread-1.dll` | mingw-w64 winpthreads, imported by virglrenderer and libgcc | MIT and BSD-3-Clause (`licenses/winpthreads.txt`) |

Sources:

- SeaBIOS: https://www.seabios.org, tag `rel-1.17.0` (QEMU's `roms/seabios`).
- edk2: https://github.com/tianocore/edk2 (QEMU's `roms/edk2` submodule for 10.2.0).
- virglrenderer: https://gitlab.freedesktop.org/virgl/virglrenderer
- libepoxy: https://github.com/anholt/libepoxy
- GCC and mingw-w64: https://gcc.gnu.org, https://www.mingw-w64.org (MSYS2 packages
  `mingw-w64-x86_64-gcc-libs`, `mingw-w64-x86_64-winpthreads`).

The LGPL and GPL components are distributed as-is, unmodified; their sources are available
at the addresses above, and on request.

`edk2-i386-vars.fd` is the empty variable store: each UEFI machine gets a raw copy of it
(`vars.fd` in its folder) at its first start.
