//! Brings the processor back to the monitor on time. Guest code can run for long without a
//! single exit, so a helper thread interrupts it at the next timer deadline, or at once when
//! the machine must stop. The same clock lets a halted processor sleep until then.
//!
//! Windows rounds waits up to its 15.6 ms tick unless asked otherwise: a guest timer at
//! 1000 Hz would run at 64. While a machine exists, the tick is 1 ms.

use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::Instant;

use windows_sys::Win32::Media::{timeBeginPeriod, timeEndPeriod};
use windows_sys::Win32::System::Hypervisor::WHV_PARTITION_HANDLE;

use crate::whp;

const TIMER_RESOLUTION_MS: u32 = 1;

#[derive(Default)]
struct State {
    deadline: Option<Instant>,
    stop: bool,
    quit: bool,
    /// A device raised an interrupt from outside the run loop.
    rung: bool,
    /// The machine is frozen until resumed.
    paused: bool,
}

struct Shared {
    state: Mutex<State>,
    wake: Condvar,
    partition: WHV_PARTITION_HANDLE,
    processors: u32,
}

// SAFETY: the handle is only used to cancel a run, which WHPX allows from any thread.
unsafe impl Send for Shared {}
unsafe impl Sync for Shared {}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    /// Brings the first processor, which drives timers and the 8259s, back to the monitor.
    fn interrupt(&self) {
        whp::cancel(self.partition, 0);
    }

    fn interrupt_all(&self) {
        for index in 0..self.processors {
            whp::cancel(self.partition, index);
        }
    }

    fn stop(&self) {
        self.lock().stop = true;
        self.wake.notify_all();
        self.interrupt_all();
    }
}

/// Stops a running machine from another thread.
#[derive(Clone)]
pub struct Canceller {
    shared: Arc<Shared>,
}

impl Canceller {
    pub fn cancel(&self) {
        self.shared.stop();
    }

    /// Freezes the processor where it is; its devices keep their state.
    pub fn pause(&self) {
        self.shared.lock().paused = true;
        self.shared.interrupt_all();
    }

    pub fn resume(&self) {
        self.shared.lock().paused = false;
        self.shared.wake.notify_all();
    }

    pub fn is_paused(&self) -> bool {
        self.shared.lock().paused
    }
}

/// Tells the machine an interrupt arrived from outside its loop (a key, a packet): a halted
/// processor wakes, a running one comes back to take it.
#[derive(Clone)]
pub struct Doorbell {
    shared: Arc<Shared>,
}

impl Doorbell {
    pub fn ring(&self) {
        self.shared.lock().rung = true;
        self.shared.wake.notify_all();
        self.shared.interrupt();
    }
}

pub(crate) struct Kicker {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl Kicker {
    pub fn new(partition: WHV_PARTITION_HANDLE, processors: u32) -> Self {
        // SAFETY: plain call, undone in drop.
        unsafe { timeBeginPeriod(TIMER_RESOLUTION_MS) };
        let shared = Arc::new(Shared {
            state: Mutex::default(),
            wake: Condvar::new(),
            partition,
            processors,
        });
        let worker = shared.clone();
        let thread = std::thread::Builder::new()
            .name("virtualmachine-kick".into())
            .spawn(move || kick(&worker))
            .expect("the kick thread starts");
        Self {
            shared,
            thread: Some(thread),
        }
    }

    pub fn canceller(&self) -> Canceller {
        Canceller {
            shared: self.shared.clone(),
        }
    }

    pub fn doorbell(&self) -> Doorbell {
        Doorbell {
            shared: self.shared.clone(),
        }
    }

    /// Blocks while the machine is paused, unless it must stop.
    pub fn wait_while_paused(&self) {
        let mut state = self.shared.lock();
        while state.paused && !state.stop {
            state = self.shared.wake.wait(state).unwrap_or_else(|poison| poison.into_inner());
        }
    }

    /// Stops every processor: one of them ended the run.
    pub fn stop(&self) {
        self.shared.stop();
    }

    pub fn stop_requested(&self) -> bool {
        self.shared.lock().stop
    }

    /// Interrupt the processor at `deadline`, replacing any earlier one.
    pub fn set_deadline(&self, deadline: Option<Instant>) {
        let mut state = self.shared.lock();
        if state.deadline != deadline {
            state.deadline = deadline;
            drop(state);
            self.shared.wake.notify_all();
        }
    }

    /// Sleeps until `deadline` (forever without one) or until the machine must stop.
    pub fn sleep_until(&self, deadline: Option<Instant>) {
        let mut state = self.shared.lock();
        loop {
            if state.stop || std::mem::take(&mut state.rung) {
                return;
            }
            match deadline {
                None => {
                    state = self
                        .shared
                        .wake
                        .wait(state)
                        .unwrap_or_else(|poison| poison.into_inner())
                }
                Some(deadline) => {
                    let now = Instant::now();
                    if now >= deadline {
                        return;
                    }
                    state = self
                        .shared
                        .wake
                        .wait_timeout(state, deadline - now)
                        .unwrap_or_else(|poison| poison.into_inner())
                        .0;
                }
            }
        }
    }
}

impl Drop for Kicker {
    fn drop(&mut self) {
        // SAFETY: pairs the call in `new`.
        unsafe { timeEndPeriod(TIMER_RESOLUTION_MS) };
        self.shared.lock().quit = true;
        self.shared.wake.notify_all();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn kick(shared: &Shared) {
    let mut state = shared.lock();
    loop {
        if state.quit {
            return;
        }
        state = match state.deadline {
            None => shared
                .wake
                .wait(state)
                .unwrap_or_else(|poison| poison.into_inner()),
            Some(deadline) => {
                let now = Instant::now();
                if now >= deadline {
                    state.deadline = None;
                    drop(state);
                    shared.interrupt();
                    shared.lock()
                } else {
                    shared
                        .wake
                        .wait_timeout(state, deadline - now)
                        .unwrap_or_else(|poison| poison.into_inner())
                        .0
                }
            }
        };
    }
}
