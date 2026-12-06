# virtualmachine-engine: the road to installing Windows 11

The processor runs on WHPX; everything else is ours. Each step ends with something that
boots further, checked by a test or by the `seabios` example
(`cargo run -p virtualmachine-engine --example seabios`), whose last lines list the ports and device
memory the guest touched that nothing answers yet.

WHPX maps a process's memory into one partition only: each machine runs in its own process.

## 1. Core (done)

- Partition, memory with the VGA hole, run loop, cancel from another thread.
- Several processors, one host thread each. Hyper-V emulates the local APICs (timers, IPIs,
  INIT/SIPI startup), so they cost no exits; the I/O APIC sends them messages through
  `WHvRequestInterrupt`, the 8259s reach the first processor as external interrupt events.
  Ubuntu boots on 4 processors in about a minute.
- Windows' instruction emulator for I/O and device memory, string and `rep` forms included.
- Debug console (0x402), CMOS and clock (0x70), port 0x92, PCI configuration (0xCF8) with the
  i440FX host bridge and PIIX3.
- SeaBIOS runs its whole POST and reaches "Press ESC for boot menu".
- `VIRTUALMACHINE_STATS=1` prints, every 5 s on stderr, exits per second by reason, port and
  device page with their handling time, and timed costs (bus lock waits, GPU commands,
  readbacks, fence waits): see `stats.rs`. The `bench` example measures a live Ubuntu
  desktop at 1920x1080 (boot time, disc, qcow2 and NAT throughput, overview and terminal
  frame rates). On an idle desktop the machine takes 1000-3000 exits a second.

## 2. Time and interrupts (done)

- 8259 PIC pair (0x20, 0xA0) with ELCR, 8254 PIT (0x40-0x43) with port 0x61, on the host clock.
- 8259 interrupts injected as external interrupt events, after an interrupt window exit or
  into a processor idling in HLT.
- Hyper-V idles halted processors; a helper thread brings the first one back at each timer
  deadline and on stop.
- SeaBIOS calibrates the CPU clock, times out its boot menu and reports "No bootable device".

## 3. Platform description

Done:
- fw_cfg (0x510): memory map (e820), processor count, boot menu, files.
- ACPI tables written by VirtualMachine and placed by the firmware's table loader: RSDP, RSDT, FADT,
  FACS, MADT, DSDT (AML: PCI root, ISA bridge, keyboard, mouse, clock, S5).
- PIIX4 power management at 0x600: PM1 registers, ACPI timer, power-off request.
- PS/2 controller 8042 with keyboard (IRQ 1) and mouse (IRQ 12); input from other threads
  wakes the machine through a doorbell.
- SeaBIOS uses all of it; Escape at "Press ESC for boot menu" opens the menu (tested).
- I/O APIC emulated by VirtualMachine, local APICs by Hyper-V; every ISA line goes to both the 8259s
  and the I/O APIC.
- Power off (ACPI S5) and reset (0xCF9, 8042 command 0xFE, port 0x92) stop the run with
  `Stop::PowerOff` and `Stop::Reset`.
- Windows' timer tick set to 1 ms while a machine exists: waits were rounded to 15.6 ms.

- HPET at 0xFED00000 (ACPI HPET table and PNP0103 device): 100 MHz counter, three timers,
  legacy replacement or I/O APIC routes, 32 and 64-bit comparators.

Left:
- DSDT resources: interrupt routing `_PRT` with link devices, device `_CRS`,
  level-triggered lines (Windows routes PCI interrupts through `_PRT`).
- Sub-millisecond timers (high-resolution waitable timers) for 1000 Hz guests.

## 4. Screen and input in the VirtualMachine window

Done:
- PCI BARs (sizing, placement, expansion ROMs); BARs backed by host memory are mapped into
  the partition wherever firmware puts them, so video memory costs no exits.
- bochs-display card (1234:1111): 64 MB framebuffer, DISPI registers, an EDID with the chosen
  native resolution, SeaVGABIOS as its ROM.
- `virtualmachine-vm` (crate `vm/`): one window per machine, as VirtualBoxVM. Runs the machine on a
  thread, shows its screen at 60 frames a second, sends the keyboard (scan code set 1),
  Ctrl+Alt+Del, Reset (the machine is rebuilt in the same process), Power off.
- Mouse: a PS/2 IntelliMouse (wheel) and VMware's absolute mouse (backdoor port 0x5658).
  Recent Linux kernels use the latter only on a real VMware hypervisor, so guests run the
  relative mouse: the window captures it on click, as VirtualBox without guest additions,
  and Right Ctrl (the host key) releases it.
- Digits and symbols type the character the host typed (Shift and AltGr lifted as needed),
  so an AZERTY host types right into a US-layout guest.
- Machine window: menus (pause, reset, ACPI shutdown through the power button, power off,
  screenshot, full screen, scale to fit or actual size, monitor resolution through EDID,
  insert and eject the disc while running, Ctrl+Alt+Del and Ctrl+Alt+Fn), host-key
  shortcuts as in VirtualBox (Right Ctrl + F, P, R, H, E, Q, C, Delete).
- The VirtualMachine app runs a machine on this engine when its engine setting says so.

- Seamless mouse: a USB tablet behind a UHCI controller (PIIX3 01.2), which Linux and
  Windows drive without extra drivers ("Mouse integrated").
- virtio-vga (`devices/virtio/gpu.rs`, slot 2, the default for Linux machines): one VGA-class
  function holding bochs-display (framebuffer, DISPI, EDID; its video BIOS renamed to the
  card's IDs) and a virtio GPU (2D: display info, EDID, resources, backing, scanout,
  transfers, flushes with damage, cursor queue). Firmware draws on the bochs side, Linux's
  virtio_gpu takes over (one DRM card, firmware framebuffer removed); OVMF uses the bochs
  side through QemuVideoDxe. Two separate cards would give Linux two monitors.
- The guest's pointer image becomes the host cursor over the screen (a subclassed window
  procedure answers WM_SETCURSOR): the pointer moves with no guest round trip.
- The guest display follows the window (View > Auto-resize guest display, Right Ctrl+G) or
  the View menu's resolutions, live: a display configuration event, and GNOME switches in
  about 200 ms. The window redraws when the guest flushes, copying only the damage.
- Tested on the Ubuntu 26.04 live desktop (`gpu` example): virtio_gpu binds, the desktop
  and the cursor plane come through it, 1024x768 to 1280x800 and back while running; the
  window side costs about 1 ms per new 1024x768 picture (mutter flips buffers, so each
  flush is a full frame).
- 3D (virgl, `devices/virtio/virgl.rs`): `libvirglrenderer-1.dll` loaded at run time from the
  firmware folder (`firmware/`, with libepoxy and the GCC runtime it imports),
  WGL contexts on a hidden window, every call on one renderer thread. Capsets, contexts,
  3D resources, transfers, command streams; fenced requests are answered once the host GPU
  passes their fence. A shown 3D resource is read back at each page flip into host memory,
  on the renderer thread after the frame's work (the processor does not wait), and the
  window sees the new picture once it is there: the window's path is the 2D one. `virtualmachine --machine --3d`, Settings > Display > Enable
  3D acceleration; 2D when the library is missing or fails to start.
- Tested on the Ubuntu 26.04 live desktop (`virgl` example): the guest's GL renderer is
  "virgl (NVIDIA GeForce RTX 5080)" instead of llvmpipe; GNOME's overview animates at 50-60
  frames a second (2 to 6 frames for the whole animation in 2D); a scrolling terminal stays
  at about 25 either way. At 1920x1080 (`bench` example) the overview went from 14-36 to
  48-61 frames a second once the readback left the processor's thread.
- Standard VGA (`devices/vga.rs`, QEMU's `-vga std`: 1234:1111, VGA class, SeaVGABIOS's
  `vgabios-stdvga.bin`): VGA ports 0x3B0-0x3DF (sequencer, graphics controller with its
  read and write modes, latches, attribute controller, DAC, CRTC), the 0xA0000 window
  (planar, odd/even text, chain-4), VBE through ports 0x1CE/0x1CF and BAR 2, bochs-display's
  framebuffer and EDID. Planes are interleaved in video memory as in QEMU, so chain-4 and
  VBE banked windows are mapped as memory (no exits); planar and text accesses exit. The
  window draws text (9-dot font from plane 2, cursor, blink), 16-colour planar, CGA,
  256-colour and VBE 8/15/16/24/32-bit modes. TempleOS boots to its desktop in mode 12h at
  its 30 frames a second and installs to an IDE disk; Ubuntu runs through VBE and
  bochs-drm. "Legacy" machines (Settings > General) get it with IDE.

Left:
- Physical scan codes from the host, for guests with a non-US layout.
- bochs-display: it is still compared whole at 60 Hz (cheap: about 0.2 ms a frame).
- Standard VGA: no 4-bit VBE modes, split screen (line compare), horizontal panning or
  Hercules graphics; a planar frame costs one exit per byte written (TempleOS keeps up).
- virtio-gpu: the pointer image is not scaled with the picture; a Windows driver (viogpudo)
  is untried; no blob resources.
- virgl: the scanout is read back with glReadPixels on the renderer thread (about 3.5 ms a
  1920x1080 flip, mostly waiting for the host GPU to finish the frame: a pixel buffer
  object read in the same job measured no faster; sharing the texture with the window
  would avoid the copy); no context_init (per-context fences),
  no Venus (Vulkan); the GStreamer plugin scanner's video probe makes virglrenderer log
  errors.

## 5. Disks

Done:
- PIIX3 IDE in legacy mode (0x1F0/IRQ 14, 0x170/IRQ 15), PIO: ATA disks (IDENTIFY,
  LBA28/48, READ/WRITE and their MULTIPLE forms, FLUSH) and an ATAPI DVD drive (INQUIRY,
  READ CAPACITY, READ(10/12), TOC, sense, configuration, events, mode pages).
- Raw images; fw_cfg boot order puts the CD first.
- Tested: SeaBIOS boots a disk (its boot sector reads through INT 13h) and an El Torito CD.
- DSDT: the PCI root bridge's resources (`_CRS`); without them Linux would not enable the
  IDE controller.
- Bus master DMA (multiword DMA 2) for disks and the DVD drive.
- qcow2 images (copy on write, refcounts; snapshots made by qemu-img stay intact), so
  machines made by the app work as they are. The engine also makes them (`qcow2::create`,
  64 KiB clusters, version 3), grows them (the L1 table moves when it outgrows its
  clusters) and takes, applies and deletes disk-only internal snapshots, all checked
  against `qemu-img check`: the app no longer needs qemu-img.
- RAM above 4 GB.
- `virtualmachine --machine --cdrom ubuntu.iso`: Ubuntu 26.04 boots to its live desktop and
  installer, keyboard, mouse and network working.
- AHCI (ICH9, 8086:2922, slot 4, ABAR in BAR 5, INTx): six ports, SATA disks and an ATAPI
  DVD drive sharing IDE's ATA/ATAPI code (`ata.rs`); a command runs whole on its PxCI
  write. SeaBIOS boots a disk and a CD from it (AHCI boot order paths); Ubuntu's live ISO
  boots from the AHCI DVD and sees the qcow2 disk (UDMA/133). VirtualMachine machines use it
  by default; Settings > Storage > Controller picks IDE for systems without an AHCI driver
  (`--storage ide`). READ NATIVE MAX ADDRESS EXT, which TempleOS sizes disks with.

Left:
- AHCI: NCQ, MSI; checked with OVMF and Windows' storahci.

## 6. UEFI

Done:
- OVMF (`firmware/edk2-x86_64-code.fd`, the build QEMU ships) on the i440FX board, which it
  supports as well as Q35: code mapped read-only below 4 GB, variables in a CFI flash chip
  (`pflash.rs`) right below, written through to the machine's `vars.fd` (raw, a copy of the
  template made at the first start; `vars.qcow2` from earlier versions still works).
  `virtualmachine --machine --uefi --vars vars.fd`; the app passes both for machines set to UEFI.
- The PIIX4 power management base comes enabled at 0x600, so OVMF finds its ACPI timer.
- OVMF reaches its shell and boot manager; the bochs-display card works through its
  QemuVideoDxe driver. `cargo run -p virtualmachine-engine --example uefi -- out.bmp 60 disc.iso`.
- Ubuntu 26.04 boots from its ISO through UEFI to its live desktop and installer (AHCI,
  about 5 minutes with 4 processors, GRUB's countdown included). UEFI machines use AHCI:
  OVMF's IDE driver reads ATAPI discs one 16-bit `in` per exit, far too slow for an ISO.

Not done, on purpose:
- Q35 (MCH, ICH9, ECAM, MCFG): OVMF and Windows 11 run on i440FX. OVMF needs Q35 only for
  its SMM build (TSEG), which WHPX cannot run anyway (see Secure Boot below).

## 7. Network (done)

- Intel e1000 (82540EM): EEPROM, PHY, descriptor rings, checksum and TCP segmentation
  offload.
- User-mode NAT as VirtualBox's (10.0.2.0/24): DHCP, DNS, ICMP to the gateway, UDP and TCP
  through host sockets. TCP scales windows when the guest offers to (up to 128 segments in
  flight, what the card's queue and ring hold): a download from the host runs at about
  225 MB/s (`bench` example), 150 without.
- COM1 (16550) for serial consoles.

## 8. Windows 11

Done:
- DSDT processor objects, HPET.
- TPM 2.0, CRB interface at 0xFED40000 (ACPI TPM2 table, MSFT0101 device), on UEFI
  machines, backed by a small software TPM (`devices/tpm/soft.rs`): startup, self test,
  capabilities, one SHA-256 PCR bank (extend, event, read), random numbers, hierarchy
  control. OVMF measures the boot into it (Tcg2 protocol, event log). No keys and no NV:
  creating an endorsement key or BitLocker needs RSA objects and NV storage.

Left:
- Secure Boot: QEMU's `edk2-x86_64-secure-code.fd` requires SMM (Q35 TSEG, SMIs, SMRAM);
  WHPX has no way to enter SMM (only an SMI-IPI trap exit), so it stops at
  "Q35BoardVerification: no TSEG". An OVMF built with SECURE_BOOT_ENABLE and without
  SMM_REQUIRE would run as is (`VIRTUALMACHINE_FIRMWARE`). Windows 11 Setup checks for Secure Boot:
  until then it needs the LabConfig BypassSecureBootCheck registry value.
- PCI interrupt routing (`_PRT`) for Windows.
- Windows Setup from the ISO to the desktop (no Windows ISO tried yet).

## 9. VirtualBox's extras

Done, with no guest additions (stock Linux drivers and agents):
- Virtio over PCI (modern 1.x interface, split virtqueues, INTx, configuration change
  events) in `devices/virtio/`.
- Shared folder: virtio-9p in slot 6, a 9P2000.L server over a host folder, mount tag
  `virtualmachine` (`mount -t 9p -o trans=virtio,version=9p2000.L virtualmachine /mnt`). Confined to the folder:
  `..` stops at its root, host links show as links and are never followed.
- Shared clipboard: virtio-serial in slot 7 with the `com.redhat.spice.0` port; VirtualMachine speaks
  the SPICE agent protocol to the guest's `spice-vdagentd` (UTF-8 text, both ways).
- Tested on the Ubuntu 26.04 live desktop (`shared` example): mount, read, write, rename,
  remove; paste from the host and copy to it.
- Sound: Intel HDA (ICH6) in slot 5 with an output codec (DAC, line-out pin), CORB/RIRB,
  immediate commands, buffer descriptor DMA paced by the host clock from the boot
  processor's loop, position buffer, wall clock, INTx. Host output through cpal (WASAPI
  shared mode, resampled to the device's mix format) in `vm/src/audio.rs`; mute in the
  window's Devices menu. Tested on the Ubuntu 26.04 live disc (`hda` example):
  snd_hda_intel and snd_hda_codec_generic bind, speaker-test plays a clean 440 Hz tone on
  each channel in real time.

Left:
- Sound input (an ADC and pin on the codec), MSI.
- Snapshots of memory and devices (disk-only snapshots are done, see 5).
