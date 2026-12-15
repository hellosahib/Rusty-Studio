//! Gradle builds: the command, line-by-line parsing, daemon adoption and build outputs.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Context;
use kiln_proc::{GRADLEW_LADDER, Kind};
use kiln_trace::TaskTiming;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::sync::{self, Model};
use crate::{Ctx, cache_dir, project, pump_lines};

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
    Finished {
        success: bool,
    },
    Other,
}

/// Pure parser for AGPBI JSON (0-based positions, +1), kotlinc `e:`/`w:`, aapt2 `ERROR:`
/// (dropped when its AGPBI twin was seen: the caller dedups on message), javac, KILN-TASK,
/// KILN-DAEMON and BUILD SUCCESSFUL/FAILED.
pub fn parse_line(line: &str) -> Line {
    let t = line.trim();
    if let Some(task) = kiln_trace::parse_task_line(t) {
        return Line::Task(task);
    }
    if let Some(pid) = kiln_trace::parse_daemon_line(t) {
        return Line::Daemon(pid);
    }
    if t.starts_with("Starting a Gradle Daemon") {
        return Line::DaemonStarted;
    }
    if t.starts_with("BUILD SUCCESSFUL") {
        return Line::Finished { success: true };
    }
    if t.starts_with("BUILD FAILED") {
        return Line::Finished { success: false };
    }
    let problem = if let Some(json) = t.strip_prefix("AGPBI: ") {
        agpbi(json)
    } else if let Some(rest) = t.strip_prefix("e: ") {
        Some(kotlinc(Severity::Error, rest))
    } else if let Some(rest) = t.strip_prefix("w: ") {
        Some(kotlinc(Severity::Warning, rest))
    } else if t.starts_with("ERROR:") {
        aapt2(t)
    } else {
        javac(t)
    };
    problem.map_or(Line::Other, Line::Problem)
}

/// `AGPBI: {"kind":"error","text":…,"sources":[{"file":…,"position":{"startLine":5,…}}],
/// "original":…,"tool":"AAPT"}`. When `original` is a parseable aapt2 line its message is the
/// specific one ("text" is a generic "Android resource linking failed"), which also makes the
/// AGPBI problem equal to its plain echo for dedup.
fn agpbi(json: &str) -> Option<Problem> {
    let v: Value = serde_json::from_str(json).ok()?;
    let severity = match v["kind"].as_str()? {
        "error" => Severity::Error,
        "warning" => Severity::Warning,
        _ => return None,
    };
    let src = &v["sources"][0];
    let file = src["file"]
        .as_str()
        .or_else(|| src["file"]["path"].as_str())
        .map(PathBuf::from);
    let pos = |k: &str| src["position"][k].as_u64().map(|n| n as u32 + 1);
    let echo = v["original"].as_str().and_then(|o| aapt2(o.trim()));
    let message = match &echo {
        Some(p) => p.message.clone(),
        None => v["text"].as_str().unwrap_or_default().to_string(),
    };
    Some(Problem {
        severity,
        file,
        line: pos("startLine"),
        col: pos("startColumn"),
        message,
        source: format!("AGPBI:{}", v["tool"].as_str().unwrap_or("?")),
    })
}

/// `file:///p/A.kt:10:54 msg`, or a message with no location.
fn kotlinc(severity: Severity, rest: &str) -> Problem {
    let rest = rest.strip_prefix("file://").unwrap_or(rest);
    let (file, line, col, message) = match split_loc(rest, ' ') {
        Some((f, l, c, m)) => (Some(PathBuf::from(f)), Some(l), Some(c), m),
        None => (None, None, None, rest),
    };
    Problem {
        severity,
        file,
        line,
        col,
        message: message.to_string(),
        source: "kotlinc".into(),
    }
}

/// `ERROR: /p/AndroidManifest.xml:6:77-85: AAPT: error: msg`.
fn aapt2(t: &str) -> Option<Problem> {
    let rest = t.strip_prefix("ERROR:")?.trim_start();
    let (loc, msg) = rest.split_once(": AAPT: error: ")?;
    let loc = match loc.rsplit_once('-') {
        Some((head, tail)) if tail.bytes().all(|b| b.is_ascii_digit()) => head,
        _ => loc,
    };
    let (file, line, col) = match split_loc(loc, '\0') {
        Some((f, l, c, _)) => (Some(PathBuf::from(f)), Some(l), Some(c)),
        None => (Some(PathBuf::from(loc)), None, None),
    };
    Some(Problem {
        severity: Severity::Error,
        file,
        line,
        col,
        message: msg.to_string(),
        source: "aapt2".into(),
    })
}

/// `/p/A.java:12: error: msg` / `warning: msg`.
fn javac(t: &str) -> Option<Problem> {
    let at = t.find(".java:")? + 5;
    let (file, rest) = (&t[..at], &t[at + 1..]);
    let (line, rest) = rest.split_once(": ")?;
    let line = line.parse().ok()?;
    let (severity, msg) = if let Some(m) = rest.strip_prefix("error: ") {
        (Severity::Error, m)
    } else {
        (Severity::Warning, rest.strip_prefix("warning: ")?)
    };
    Some(Problem {
        severity,
        file: Some(file.into()),
        line: Some(line),
        col: None,
        message: msg.to_string(),
        source: "javac".into(),
    })
}

/// Split `path:line:col<sep>rest` at the first `:<digits>:<digits>` followed by `sep` (or the
/// end of the string).
fn split_loc(s: &str, sep: char) -> Option<(&str, u32, u32, &str)> {
    for (i, _) in s.match_indices(':') {
        let tail = &s[i + 1..];
        let Some((l, tail)) = tail.split_once(':') else {
            continue;
        };
        let digits = tail
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(tail.len());
        let (c, after) = tail.split_at(digits);
        let rest = if after.is_empty() {
            ""
        } else if let Some(r) = after.strip_prefix(sep) {
            r
        } else {
            continue;
        };
        if let (Ok(l), Ok(c)) = (l.parse(), c.parse()) {
            return Some((&s[..i], l, c, rest));
        }
    }
    None
}

/// Keep one copy of each problem. The AGPBI twin and its plain echo have the same file, line,
/// column and message; the AGPBI one wins whichever arrives first (stdout and stderr interleave).
fn push_dedup(problems: &mut Vec<Problem>, p: Problem) {
    let same = |q: &Problem| {
        q.file == p.file && q.line == p.line && q.col == p.col && q.message == p.message
    };
    match problems.iter().position(same) {
        Some(i) if p.source.starts_with("AGPBI:") && !problems[i].source.starts_with("AGPBI:") => {
            problems[i] = p
        }
        Some(_) => {}
        None => problems.push(p),
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum OutputKind {
    #[default]
    Apk,
    Aab,
}

#[derive(Clone, Debug, Default)]
pub struct Opts {
    /// An explicit task (tests, lint): run as given, no outputs read. A bare name runs on the
    /// app module. When None, module, variant and kind pick the task.
    pub task: Option<String>,
    /// Gradle path, ":app"; defaults to the app module.
    pub module: Option<String>,
    /// Defaults to the module's first debuggable variant ("debug", "freeDebug").
    pub variant: Option<String>,
    pub kind: OutputKind,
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
    /// The APKs, or the .aab for an AAB build.
    pub apks: Vec<PathBuf>,
    pub application_id: Option<String>,
    /// The exact command line that ran.
    pub command: String,
    /// Full output, spilled to ~/Library/Caches/Kiln/projects/<hash>/build-logs/<ts>.log.
    pub log: PathBuf,
    /// True when the configuration cache was rejected and the build was retried without it.
    pub config_cache_fallback: bool,
}

/// What one gradlew invocation produced.
#[derive(Default)]
pub(crate) struct Attempt {
    pub success: bool,
    pub problems: Vec<Problem>,
    pub tasks: Vec<TaskTiming>,
    pub daemon: Option<u32>,
    pub daemon_started: bool,
    pub cc_rejected: bool,
}

/// The task to run and where its outputs are listed.
#[derive(Clone, Debug, PartialEq)]
pub struct Target {
    pub module: String,
    pub variant: String,
    /// With the module path: ":app:assembleFreeDebug".
    pub task: String,
    /// The redirect file for the APK or bundle listing; None for a library.
    pub listing: Option<PathBuf>,
    pub application_id: Option<String>,
}

/// ":app" for "app" or ":app".
pub fn module_path(m: &str) -> String {
    if m.starts_with(':') {
        m.to_string()
    } else {
        format!(":{m}")
    }
}

/// The module (default: the app module, [`sync::app_module`]) and variant (default: its first
/// debuggable variant in the model, else "debug").
pub fn module_variant(
    project: &project::Project,
    model: Option<&Model>,
    module: Option<&str>,
    variant: Option<&str>,
) -> anyhow::Result<(String, String)> {
    let module = match module {
        Some(m) => module_path(m),
        None => sync::require_app_module(project, model)?,
    };
    let m = model.and_then(|m| m.module(&module));
    let variant = match (variant, m) {
        (Some(v), Some(m)) if m.variant(v).is_none() => anyhow::bail!(
            "{module} has no variant {v} (variants: {})",
            m.variants
                .iter()
                .map(|v| v.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ),
        (Some(v), _) => v.to_string(),
        (None, m) => m
            .and_then(|m| m.default_variant())
            .map_or("debug".to_string(), |v| v.name.clone()),
    };
    Ok((module, variant))
}

/// "assemble<Variant>" / "bundle<Variant>" and the redirect file: from the model when it knows
/// the module, else by AGP's naming convention.
pub fn target(
    project: &project::Project,
    model: Option<&Model>,
    opts: &Opts,
) -> anyhow::Result<Target> {
    let (module, variant) = module_variant(
        project,
        model,
        opts.module.as_deref(),
        opts.variant.as_deref(),
    )?;
    let in_module = |t: &str| format!("{}:{t}", module.trim_end_matches(':'));
    let v = model
        .and_then(|m| m.module(&module))
        .and_then(|m| m.variant(&variant));
    let (task, listing) = match (v, opts.kind) {
        (Some(v), OutputKind::Apk) => (v.assemble_task.clone(), v.apk_listing.clone()),
        (Some(v), OutputKind::Aab) => (
            v.bundle_task.clone().with_context(|| {
                format!("{module} builds no bundle (only application modules do)")
            })?,
            v.bundle_listing.clone(),
        ),
        (None, kind) => {
            let v = upper_first(&variant);
            let (task, dir, what) = match kind {
                OutputKind::Apk => ("assemble", "apk", "Apk"),
                OutputKind::Aab => ("bundle", "bundle", "Bundle"),
            };
            let redirect = project.module_dir(&module).join(format!(
                "build/intermediates/{dir}_ide_redirect_file/{variant}/create{v}{what}ListingFileRedirect/redirect.txt"
            ));
            (format!("{task}{v}"), Some(redirect))
        }
    };
    Ok(Target {
        task: in_module(&task),
        listing,
        application_id: v.and_then(|v| v.application_id.clone()),
        module,
        variant,
    })
}

/// Run `gradlew --console=plain -Pandroid.injected.invoked.from.ide=true
/// --configuration-cache --build-cache -Dorg.gradle.daemon.idletimeout=900000 --init-script <kiln>
/// <task>` with JAVA_HOME set.
/// Never edits org.gradle.jvmargs, never runs --stop. Streams parsed lines to `on_line` as
/// they arrive. Adopts a daemon this build started into the supervisor's ledger. Saves the
/// result to `<root>/.kiln/last-build.json` (explicit tasks: `last-task.json`). `cancel` makes it
/// walk GRADLEW_LADDER.
pub fn run(
    ctx: &Ctx,
    opts: &Opts,
    cancel: &AtomicBool,
    on_line: &mut dyn FnMut(&str, &Line),
) -> anyhow::Result<BuildResult> {
    let root = &ctx.project.root;
    let gradlew = gradlew(ctx)?;
    let (task, target) = match opts.task.as_deref() {
        Some(t) if t.starts_with(':') => (t.to_string(), None),
        Some(t) => {
            // A bare task runs in the app module, which may be known only after a sync.
            let model = || sync::load(root).and_then(|s| s.model);
            if sync::app_module(&ctx.project, model().as_ref()).is_none() {
                sync::ensure(ctx, cancel, on_line)?;
            }
            let app = sync::require_app_module(&ctx.project, model().as_ref())?;
            (format!("{}:{t}", app.trim_end_matches(':')), None)
        }
        None => {
            let model = sync::load(root).and_then(|s| s.model);
            let t = target(&ctx.project, model.as_ref(), opts)?;
            (t.task.clone(), Some(t))
        }
    };
    let init =
        kiln_trace::install_init_script(&cache_dir()).context("writing the Kiln init script")?;
    let log = log_path(root);
    fs::create_dir_all(log.parent().unwrap())?;
    let mut log_file = std::io::BufWriter::new(fs::File::create(&log)?);

    let started = Instant::now();
    let started_us = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros() as u64;

    let gargs = |cc| {
        let mut a = gradle_args(opts, &init, &task, cc);
        if ctx.offline {
            a.push("--offline".into());
        }
        a
    };
    let mut args = gargs(true);
    let mut attempt = attempt(ctx, &gradlew, &args, cancel, &mut log_file, on_line)?;
    // Per attempt: the retry may land on another daemon, which this build did not start.
    adopt_gradle_daemon(ctx, attempt.daemon, attempt.daemon_started, started_us);
    let mut fallback = false;
    if !attempt.success && attempt.cc_rejected && !cancel.load(Ordering::Relaxed) {
        fallback = true;
        args = gargs(false);
        attempt = self::attempt(ctx, &gradlew, &args, cancel, &mut log_file, on_line)?;
        adopt_gradle_daemon(ctx, attempt.daemon, attempt.daemon_started, started_us);
    }
    log_file.flush()?;
    adopt_kotlin_daemons(ctx, started_us);

    let cancelled = cancel.load(Ordering::Relaxed);
    let success = attempt.success && !cancelled;
    let mut apks = Vec::new();
    let mut application_id = target.as_ref().and_then(|t| t.application_id.clone());
    if success
        && let Some(listing) = target.as_ref().and_then(|t| t.listing.as_ref())
        && let Ok((files, id)) = outputs(listing)
    {
        apks = files;
        application_id = application_id.or(id);
    }
    let application_id = application_id.or_else(|| ctx.project.application_id.clone());
    let result = BuildResult {
        success,
        cancelled,
        duration_ms: started.elapsed().as_millis() as u64,
        problems: attempt.problems,
        tasks: attempt.tasks,
        apks,
        application_id,
        command: std::iter::once(gradlew.to_string_lossy().into_owned())
            .chain(args)
            .map(quote)
            .collect::<Vec<_>>()
            .join(" "),
        log,
        config_cache_fallback: fallback,
    };
    // Explicit tasks (tests, lint, run_gradle_task) go to last-task.json, so last-build.json
    // keeps the last app build: its outputs and app id are what run and `package:mine` use.
    save_last(root, &result, if opts.task.is_some() { "last-task.json" } else { "last-build.json" })?;
    Ok(result)
}

/// 15 minutes, the spec's default idle stop for JVM children.
pub(crate) const DAEMON_IDLE_MS: u64 = 15 * 60 * 1000;

fn gradle_args(opts: &Opts, init: &Path, task: &str, cc: bool) -> Vec<String> {
    let mut a = vec![
        "--console=plain".to_string(),
        "-Pandroid.injected.invoked.from.ide=true".into(),
    ];
    if let (Some(api), Some(abi)) = (opts.device_api, &opts.device_abi) {
        a.push(format!("-Pandroid.injected.build.api={api}"));
        a.push(format!("-Pandroid.injected.build.abi={abi}"));
    }
    a.push(
        if cc {
            "--configuration-cache"
        } else {
            "--no-configuration-cache"
        }
        .into(),
    );
    a.push("--build-cache".into());
    // Spec: idle JVM children stop after 15 minutes. Gradle's own timeout only applies to a daemon
    // this build starts (observed: a -D here set a new daemon's timeout, and it is not part of
    // daemon compatibility, so the terminal's daemon is reused untouched).
    a.push(format!("-Dorg.gradle.daemon.idletimeout={DAEMON_IDLE_MS}"));
    a.push("--init-script".into());
    a.push(init.to_string_lossy().into_owned());
    a.push(task.into());
    a
}

pub(crate) fn attempt(
    ctx: &Ctx,
    exe: &Path,
    args: &[String],
    cancel: &AtomicBool,
    log: &mut impl Write,
    on_line: &mut dyn FnMut(&str, &Line),
) -> anyhow::Result<Attempt> {
    let mut cmd = ctx.env.command(exe);
    cmd.args(args)
        .current_dir(&ctx.project.root)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = ctx
        .sup
        .spawn(Kind::Gradle, &mut cmd)
        .context("starting gradlew")?;
    let pid = child.id();
    let (tx, rx) = mpsc::channel();
    let (out, err) = (child.stdout.take().unwrap(), child.stderr.take().unwrap());
    let tx2 = tx.clone();
    std::thread::spawn(move || pump_lines(out, tx));
    std::thread::spawn(move || pump_lines(err, tx2));

    let mut a = Attempt::default();
    let (mut stopped, mut exited_at) = (false, None::<Instant>);
    let mut what_went_wrong: Option<String> = None;
    loop {
        if cancel.load(Ordering::Relaxed) && !stopped {
            stopped = true;
            // Blocks up to the ladder's 10 s; the readers keep buffering meanwhile.
            // stop() reaps the child: never wait on or kill it afterwards.
            ctx.sup.stop(pid, GRADLEW_LADDER);
        }
        let line = match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(l) => l,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                // A daemon that inherited a pipe must not keep the build "running".
                let gone = stopped || child.try_wait().ok().flatten().is_some();
                if gone
                    && exited_at.get_or_insert_with(Instant::now).elapsed() > Duration::from_secs(1)
                {
                    break;
                }
                continue;
            }
        };
        writeln!(log, "{line}")?;
        let parsed = parse_line(&line);
        match &parsed {
            Line::Task(t) => a.tasks.push(t.clone()),
            Line::Daemon(p) => a.daemon = Some(*p),
            Line::DaemonStarted => a.daemon_started = true,
            Line::Problem(p) => push_dedup(&mut a.problems, p.clone()),
            Line::Finished { success } => a.success = *success,
            Line::Other => {
                if line.contains("Configuration cache problems found")
                    || line.contains("Configuration cache state could not be cached")
                {
                    a.cc_rejected = true;
                }
                // The "* What went wrong:" block, kept as a gradle problem if nothing else explains the failure.
                if line.starts_with("* What went wrong:") {
                    what_went_wrong = Some(String::new());
                } else if let Some(w) = &mut what_went_wrong {
                    if line.starts_with("* ") {
                        let msg = std::mem::take(w);
                        what_went_wrong = None;
                        if !msg.is_empty() {
                            a.problems.push(gradle_problem(msg));
                        }
                    } else if !line.trim().is_empty() {
                        if !w.is_empty() {
                            w.push('\n');
                        }
                        w.push_str(line.trim());
                    }
                }
            }
        }
        on_line(&line, &parsed);
    }
    if !stopped {
        let status = child.wait()?;
        a.success &= status.success();
        ctx.sup.forget(pid);
    } else {
        // stop() reaped it already.
        a.success = false;
    }
    // A gradle problem only when no tool problem explains the failure.
    if a.problems.iter().any(|p| p.source != "gradle") {
        a.problems.retain(|p| p.source != "gradle");
    }
    Ok(a)
}

fn gradle_problem(message: String) -> Problem {
    Problem {
        severity: Severity::Error,
        file: None,
        line: None,
        col: None,
        message,
        source: "gradle".into(),
    }
}

/// Adopt the Gradle daemon if this build printed "Starting a Gradle Daemon", or if it is
/// unknown to the ledger and started after the build did.
pub(crate) fn adopt_gradle_daemon(
    ctx: &Ctx,
    daemon: Option<u32>,
    started: bool,
    build_start_us: u64,
) {
    let Some(pid) = daemon else { return };
    if ctx.sup.entries().iter().any(|e| e.pid == pid) {
        return;
    }
    if started || kiln_proc::start_time(pid).is_some_and(|t| t >= build_start_us) {
        let _ = ctx.sup.adopt(Kind::GradleDaemon, pid);
    }
}

/// Adopt every KotlinCompileDaemon that started after the build did and is not in the ledger.
/// The Gradle daemon spawns it mid-build, so by the end of the build it is there.
pub(crate) fn adopt_kotlin_daemons(ctx: &Ctx, build_start_us: u64) {
    let known: Vec<u32> = ctx.sup.entries().iter().map(|e| e.pid).collect();
    for pid in kiln_proc::find_by_argv("KotlinCompileDaemon") {
        let new = kiln_proc::start_time(pid).is_some_and(|t| t >= build_start_us);
        if new && !known.contains(&pid) {
            let _ = ctx.sup.adopt(Kind::KotlinDaemon, pid);
        }
    }
}

pub(crate) fn upper_first(s: &str) -> String {
    let mut c = s.chars();
    c.next()
        .map(|f| f.to_uppercase().chain(c).collect())
        .unwrap_or_default()
}

fn quote(s: String) -> String {
    if s.contains([' ', '"', '\'']) {
        format!("'{}'", s.replace('\'', "'\\''"))
    } else {
        s
    }
}

/// `~/Library/Caches/Kiln/projects/<hash>/build-logs/<epoch ms>.log`; the newest 50 are kept.
pub(crate) fn log_path(root: &Path) -> PathBuf {
    let hash = sync::fnv1a(root.to_string_lossy().as_bytes());
    let dir = cache_dir().join(format!("projects/{hash:016x}/build-logs"));
    if let Ok(rd) = fs::read_dir(&dir) {
        let mut logs: Vec<PathBuf> = rd.filter_map(|e| Some(e.ok()?.path())).collect();
        logs.sort();
        for old in &logs[..logs.len().saturating_sub(49)] {
            let _ = fs::remove_file(old);
        }
    }
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    dir.join(format!("{ms}.log"))
}

fn save_last(root: &Path, r: &BuildResult, name: &str) -> anyhow::Result<()> {
    let dir = root.join(".kiln");
    fs::create_dir_all(&dir)?;
    let ignore = dir.join(".gitignore");
    if !ignore.exists() {
        fs::write(&ignore, "*\n")?;
    }
    // Temp file and rename: MCP in another process may be reading it.
    let tmp = dir.join(format!(".{name}.{}", std::process::id()));
    fs::write(&tmp, serde_json::to_vec_pretty(r)?)?;
    fs::rename(&tmp, dir.join(name))?;
    Ok(())
}

/// The outputs (APKs, or the .aab) and the application id, from a redirect file
/// (`listingFile=<relative path>`) and the output-metadata.json it points at.
pub fn outputs(redirect: &Path) -> anyhow::Result<(Vec<PathBuf>, Option<String>)> {
    let text =
        fs::read_to_string(redirect).with_context(|| format!("reading {}", redirect.display()))?;
    let listing = text
        .lines()
        .find_map(|l| l.strip_prefix("listingFile="))
        .with_context(|| format!("no listingFile= in {}", redirect.display()))?;
    let metadata = redirect.parent().unwrap().join(listing.trim());
    let meta: Value = serde_json::from_slice(
        &fs::read(&metadata).with_context(|| format!("reading {}", metadata.display()))?,
    )?;
    let dir = metadata.parent().unwrap();
    let apks: Vec<PathBuf> = meta["elements"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|e| e["outputFile"].as_str())
        .map(|f| normalize(&dir.join(f)))
        .collect();
    let id = meta["applicationId"].as_str().map(String::from);
    anyhow::ensure!(
        !apks.is_empty(),
        "no output listed in {}",
        metadata.display()
    );
    Ok((apks, id))
}

/// `<root>/gradlew`. Without one, an error that names the ways forward: Kiln never writes a
/// wrapper on its own.
pub fn gradlew(ctx: &Ctx) -> anyhow::Result<PathBuf> {
    let root = &ctx.project.root;
    let g = root.join("gradlew");
    if g.exists() {
        return Ok(g);
    }
    anyhow::bail!("{}", no_wrapper_message(root, &gradle_installs(&ctx.env)))
}

fn no_wrapper_message(root: &Path, installs: &[(PathBuf, String)]) -> String {
    let mut m = format!(
        "{} has no gradlew, and Kiln never writes a Gradle wrapper on its own. Either:\n",
        root.display()
    );
    if installs.is_empty() {
        m += "  - install Gradle, then run `kiln wrapper --gradle-version <v>`\n";
    } else {
        m += "  - write one with a Gradle you pick: `kiln wrapper --gradle-version <v> --gradle <path>`, from:\n";
        for (p, v) in installs {
            m += &format!("      {v:<22} {}\n", p.display());
        }
        m += &format!(
            "  - or run `kiln wrapper --gradle-version <v>`, which uses {}\n",
            installs[0].0.display()
        );
    }
    m + "<v> must be a Gradle version your Android Gradle Plugin supports (AGP 8.13 needs Gradle 8.13 or newer)."
}

/// Gradle installs: `~/.gradle/wrapper/dists/gradle-<v>-<bin|all>/<hash>/gradle-<v>/bin/gradle`,
/// newest stable first, then `gradle` on the login shell's PATH. Each with its version label.
pub fn gradle_installs(env: &crate::env::Env) -> Vec<(PathBuf, String)> {
    let mut dists = Vec::new();
    let base = crate::home().join(".gradle/wrapper/dists");
    for dist in fs::read_dir(&base).into_iter().flatten().flatten() {
        for hash in fs::read_dir(dist.path()).into_iter().flatten().flatten() {
            for g in fs::read_dir(hash.path()).into_iter().flatten().flatten() {
                let name = g.file_name().to_string_lossy().into_owned();
                let bin = g.path().join("bin/gradle");
                if let Some(v) = name.strip_prefix("gradle-")
                    && bin.is_file()
                    && !dists.iter().any(|(p, _)| *p == bin)
                {
                    dists.push((bin, v.to_string()));
                }
            }
        }
    }
    // Stable before pre-release, then by numeric parts, newest first.
    let key = |v: &str| {
        let nums: Vec<u32> = v.split(['.', '-']).map_while(|p| p.parse().ok()).collect();
        (!v.contains('-'), nums)
    };
    dists.sort_by_key(|d| std::cmp::Reverse(key(&d.1)));
    let path = env
        .vars
        .iter()
        .find(|(k, _)| k == "PATH")
        .map(|(_, v)| v.clone())
        .or_else(|| std::env::var("PATH").ok())
        .unwrap_or_default();
    if let Some(g) = path
        .split(':')
        .map(|d| Path::new(d).join("gradle"))
        .find(|g| g.is_file())
    {
        dists.push((g, "on PATH".into()));
    }
    dists
}

/// `<gradle> --no-daemon wrapper --gradle-version <v>` in the project, only on the user's
/// `kiln wrapper` command. Refuses when a gradlew exists. `--no-daemon`: no daemon of another
/// Gradle version is left behind.
pub fn wrapper(
    ctx: &Ctx,
    version: &str,
    gradle: Option<&Path>,
    cancel: &AtomicBool,
    on_line: &mut dyn FnMut(&str, &Line),
) -> anyhow::Result<bool> {
    let root = &ctx.project.root;
    anyhow::ensure!(
        !root.join("gradlew").exists(),
        "{} already has a gradlew",
        root.display()
    );
    let gradle = match gradle {
        Some(g) => g.to_path_buf(),
        None => gradle_installs(&ctx.env)
            .into_iter()
            .next()
            .map(|(p, _)| p)
            .context(
                "no Gradle install in ~/.gradle/wrapper/dists or on PATH: pass --gradle <path>",
            )?,
    };
    let args: Vec<String> = [
        "--console=plain",
        "--no-daemon",
        "wrapper",
        "--gradle-version",
        version,
    ]
    .map(String::from)
    .into();
    let mut log = std::io::sink();
    let a = attempt(ctx, &gradle, &args, cancel, &mut log, on_line)?;
    Ok(a.success && root.join("gradlew").exists())
}

/// Drop `..` segments lexically, so the path reads well in the UI.
fn normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            c => out.push(c),
        }
    }
    out
}

/// `<root>/.kiln/last-build.json`: the last app build (assemble or bundle), if one ran.
pub fn last(project_root: &Path) -> Option<BuildResult> {
    serde_json::from_slice(&fs::read(project_root.join(".kiln/last-build.json")).ok()?).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn data(name: &str) -> String {
        fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/data")
                .join(name),
        )
        .unwrap()
    }

    fn problems(log: &str) -> Vec<Problem> {
        let mut out = Vec::new();
        for l in log.lines() {
            if let Line::Problem(p) = parse_line(l) {
                push_dedup(&mut out, p);
            }
        }
        out
    }

    #[test]
    fn kotlinc_error_from_log() {
        let log = data("build-kt.log");
        let ps = problems(&log);
        assert_eq!(ps.len(), 1);
        let p = &ps[0];
        assert_eq!(p.severity, Severity::Error);
        assert!(
            p.file
                .as_ref()
                .unwrap()
                .ends_with("dev/kiln/hello/MainActivity.kt")
        );
        assert!(p.file.as_ref().unwrap().is_absolute());
        assert_eq!((p.line, p.col), (Some(10), Some(54)));
        assert_eq!(p.message, "Unresolved reference 'undefinedThing'.");
        assert_eq!(p.source, "kotlinc");
        assert!(
            log.lines()
                .any(|l| parse_line(l) == Line::Finished { success: false })
        );
    }

    #[test]
    fn aapt2_error_from_log() {
        let ps = problems(&data("build-err.log"));
        assert_eq!(ps.len(), 1);
        let p = &ps[0];
        assert!(
            p.file
                .as_ref()
                .unwrap()
                .ends_with("app/src/main/AndroidManifest.xml")
        );
        assert_eq!((p.line, p.col), (Some(6), Some(77)));
        assert!(p.message.starts_with("unexpected element <bogus> found in"));
        assert_eq!(p.source, "aapt2");
    }

    #[test]
    fn clean_logs_have_no_problems() {
        for name in ["build1.log", "build2.log"] {
            let log = data(name);
            assert!(problems(&log).is_empty(), "{name}");
            assert!(
                log.lines()
                    .any(|l| parse_line(l) == Line::Finished { success: true }),
                "{name}"
            );
        }
    }

    /// The spec's AGPBI example (0-based positions) and its plain echo dedup to the AGPBI one.
    #[test]
    fn agpbi_wins_over_echo() {
        let echo = "ERROR: /p/app/src/main/AndroidManifest.xml:6:77-85: AAPT: error: unexpected element <bogus> found in <manifest>.";
        let agpbi = format!(
            r#"AGPBI: {{"kind":"error","text":"Android resource linking failed","sources":[{{"file":"/p/app/src/main/AndroidManifest.xml","position":{{"startLine":5,"startColumn":76,"endColumn":84}}}}],"original":"{echo}","tool":"AAPT"}}"#
        );
        let Line::Problem(a) = parse_line(&agpbi) else {
            panic!()
        };
        assert_eq!((a.line, a.col), (Some(6), Some(77)));
        assert_eq!(a.source, "AGPBI:AAPT");
        for order in [[echo, agpbi.as_str()], [agpbi.as_str(), echo]] {
            let ps = problems(&order.join("\n"));
            assert_eq!(ps, std::slice::from_ref(&a));
        }
    }

    #[test]
    fn other_shapes() {
        assert_eq!(
            parse_line("Starting a Gradle Daemon (subsequent builds will be faster)"),
            Line::DaemonStarted
        );
        assert_eq!(
            parse_line("Starting a Gradle Daemon, 1 busy Daemon could not be reused"),
            Line::DaemonStarted
        );
        assert_eq!(parse_line("KILN-DAEMON 4242"), Line::Daemon(4242));
        let Line::Task(t) = parse_line("KILN-TASK :app:preBuild 1000 1005 SKIPPED") else {
            panic!()
        };
        assert_eq!((t.path.as_str(), t.end_ms), (":app:preBuild", 1005));
        let Line::Problem(j) = parse_line("/p/src/A.java:12: error: cannot find symbol") else {
            panic!()
        };
        assert_eq!(
            (j.line, j.col, j.source.as_str()),
            (Some(12), None, "javac")
        );
        assert_eq!(j.file.unwrap(), PathBuf::from("/p/src/A.java"));
        let Line::Problem(w) = parse_line("w: file:///p/A.kt:3:5 'x' is deprecated.") else {
            panic!()
        };
        assert_eq!(
            (w.severity, w.line, w.message.as_str()),
            (Severity::Warning, Some(3), "'x' is deprecated.")
        );
        let Line::Problem(n) = parse_line("e: Could not connect to Kotlin compile daemon") else {
            panic!()
        };
        assert_eq!(n.file, None);
        assert_eq!(parse_line("> Task :app:compileDebugKotlin"), Line::Other);
        assert_eq!(
            parse_line(r#"AGPBI: {"kind":"info","text":"x"}"#),
            Line::Other
        );
    }

    #[test]
    fn args_and_names() {
        let o = Opts {
            device_api: Some(35),
            device_abi: Some("arm64-v8a".into()),
            ..Default::default()
        };
        let a = gradle_args(
            &o,
            Path::new("/c/kiln.init.gradle.kts"),
            ":app:assembleDebug",
            true,
        );
        assert_eq!(
            a.join(" "),
            "--console=plain -Pandroid.injected.invoked.from.ide=true -Pandroid.injected.build.api=35 \
             -Pandroid.injected.build.abi=arm64-v8a --configuration-cache --build-cache \
             -Dorg.gradle.daemon.idletimeout=900000 --init-script /c/kiln.init.gradle.kts :app:assembleDebug"
        );
        assert!(
            gradle_args(&Opts::default(), Path::new("/i"), ":a", false)
                .contains(&"--no-configuration-cache".into())
        );
        assert_eq!(upper_first("freeDebug"), "FreeDebug");
        assert_eq!(quote("/a b/c".into()), "'/a b/c'");
    }

    #[test]
    fn targets_from_model() {
        let read = |m: &str, f: &str| -> Value {
            serde_json::from_str(&data(&format!("model/{m}/{f}.json"))).unwrap()
        };
        let dsl = read("app", "AndroidDsl");
        let model = Model {
            agp: None,
            modules: vec![
                sync::parse_module(
                    &read("app", "BasicAndroidProject"),
                    &read("app", "AndroidProject"),
                    Some(&dsl),
                ),
                sync::parse_module(
                    &read("core", "BasicAndroidProject"),
                    &read("core", "AndroidProject"),
                    None,
                ),
            ],
            errors: vec![],
        };
        let p = project::Project {
            root: "/p".into(),
            name: "multi".into(),
            app_module: Some(":app".into()),
            application_id: None,
        };
        let t = target(&p, Some(&model), &Opts::default()).unwrap();
        assert_eq!(
            (t.task.as_str(), t.variant.as_str()),
            (":app:assembleFreeDebug", "freeDebug")
        );
        assert_eq!(t.application_id.as_deref(), Some("dev.kiln.multi.free"));
        let aab = Opts {
            kind: OutputKind::Aab,
            variant: Some("paidRelease".into()),
            ..Default::default()
        };
        let t = target(&p, Some(&model), &aab).unwrap();
        assert_eq!(t.task, ":app:bundlePaidRelease");
        assert!(
            t.listing
                .unwrap()
                .ends_with("createPaidReleaseBundleListingFileRedirect/redirect.txt")
        );
        let core = Opts {
            module: Some("core".into()),
            ..Default::default()
        };
        let t = target(&p, Some(&model), &core).unwrap();
        assert_eq!((t.task.as_str(), t.listing), (":core:assembleDebug", None));
        assert!(
            target(
                &p,
                Some(&model),
                &Opts {
                    kind: OutputKind::Aab,
                    ..core
                }
            )
            .is_err()
        );
        let bogus = Opts {
            variant: Some("bogus".into()),
            ..Default::default()
        };
        assert!(
            target(&p, Some(&model), &bogus)
                .unwrap_err()
                .to_string()
                .contains("freeDebug, paidDebug")
        );

        // The model wins over the build-file hint, and over no hint at all.
        let unknown = project::Project { app_module: None, ..p.clone() };
        let t = target(&unknown, Some(&model), &Opts::default()).unwrap();
        assert_eq!(t.module, ":app");
        let hinted = project::Project { app_module: Some(":core".into()), ..p.clone() };
        assert_eq!(target(&hinted, Some(&model), &Opts::default()).unwrap().module, ":app");
        // Several application modules: the first by path.
        let mut two = model.clone();
        let mut catalog = two.modules[0].clone();
        catalog.path = ":app-catalog".into();
        two.modules.insert(0, catalog);
        assert_eq!(module_variant(&unknown, Some(&two), None, None).unwrap().0, ":app");
        // A model with no application module says so; no model and no hint asks for a sync.
        let libs = Model { modules: vec![model.modules[1].clone()], ..model.clone() };
        let e = module_variant(&p, Some(&libs), None, None).unwrap_err().to_string();
        assert_eq!(e, "no application module in the synced model");
        let e = module_variant(&unknown, None, None, None).unwrap_err().to_string();
        assert!(e.contains("sync"), "{e}");
        assert_eq!(module_variant(&unknown, None, Some("core"), None).unwrap().0, ":core");
    }

    #[test]
    fn no_wrapper_lists_the_ways_forward() {
        let m = no_wrapper_message(
            Path::new("/p"),
            &[("/g/9/bin/gradle".into(), "9.0.0".into())],
        );
        assert!(m.contains("never writes a Gradle wrapper"), "{m}");
        assert!(
            m.contains("kiln wrapper --gradle-version <v> --gradle <path>"),
            "{m}"
        );
        assert!(m.contains("9.0.0") && m.contains("/g/9/bin/gradle"), "{m}");
        assert!(no_wrapper_message(Path::new("/p"), &[]).contains("install Gradle"));
    }

    #[test]
    fn reads_outputs() {
        let root = std::env::temp_dir().join(format!("kiln-out-{}", std::process::id()));
        let redirect = root.join(
            "app/build/intermediates/apk_ide_redirect_file/debug/createDebugApkListingFileRedirect",
        );
        fs::create_dir_all(&redirect).unwrap();
        fs::write(
            redirect.join("redirect.txt"),
            "#- File Locator -\nlistingFile=../../../../outputs/apk/debug/output-metadata.json\n",
        )
        .unwrap();
        let out = root.join("app/build/outputs/apk/debug");
        fs::create_dir_all(&out).unwrap();
        fs::write(
            out.join("output-metadata.json"),
            r#"{"version":3,"applicationId":"dev.kiln.hello","variantName":"debug","elements":[{"type":"SINGLE","outputFile":"app-debug.apk"}]}"#,
        )
        .unwrap();
        let p = project::Project {
            root: root.clone(),
            name: "x".into(),
            app_module: Some(":app".into()),
            application_id: None,
        };
        // No model: AGP's naming convention.
        let t = target(&p, None, &Opts::default()).unwrap();
        assert_eq!(t.task, ":app:assembleDebug");
        let (apks, id) = outputs(t.listing.as_ref().unwrap()).unwrap();
        assert_eq!(apks, [out.join("app-debug.apk")]);
        assert_eq!(id.as_deref(), Some("dev.kiln.hello"));
        let _ = fs::remove_dir_all(&root);
    }
}
