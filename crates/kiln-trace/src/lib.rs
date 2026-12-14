//! Tracing: where every second goes.
//!
//! Kiln injects [`INIT_SCRIPT`] into every Gradle run. It prints `KILN-TASK <path> <startMs>
//! <endMs> <result>` per task and `KILN-DAEMON <pid>` once per build. Kiln's own steps (build,
//! install, launch) and the task lines go into one Chrome-trace JSON per run, written to
//! `<project>/.kiln/traces/<timestamp>.json` (Perfetto opens it). The last 50 are kept.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

pub const INIT_SCRIPT: &str = include_str!("kiln.init.gradle.kts");

/// Write [`INIT_SCRIPT`] to `dir/kiln.init.gradle.kts` if missing or different; return its path.
pub fn install_init_script(_dir: &Path) -> std::io::Result<PathBuf> {
    todo!()
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TaskTiming {
    pub path: String,
    pub start_ms: u64,
    pub end_ms: u64,
    /// The Gradle result class: TaskSuccessResult, TaskSkippedResult, TaskFailureResult...
    pub result: String,
}

/// Parse one `KILN-TASK` line.
pub fn parse_task_line(_line: &str) -> Option<TaskTiming> {
    todo!()
}

/// Parse one `KILN-DAEMON <pid>` line.
pub fn parse_daemon_line(_line: &str) -> Option<u32> {
    todo!()
}

/// One run's timeline.
#[derive(Default)]
pub struct Trace {
    _private: (),
}

impl Trace {
    pub fn new() -> Self {
        todo!()
    }

    /// A complete span ("ph":"X"). `args` holds the exact command, RSS at start and end, etc.
    pub fn span(&mut self, _name: &str, _cat: &str, _start: SystemTime, _end: SystemTime, _args: serde_json::Value) {
        todo!()
    }

    /// Gradle tasks, on their own track (ms in, µs out).
    pub fn tasks(&mut self, _tasks: &[TaskTiming]) {
        todo!()
    }

    /// Write `<root>/.kiln/traces/<timestamp>.json`, make sure `<root>/.kiln/.gitignore` holds
    /// `*`, keep the newest 50 traces, and return the path.
    pub fn write(&self, _project_root: &Path) -> std::io::Result<PathBuf> {
        todo!()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Summary {
    pub path: PathBuf,
    pub total_ms: u64,
    /// The ten slowest spans and tasks, slowest first: (name, ms).
    pub slowest: Vec<(String, u64)>,
}

/// The newest trace under `<root>/.kiln/traces`, if any.
pub fn latest(_project_root: &Path) -> Option<PathBuf> {
    todo!()
}

pub fn summarize(_trace: &Path) -> std::io::Result<Summary> {
    todo!()
}
