//! VMware's absolute mouse ("vmmouse"): the guest pulls pointer positions in 0..65535
//! through the VMware backdoor, `in eax, dx` on port 0x5658 with a magic number in EAX and
//! a command in ECX. The PS/2 mouse still raises IRQ 12 to say a position is waiting.
//!
//! Linux supports it out of the box (psmouse), so the guest pointer sits exactly under the
//! host's without capturing it.

use std::collections::VecDeque;

pub const PORT: u16 = 0x5658;
const MAGIC: u32 = 0x564D_5868;
const VERSION: u32 = 6;

const GET_VERSION: u32 = 10;
const POINTER_DATA: u32 = 39;
const POINTER_STATUS: u32 = 40;
const POINTER_COMMAND: u32 = 41;
const POINTER_RESTRICT: u32 = 86;

const ENABLE: u32 = 0x4541_4552;
const DISABLE: u32 = 0x0000_00F5;
const REQUEST_RELATIVE: u32 = 0x4C45_5252;
const REQUEST_ABSOLUTE: u32 = 0x5342_4152;
/// The first word after ENABLE: how the guest knows the device answers.
const VERSION_ID: u32 = 0x3442_554A;
const ERROR: u32 = 0xFFFF_0000;

/// Positions waiting, in words of 4.
const MAX_QUEUE: usize = 4 * 64;

// Buttons in the status word.
const LEFT: u32 = 0x20;
const RIGHT: u32 = 0x10;
const MIDDLE: u32 = 0x08;

#[derive(Default)]
pub struct VmMouse {
    enabled: bool,
    absolute: bool,
    queue: VecDeque<u32>,
}

impl VmMouse {
    /// Whether the guest reads absolute positions: then the window sends those.
    pub fn absolute(&self) -> bool {
        self.enabled && self.absolute
    }

    /// A pointer position (0..65535 on each axis), buttons (bit 0 left, 1 right, 2 middle)
    /// and wheel clicks (up is positive).
    pub fn push(&mut self, x: u16, y: u16, buttons: u8, wheel: i8) {
        if !self.absolute() || self.queue.len() + 4 > MAX_QUEUE {
            return;
        }
        let mut status = 0;
        for (bit, flag) in [(1, LEFT), (2, RIGHT), (4, MIDDLE)] {
            if buttons & bit != 0 {
                status |= flag;
            }
        }
        // The guest reads the wheel as a signed byte counting down.
        let z = u32::from((-wheel) as u8);
        self.queue.extend([status, u32::from(x), u32::from(y), z]);
    }

    /// One backdoor call with EAX, EBX, ECX, EDX; their values after it, or none when the
    /// call is not for VMware's backdoor.
    pub fn backdoor(&mut self, registers: [u32; 4]) -> Option<[u32; 4]> {
        let [eax, ebx, ecx, edx] = registers;
        if eax != MAGIC {
            return None;
        }
        let out = match ecx & 0xFFFF {
            GET_VERSION => [VERSION, MAGIC, ecx, edx],
            POINTER_STATUS => {
                let status = if self.enabled { self.queue.len() as u32 } else { ERROR };
                [status, ebx, ecx, edx]
            }
            POINTER_DATA => {
                let mut words = [0u32; 4];
                for word in words.iter_mut().take(ebx.min(4) as usize) {
                    *word = self.queue.pop_front().unwrap_or(0);
                }
                words
            }
            POINTER_COMMAND => {
                match ebx {
                    ENABLE => {
                        self.enabled = true;
                        self.queue.clear();
                        self.queue.push_back(VERSION_ID);
                    }
                    DISABLE => {
                        self.enabled = false;
                        self.absolute = false;
                        self.queue.clear();
                    }
                    REQUEST_ABSOLUTE => self.absolute = true,
                    REQUEST_RELATIVE => self.absolute = false,
                    _ => {}
                }
                [eax, ebx, ecx, edx]
            }
            POINTER_RESTRICT => [eax, ebx, ecx, edx],
            _ => [eax, ebx, ecx, edx],
        };
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(mouse: &mut VmMouse, command: u32, ebx: u32) -> [u32; 4] {
        mouse.backdoor([MAGIC, ebx, command, u32::from(PORT)]).unwrap()
    }

    /// The sequence Linux's psmouse driver runs, then one position.
    #[test]
    fn linux_detection_and_a_position() {
        let mut mouse = VmMouse::default();
        assert_eq!(call(&mut mouse, GET_VERSION, 0)[1], MAGIC);
        assert_eq!(call(&mut mouse, POINTER_STATUS, 0)[0], ERROR);
        call(&mut mouse, POINTER_COMMAND, ENABLE);
        assert_eq!(call(&mut mouse, POINTER_STATUS, 0)[0], 1);
        assert_eq!(call(&mut mouse, POINTER_DATA, 1)[0], VERSION_ID);
        call(&mut mouse, POINTER_COMMAND, REQUEST_ABSOLUTE);
        assert!(mouse.absolute());
        mouse.push(32768, 100, 1, -1);
        assert_eq!(call(&mut mouse, POINTER_STATUS, 0)[0], 4);
        assert_eq!(call(&mut mouse, POINTER_DATA, 4), [LEFT, 32768, 100, 1]);
    }

    #[test]
    fn ignores_other_calls() {
        let mut mouse = VmMouse::default();
        assert_eq!(mouse.backdoor([0, 0, GET_VERSION, 0]), None);
        mouse.push(1, 1, 0, 0);
        call(&mut mouse, POINTER_COMMAND, ENABLE);
        call(&mut mouse, POINTER_DATA, 1);
        assert_eq!(call(&mut mouse, POINTER_STATUS, 0)[0], 0);
    }
}
