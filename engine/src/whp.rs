//! Thin safe layer over the Windows Hypervisor Platform: a partition (the machine) and its
//! virtual processors.

use std::ffi::c_void;
use std::mem::size_of;

use windows_sys::Win32::System::Hypervisor::*;

use crate::error::{Result, check};

/// Whether this Windows can run guests: the "Windows Hypervisor Platform" feature is on.
pub fn available() -> bool {
    let mut present: i32 = 0;
    let mut written = 0;
    // SAFETY: the buffer is a BOOL, as this capability expects.
    let code = unsafe {
        WHvGetCapability(
            WHvCapabilityCodeHypervisorPresent,
            (&raw mut present).cast(),
            size_of::<i32>() as u32,
            &mut written,
        )
    };
    code >= 0 && present != 0
}

pub struct Partition {
    handle: WHV_PARTITION_HANDLE,
}

// SAFETY: WHPX partition handles may be used from any thread.
unsafe impl Send for Partition {}
unsafe impl Sync for Partition {}

impl Partition {
    pub fn new(processors: u32) -> Result<Self> {
        let mut handle: WHV_PARTITION_HANDLE = 0;
        // SAFETY: plain out-parameter.
        check("WHvCreatePartition", unsafe {
            WHvCreatePartition(&mut handle)
        })?;
        let partition = Self { handle };
        partition.set_property(WHvPartitionPropertyCodeProcessorCount, &processors)?;
        // Hyper-V runs the local APICs itself: timers, end of interrupt and IPIs, startup of
        // the other processors included, without leaving the guest.
        partition.set_property(
            WHvPartitionPropertyCodeLocalApicEmulationMode,
            &WHvX64LocalApicEmulationModeXApic,
        )?;
        // SAFETY: the handle is a created, not yet set up, partition.
        check("WHvSetupPartition", unsafe { WHvSetupPartition(handle) })?;
        Ok(partition)
    }

    fn set_property<T>(&self, code: WHV_PARTITION_PROPERTY_CODE, value: &T) -> Result<()> {
        // SAFETY: `value` is the property's documented type, borrowed for the call.
        let result = unsafe {
            WHvSetPartitionProperty(
                self.handle,
                code,
                (value as *const T).cast(),
                size_of::<T>() as u32,
            )
        };
        check("WHvSetPartitionProperty", result)
    }

    /// Lets the guest see `size` bytes of host memory at `guest_address`.
    ///
    /// # Safety
    /// `host` must stay valid and allocated for `size` bytes as long as the partition lives.
    pub unsafe fn map(
        &self,
        host: *mut u8,
        guest_address: u64,
        size: u64,
        writable: bool,
    ) -> Result<()> {
        let mut flags = WHvMapGpaRangeFlagRead | WHvMapGpaRangeFlagExecute;
        if writable {
            flags |= WHvMapGpaRangeFlagWrite;
        }
        // SAFETY: guaranteed by the caller.
        let result = unsafe {
            WHvMapGpaRange(
                self.handle,
                host.cast::<c_void>(),
                guest_address,
                size,
                flags,
            )
        };
        check("WHvMapGpaRange", result)
    }

    pub fn handle(&self) -> WHV_PARTITION_HANDLE {
        self.handle
    }

    pub fn interrupter(&self) -> Interrupter {
        Interrupter {
            partition: self.handle,
        }
    }

    pub fn unmap(&self, guest_address: u64, size: u64) -> Result<()> {
        // SAFETY: removing a mapping only changes what the guest sees.
        check("WHvUnmapGpaRange", unsafe {
            WHvUnmapGpaRange(self.handle, guest_address, size)
        })
    }

    pub fn create_vcpu(&self, index: u32) -> Result<Vcpu> {
        // SAFETY: the partition is set up.
        check("WHvCreateVirtualProcessor", unsafe {
            WHvCreateVirtualProcessor(self.handle, index, 0)
        })?;
        Ok(Vcpu {
            partition: self.handle,
            index,
        })
    }
}

impl Drop for Partition {
    fn drop(&mut self) {
        // SAFETY: the handle is ours and nothing uses it after this.
        unsafe { WHvDeletePartition(self.handle) };
    }
}

/// A register value on the 16-byte boundary WHPX requires: 128-bit registers are moved with
/// aligned instructions, and windows-sys declares the union with 8-byte alignment only.
#[repr(C, align(16))]
#[derive(Clone, Copy, Default)]
struct Aligned(WHV_REGISTER_VALUE);

/// One virtual processor. It lives as long as its partition: `Vm` owns both.
pub struct Vcpu {
    partition: WHV_PARTITION_HANDLE,
    index: u32,
}

// SAFETY: a processor is run from one thread at a time, which `&mut` in `Vm` ensures.
unsafe impl Send for Vcpu {}

impl Vcpu {
    /// Runs guest code until the processor needs the monitor.
    pub fn run(&self) -> Result<WHV_RUN_VP_EXIT_CONTEXT> {
        let mut exit = WHV_RUN_VP_EXIT_CONTEXT::default();
        // SAFETY: the buffer is an exit context of the size given.
        let result = unsafe {
            WHvRunVirtualProcessor(
                self.partition,
                self.index,
                (&raw mut exit).cast(),
                size_of::<WHV_RUN_VP_EXIT_CONTEXT>() as u32,
            )
        };
        check("WHvRunVirtualProcessor", result)?;
        Ok(exit)
    }

    pub fn get_registers(
        &self,
        names: &[WHV_REGISTER_NAME],
        values: &mut [WHV_REGISTER_VALUE],
    ) -> Result<()> {
        assert_eq!(names.len(), values.len());
        let mut aligned = vec![Aligned::default(); values.len()];
        // SAFETY: both buffers hold `names.len()` items; `Aligned` is a register value.
        let result = unsafe {
            WHvGetVirtualProcessorRegisters(
                self.partition,
                self.index,
                names.as_ptr(),
                names.len() as u32,
                aligned.as_mut_ptr().cast(),
            )
        };
        for (value, register) in values.iter_mut().zip(&aligned) {
            *value = register.0;
        }
        check("WHvGetVirtualProcessorRegisters", result)
    }

    pub fn set_registers(
        &self,
        names: &[WHV_REGISTER_NAME],
        values: &[WHV_REGISTER_VALUE],
    ) -> Result<()> {
        assert_eq!(names.len(), values.len());
        let aligned: Vec<Aligned> = values.iter().map(|value| Aligned(*value)).collect();
        // SAFETY: both buffers hold `names.len()` items; `Aligned` is a register value.
        let result = unsafe {
            WHvSetVirtualProcessorRegisters(
                self.partition,
                self.index,
                names.as_ptr(),
                names.len() as u32,
                aligned.as_ptr().cast(),
            )
        };
        check("WHvSetVirtualProcessorRegisters", result)
    }

    /// The guest physical address of a guest virtual one, through the guest's page tables.
    pub fn translate(
        &self,
        gva: u64,
        flags: WHV_TRANSLATE_GVA_FLAGS,
    ) -> Result<(WHV_TRANSLATE_GVA_RESULT_CODE, u64)> {
        let mut result = WHV_TRANSLATE_GVA_RESULT::default();
        let mut gpa = 0;
        // SAFETY: plain out-parameters.
        let code = unsafe {
            WHvTranslateGva(
                self.partition,
                self.index,
                gva,
                flags,
                &mut result,
                &mut gpa,
            )
        };
        check("WHvTranslateGva", code)?;
        Ok((result.ResultCode, gpa))
    }
}

pub(crate) fn cancel(partition: WHV_PARTITION_HANDLE, index: u32) {
    // SAFETY: cancelling a processor that is not running is harmless.
    unsafe { WHvCancelRunVirtualProcessor(partition, index, 0) };
}

/// Sends interrupts to the processors' local APICs, as an I/O APIC message does.
#[derive(Clone, Copy)]
pub struct Interrupter {
    partition: WHV_PARTITION_HANDLE,
}

// SAFETY: WHvRequestInterrupt may be called from any thread.
unsafe impl Send for Interrupter {}
unsafe impl Sync for Interrupter {}

impl Interrupter {
    /// `kind` is the APIC delivery mode (0 fixed, 1 lowest priority, 4 NMI), `logical` the
    /// destination mode, `destination` an APIC id or a logical mask. Edge-triggered.
    pub fn request(&self, kind: u8, logical: bool, destination: u8, vector: u8) {
        let control = WHV_INTERRUPT_CONTROL {
            // Type in bits 0-7, destination mode in bits 8-11, trigger mode (edge, 0) next.
            _bitfield: u64::from(kind) | u64::from(logical) << 8,
            Destination: u32::from(destination),
            Vector: u32::from(vector),
        };
        // SAFETY: a valid control block of the size given. A failure (a machine being torn
        // down) loses only this interrupt.
        unsafe {
            WHvRequestInterrupt(
                self.partition,
                &control,
                size_of::<WHV_INTERRUPT_CONTROL>() as u32,
            )
        };
    }
}
