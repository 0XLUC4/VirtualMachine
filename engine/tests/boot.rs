//! Guests running for real on the hypervisor. Skipped where WHPX is off.

#![cfg(windows)]

use virtualmachine_engine::devices::{Console, DebugCon};
use virtualmachine_engine::{Stop, Vm};
use std::sync::{Mutex, MutexGuard};

/// One machine per process at a time: WHPX maps a process's memory into one partition.
static ONE_MACHINE: Mutex<()> = Mutex::new(());

const ENTRY: u16 = 0x7C00;

/// Real-mode code printing a string to the debug console, then halting:
///
/// ```text
///         mov si, message
///         mov dx, 0x402
/// next:   lodsb
///         test al, al
///         jz done
///         out dx, al
///         jmp next
/// done:   hlt
/// ```
fn hello_program(message: &str) -> Vec<u8> {
    let text = ENTRY + 15;
    let mut code = vec![0xBE, text as u8, (text >> 8) as u8, 0xBA, 0x02, 0x04];
    code.extend([0xAC, 0x84, 0xC0, 0x74, 0x03, 0xEE, 0xEB, 0xF8, 0xF4]);
    code.extend(message.bytes());
    code.push(0);
    code
}

/// Runs until `done` holds (or `limit` passes), then stops the machine. Hyper-V idles a
/// halted processor itself, so a guest's final HLT does not end the run.
fn run_until(
    vm: &mut Vm,
    limit: std::time::Duration,
    done: impl Fn() -> bool + Send + 'static,
) -> Stop {
    let canceller = vm.canceller();
    std::thread::spawn(move || {
        let started = std::time::Instant::now();
        while !done() && started.elapsed() < limit {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        canceller.cancel();
    });
    vm.run().unwrap()
}

const LIMIT: std::time::Duration = std::time::Duration::from_secs(2);

fn machine_with_console() -> Option<(MutexGuard<'static, ()>, Vm, Console)> {
    let guard = ONE_MACHINE
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    if !virtualmachine_engine::available() {
        eprintln!("skipped: the Windows Hypervisor Platform is off");
        return None;
    }
    let mut vm = Vm::new(16, 1).expect("machine");
    let console = Console::default();
    vm.bus.attach_ports(
        DebugCon::PORT..=DebugCon::PORT,
        DebugCon::new(console.clone()),
    );
    Some((guard, vm, console))
}

#[test]
fn runs_real_mode_code_and_prints() {
    let Some((_guard, mut vm, console)) = machine_with_console() else {
        return;
    };
    vm.memory()
        .load(u64::from(ENTRY), &hello_program("Hello from VirtualMachine"))
        .unwrap();
    vm.set_real_mode_entry(0, 0, ENTRY).unwrap();
    let output = console.clone();
    run_until(&mut vm, LIMIT, move || output.text() == "Hello from VirtualMachine");
    assert_eq!(console.text(), "Hello from VirtualMachine");
}

/// `rep outsb` goes through the instruction emulator, which reads the string from RAM.
#[test]
fn emulates_string_io() {
    let Some((_guard, mut vm, console)) = machine_with_console() else {
        return;
    };
    let message = b"rep outsb works";
    let text = ENTRY + 12;
    // mov si, text; mov cx, len; mov dx, 0x402; rep outsb; hlt
    let mut code = vec![
        0xBE,
        text as u8,
        (text >> 8) as u8,
        0xB9,
        message.len() as u8,
        0x00,
    ];
    code.extend([0xBA, 0x02, 0x04, 0xF3, 0x6E, 0xF4]);
    code.extend(message);
    vm.memory().load(u64::from(ENTRY), &code).unwrap();
    vm.set_real_mode_entry(0, 0, ENTRY).unwrap();
    let output = console.clone();
    run_until(&mut vm, LIMIT, move || output.text() == "rep outsb works");
    assert_eq!(console.text(), "rep outsb works");
}

/// A write to the VGA window reaches the bus, not RAM.
#[test]
fn device_memory_reaches_the_bus() {
    let Some((_guard, mut vm, _)) = machine_with_console() else {
        return;
    };
    // mov ax, 0xA000; mov ds, ax; mov byte [0x10], 0x41; hlt
    let code = [
        0xB8, 0x00, 0xA0, 0x8E, 0xD8, 0xC6, 0x06, 0x10, 0x00, 0x41, 0xF4,
    ];
    vm.memory().load(u64::from(ENTRY), &code).unwrap();
    vm.set_real_mode_entry(0, 0, ENTRY).unwrap();
    run_until(&mut vm, std::time::Duration::from_millis(200), || false);
    assert!(vm.bus.unhandled_mmio.contains(&0xA0010));
}

/// The timer interrupts a halted guest until it counted three; its handler prints `*` each time.
///
/// ```text
///         mov word [0x20], handler      ; vector 8 (IRQ 0)
///         mov word [0x22], 0
///         PIC: ICW1-4 with base 0x08, then mask all but IRQ 0
///         PIT channel 0: mode 2, 1193 ticks (1 ms)
///         xor bx, bx
/// wait:   sti
///         hlt
///         cmp bx, 3
///         jb wait
///         cli
///         hlt
/// handler: inc bx
///         out 0x402, '*'
///         out 0x20, 0x20                ; end of interrupt
///         iret
/// ```
#[test]
fn timer_interrupts_wake_a_halted_guest() {
    if !virtualmachine_engine::available() {
        return;
    }
    let _guard = ONE_MACHINE
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let mut vm = Vm::new(16, 1).unwrap();
    let console = Console::default();
    let _pc = virtualmachine_engine::devices::install_pc(
        &mut vm,
        virtualmachine_engine::devices::PcConfig {
            console: console.clone(),
            ..Default::default()
        },
    )
    .unwrap();
    let handler = ENTRY + 55;
    let mut code = vec![0xC7, 0x06, 0x20, 0x00, handler as u8, (handler >> 8) as u8];
    code.extend([0xC7, 0x06, 0x22, 0x00, 0x00, 0x00]);
    for (value, port) in [
        (0x11, 0x20),
        (0x08, 0x21),
        (0x04, 0x21),
        (0x01, 0x21),
        (0xFE, 0x21),
    ] {
        code.extend([0xB0, value, 0xE6, port]);
    }
    for (value, port) in [(0x34, 0x43), (0xA9, 0x40), (0x04, 0x40)] {
        code.extend([0xB0, value, 0xE6, port]);
    }
    code.extend([
        0x31, 0xDB, 0xFB, 0xF4, 0x83, 0xFB, 0x03, 0x72, 0xF9, 0xFA, 0xF4,
    ]);
    assert_eq!(code.len(), 55);
    code.extend([
        0x43, 0xB0, b'*', 0xBA, 0x02, 0x04, 0xEE, 0xB0, 0x20, 0xE6, 0x20, 0xCF,
    ]);
    vm.memory().load(u64::from(ENTRY), &code).unwrap();
    vm.set_real_mode_entry(0, 0, ENTRY).unwrap();
    let started = std::time::Instant::now();
    let output = console.clone();
    run_until(&mut vm, LIMIT, move || output.text().len() >= 3);
    // At least three; a late wake-up can rightly bring two ticks at once.
    let text = console.text();
    assert!(text.len() >= 3 && text.chars().all(|c| c == '*'), "{text}");
    // Three 1 ms periods, not a busy loop nor a stall.
    assert!(started.elapsed() < std::time::Duration::from_millis(500));
}

/// A canceller stops a guest spinning in a loop that never exits on its own.
#[test]
fn cancel_stops_a_busy_guest() {
    if !virtualmachine_engine::available() {
        return;
    }
    let _guard = ONE_MACHINE
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let mut vm = Vm::new(16, 1).unwrap();
    vm.memory().load(u64::from(ENTRY), &[0xEB, 0xFE]).unwrap(); // jmp $
    vm.set_real_mode_entry(0, 0, ENTRY).unwrap();
    let canceller = vm.canceller();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(50));
        canceller.cancel();
    });
    assert_eq!(vm.run().unwrap(), Stop::Cancelled);
}

const CODE32: u32 = 0x10000;
const IDT: u32 = 0x20000;
const IDT_POINTER: u32 = 0x20800;

/// An interrupt gate for `vector` at `handler`, then the pointer `lidt` loads.
fn install_idt(vm: &mut Vm, vector: u8, handler: u32) {
    let mut gate = Vec::new();
    gate.extend((handler as u16).to_le_bytes());
    gate.extend(0x08u16.to_le_bytes()); // Code segment.
    gate.extend([0x00, 0x8E]); // Present, ring 0, 32-bit interrupt gate.
    gate.extend(((handler >> 16) as u16).to_le_bytes());
    vm.memory()
        .load(u64::from(IDT) + 8 * u64::from(vector), &gate)
        .unwrap();
    let mut pointer = 0x7FFu16.to_le_bytes().to_vec();
    pointer.extend(IDT.to_le_bytes());
    vm.memory().load(u64::from(IDT_POINTER), &pointer).unwrap();
}

/// `mov dword [address], value` in 32-bit code.
fn store(code: &mut Vec<u8>, address: u32, value: u32) {
    code.extend([0xC7, 0x05]);
    code.extend(address.to_le_bytes());
    code.extend(value.to_le_bytes());
}

/// 32-bit protected mode, interrupts through Hyper-V's local APIC: its periodic timer wakes the
/// halted guest three times, the handler prints `!` and signals end of interrupt.
#[test]
fn local_apic_timer_in_protected_mode() {
    if !virtualmachine_engine::available() {
        return;
    }
    let _guard = ONE_MACHINE
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let mut vm = Vm::new(16, 1).unwrap();
    let console = Console::default();
    let _pc = virtualmachine_engine::devices::install_pc(
        &mut vm,
        virtualmachine_engine::devices::PcConfig {
            console: console.clone(),
            ..Default::default()
        },
    )
    .unwrap();
    let mut code = vec![0x0F, 0x01, 0x1D]; // lidt [IDT_POINTER]
    code.extend(IDT_POINTER.to_le_bytes());
    store(&mut code, 0xFEE0_00F0, 0x1FF); // Spurious vector register: APIC on.
    store(&mut code, 0xFEE0_03E0, 0x0B); // Divide by 1.
    store(&mut code, 0xFEE0_0320, 0x2_0040); // Timer: periodic, vector 0x40.
    store(&mut code, 0xFEE0_0380, 1_000_000); // 1 ms.
    // xor ebx, ebx; wait: sti; hlt; cmp ebx, 3; jb wait; cli; hlt
    code.extend([
        0x31, 0xDB, 0xFB, 0xF4, 0x83, 0xFB, 0x03, 0x72, 0xF9, 0xFA, 0xF4,
    ]);
    let handler = CODE32 + code.len() as u32;
    // inc ebx; mov al, '!'; mov dx, 0x402; out dx, al; EOI; iret
    code.extend([0x43, 0xB0, b'!', 0x66, 0xBA, 0x02, 0x04, 0xEE]);
    store(&mut code, 0xFEE0_00B0, 0);
    code.push(0xCF);
    vm.memory().load(u64::from(CODE32), &code).unwrap();
    install_idt(&mut vm, 0x40, handler);
    vm.enter_protected_mode(CODE32, 0x9000, 0x1000).unwrap();
    let started = std::time::Instant::now();
    let output = console.clone();
    run_until(&mut vm, LIMIT, move || output.text().len() >= 3);
    let text = console.text();
    assert!(text.len() >= 3 && text.chars().all(|c| c == '!'), "{text}");
    assert!(started.elapsed() < std::time::Duration::from_millis(500));
}

/// Writing SLP_TYP 0 with SLP_EN to PM1 control powers the machine off, as ACPI systems do.
#[test]
fn acpi_power_off() {
    if !virtualmachine_engine::available() {
        return;
    }
    let _guard = ONE_MACHINE
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let mut vm = Vm::new(16, 1).unwrap();
    let _pc =
        virtualmachine_engine::devices::install_pc(&mut vm, virtualmachine_engine::devices::PcConfig::default())
            .unwrap();
    // mov dx, 0x604; mov ax, 0x2000; out dx, ax; jmp $
    let code = [0xBA, 0x04, 0x06, 0xB8, 0x00, 0x20, 0xEF, 0xEB, 0xFE];
    vm.memory().load(u64::from(ENTRY), &code).unwrap();
    vm.set_real_mode_entry(0, 0, ENTRY).unwrap();
    assert_eq!(vm.run().unwrap(), Stop::PowerOff);
}

/// The reset control register (0xCF9) restarts the machine.
#[test]
fn reset_register() {
    if !virtualmachine_engine::available() {
        return;
    }
    let _guard = ONE_MACHINE
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let mut vm = Vm::new(16, 1).unwrap();
    let _pc =
        virtualmachine_engine::devices::install_pc(&mut vm, virtualmachine_engine::devices::PcConfig::default())
            .unwrap();
    // mov dx, 0xCF9; mov al, 0x06; out dx, al; jmp $
    let code = [0xBA, 0xF9, 0x0C, 0xB0, 0x06, 0xEE, 0xEB, 0xFE];
    vm.memory().load(u64::from(ENTRY), &code).unwrap();
    vm.set_real_mode_entry(0, 0, ENTRY).unwrap();
    assert_eq!(vm.run().unwrap(), Stop::Reset);
}
