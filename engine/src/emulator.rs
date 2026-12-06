//! Windows' instruction emulator: when the processor exits on an I/O or device-memory
//! instruction, it decodes that instruction, performs it through our callbacks and moves the
//! processor past it. String and `rep` instructions included.

use std::ffi::c_void;
use std::mem::size_of;
use std::sync::{Mutex, MutexGuard};

use windows_sys::Win32::System::Hypervisor::*;
use windows_sys::core::HRESULT;

use crate::bus::Bus;
use crate::error::{Error, Result, check};
use crate::memory::GuestMemory;
use crate::stats;
use crate::whp::Vcpu;

const S_OK: HRESULT = 0;
const E_FAIL: HRESULT = 0x8000_4005_u32 as HRESULT;

/// What the callbacks reach while one instruction is emulated.
pub struct Context<'a, 'b> {
    pub vcpu: &'a Vcpu,
    pub memory: &'a GuestMemory,
    /// Shared by every processor: one device access at a time.
    pub bus: &'a Mutex<&'b mut Bus>,
}

fn lock<'a, 'b>(bus: &'a Mutex<&'b mut Bus>) -> MutexGuard<'a, &'b mut Bus> {
    let started = stats::start();
    let guard = bus.lock().unwrap_or_else(|poison| poison.into_inner());
    stats::finish(stats::Key::Cost("bus lock wait"), started);
    guard
}

pub struct Emulator {
    handle: *mut c_void,
}

// SAFETY: the emulator holds no thread affinity; each processor thread owns its own.
unsafe impl Send for Emulator {}

impl Emulator {
    pub fn new() -> Result<Self> {
        let callbacks = WHV_EMULATOR_CALLBACKS {
            Size: size_of::<WHV_EMULATOR_CALLBACKS>() as u32,
            Reserved: 0,
            WHvEmulatorIoPortCallback: Some(io_port),
            WHvEmulatorMemoryCallback: Some(memory),
            WHvEmulatorGetVirtualProcessorRegisters: Some(get_registers),
            WHvEmulatorSetVirtualProcessorRegisters: Some(set_registers),
            WHvEmulatorTranslateGvaPage: Some(translate),
        };
        let mut handle = std::ptr::null_mut();
        // SAFETY: the emulator copies the callback table.
        check("WHvEmulatorCreateEmulator", unsafe {
            WHvEmulatorCreateEmulator(&callbacks, &mut handle)
        })?;
        Ok(Self { handle })
    }

    pub fn io(&self, context: &mut Context, exit: &WHV_RUN_VP_EXIT_CONTEXT) -> Result<()> {
        let mut status = WHV_EMULATOR_STATUS::default();
        // SAFETY: `context` outlives the call; the exit context is an I/O port exit.
        let code = unsafe {
            WHvEmulatorTryIoEmulation(
                self.handle,
                (context as *mut Context).cast(),
                &exit.VpContext,
                &exit.Anonymous.IoPortAccess,
                &mut status,
            )
        };
        finish(
            "WHvEmulatorTryIoEmulation",
            code,
            status,
            "an I/O port access",
            exit,
        )
    }

    pub fn mmio(&self, context: &mut Context, exit: &WHV_RUN_VP_EXIT_CONTEXT) -> Result<()> {
        let mut status = WHV_EMULATOR_STATUS::default();
        // SAFETY: as above, for a memory access exit.
        let code = unsafe {
            WHvEmulatorTryMmioEmulation(
                self.handle,
                (context as *mut Context).cast(),
                &exit.VpContext,
                &exit.Anonymous.MemoryAccess,
                &mut status,
            )
        };
        finish(
            "WHvEmulatorTryMmioEmulation",
            code,
            status,
            "a device memory access",
            exit,
        )
    }
}

impl Drop for Emulator {
    fn drop(&mut self) {
        // SAFETY: created by WHvEmulatorCreateEmulator, destroyed once.
        unsafe { WHvEmulatorDestroyEmulator(self.handle) };
    }
}

fn finish(
    call: &'static str,
    code: HRESULT,
    status: WHV_EMULATOR_STATUS,
    what: &'static str,
    exit: &WHV_RUN_VP_EXIT_CONTEXT,
) -> Result<()> {
    check(call, code)?;
    // SAFETY: every variant of the union is a plain u32.
    let successful = unsafe { status.AsUINT32 } & 1 != 0;
    if successful {
        Ok(())
    } else {
        Err(Error::Emulation {
            what,
            rip: exit.VpContext.Rip,
        })
    }
}

/// # Safety
/// `context` is the `Context` passed to `io` or `mmio`, alive for the call.
unsafe fn context<'a>(context: *const c_void) -> &'a mut Context<'a, 'a> {
    // SAFETY: guaranteed by the caller.
    unsafe { &mut *(context as *mut Context) }
}

unsafe extern "system" fn io_port(
    ctx: *const c_void,
    access: *mut WHV_EMULATOR_IO_ACCESS_INFO,
) -> HRESULT {
    // SAFETY: called by the emulator with our context and a valid access.
    let (ctx, access) = unsafe { (context(ctx), &mut *access) };
    let size = access.AccessSize as u8;
    if access.Direction == 0 {
        access.Data = lock(ctx.bus).io_read(access.Port, size);
    } else {
        lock(ctx.bus).io_write(access.Port, size, access.Data);
    }
    S_OK
}

unsafe extern "system" fn memory(
    ctx: *const c_void,
    access: *mut WHV_EMULATOR_MEMORY_ACCESS_INFO,
) -> HRESULT {
    // SAFETY: as above.
    let (ctx, access) = unsafe { (context(ctx), &mut *access) };
    let len = usize::from(access.AccessSize).min(access.Data.len());
    let data = &mut access.Data[..len];
    // RAM first (string instructions read their operands there), then devices.
    if access.Direction == 0 {
        if !ctx.memory.read(access.GpaAddress, data) {
            lock(ctx.bus).mmio_read(access.GpaAddress, data);
        }
    } else if !ctx.memory.write(access.GpaAddress, data) {
        lock(ctx.bus).mmio_write(access.GpaAddress, data);
    }
    S_OK
}

unsafe extern "system" fn get_registers(
    ctx: *const c_void,
    names: *const WHV_REGISTER_NAME,
    count: u32,
    values: *mut WHV_REGISTER_VALUE,
) -> HRESULT {
    // SAFETY: the emulator passes `count` names and values.
    let (ctx, names, values) = unsafe {
        (
            context(ctx),
            std::slice::from_raw_parts(names, count as usize),
            std::slice::from_raw_parts_mut(values, count as usize),
        )
    };
    match ctx.vcpu.get_registers(names, values) {
        Ok(()) => S_OK,
        Err(_) => E_FAIL,
    }
}

unsafe extern "system" fn set_registers(
    ctx: *const c_void,
    names: *const WHV_REGISTER_NAME,
    count: u32,
    values: *const WHV_REGISTER_VALUE,
) -> HRESULT {
    // SAFETY: as above.
    let (ctx, names, values) = unsafe {
        (
            context(ctx),
            std::slice::from_raw_parts(names, count as usize),
            std::slice::from_raw_parts(values, count as usize),
        )
    };
    match ctx.vcpu.set_registers(names, values) {
        Ok(()) => S_OK,
        Err(_) => E_FAIL,
    }
}

unsafe extern "system" fn translate(
    ctx: *const c_void,
    gva: u64,
    flags: WHV_TRANSLATE_GVA_FLAGS,
    result: *mut WHV_TRANSLATE_GVA_RESULT_CODE,
    gpa: *mut u64,
) -> HRESULT {
    // SAFETY: as above, with valid out-pointers.
    let ctx = unsafe { context(ctx) };
    match ctx.vcpu.translate(gva, flags) {
        Ok((code, address)) => {
            // SAFETY: valid out-pointers from the emulator.
            unsafe {
                *result = code;
                *gpa = address;
            }
            S_OK
        }
        Err(_) => E_FAIL,
    }
}
