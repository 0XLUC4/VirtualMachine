//! Where a running machine spends its time: processor exits by reason, port and device page,
//! and named costs (a GPU readback, a wait for the bus). Off unless `VIRTUALMACHINE_STATS`
//! is set; then the boot processor prints a table to stderr every few seconds.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

const PERIOD: Duration = Duration::from_secs(5);
/// Lines per table: the rest is noise.
const TOP: usize = 16;

/// What a count is about.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Key {
    /// An exit reason with no further detail.
    Exit(&'static str),
    Port(u16),
    /// A device memory page (4 KB aligned).
    Mmio(u64),
    /// Anything else timed: a readback, a lock wait.
    Cost(&'static str),
}

struct Table {
    since: Instant,
    /// Occurrences and nanoseconds spent, per key.
    entries: HashMap<Key, (u64, u64)>,
}

static ENABLED: LazyLock<bool> = LazyLock::new(|| std::env::var_os("VIRTUALMACHINE_STATS").is_some());
static TABLE: LazyLock<Mutex<Table>> =
    LazyLock::new(|| Mutex::new(Table { since: Instant::now(), entries: HashMap::new() }));

fn table() -> std::sync::MutexGuard<'static, Table> {
    TABLE.lock().unwrap_or_else(|poison| poison.into_inner())
}

pub fn enabled() -> bool {
    *ENABLED
}

/// Counts one `key` that took `spent`.
pub fn record(key: Key, spent: Duration) {
    if !enabled() {
        return;
    }
    let mut table = table();
    let entry = table.entries.entry(key).or_default();
    entry.0 += 1;
    entry.1 += spent.as_nanos() as u64;
}

/// The time from now, for `record`, when counting; nothing to measure otherwise.
pub fn start() -> Option<Instant> {
    enabled().then(Instant::now)
}

/// Counts `key` with the time since `started` (from `start`).
pub fn finish(key: Key, started: Option<Instant>) {
    if let Some(started) = started {
        record(key, started.elapsed());
    }
}

/// Prints and clears the table once a period has passed.
pub fn report_if_due() {
    if !enabled() {
        return;
    }
    let mut table = table();
    let elapsed = table.since.elapsed();
    if elapsed < PERIOD {
        return;
    }
    let seconds = elapsed.as_secs_f64();
    let rows: Vec<_> = table.entries.drain().collect();
    table.since = Instant::now();
    drop(table);
    // Exits by count, then every cost by time spent.
    let (mut costs, mut exits): (Vec<_>, Vec<_>) = rows.into_iter().partition(|(key, _)| matches!(key, Key::Cost(_)));
    exits.sort_by_key(|(_, (count, _))| std::cmp::Reverse(*count));
    costs.sort_by_key(|(_, (_, nanos))| std::cmp::Reverse(*nanos));
    let total: u64 = exits.iter().map(|(_, (count, _))| count).sum();
    let mut text = format!("--- {:.0} exits/s over {seconds:.1} s\n", total as f64 / seconds);
    for (key, (count, nanos)) in exits.iter().take(TOP).chain(&costs) {
        let name = match key {
            Key::Exit(reason) => (*reason).to_owned(),
            Key::Port(port) => format!("port 0x{port:x}"),
            Key::Mmio(page) => format!("mmio 0x{page:x}"),
            Key::Cost(what) => format!("[{what}]"),
        };
        text += &format!(
            "{name:>24}: {:>8.0}/s {:>7.1} us avg {:>6.1} ms/s\n",
            *count as f64 / seconds,
            *nanos as f64 / *count as f64 / 1000.0,
            *nanos as f64 / seconds / 1e6,
        );
    }
    eprint!("{text}");
}
