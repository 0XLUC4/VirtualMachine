//! Watches the running machines from a thread, once a second: alive or not, and what they
//! cost the host. A machine runs while its process lives.

use std::collections::HashMap;
use std::fs;
use std::time::Duration;

use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};

use crate::vm;

const INTERVAL: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, Debug, Default)]
pub struct Live {
    /// Share of the whole host, 0 to 100.
    pub cpu: f32,
    /// Bytes of host memory.
    pub memory: u64,
}

/// Running machines by id. Machines missing from it are off.
pub type LiveMap = HashMap<String, Live>;

pub fn spawn() -> async_channel::Receiver<LiveMap> {
    let (sender, receiver) = async_channel::bounded(1);
    std::thread::spawn(move || {
        let mut system = System::new();
        let cores = std::thread::available_parallelism().map_or(1, |n| n.get()) as f32;
        loop {
            if sender.send_blocking(poll(&mut system, cores)).is_err() {
                break;
            }
            std::thread::sleep(INTERVAL);
        }
    });
    receiver
}

fn poll(system: &mut System, cores: f32) -> LiveMap {
    let Ok(entries) = fs::read_dir(vm::root()) else {
        return LiveMap::new();
    };
    let running: Vec<_> = entries
        .flatten()
        .filter_map(|entry| {
            let dir = entry.path();
            let info = vm::run_info(&dir)?;
            Some((entry.file_name().to_string_lossy().into_owned(), dir, info))
        })
        .collect();
    // All processes: refreshing chosen pids keeps ended ones listed, so a machine whose
    // window was closed would stay "Running".
    system.refresh_processes_specifics(
        ProcessesToUpdate::All,
        ProcessRefreshKind::new().with_cpu().with_memory(),
    );
    let mut live = LiveMap::new();
    for (id, dir, info) in running {
        // A pid the system gave to another program after the machine ended is not ours.
        // Releases name the program VirtualMachine.exe, builds virtualmachine.exe.
        let process = system
            .process(Pid::from_u32(info.pid))
            .filter(|process| process.name().to_string_lossy().to_lowercase().contains("virtualmachine"));
        let Some(process) = process else {
            let _ = fs::remove_file(vm::run_file(&dir));
            continue;
        };
        live.insert(
            id,
            Live {
                cpu: process.cpu_usage() / cores,
                memory: process.memory(),
            },
        );
    }
    live
}
