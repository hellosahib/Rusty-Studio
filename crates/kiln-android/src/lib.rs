//! The Android toolchain, driven through its own CLIs: environment detection, Gradle builds,
//! adb install and launch, logcat, and the emulator. Every child goes through `kiln-proc`.
//!
//! [`ops`] is the one surface the CLI, the MCP server and the app call.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use kiln_proc::Supervisor;

/// Everything an operation needs.
pub struct Ctx {
    pub env: env::Env,
    pub project: project::Project,
    pub sup: Arc<Supervisor>,
}

impl Ctx {
    /// Detect the environment for `root` and open the project.
    pub fn open(_root: &Path, _sup: Arc<Supervisor>) -> anyhow::Result<Self> {
        todo!()
    }
}

pub mod env {
    use super::*;

    /// Spec "Environment and JDK". The login-shell environment is captured once
    /// (`$SHELL -l -i -c '/usr/bin/env -0'`, 5 s timeout) and passed to children; never stored
    /// or logged.
    #[derive(Clone, Debug)]
    pub struct Env {
        pub sdk: PathBuf,
        pub sdk_source: String,
        pub java_home: PathBuf,
        /// Major version read from `$JAVA_HOME/release`, never from java_home's exit code.
        pub java_version: u32,
        /// Which rung of the ladder found it, for the build chip.
        pub java_source: String,
        pub warnings: Vec<String>,
        pub vars: Vec<(String, String)>,
    }

    /// SDK: local.properties sdk.dir, then ANDROID_HOME / ANDROID_SDK_ROOT, then
    /// ~/Library/Android/sdk. JDK, first hit wins: gradle/gradle-daemon-jvm.properties,
    /// org.gradle.java.home, .idea/gradle.xml gradleJvm, `java_home -v 21` (verified 21), then
    /// `-v 17` (verified) with a warning, else error.
    pub fn detect(_project_root: &Path) -> anyhow::Result<Env> {
        todo!()
    }

    impl Env {
        pub fn adb(&self) -> PathBuf {
            self.sdk.join("platform-tools/adb")
        }
        pub fn emulator(&self) -> PathBuf {
            self.sdk.join("emulator/emulator")
        }
        /// A Command with the captured environment plus JAVA_HOME and ANDROID_HOME set.
        pub fn command(&self, _program: impl AsRef<std::ffi::OsStr>) -> std::process::Command {
            todo!()
        }
    }
}

pub mod project {
    use super::*;

    /// The static, Gradle-free view of a project (spec "Open without Gradle").
    #[derive(Clone, Debug)]
    pub struct Project {
        pub root: PathBuf,
        pub name: String,
        /// Gradle path of the application module, e.g. ":app".
        pub app_module: String,
        /// From a literal applicationId / namespace; None when it is not a literal.
        pub application_id: Option<String>,
    }

    pub fn open(_root: &Path) -> anyhow::Result<Project> {
        todo!()
    }
}

pub mod build {
    use super::*;
    use kiln_trace::TaskTiming;
    use serde::{Deserialize, Serialize};

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
    pub enum Severity {
        Error,
        Warning,
    }

    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub struct Problem {
        pub severity: Severity,
        pub file: Option<PathBuf>,
        /// 1-based.
        pub line: Option<u32>,
        /// 1-based.
        pub col: Option<u32>,
        pub message: String,
        /// "kotlinc", "aapt2", "AGPBI:<tool>", "javac", "gradle".
        pub source: String,
    }

    /// One parsed line of Gradle output.
    #[derive(Clone, Debug, PartialEq)]
    pub enum Line {
        Task(TaskTiming),
        Daemon(u32),
        /// "Starting a Gradle Daemon" was printed: this build started a new daemon.
        DaemonStarted,
        Problem(Problem),
        Finished { success: bool },
        Other,
    }

    /// Pure parser for AGPBI JSON (0-based positions, +1), kotlinc `e:`/`w:`, aapt2 `ERROR:`
    /// (dropped when its AGPBI twin was seen: the caller dedups on message), javac, KILN-TASK,
    /// KILN-DAEMON and BUILD SUCCESSFUL/FAILED.
    pub fn parse_line(_line: &str) -> Line {
        todo!()
    }

    #[derive(Clone, Debug, Default)]
    pub struct Opts {
        /// Defaults to "assembleDebug" on the app module.
        pub task: Option<String>,
        /// -Pandroid.injected.build.api / .abi from the target device.
        pub device_api: Option<u32>,
        pub device_abi: Option<String>,
    }

    #[derive(Clone, Debug, Serialize, Deserialize)]
    pub struct BuildResult {
        pub success: bool,
        pub cancelled: bool,
        pub duration_ms: u64,
        pub problems: Vec<Problem>,
        pub tasks: Vec<TaskTiming>,
        pub apks: Vec<PathBuf>,
        pub application_id: Option<String>,
        /// The exact command line that ran.
        pub command: String,
        /// Full output, spilled to ~/Library/Caches/Kiln/projects/<hash>/build-logs/<ts>.log.
        pub log: PathBuf,
        /// True when the configuration cache was rejected and the build was retried without it.
        pub config_cache_fallback: bool,
    }

    /// Run `gradlew --console=plain -Pandroid.injected.invoked.from.ide=true
    /// --configuration-cache --build-cache --init-script <kiln> <task>` with JAVA_HOME set.
    /// Never edits org.gradle.jvmargs, never runs --stop. Streams parsed lines to `on_line` as
    /// they arrive. Adopts a daemon this build started into the supervisor's ledger. Saves the
    /// result to `<root>/.kiln/last-build.json`. `cancel` makes it walk GRADLEW_LADDER.
    pub fn run(
        _ctx: &Ctx,
        _opts: &Opts,
        _cancel: &std::sync::atomic::AtomicBool,
        _on_line: &mut dyn FnMut(&str, &Line),
    ) -> anyhow::Result<BuildResult> {
        todo!()
    }

    /// The APKs and application id from the redirect file and output-metadata.json.
    pub fn outputs(_project: &project::Project, _variant: &str) -> anyhow::Result<(Vec<PathBuf>, String)> {
        todo!()
    }

    /// `<root>/.kiln/last-build.json`, if a build ran.
    pub fn last(_project_root: &Path) -> Option<BuildResult> {
        todo!()
    }
}

pub mod adb {
    use super::*;
    use serde::{Deserialize, Serialize};

    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub struct Device {
        pub serial: String,
        /// device, offline, unauthorized...
        pub state: String,
        pub model: Option<String>,
        pub api: Option<u32>,
        pub abi: Option<String>,
        /// For emulators: `adb emu avd name`.
        pub avd: Option<String>,
    }

    pub fn devices(_env: &env::Env) -> anyhow::Result<Vec<Device>> {
        todo!()
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
    pub enum Install {
        /// Every path `pm path` lists has the same sha256 as the local APK it matches, and the
        /// counts agree.
        Skipped,
        Installed,
    }

    pub fn install(_env: &env::Env, _serial: &str, _apks: &[PathBuf], _app_id: &str) -> anyhow::Result<Install> {
        todo!()
    }

    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub struct Launch {
        pub component: String,
        pub total_time_ms: Option<u32>,
        pub launch_state: Option<String>,
        pub pid: Option<u32>,
    }

    /// resolve-activity, then `am start -W -n <component> -a MAIN -c LAUNCHER`, then pidof.
    pub fn launch(_env: &env::Env, _serial: &str, _app_id: &str) -> anyhow::Result<Launch> {
        todo!()
    }

    pub fn pidof(_env: &env::Env, _serial: &str, _app_id: &str) -> Option<u32> {
        todo!()
    }

    /// Stop the app (am force-stop). Used by Stop in the toolbar.
    pub fn force_stop(_env: &env::Env, _serial: &str, _app_id: &str) -> anyhow::Result<()> {
        todo!()
    }
}

pub mod logcat {
    use super::*;
    use serde::{Deserialize, Serialize};

    /// `1797267612.157 10149  2020  2020 I KilnHello: onCreate`
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub struct Entry {
        pub epoch: f64,
        pub uid: String,
        pub pid: u32,
        pub tid: u32,
        pub level: char,
        pub tag: String,
        pub msg: String,
    }

    /// The spec's regex; a line that does not match continues the previous entry.
    pub fn parse(_line: &str) -> Option<Entry> {
        todo!()
    }

    #[derive(Clone, Debug, Default)]
    pub struct Filter {
        /// Keep only this app's pid; re-resolved with pidof when the app restarts.
        pub package: Option<String>,
        pub tag: Option<String>,
        /// Minimum level, one of VDIWEF.
        pub min_level: Option<char>,
    }

    /// Stream `adb -s <serial> logcat -v epoch,uid` (history included, so a line logged before
    /// the stream attached still shows) through the supervisor, filtered. Calls `on_entry` until
    /// it returns false or `stop` is set, then stops the logcat child.
    pub fn stream(
        _ctx: &Ctx,
        _serial: &str,
        _filter: &Filter,
        _stop: &std::sync::atomic::AtomicBool,
        _on_entry: &mut dyn FnMut(Entry) -> bool,
    ) -> anyhow::Result<()> {
        todo!()
    }

    /// One-shot `logcat -d`, filtered, newest `max` entries (MCP).
    pub fn dump(_env: &env::Env, _serial: &str, _filter: &Filter, _max: usize) -> anyhow::Result<Vec<Entry>> {
        todo!()
    }
}

pub mod emulator {
    use super::*;

    #[derive(Clone, Debug)]
    pub struct Avd {
        pub name: String,
        pub dir: PathBuf,
    }

    /// From ~/.android/avd/*.ini.
    pub fn avds() -> Vec<Avd> {
        todo!()
    }

    /// Boot `-avd <name> -netdelay none -netspeed full` (plus `-no-window -read-only` when
    /// headless) through the supervisor as Kind::Emulator, wait until sys.boot_completed is 1
    /// (180 s), and return the serial.
    pub fn boot(_ctx: &Ctx, _avd: &str, _headless: bool) -> anyhow::Result<String> {
        todo!()
    }

    /// `adb -s <serial> emu kill`, only for an emulator in Kiln's ledger.
    pub fn kill(_ctx: &Ctx, _serial: &str) -> anyhow::Result<()> {
        todo!()
    }
}

/// The operations every front end shares. Each records a span in a trace.
pub mod ops {
    use super::*;
    use serde::{Deserialize, Serialize};

    #[derive(Clone, Debug, Serialize, Deserialize)]
    pub struct RunReport {
        pub build: build::BuildResult,
        pub serial: String,
        pub install: Option<adb::Install>,
        pub launch: Option<adb::Launch>,
        pub trace: Option<PathBuf>,
    }

    /// Pick the device: `serial` if given, else the only online device, else an error.
    pub fn pick_device(_ctx: &Ctx, _serial: Option<&str>) -> anyhow::Result<adb::Device> {
        todo!()
    }

    /// Build only, traced.
    pub fn build(
        _ctx: &Ctx,
        _cancel: &std::sync::atomic::AtomicBool,
        _on_line: &mut dyn FnMut(&str, &build::Line),
    ) -> anyhow::Result<(build::BuildResult, Option<PathBuf>)> {
        todo!()
    }

    /// Build for the device, install (skipping when unchanged), launch; one trace for all.
    pub fn run(
        _ctx: &Ctx,
        _serial: Option<&str>,
        _cancel: &std::sync::atomic::AtomicBool,
        _on_line: &mut dyn FnMut(&str, &build::Line),
    ) -> anyhow::Result<RunReport> {
        todo!()
    }

    /// Stop the Gradle and Kotlin daemons in the ledger (by pid, never `--stop`).
    pub fn stop_daemons(_sup: &Supervisor) -> Vec<u32> {
        todo!()
    }
}
