//! `rusty`: the headless toolbelt.
//!
//! rusty [--project <path>] env | devices | build | run [--serial S] |
//!      sync | model | deps | test | lint | wrapper (see project_cmds) |
//!      logcat [--serial S] [--until <text>] [--timeout <s>] | trace |
//!      emulator start <avd> [--headless] | emulator stop <serial> |
//!      daemons [stop] | mcp [--http] | debug --port <p> --break <File.kt:LINE> |
//!      sdk … | avd create|delete … | signing init … (see sdk_cmds)
//! device_cmds.rs: devices --watch | shell | pid | run --activity/--debug/--reinstall/--session-install

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use kiln_android::build::{BuildResult, Line, Severity};
use kiln_android::{Ctx, adb, emulator, env, logcat, ops};
use kiln_proc::Supervisor;

mod debug_cmds;
mod device_cmds;
mod git_cmds;
mod index_cmds;
mod instance_cmds;
mod lsp_cmds;
mod new_cmds;
mod project_cmds;
mod sdk_cmds;
mod ui_cmds;

const USAGE: &str = "usage: rusty [--project <path>] [-v] <command>
  env                                   SDK and JDK Rusty Studio will use
  devices [--watch]                     connected devices; --watch prints hotplug changes
  shell <serial> <command>              run a device shell command, print its exit code
  pid <app-id> [--serial S]             the app's pid (track-app, else pidof)
  build [--module :m] [--variant v] [--aab]   build an APK (or AAB), traced; syncs first if needed
  run [--serial S] [--module :m] [--variant v] build, install, launch
      [--activity <component>]          launch this activity instead of the launcher
      [--debug]                         am start -D, JDWP forward on a printed port until Ctrl-C
      [--reinstall]                     on a signature mismatch, uninstall (deletes app data) and retry
      [--session-install]               install over the adb socket (abb_exec session)
      [--delta]                         delta install and launch through the Android CLI (APKs > 15 MB)
  sync                                  read the project model from Gradle
  (build, run, sync, deps, test and lint take --offline: Gradle uses only its local caches)
  model                                 modules, variants and sync state (no Gradle)
  deps [--module :m] [--variant v] [--runtime]   compile (or runtime) dependency tree
  test [--module :m] [--variant v] [--connected]   unit (or instrumented) tests
  lint [--module :m] [--variant v]      Android lint
  wrapper --gradle-version <v> [--gradle <path>]   write a Gradle wrapper (only when asked)
  new --name <n> [--template compose|views|none] [--package <p>] [--min-sdk <n>] <dir>
                                        a new project (AGP 8.13.0, Gradle 9.0.0, Kotlin 2.2.20)
  logcat [--serial S] [--until <text>] [--timeout <s>]
  trace                                 summary of the newest trace
  emulator start <avd> [--headless] | emulator stop <serial>
  daemons [stop]                        Rusty Studio-managed processes and their memory
  instance                              whether the Rusty Studio app is running (pid, ping); exit 1 if not
  open <path> | <path>                  open the folder in the running Rusty Studio app; exit 1 if none runs
  mcp [--http]                          MCP server on stdio (through the running Rusty Studio app if one
                                        is up), or on 127.0.0.1
      [--allow-device-input] [--allow-gradle-tasks] [--allow-first-build] [--allow-create-project]
                                        agent opt-ins
  debug --port <p> --break <File.kt|class>:<line> [--step over|into|out] [--timeout <s>]
  screenshot [--serial S]               JPEG (1280 px, q70) of the screen
  ui [--serial S]                       clickable and text nodes with bounds
  tap <x> <y> | swipe <x1> <y1> <x2> <y2> [ms] | type <text> | key <code>   [--serial S]
  avds                                  AVDs with their details, and which are running
  logcat --filter <query> [--binary] [--serial S] [--until <text>] [--timeout <s>]
                                        query: package:mine tag:X -tag:Y level:W text
  sdk list [--sdk-root <dir>]           installed SDK packages
  sdk install|uninstall <path>... | sdk update [<path>...] | sdk licenses
      [--sdk-root <dir>] [--yes]        dry run unless --yes; licences asked one by one
  sdk install-zip <zip> --repo <xml> --package <path> [--sdk-root <dir>] [--yes]
  avd create <name> --image <path> [--device <id>] [--rust] [--yes]
  avd delete <name> [--yes]             in $ANDROID_AVD_HOME, else ~/.android/avd
  signing init [--module <app module>] --keystore <path> --alias <a> [--dname <dn>]
  lsp status                            language servers: installed, or what they need
  lsp install jdtls|kotlin-lsp|jdk [--yes]   download one (dry run unless --yes)
  lsp check --fake                      the LSP client's lifecycle against the scripted server
  lsp bench jdtls|kotlin-lsp <file> [--at L:C] [--heap MB] [--shrink-heap]   cold start, hover and completion latency, RSS (--heap 0: the server's own default)
  lsp fake-server <script.json>         the scripted LSP server on stdio
  index build [--no-cache]              index sources and jars (synced model, else convention + android.jar)
  index stats                           symbols, files and memory of the index
  index query <prefix> [--limit N] [--project-only]   name completion (prefix and camel humps)
  index def <name> --file <f> | index def --file <f> --at L:C   go to definition from that file
  index bench [--synthetic N]           G5 figures: cold, warm, completion and definition times, footprint
  index serve                           the index child: line-delimited JSON on stdio
  index agree [--file <log.tsv>]        G5 accuracy: each reference's definition, kotlin-lsp against the index
  git status | branches                 branch, upstream, changed files | local branches
  git diff <path>                       changed line ranges against HEAD (the gutter's view)
  git stage|unstage <path>...           add to / take out of the index (the working tree stays)
  git commit -m <message>               commit what is staged; hooks run
  git switch <branch>                   refused by git if local changes would be overwritten";

/// Enough for gradlew's SIGINT ladder (10 s) to finish.
const SHUTDOWN: Duration = Duration::from_secs(12);

#[derive(Debug, PartialEq)]
enum Cmd {
    Help,
    Env,
    Devices,
    Build,
    Run { serial: Option<String> },
    Logcat { serial: Option<String>, until: Option<String>, timeout: Option<Duration> },
    Trace,
    EmulatorStart { avd: String, headless: bool },
    EmulatorStop { serial: String },
    Daemons { stop: bool },
    Instance,
    Open(PathBuf),
    Mcp { http: bool, allow: kiln_mcp::Allow },
    Device(device_cmds::Cmd),
    Debug(Vec<String>),
    Project(String),
}

#[derive(Debug, PartialEq)]
struct Args {
    project: Option<PathBuf>,
    verbose: bool,
    cmd: Cmd,
    flags: project_cmds::Flags,
}

fn take_flag(a: &mut Vec<String>, name: &str) -> bool {
    let before = a.len();
    a.retain(|x| x != name);
    a.len() != before
}

fn take_opt(a: &mut Vec<String>, name: &str) -> Result<Option<String>, String> {
    let Some(i) = a.iter().position(|x| x == name) else { return Ok(None) };
    if i + 1 >= a.len() {
        return Err(format!("{name} needs a value"));
    }
    let v = a.remove(i + 1);
    a.remove(i);
    if a.iter().any(|x| x == name) {
        return Err(format!("{name} given twice"));
    }
    Ok(Some(v))
}

fn parse(mut a: Vec<String>) -> Result<Args, String> {
    let shell = device_cmds::parse_shell(&mut a)?;
    let project = take_opt(&mut a, "--project")?.map(PathBuf::from);
    let verbose = take_flag(&mut a, "-v") | take_flag(&mut a, "--verbose");
    if a.first().is_some_and(|c| c == "debug") {
        return Ok(Args { project, verbose, cmd: Cmd::Debug(a.split_off(1)), flags: Default::default() });
    }
    if take_flag(&mut a, "-h") | take_flag(&mut a, "--help") || a.first().is_some_and(|c| c == "help") {
        return Ok(Args { project, verbose, cmd: Cmd::Help, flags: Default::default() });
    }
    // Before device_cmds::parse, so `run --variant v --debug` keeps both kinds of flags.
    let flags = project_cmds::take_flags(&mut a)?;
    if let Some(cmd) = shell.map_or_else(|| device_cmds::parse(&mut a), |c| Ok(Some(c)))? {
        project_cmds::check(&flags, if matches!(cmd, device_cmds::Cmd::Run { .. }) { "run" } else { "" })?;
        return Ok(Args { project, verbose, cmd: Cmd::Device(cmd), flags });
    }
    let serial = take_opt(&mut a, "--serial")?;
    let until = take_opt(&mut a, "--until")?;
    let timeout = match take_opt(&mut a, "--timeout")? {
        None => None,
        Some(s) => match s.parse::<f64>() {
            Ok(secs) if secs > 0.0 && secs.is_finite() => Some(Duration::from_secs_f64(secs)),
            _ => return Err(format!("--timeout wants seconds, got `{s}`")),
        },
    };
    let headless = take_flag(&mut a, "--headless");
    let http = take_flag(&mut a, "--http");
    let allow = kiln_mcp::Allow::take_flags(&mut a);
    if let Some(opt) = a.iter().find(|x| x.starts_with('-')) {
        return Err(format!("unknown option {opt}"));
    }
    let pos: Vec<&str> = a.iter().map(String::as_str).collect();
    let cmd = match pos.as_slice() {
        ["env"] => Cmd::Env,
        ["devices"] => Cmd::Devices,
        ["build"] => Cmd::Build,
        ["run"] => Cmd::Run { serial: serial.clone() },
        ["logcat"] => Cmd::Logcat { serial: serial.clone(), until: until.clone(), timeout },
        ["trace"] => Cmd::Trace,
        ["emulator", "start", avd] => Cmd::EmulatorStart { avd: avd.to_string(), headless },
        ["emulator", "stop", s] => Cmd::EmulatorStop { serial: s.to_string() },
        ["daemons"] => Cmd::Daemons { stop: false },
        ["daemons", "stop"] => Cmd::Daemons { stop: true },
        ["mcp"] => Cmd::Mcp { http, allow },
        ["instance"] => Cmd::Instance,
        ["open", p] => Cmd::Open(PathBuf::from(p)),
        [c] if project_cmds::COMMANDS.contains(c) => Cmd::Project(c.to_string()),
        // `rusty <path>`, after every command name: a folder called `build` is still the command.
        [p] if p.contains('/') || matches!(*p, "." | "..") || Path::new(p).is_dir() => Cmd::Open(PathBuf::from(p)),
        [] => return Err("missing command".into()),
        _ => return Err(format!("unknown command `{}`", pos.join(" "))),
    };
    let misplaced = [
        ("--serial", serial.is_some() && !matches!(cmd, Cmd::Run { .. } | Cmd::Logcat { .. })),
        ("--until", until.is_some() && !matches!(cmd, Cmd::Logcat { .. })),
        ("--timeout", timeout.is_some() && !matches!(cmd, Cmd::Logcat { .. })),
        ("--headless", headless && !matches!(cmd, Cmd::EmulatorStart { .. })),
        ("--http", http && !matches!(cmd, Cmd::Mcp { .. })),
        ("--allow-…", allow != Default::default() && !matches!(cmd, Cmd::Mcp { .. })),
    ];
    if let Some((opt, _)) = misplaced.iter().find(|(_, bad)| *bad) {
        return Err(format!("{opt} does not apply to `{}`", pos.join(" ")));
    }
    project_cmds::check(&flags, pos[0])?;
    Ok(Args { project, verbose, cmd, flags })
}

/// Set by SIGINT/SIGTERM; doubles as the cancel flag for builds and the stop flag for logcat.
static INTERRUPTED: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_: libc::c_int) {
    // A second Ctrl-C means "now": the ledger reaps our children on the next open.
    if INTERRUPTED.swap(true, Ordering::SeqCst) {
        unsafe { libc::_exit(130) };
    }
}

fn catch_signals() {
    let handler = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
    unsafe {
        libc::signal(libc::SIGINT, handler);
        libc::signal(libc::SIGTERM, handler);
    }
}

fn main() -> ExitCode {
    let raw: Vec<String> = std::env::args().skip(1).collect();
    if let Some(code) = ui_cmds::main(&raw) {
        return code;
    }
    if let Some(code) = sdk_cmds::dispatch(&raw) {
        return code;
    }
    if let Some(code) = lsp_cmds::dispatch(&raw) {
        return code;
    }
    if let Some(code) = git_cmds::dispatch(&raw) {
        return code;
    }
    if let Some(code) = index_cmds::dispatch(&raw) {
        return code;
    }
    if let Some(code) = new_cmds::dispatch(&raw) {
        return code;
    }
    let args = match parse(raw) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("rusty: {e}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    if args.cmd == Cmd::Help {
        println!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    let root = match args.project.clone().map_or_else(std::env::current_dir, std::path::absolute) {
        // Ctx::open canonicalizes too; matching it keeps printed paths project-relative.
        Ok(r) => r.canonicalize().unwrap_or(r),
        Err(e) => {
            eprintln!("rusty: project path: {e}");
            return ExitCode::from(2);
        }
    };
    match run(args, &root) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(e) => {
            eprintln!("rusty: {e:#}");
            ExitCode::FAILURE
        }
    }
}

/// Open the supervisor, run `f`, and shut the supervisor down on every path.
fn supervised(f: impl FnOnce(&Arc<Supervisor>) -> anyhow::Result<bool>) -> anyhow::Result<bool> {
    let sup = Arc::new(Supervisor::open(Supervisor::default_ledger_path())?);
    let r = f(&sup);
    sup.shutdown(SHUTDOWN);
    r
}

fn run(args: Args, root: &Path) -> anyhow::Result<bool> {
    let verbose = args.verbose;
    let flags = args.flags;
    let offline = flags.offline;
    let ctx = |sup: &Arc<Supervisor>| Ctx::open(root, sup.clone()).map(|c| Ctx { offline, ..c });
    match args.cmd {
        Cmd::Help => Ok(true),
        Cmd::Device(cmd) => device_cmds::run(cmd, &project_cmds::opts(&flags), root, verbose),
        Cmd::Debug(a) => debug_cmds::run(&a, root),
        Cmd::Env => {
            let e = env::detect(root)?;
            println!("SDK  {}  ({})", e.sdk.display(), e.sdk_source);
            println!("JDK  {}  {}  ({})", e.java_version, e.java_home.display(), e.java_source);
            for w in &e.warnings {
                println!("warning: {w}");
            }
            Ok(true)
        }
        Cmd::Devices => {
            let devices = adb::devices(&env::detect(root)?)?;
            if devices.is_empty() {
                println!("no devices");
            }
            for d in &devices {
                println!("{}", device_line(d));
            }
            Ok(true)
        }
        Cmd::Build => {
            catch_signals();
            supervised(|sup| {
                let ctx = ctx(sup)?;
                let (b, trace) = ops::build(&ctx, &project_cmds::opts(&flags), &INTERRUPTED, &mut |raw, line| print_line(verbose, raw, line))?;
                println!("{}", build_line(&b, trace.as_deref(), root));
                Ok(b.success)
            })
        }
        Cmd::Run { serial } => {
            catch_signals();
            supervised(|sup| {
                let ctx = ctx(sup)?;
                let r = ops::run(&ctx, &project_cmds::opts(&flags), serial.as_deref(), &INTERRUPTED, &mut |raw, line| print_line(verbose, raw, line))?;
                println!("{}", build_line(&r.build, r.trace.as_deref(), root));
                if let Some(i) = r.install {
                    let what = if i == adb::Install::Skipped { "skipped (unchanged)" } else { "installed" };
                    println!("install: {what} on {}", r.serial);
                }
                if let Some(l) = &r.launch {
                    println!("{}", launch_line(l));
                }
                Ok(r.build.success && r.launch.is_some())
            })
        }
        Cmd::Logcat { serial, until, timeout } => {
            catch_signals();
            supervised(|sup| logcat(&ctx(sup)?, serial.as_deref(), until.as_deref(), timeout))
        }
        Cmd::Trace => {
            let path = kiln_trace::latest(root).ok_or_else(|| anyhow::anyhow!("no trace yet in {}: run `rusty build`", root.display()))?;
            let s = kiln_trace::summarize(&path)?;
            println!("{}  total {}", short(&s.path, root), secs(s.total_ms));
            for (name, ms) in &s.slowest {
                println!("{:>9}  {name}", secs(*ms));
            }
            Ok(true)
        }
        Cmd::EmulatorStart { avd, headless } => supervised(|sup| {
            let serial = emulator::boot(&ctx(sup)?, &avd, headless)?;
            println!("emulator: {serial} booted ({avd})");
            Ok(true)
        }),
        Cmd::EmulatorStop { serial } => supervised(|sup| {
            emulator::kill(&ctx(sup)?, &serial)?;
            println!("emulator: {serial} stopped");
            Ok(true)
        }),
        Cmd::Daemons { stop: false } => supervised(|sup| {
            let entries = sup.entries();
            if entries.is_empty() {
                println!("no Rusty Studio-managed processes");
            }
            for e in entries {
                let mem = kiln_proc::footprint(e.pid).map_or("?".into(), |b| format!("{} MB", b / (1024 * 1024)));
                let exe = Path::new(&e.exe).file_name().map_or(e.exe.clone(), |n| n.to_string_lossy().into_owned());
                println!("{:<13} pid {:<7} {:>8}  {exe}", format!("{:?}", e.kind), e.pid, mem);
            }
            Ok(true)
        }),
        Cmd::Daemons { stop: true } => supervised(|sup| {
            let pids = ops::stop_daemons(sup);
            if pids.is_empty() {
                println!("no daemons to stop");
            }
            for pid in pids {
                println!("stopped pid {pid}");
            }
            Ok(true)
        }),
        Cmd::Project(c) => {
            catch_signals();
            project_cmds::run(&c, &flags, root, verbose, &INTERRUPTED)
        }
        Cmd::Instance => instance_cmds::status(),
        Cmd::Open(p) => instance_cmds::open(&p),
        Cmd::Mcp { http: false, allow } => supervised(|sup| instance_cmds::mcp(root, allow, &|| ctx(sup))),
        Cmd::Mcp { http: true, allow } => {
            catch_signals();
            supervised(|sup| {
                let server = kiln_mcp::HttpServer::start_with(Arc::new(ctx(sup)?), allow)?;
                // The token goes only to the 0600 file, never to stdout.
                println!("MCP on http://{}/mcp (token in {})", server.addr, kiln_mcp::mcp_json_path().display());
                let _ = std::io::stdout().flush();
                while !INTERRUPTED.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(100));
                }
                server.stop();
                Ok(true)
            })
        }
    }
}

fn logcat(ctx: &Ctx, serial: Option<&str>, until: Option<&str>, timeout: Option<Duration>) -> anyhow::Result<bool> {
    let device = ops::pick_device(ctx, serial)?;
    // Inside a project, show that app; the filter follows its pid across restarts.
    let package = ops::mine(ctx);
    let filter = logcat::Filter { package, ..Default::default() };
    let stop = AtomicBool::new(false);
    let timed_out = AtomicBool::new(false);
    let mut found = false;
    let r = std::thread::scope(|s| {
        s.spawn(|| {
            let deadline = timeout.map(|t| Instant::now() + t);
            while !stop.load(Ordering::SeqCst) {
                if INTERRUPTED.load(Ordering::SeqCst) {
                    stop.store(true, Ordering::SeqCst);
                } else if deadline.is_some_and(|d| Instant::now() >= d) {
                    timed_out.store(true, Ordering::SeqCst);
                    stop.store(true, Ordering::SeqCst);
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        });
        let mut out = std::io::stdout().lock();
        let r = logcat::stream(ctx, &device.serial, &filter, &stop, &mut |e| {
            let line = entry_line(&e);
            if writeln!(out, "{line}").is_err() {
                return false; // reader went away (`| head`)
            }
            if until.is_some_and(|u| line.contains(u)) {
                found = true;
                return false;
            }
            true
        });
        stop.store(true, Ordering::SeqCst);
        r
    });
    r?;
    let timed_out = timed_out.load(Ordering::SeqCst);
    if timed_out && !found {
        eprintln!("rusty: logcat: timed out after {} s", timeout.unwrap_or_default().as_secs_f64());
    }
    Ok(found || (until.is_none() && !timed_out))
}

fn print_line(verbose: bool, raw: &str, line: &Line) {
    if verbose {
        println!("{raw}");
        return;
    }
    match line {
        Line::Task(t) => println!("  {:<48} {:>8}", t.path, secs(t.end_ms.saturating_sub(t.start_ms))),
        Line::Problem(p) => {
            let mut at = p.file.as_ref().map_or(String::new(), |f| f.display().to_string());
            for n in [p.line, p.col].into_iter().flatten() {
                at.push_str(&format!(":{n}"));
            }
            let sev = if p.severity == Severity::Error { "e" } else { "w" };
            if at.is_empty() {
                println!("{sev}: {}", p.message);
            } else {
                println!("{sev}: {at}: {}", p.message);
            }
        }
        _ => {}
    }
}

fn secs(ms: u64) -> String {
    format!("{:.2} s", ms as f64 / 1000.0)
}

/// A path relative to the project when it is inside it.
fn short(p: &Path, root: &Path) -> String {
    p.strip_prefix(root).unwrap_or(p).display().to_string()
}

fn plural(n: usize, word: &str) -> String {
    format!("{n} {word}{}", if n == 1 { "" } else { "s" })
}

/// `BUILD OK in 0.41 s · 36 tasks · apk app-debug.apk · trace .kiln/traces/…`
fn build_line(b: &BuildResult, trace: Option<&Path>, root: &Path) -> String {
    let status = if b.cancelled {
        "CANCELLED"
    } else if b.success {
        "OK"
    } else {
        "FAILED"
    };
    let mut parts = vec![format!("BUILD {status} in {}", secs(b.duration_ms)), plural(b.tasks.len(), "task")];
    let errors = b.problems.iter().filter(|p| p.severity == Severity::Error).count();
    let warnings = b.problems.len() - errors;
    if errors > 0 {
        parts.push(plural(errors, "error"));
    }
    if warnings > 0 {
        parts.push(plural(warnings, "warning"));
    }
    if let Some(apk) = b.apks.first().and_then(|a| a.file_name()) {
        let kind = if apk.to_string_lossy().ends_with(".aab") { "aab" } else { "apk" };
        parts.push(format!("{kind} {}", apk.to_string_lossy()));
    }
    if let Some(t) = trace {
        parts.push(format!("trace {}", short(t, root)));
    }
    if b.config_cache_fallback {
        parts.push("configuration cache rejected, retried without".into());
    }
    if !b.success {
        parts.push(format!("log {}", b.log.display()));
    }
    parts.join(" · ")
}

/// `launch: dev.kiln.hello/.MainActivity TotalTime 848 ms (COLD) pid 1234`
fn launch_line(l: &adb::Launch) -> String {
    let mut s = format!("launch: {}", l.component);
    if let Some(t) = l.total_time_ms {
        s.push_str(&format!(" TotalTime {t} ms"));
    }
    if let Some(state) = &l.launch_state {
        s.push_str(&format!(" ({state})"));
    }
    if let Some(pid) = l.pid {
        s.push_str(&format!(" pid {pid}"));
    }
    s
}

fn device_line(d: &adb::Device) -> String {
    let mut s = format!("{}  {}", d.serial, d.state);
    for part in [d.model.clone(), d.api.map(|a| format!("API {a}")), d.abi.clone(), d.avd.as_ref().map(|a| format!("avd {a}"))]
        .into_iter()
        .flatten()
    {
        s.push_str("  ");
        s.push_str(&part);
    }
    s
}

/// `HH:MM:SS.mmm  I KilnHello: onCreate`, local time.
fn entry_line(e: &logcat::Entry) -> String {
    format!("{}  {} {}: {}", clock(e.epoch), e.level, e.tag, e.msg)
}

fn clock(epoch: f64) -> String {
    let ms = (epoch * 1000.0).round() as i64;
    let t = ms.div_euclid(1000) as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: both pointers are valid for the call; localtime_r is the thread-safe variant.
    unsafe { libc::localtime_r(&t, &mut tm) };
    format!("{:02}:{:02}:{:02}.{:03}", tm.tm_hour, tm.tm_min, tm.tm_sec, ms.rem_euclid(1000))
}

#[cfg(test)]
mod tests {
    use super::*;
    use kiln_android::build::Problem;

    fn p(s: &str) -> Result<Args, String> {
        parse(s.split_whitespace().map(String::from).collect())
    }

    fn cmd(s: &str) -> Cmd {
        p(s).unwrap().cmd
    }

    #[test]
    fn parses_commands() {
        assert_eq!(cmd("env"), Cmd::Env);
        assert_eq!(cmd("run --serial emulator-5554"), Cmd::Run { serial: Some("emulator-5554".into()) });
        assert_eq!(
            cmd("logcat --until onCreate --timeout 30"),
            Cmd::Logcat { serial: None, until: Some("onCreate".into()), timeout: Some(Duration::from_secs(30)) }
        );
        assert_eq!(cmd("emulator start Pixel --headless"), Cmd::EmulatorStart { avd: "Pixel".into(), headless: true });
        assert_eq!(cmd("emulator stop emulator-5556"), Cmd::EmulatorStop { serial: "emulator-5556".into() });
        assert_eq!(cmd("daemons stop"), Cmd::Daemons { stop: true });
        assert_eq!(cmd("instance"), Cmd::Instance);
        assert_eq!(cmd("open some/where"), Cmd::Open("some/where".into()));
        assert_eq!(cmd("./proj"), Cmd::Open("./proj".into()));
        assert_eq!(cmd("."), Cmd::Open(".".into()));
        assert_eq!(cmd("mcp --http"), Cmd::Mcp { http: true, allow: Default::default() });
        assert_eq!(cmd("--help"), Cmd::Help);
        let a = p("build --project /tmp/x -v").unwrap();
        assert_eq!((a.project, a.verbose, a.cmd), (Some(PathBuf::from("/tmp/x")), true, Cmd::Build));
    }

    #[test]
    fn rejects_bad_usage() {
        for bad in ["", "bogus", "build extra", "build --serial x", "logcat --timeout soon", "logcat --timeout -1",
            "run --serial", "devices --http", "emulator start", "build --wat", "--project"]
        {
            assert!(p(bad).is_err(), "{bad:?}");
        }
    }

    fn result(success: bool, problems: Vec<Problem>) -> BuildResult {
        BuildResult {
            success,
            cancelled: false,
            duration_ms: 410,
            problems,
            tasks: vec![],
            apks: vec!["/p/app/build/outputs/apk/debug/app-debug.apk".into()],
            application_id: None,
            command: String::new(),
            log: "/c/build.log".into(),
            config_cache_fallback: false,
        }
    }

    #[test]
    fn summary_lines() {
        let root = Path::new("/p");
        let trace = Path::new("/p/.kiln/traces/20261215-000000-000.json");
        assert_eq!(
            build_line(&result(true, vec![]), Some(trace), root),
            "BUILD OK in 0.41 s · 0 tasks · apk app-debug.apk · trace .kiln/traces/20261215-000000-000.json"
        );
        let err = Problem { severity: Severity::Error, file: None, line: None, col: None, message: "x".into(), source: "kotlinc".into() };
        let failed = BuildResult { apks: vec![], ..result(false, vec![err]) };
        assert_eq!(build_line(&failed, None, root), "BUILD FAILED in 0.41 s · 0 tasks · 1 error · log /c/build.log");

        let l = adb::Launch {
            component: "dev.kiln.hello/.MainActivity".into(),
            total_time_ms: Some(848),
            launch_state: Some("COLD".into()),
            pid: Some(1234),
        };
        assert_eq!(launch_line(&l), "launch: dev.kiln.hello/.MainActivity TotalTime 848 ms (COLD) pid 1234");
    }

    #[test]
    fn logcat_line() {
        let e = logcat::Entry {
            epoch: 1797267612.157,
            uid: "10149".into(),
            pid: 2020,
            tid: 2020,
            level: 'I',
            tag: "KilnHello".into(),
            msg: "onCreate".into(),
        };
        let line = entry_line(&e);
        // Hours and minutes depend on the time zone; seconds and millis do not.
        assert!(line.ends_with(":12.157  I KilnHello: onCreate"), "{line}");
        assert_eq!(line.len(), "00:00:12.157  I KilnHello: onCreate".len());
    }
}
