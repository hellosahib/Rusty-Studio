//! Child-process supervisor.
//!
//! Every process Kiln starts (gradlew, adb logcat, the emulator) is spawned here, leads its own
//! process group, and is written to a ledger *before* the spawn returns. A ledger entry is keyed
//! by `(pid, start_time)`: a pid alone never proves ownership. Processes Kiln did not spawn but
//! caused (the Gradle and Kotlin daemons) are recorded with [`Supervisor::adopt`].
//!
//! The ledger is shared by every Kiln process of this user (the CLI, the app, `kiln mcp`), so
//! every read-modify-write holds an `flock` on the ledger file.

use std::io;
use std::path::PathBuf;
use std::process::{Child, Command};
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// What a ledger entry is. Persistent kinds outlive the Kiln process that started them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Kind {
    Gradle,
    GradleDaemon,
    KotlinDaemon,
    Emulator,
    Logcat,
    Adb,
    Other,
}

impl Kind {
    /// Daemons and emulators are adopted by the next Kiln process instead of being stopped.
    pub fn persistent(self) -> bool {
        matches!(self, Kind::GradleDaemon | Kind::KotlinDaemon | Kind::Emulator)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    pub kind: Kind,
    pub pid: u32,
    /// Process start time in microseconds since the Unix epoch (PROC_PIDTBSDINFO).
    pub start_time: u64,
    pub exe: String,
    pub argv: Vec<String>,
    pub cwd: PathBuf,
    /// The Kiln process that owns this entry, as (pid, start_time).
    pub owner: (u32, u64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Signal {
    Int,
    Term,
    Hup,
    Kill,
}

/// gradlew: SIGINT, wait 10 s, then SIGKILL (spec, "Stop ladders").
pub const GRADLEW_LADDER: &[(Signal, Duration)] =
    &[(Signal::Int, Duration::from_secs(10)), (Signal::Kill, Duration::ZERO)];
/// Generic children (logcat, daemons Kiln started): SIGTERM, wait 3 s, then SIGKILL.
pub const TERM_LADDER: &[(Signal, Duration)] =
    &[(Signal::Term, Duration::from_secs(3)), (Signal::Kill, Duration::ZERO)];

pub struct Supervisor {
    _private: (),
}

impl Supervisor {
    /// `~/Library/Application Support/Kiln/ledger.json`.
    pub fn default_ledger_path() -> PathBuf {
        todo!()
    }

    /// Open the ledger. Entries whose `(pid, start_time)` still match a live process and whose
    /// owner is dead are reaped: persistent kinds are adopted, others are stopped. Entries that
    /// no longer match a live process are dropped.
    pub fn open(_ledger: PathBuf) -> io::Result<Self> {
        todo!()
    }

    /// Spawn `cmd` as the leader of a new process group with a piped stdin (so the child sees
    /// EOF if Kiln dies), and record it in the ledger before returning.
    pub fn spawn(&self, _kind: Kind, _cmd: &mut Command) -> io::Result<Child> {
        todo!()
    }

    /// Record a live process Kiln caused but did not spawn (a Gradle or Kotlin daemon).
    pub fn adopt(&self, _kind: Kind, _pid: u32) -> io::Result<()> {
        todo!()
    }

    /// Remove an entry (the child exited and was waited on).
    pub fn forget(&self, _pid: u32) {
        todo!()
    }

    /// Walk the ladder against the process group of `pid` (or the pid alone when it is not a
    /// group leader) until it exits. Returns true if it is gone. Refuses pids not in the ledger.
    pub fn stop(&self, _pid: u32, _ladder: &[(Signal, Duration)]) -> bool {
        todo!()
    }

    /// Live entries, in spawn order.
    pub fn entries(&self) -> Vec<Entry> {
        todo!()
    }

    /// Stop every non-persistent entry this process owns, in parallel, within `timeout`.
    pub fn shutdown(&self, _timeout: Duration) {
        todo!()
    }
}

/// Process start time in microseconds since the epoch, or None if the pid is gone.
pub fn start_time(_pid: u32) -> Option<u64> {
    todo!()
}

/// Physical footprint in bytes (what Activity Monitor shows), via proc_pid_rusage.
pub fn footprint(_pid: u32) -> Option<u64> {
    todo!()
}

/// Resident set size in bytes.
pub fn rss(_pid: u32) -> Option<u64> {
    todo!()
}

/// Pids of processes whose argv contains `needle` (for example "GradleDaemon").
pub fn find_by_argv(_needle: &str) -> Vec<u32> {
    todo!()
}
