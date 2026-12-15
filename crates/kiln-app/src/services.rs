//! Every call into kiln-android, kiln-proc and kiln-mcp, each on its own thread. Results come
//! back to the UI as [`Ev`] over one channel. `--mock <scenario>` swaps in canned data so the
//! UI can be checked without a device or Gradle.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Context as _;
use kiln_android::adb::{Device, JdwpForward};
use kiln_android::build::{BuildResult, Line, Opts, OutputKind, Problem, Severity};
use kiln_android::lint::LintReport;
use kiln_android::emulator::Avd;
use kiln_android::logcat::{Entry, Query};
use kiln_android::sync::{self, Model, State};
use kiln_android::testrun::TestReport;
use kiln_android::{Ctx, adb, device, emulator, lint, logcat, ops, sdk, testrun};
use kiln_debug::Where;

use crate::debugger::{self, DbgEv, Debugger};
use crate::xmlcomplete::{self, Intel};
use kiln_mcp::HttpServer;
use kiln_proc::{Kind, Supervisor};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mock {
    Ok,
    Fail,
    NoDevice,
}

impl Mock {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "ok" => Some(Mock::Ok),
            "fail" => Some(Mock::Fail),
            "nodevice" => Some(Mock::NoDevice),
            _ => None,
        }
    }
}

pub struct Opened {
    pub ctx: Arc<Ctx>,
    pub mcp: Option<HttpServer>,
    /// The same window hook and approval card, for calls `rusty mcp` forwards over kiln.sock.
    pub forward: crate::instance::Forward,
}

pub struct RunSummary {
    pub success: bool,
    pub cancelled: bool,
    pub duration_ms: u64,
    pub problems: Vec<Problem>,
    pub app_id: Option<String>,
    pub serial: String,
    pub launch_ms: Option<u32>,
    /// A debug launch: the app waits for a debugger on this forward.
    pub debug: Option<JdwpForward>,
}

/// The run configuration: module, variant and output kind (`ops` defaults when None).
#[derive(Clone, Debug, Default)]
pub struct Config {
    pub module: Option<String>,
    pub variant: Option<String>,
    pub kind: OutputKind,
}

impl Config {
    pub fn opts(&self) -> Opts {
        Opts { module: self.module.clone(), variant: self.variant.clone(), kind: self.kind, ..Default::default() }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Job {
    Run,
    Debug,
    Build,
    Test,
    Lint,
    Sync,
}

/// The result of a job other than Run and Debug.
pub enum Done {
    Build(BuildResult),
    Test(TestReport),
    Lint(LintReport),
    Sync(sync::Report),
}

pub enum Ev {
    Opened(Result<Opened, String>),
    /// Application id and app module, known before Gradle runs (mock path).
    Project { app_id: Option<String>, module: String },
    Devices(Vec<Device>),
    BuildLine { text: String, task: Option<String>, problem: Option<Problem> },
    BuildTotal(usize),
    /// Gradle printed BUILD SUCCESSFUL or BUILD FAILED; install and launch come next.
    BuildFinished(bool),
    RunDone(Result<RunSummary, String>),
    JobDone(Result<Done, String>),
    SyncState(State, Option<Model>),
    Avds(Vec<AvdRow>),
    /// A Running Devices frame, scaled to the panel: (image, device width, device height).
    Frame(Arc<gpui::RenderImage>, u32, u32),
    Xml(Arc<Intel>),
    Log(Entry),
    /// The footer's chips, and the other Kiln daemons as (count, bytes): see [`mem_chips`].
    Mem(Vec<(Kind, u64)>, (usize, u64)),
    Note(String),
    Dbg(DbgEv),
    /// A line of sdkmanager's output.
    SdkLine(String),
    /// sdkmanager waits on this licence until `reply` gets the user's answer.
    SdkLicence { id: String, text: String, reply: Sender<bool> },
    /// Success; a declined licence for an install or update counts as failure.
    SdkDone(Result<bool, String>),
    Lsp(crate::lsp::LspEv),
    /// MCP open_file and show_diff, for the editor.
    Mcp(crate::editor::diff::McpUi),
    /// An MCP call waits for the user's answer on the approval card.
    Approve(kiln_mcp::Ask, Sender<kiln_mcp::Answer>),
    /// A Compose preview's image, decoded and scaled, or the render's error. `done`: a render
    /// ended (false: the last PNG on disk, shown while it renders).
    /// A preview's image, its dark one when it declares both themes, and whether a render ended.
    Preview(crate::workspace::PreviewKey, Result<Arc<gpui::RenderImage>, String>, Option<Arc<gpui::RenderImage>>, bool),
}

/// An AVD for the Device Manager, with its emulator if one runs.
pub struct AvdRow {
    pub avd: Avd,
    pub serial: Option<String>,
    /// The running emulator is in Kiln's ledger, so Kiln may stop it.
    pub ours: bool,
}

/// Frames are scaled to this width before they reach the UI: a 1440 × 3120 frame is 18 MB as
/// a texture, 480 px wide is 2 MB.
pub const FRAME_WIDTH: u32 = 480;

pub struct Services {
    pub mock: Option<Mock>,
    pub ctx: Option<Arc<Ctx>>,
    root: PathBuf,
    pub tx: Sender<Ev>,
    /// The Gradle daemon this project's latest build or sync ran on (0: none yet).
    daemon: Arc<AtomicU32>,
    /// settings.json `emulator_stream`: "auto", "grpc" or "screencap".
    pub emulator_stream: String,
    /// The gRPC stream feeding Running Devices, for its input: (serial, stream).
    grpc: Arc<Mutex<Option<GrpcScreen>>>,
    /// A gRPC frame is on its way to the UI. The stream waits for it to be drawn and then takes
    /// the newest, so a busy UI thread never queues 2 MB frames.
    pub frame_pending: Arc<AtomicBool>,
    /// Where the pointer went down on the screen (device pixels), until it comes up.
    press: Mutex<Option<(i32, i32)>>,
    /// `--mock`: screen presses recorded instead of sent (tests).
    pub pointed: Mutex<Vec<(Pointer, i32, i32)>>,
    /// `--mock`: preview renders recorded instead of run (tests).
    pub previews: Mutex<Vec<crate::workspace::PreviewKey>>,
    /// `--mock`: how many times this window held and let go of the preview renderer (tests).
    pub preview_holds: AtomicU32,
    pub preview_releases: AtomicU32,
}

impl Services {
    pub fn new(mock: Option<Mock>, tx: Sender<Ev>) -> Self {
        Self {
            mock,
            ctx: None,
            root: PathBuf::new(),
            tx,
            daemon: Arc::default(),
            emulator_stream: "auto".into(),
            grpc: Arc::default(),
            frame_pending: Arc::default(),
            press: Mutex::default(),
            pointed: Mutex::default(),
            previews: Mutex::default(),
            preview_holds: AtomicU32::new(0),
            preview_releases: AtomicU32::new(0),
        }
    }

    pub fn open(&mut self, root: &Path) {
        self.root = root.to_path_buf();
        // A fresh Arc: a memory loop still running for a previous project keeps its own.
        self.daemon = Arc::default();
        let daemon = self.daemon.clone();
        let tx = self.tx.clone();
        let root = root.to_path_buf();
        if self.mock.is_some() {
            let _ = tx.send(Ev::Project { app_id: Some("dev.kiln.hello".into()), module: ":app".into() });
            let _ = tx.send(Ev::BuildTotal(36));
            self.devices();
            let no_emulator = self.mock == Some(Mock::NoDevice);
            daemon.store(MOCK_DAEMON, Ordering::Relaxed);
            thread::spawn(move || mock_memory(no_emulator, daemon, tx));
            return;
        }
        thread::spawn(move || {
            let opened = (|| -> anyhow::Result<Opened> {
                let sup = Arc::new(Supervisor::open(Supervisor::default_ledger_path())?);
                let ctx = Arc::new(Ctx::open(&root, sup)?);
                let ui: kiln_mcp::Ui = {
                    let (root, tx) = (ctx.project.root.clone(), tx.clone());
                    Arc::new(move |c| crate::editor::diff::mcp_call(&root, &tx, c))
                };
                let approver = {
                    let tx = tx.clone();
                    Arc::new(kiln_mcp::Approver::new(kiln_mcp::Approver::TIMEOUT, move |ask, reply| {
                        // A window that is gone drops `reply` with the event: the call is refused.
                        let _ = tx.send(Ev::Approve(ask, reply));
                    }))
                };
                let forward = crate::instance::Forward { ctx: ctx.clone(), ui: ui.clone(), approver: approver.clone() };
                let mcp = match HttpServer::start_with_ui(ctx.clone(), kiln_mcp::Allow::default(), ui, approver) {
                    Ok(s) => {
                        eprintln!("kiln-app: MCP server on http://{}", s.addr);
                        Some(s)
                    }
                    Err(e) => {
                        eprintln!("kiln-app: MCP server failed: {e:#}");
                        None
                    }
                };
                Ok(Opened { ctx, mcp, forward })
            })();
            let last = kiln_android::build::last(&root);
            let total = last.as_ref().map(|b| b.tasks.len()).filter(|n| *n > 0);
            if let Some(pid) = last.and_then(|b| last_daemon(&b.log)) {
                daemon.store(pid, Ordering::Relaxed);
            }
            if let Ok(o) = &opened {
                let ctx = o.ctx.clone();
                let tx2 = tx.clone();
                thread::spawn(move || memory_loop(ctx.sup.clone(), daemon, tx2));
                if let Ok(d) = adb::devices(&o.ctx.env) {
                    let _ = tx.send(Ev::Devices(d));
                }
            }
            if let Some(n) = total {
                let _ = tx.send(Ev::BuildTotal(n));
            }
            let ctx = opened.as_ref().ok().map(|o| o.ctx.clone());
            let _ = tx.send(Ev::Opened(opened.map_err(|e| format!("{e:#}"))));
            if let Some(ctx) = ctx {
                send_state(&ctx, &tx);
            }
        });
    }

    /// The Gradle daemon this project's latest build or sync ran on (0: none yet).
    pub fn daemon_pid(&self) -> u32 {
        self.daemon.load(Ordering::Relaxed)
    }

    /// The project closed: stop its Gradle daemon by pid, unless another open project's builds
    /// run on it too (`busy`). Only a daemon in Kiln's ledger; off the UI thread.
    pub fn stop_daemon(&self, busy: &[u32]) {
        let (Some(ctx), None) = (self.ctx.clone(), self.mock) else { return };
        let pid = self.daemon_pid();
        if pid == 0 || busy.contains(&pid) {
            return;
        }
        thread::spawn(move || {
            if ctx.sup.entries().iter().any(|e| e.pid == pid && e.kind == Kind::GradleDaemon) {
                let gone = ctx.sup.stop(pid, kiln_proc::TERM_LADDER);
                eprintln!("kiln-app: Gradle daemon pid {pid} {}", if gone { "stopped" } else { "STILL RUNNING" });
            }
        });
    }

    pub fn devices(&self) {
        let tx = self.tx.clone();
        match (self.mock, &self.ctx) {
            (Some(m), _) => {
                let list = if m == Mock::NoDevice { vec![] } else { vec![mock_device()] };
                let _ = tx.send(Ev::Devices(list));
            }
            (None, Some(ctx)) => {
                let ctx = ctx.clone();
                thread::spawn(move || match adb::devices(&ctx.env) {
                    Ok(d) => drop(tx.send(Ev::Devices(d))),
                    Err(e) => drop(tx.send(Ev::Note(format!("adb devices: {e:#}")))),
                });
            }
            (None, None) => {}
        }
    }

    /// Run, Debug, Build, Test, Lint or Sync on a worker thread. One at a time: the caller
    /// guards on its building state, so two gradlews never overlap.
    pub fn job(&self, job: Job, cfg: Config, serial: Option<String>, cancel: Arc<AtomicBool>) {
        let tx = self.tx.clone();
        if let Some(m) = self.mock {
            let root = self.root.clone();
            thread::spawn(move || mock_run(m, &root, &cancel, tx));
            return;
        }
        let Some(ctx) = self.ctx.clone() else {
            let _ = tx.send(Ev::RunDone(Err("the project is still opening".into())));
            return;
        };
        let daemon = self.daemon.clone();
        thread::spawn(move || {
            let tx2 = tx.clone();
            let mut on_line = move |raw: &str, line: &Line| {
                let (task, problem) = match line {
                    Line::Daemon(pid) => {
                        daemon.store(*pid, Ordering::Relaxed);
                        (None, None)
                    }
                    Line::Task(t) => (Some(t.path.clone()), None),
                    Line::Problem(p) => (None, Some(p.clone())),
                    Line::Finished { success } => {
                        let _ = tx2.send(Ev::BuildFinished(*success));
                        (None, None)
                    }
                    _ => (None, None),
                };
                let _ = tx2.send(Ev::BuildLine { text: raw.to_string(), task, problem });
            };
            let (module, variant) = (cfg.module.as_deref(), cfg.variant.as_deref());
            let err = |e: anyhow::Error| format!("{e:#}");
            let done = match job {
                Job::Run | Job::Debug => {
                    let res = if job == Job::Run {
                        ops::run(&ctx, &cfg.opts(), serial.as_deref(), &cancel, &mut on_line).map(|r| summary(r.build, r.serial, r.launch, None))
                    } else {
                        debug_run(&ctx, &cfg, serial.as_deref(), &cancel, &mut on_line)
                    };
                    let _ = tx.send(Ev::RunDone(res.map_err(err)));
                    return send_state(&ctx, &tx);
                }
                Job::Build => ops::build(&ctx, &cfg.opts(), &cancel, &mut on_line).map(|(b, _)| Done::Build(b)),
                Job::Test => testrun::run(&ctx, module, variant, false, &cancel, &mut on_line).map(Done::Test),
                Job::Lint => lint::run(&ctx, module, variant, &cancel, &mut on_line).map(Done::Lint),
                Job::Sync => sync::run(&ctx, &cancel, &mut on_line).map(Done::Sync),
            };
            let _ = tx.send(Ev::JobDone(done.map_err(err)));
            send_state(&ctx, &tx);
        });
    }

    /// Re-read the sync state (hashes the build files, so off the UI thread).
    pub fn sync_state(&self) {
        let (Some(ctx), None) = (self.ctx.clone(), self.mock) else { return };
        let tx = self.tx.clone();
        thread::spawn(move || send_state(&ctx, &tx));
    }

    /// Load the platform schema and the resource index, the first time an XML file opens and
    /// after a resource file is saved.
    pub fn load_xml(&self) {
        let Some(ctx) = self.ctx.clone() else { return };
        let tx = self.tx.clone();
        thread::spawn(move || {
            let dirs = xmlcomplete::res_dirs(&ctx.project.root);
            let intel = Intel::load(&ctx.env.sdk, &dirs);
            eprintln!("kiln-app: XML schema {} attributes, {} resources", intel.schema.attrs.len(), intel.res.entries.len());
            let _ = tx.send(Ev::Xml(Arc::new(intel)));
        });
    }

    /// Attach the debugger to a debug launch's forward.
    pub fn debugger(&self, port: u16, breakpoints: Vec<(Where, i32)>) -> Option<Debugger> {
        self.mock.is_none().then(|| debugger::start(port, breakpoints, self.tx.clone()))
    }

    /// Detach the debugger, then remove the session's forward (adb call, so off the UI thread).
    pub fn end_debug(&self, fwd: JdwpForward, dbg: Option<Debugger>) {
        let tx = self.tx.clone();
        thread::spawn(move || {
            if let Some(d) = dbg {
                d.detach(Duration::from_secs(2));
            }
            let port = fwd.port;
            let note = match fwd.remove() {
                Ok(()) => format!("Removed debugger forward tcp:{port}"),
                Err(e) => format!("adb forward --remove tcp:{port}: {e:#}"),
            };
            let _ = tx.send(Ev::Note(note));
        });
    }

    pub fn logcat(&self, serial: String, query: Query, stop: Arc<AtomicBool>) {
        let tx = self.tx.clone();
        if self.mock.is_some() {
            thread::spawn(move || mock_logcat(&stop, tx));
            return;
        }
        let Some(ctx) = self.ctx.clone() else { return };
        thread::spawn(move || {
            if let Err(e) = logcat::stream_query(&ctx, &serial, &query, false, &stop, &mut |e| tx.send(Ev::Log(e)).is_ok()) {
                let _ = tx.send(Ev::Note(format!("logcat: {e:#}")));
            }
        });
    }

    pub fn force_stop(&self, serial: String, app_id: String) {
        let Some(ctx) = self.ctx.clone().filter(|_| self.mock.is_none()) else { return };
        let tx = self.tx.clone();
        thread::spawn(move || {
            if let Err(e) = adb::force_stop(&ctx.env, &serial, &app_id) {
                let _ = tx.send(Ev::Note(format!("force-stop: {e:#}")));
            }
        });
    }

    /// Render one Compose preview off the UI thread (D13); its image or error comes back as
    /// `Ev::Preview`. Ok is the command line it runs; Err says why it can't run.
    pub fn preview(&self, key: crate::workspace::PreviewKey, module: String, variant: Option<String>, pid: Arc<AtomicU32>) -> Result<String, String> {
        use kiln_android::preview;
        if self.mock.is_some() {
            self.previews.lock().unwrap().push(key);
            return Ok(format!("android --no-metrics preview render (mock) {module}"));
        }
        let ctx = self.ctx.clone().ok_or("The project is still opening")?;
        let cli = preview::cli(&ctx.env).ok_or("Android CLI not found")?;
        let job = preview::job(&ctx.project.root, &cli, &ctx.env.java_home, &key.1, &module, variant.as_deref());
        let (line, tx, daemon) = (job.line(), self.tx.clone(), self.daemon.clone());
        thread::spawn(move || {
            let t0 = Instant::now();
            let mut started = Vec::new();
            let res = preview::run(&ctx.env, &ctx.sup, &job, &pid, &mut started)
                .and_then(|(png, dark)| Ok((decode_preview(&png)?, dark.map(|d| decode_preview(&d)).transpose()?)));
            let (res, dark) = match res {
                Ok((image, dark)) => (Ok(image), dark),
                Err(e) => (Err(e), None),
            };
            // A Gradle daemon the render started is this project's, stopped with it like a build's.
            if let Some(&d) = started.iter().find(|&&p| kiln_proc::has_arg(p, "org.gradle.launcher.daemon.bootstrap.GradleDaemon")) {
                let _ = daemon.compare_exchange(0, d, Ordering::Relaxed, Ordering::Relaxed);
            }
            eprintln!("kiln-app: preview {} rendered in {:.1} s: {}", key.1, t0.elapsed().as_secs_f64(), if res.is_ok() { "ok" } else { "failed" });
            let _ = tx.send(Ev::Preview(key, res, dark, true));
        });
        Ok(line)
    }

    /// This window's renders keep the renderer (`--daemon`): hold it, app-wide, before rendering.
    pub fn preview_hold(&self) {
        if self.mock.is_some() {
            self.preview_holds.fetch_add(1, Ordering::Relaxed);
        } else if let Some(ctx) = &self.ctx {
            kiln_android::preview::hold(&ctx.sup);
        }
    }

    /// This window lets the renderer go; the last window to do so stops it by pid, off the UI
    /// thread. The app-quit sweep stops it too (`Kind::Preview`).
    pub fn preview_release(&self) {
        if self.mock.is_some() {
            self.preview_releases.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let Some(ctx) = self.ctx.clone() else { return };
        thread::spawn(move || {
            for pid in kiln_android::preview::let_go(&ctx.sup) {
                let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
                eprintln!("kiln-app: preview renderer stopped (pid {pid}) at {}", crate::workspace::clock(now));
            }
        });
    }

    /// The last PNG of a preview, decoded off the UI thread for a window that has none in memory.
    pub fn preview_from_disk(&self, key: crate::workspace::PreviewKey, png: Option<PathBuf>) {
        let (Some(png), tx) = (png, self.tx.clone()) else { return };
        thread::spawn(move || {
            if let Ok(image) = decode_preview(&png) {
                let _ = tx.send(Ev::Preview(key, Ok(image), None, false));
            }
        });
    }

    /// Whether previews can render. Err says why not (still opening, no Android CLI); Ok(false):
    /// the CLI's renderer is not downloaded yet. Always Ok(true) under `--mock`.
    pub fn preview_ready(&self) -> Result<bool, String> {
        if self.mock.is_some() {
            return Ok(true);
        }
        let ctx = self.ctx.as_ref().ok_or("The project is still opening")?;
        kiln_android::preview::cli(&ctx.env).ok_or("Android CLI not found")?;
        Ok(kiln_android::preview::renderer_present(Path::new(&std::env::var_os("HOME").unwrap_or_default())))
    }

    /// AVDs with their running emulators (discovery files) and whether Kiln started them.
    pub fn avds(&self) {
        let (Some(ctx), None) = (self.ctx.clone(), self.mock) else { return };
        let tx = self.tx.clone();
        thread::spawn(move || drop(tx.send(Ev::Avds(avd_rows(&ctx)))));
    }

    /// Boot an AVD headless and read-only (the Device Manager's Boot button).
    pub fn boot_avd(&self, name: String) {
        let Some(ctx) = self.ctx.clone().filter(|_| self.mock.is_none()) else { return };
        let tx = self.tx.clone();
        thread::spawn(move || {
            let _ = tx.send(Ev::Note(format!("Booting {name} (headless, read-only)")));
            match emulator::boot(&ctx, &name, true) {
                Ok(serial) => drop(tx.send(Ev::Note(format!("{name} is up as {serial}")))),
                Err(e) => drop(tx.send(Ev::Note(format!("emulator: {e:#}")))),
            }
            let _ = tx.send(Ev::Avds(avd_rows(&ctx)));
            if let Ok(d) = adb::devices(&ctx.env) {
                let _ = tx.send(Ev::Devices(d));
            }
        });
    }

    /// `emu kill`; kiln-android refuses an emulator that is not in Kiln's ledger.
    pub fn stop_emulator(&self, serial: String) {
        let Some(ctx) = self.ctx.clone().filter(|_| self.mock.is_none()) else { return };
        let tx = self.tx.clone();
        thread::spawn(move || {
            let note = match emulator::kill(&ctx, &serial) {
                Ok(()) => format!("Stopped {serial}"),
                Err(e) => format!("stop {serial}: {e:#}"),
            };
            let _ = tx.send(Ev::Note(note));
            let _ = tx.send(Ev::Avds(avd_rows(&ctx)));
        });
    }

    /// Screen frames for the Running Devices panel until `stop` is set (the panel is hidden):
    /// the emulator's gRPC stream when `emulator_stream` allows it and the emulator is Kiln's
    /// with a token, else `screencap` at `fps`. Decoding and scaling happen here, off the UI thread.
    pub fn frames(&self, serial: String, fps: f64, stop: Arc<AtomicBool>) {
        let Some(ctx) = self.ctx.clone().filter(|_| self.mock.is_none()) else { return };
        let (tx, mode, grpc, pending) = (self.tx.clone(), self.emulator_stream.clone(), self.grpc.clone(), self.frame_pending.clone());
        pending.store(false, Ordering::Relaxed);
        thread::spawn(move || {
            if mode != "screencap" {
                let stream = emulator::grpc_endpoint(&ctx.env, &ctx.sup, &serial)
                    .context("no gRPC: not a Rusty Studio-started emulator with a token")
                    .and_then(|(port, token)| kiln_emu::open(port, &token, FRAME_WIDTH));
                match stream {
                    Ok(s) => return grpc_frames(serial, Arc::new(s), &grpc, &pending, &stop, &tx),
                    Err(e) if mode == "grpc" => return drop(tx.send(Ev::Note(format!("Running Devices: {e:#}")))),
                    Err(e) => eprintln!("kiln-app: Running Devices uses screencap for {serial}: {e:#}"),
                }
            }
            let rx = device::frames(ctx.env.clone(), serial, fps);
            while !stop.load(Ordering::Relaxed) {
                let Ok(frame) = rx.recv_timeout(Duration::from_millis(200)) else { continue };
                let ev = frame.and_then(|f| Ok(Ev::Frame(Arc::new(scale_png(&f.png, FRAME_WIDTH)?), f.width, f.height)));
                let ev = ev.unwrap_or_else(|e| Ev::Note(format!("screen: {e:#}")));
                let failed = matches!(ev, Ev::Note(_));
                if tx.send(ev).is_err() || failed {
                    return;
                }
            }
            // Dropping `rx` ends the capture thread.
        });
    }

    /// A pointer on the Running Devices screen, in device pixels. Over gRPC the finger follows
    /// the mouse; over adb the press becomes one `input tap` or `input swipe` on release.
    pub fn pointer(&self, serial: String, phase: Pointer, x: i32, y: i32) {
        if self.mock.is_some() {
            return self.pointed.lock().unwrap().push((phase, x, y));
        }
        let Some(ctx) = self.ctx.clone().filter(|_| self.mock.is_none()) else { return };
        let mut press = self.press.lock().unwrap();
        let from = match phase {
            Pointer::Down => press.replace((x, y)),
            Pointer::Move => *press,
            Pointer::Up => press.take(),
        };
        if phase != Pointer::Down && from.is_none() {
            return; // a move or release with no press on the screen
        }
        if let Some(s) = self.grpc_for(&serial) {
            if phase != Pointer::Move {
                eprintln!("kiln-app: sendMouse {x},{y} {phase:?} (gRPC)");
            }
            return s.send(kiln_emu::Input::Mouse { x, y, down: phase != Pointer::Up });
        }
        let (Pointer::Up, Some(from)) = (phase, from) else { return };
        eprintln!("kiln-app: input {from:?} → ({x}, {y}) (adb)");
        let tx = self.tx.clone();
        thread::spawn(move || {
            let r = match is_tap(from, (x, y)) {
                true => device::tap(&ctx.env, &serial, x, y),
                false => device::swipe(&ctx.env, &serial, from, (x, y), 300),
            };
            if let Err(e) = r {
                let _ = tx.send(Ev::Note(format!("input: {e:#}")));
            }
        });
    }

    /// Back, Home or Overview: `key` is the W3C value gRPC takes, `code` the adb keycode.
    pub fn key(&self, serial: String, key: &str, code: &'static str) {
        let Some(ctx) = self.ctx.clone().filter(|_| self.mock.is_none()) else { return };
        if let Some(s) = self.grpc_for(&serial) {
            return s.send(kiln_emu::Input::Key(key.into()));
        }
        let tx = self.tx.clone();
        thread::spawn(move || {
            if let Err(e) = device::key(&ctx.env, &serial, code) {
                let _ = tx.send(Ev::Note(format!("key: {e:#}")));
            }
        });
    }

    fn grpc_for(&self, serial: &str) -> Option<Arc<kiln_emu::Stream>> {
        self.grpc.lock().unwrap().as_ref().filter(|(s, _)| s == serial).map(|(_, s)| s.clone())
    }

    /// `android --no-metrics device hub --device <serial>`: Studio's full-speed mirroring
    /// window, as a supervised child.
    pub fn device_hub(&self, serial: String) {
        let Some(ctx) = self.ctx.clone().filter(|_| self.mock.is_none()) else { return };
        let mut cmd = ctx.env.command("android");
        cmd.args(["--no-metrics", "device", "hub", "--device", &serial]).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
        let note = match ctx.sup.spawn(Kind::Other, &mut cmd) {
            Ok(mut child) => {
                let pid = child.id();
                thread::spawn(move || {
                    let _ = child.wait();
                    ctx.sup.forget(pid);
                });
                format!("Opened the device hub for {serial} (pid {pid})")
            }
            Err(e) => format!("android device hub: {e:#} (is the Android CLI on PATH?)"),
        };
        let _ = self.tx.send(Ev::Note(note));
    }

    /// Run an SDK command the user confirmed. sdkmanager's licences come to the UI one at a
    /// time as [`Ev::SdkLicence`]; a dropped reply (dialog gone, app quitting) declines.
    pub fn sdk_run(&self, program: PathBuf, args: Vec<String>, op: sdk::Op) {
        let Some(ctx) = self.ctx.clone().filter(|_| self.mock.is_none()) else { return };
        let tx = self.tx.clone();
        thread::spawn(move || {
            let mut cmd = ctx.env.command(&program);
            cmd.args(&args);
            // A user home set for this run (tests, scripts) must win over the login shell's, so
            // the tools never write the real ~/.android by mistake.
            for k in ["ANDROID_USER_HOME", "ANDROID_AVD_HOME"] {
                if let Some(v) = std::env::var_os(k) {
                    cmd.env(k, v);
                }
            }
            let mut declined = false;
            let mut accept = |id: &str, text: &str| {
                let yes = ask_licence(&tx, id, text);
                declined |= !yes;
                yes
            };
            let status = sdk::run_with_licences(cmd, &mut accept, &mut |l| drop(tx.send(Ev::SdkLine(l.to_string()))));
            let res = status
                .map(|s| s.success() && !(declined && matches!(op, sdk::Op::Install | sdk::Op::Update)))
                .map_err(|e| format!("{}: {e}", program.display()));
            let _ = tx.send(Ev::SdkDone(res));
        });
    }

    /// Only ever called from the "Start Emulator" button.
    pub fn boot_emulator(&self) {
        let Some(ctx) = self.ctx.clone().filter(|_| self.mock.is_none()) else { return };
        let tx = self.tx.clone();
        thread::spawn(move || {
            let Some(avd) = emulator::avds().into_iter().next() else {
                let _ = tx.send(Ev::Note("No emulator found in ~/.android/avd".into()));
                return;
            };
            let _ = tx.send(Ev::Note(format!("Starting {}", avd.name)));
            match emulator::boot(&ctx, &avd.name, false) {
                Ok(_) => {
                    if let Ok(d) = adb::devices(&ctx.env) {
                        let _ = tx.send(Ev::Devices(d));
                    }
                }
                Err(e) => drop(tx.send(Ev::Note(format!("emulator: {e:#}")))),
            }
        });
    }
}

/// Show a licence in the UI and block until the user answers; a dropped reply declines.
fn ask_licence(tx: &Sender<Ev>, id: &str, text: &str) -> bool {
    let (reply, answer) = channel();
    tx.send(Ev::SdkLicence { id: id.into(), text: text.into(), reply }).is_ok() && answer.recv().unwrap_or(false)
}

/// Running state from the emulators' discovery files, else from adb (an emulator started
/// without `-grpc-use-token` may write no discovery file). Kiln's own emulators are the ledger's:
/// by pid, or by the `-port` Kiln booted them with.
fn avd_rows(ctx: &Ctx) -> Vec<AvdRow> {
    let running = emulator::running(&ctx.env);
    let devices = adb::devices(&ctx.env).unwrap_or_default();
    let ledger: Vec<_> = ctx.sup.entries().into_iter().filter(|e| e.kind == Kind::Emulator).collect();
    emulator::avds()
        .into_iter()
        .map(|avd| {
            let r = running.iter().find(|r| r.avd_id == avd.name);
            let serial = r.map(|r| r.serial()).or_else(|| devices.iter().find(|d| d.avd.as_deref() == Some(avd.name.as_str())).map(|d| d.serial.clone()));
            let port = serial.as_deref().and_then(|s| s.strip_prefix("emulator-")).map(str::to_string);
            let ours = ledger.iter().any(|e| r.is_some_and(|r| r.pid == e.pid) || port.as_ref().is_some_and(|p| e.argv.windows(2).any(|w| w[0] == "-port" && w[1] == *p)));
            AvdRow { serial, ours, avd }
        })
        .collect()
}

/// The serial a gRPC screen stream belongs to, and the stream.
type GrpcScreen = (String, Arc<kiln_emu::Stream>);

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Pointer {
    Down,
    Move,
    Up,
}

/// A release this close to the press (device pixels) is a tap, not a swipe.
fn is_tap(a: (i32, i32), b: (i32, i32)) -> bool {
    (a.0 - b.0).abs() <= 24 && (a.1 - b.1).abs() <= 24
}

/// gRPC frames to the UI until `stop`. The stream is published for input meanwhile.
fn grpc_frames(
    serial: String,
    s: Arc<kiln_emu::Stream>,
    grpc: &Mutex<Option<GrpcScreen>>,
    pending: &AtomicBool,
    stop: &AtomicBool,
    tx: &Sender<Ev>,
) {
    eprintln!("kiln-app: Running Devices streams {serial} over gRPC");
    *grpc.lock().unwrap() = Some((serial, s.clone()));
    while !stop.load(Ordering::Relaxed) {
        if pending.load(Ordering::Relaxed) {
            thread::sleep(Duration::from_millis(5));
            continue;
        }
        let ev = match s.next(Duration::from_millis(200)) {
            None => continue,
            Some(Ok(f)) => {
                let (w, h) = s.device_size(&f);
                Ev::Frame(Arc::new(bgra(f)), w, h)
            }
            Some(Err(e)) => Ev::Note(format!("Running Devices: {e:#}")),
        };
        let failed = matches!(ev, Ev::Note(_));
        pending.store(true, Ordering::Relaxed);
        if tx.send(ev).is_err() || failed {
            break;
        }
    }
    let mut g = grpc.lock().unwrap();
    if g.as_ref().is_some_and(|(_, cur)| Arc::ptr_eq(cur, &s)) {
        *g = None; // dropping the last Arc ends the stream's thread and its connection
    }
}

/// A gRPC RGBA frame as the BGRA image gpui draws.
fn bgra(mut f: kiln_emu::Frame) -> gpui::RenderImage {
    for px in f.rgba.as_chunks_mut::<4>().0 {
        px.swap(0, 2);
    }
    let img = image::RgbaImage::from_raw(f.width, f.height, f.rgba).expect("kiln-emu checks the length");
    gpui::RenderImage::new(vec![image::Frame::new(img)])
}

/// A preview PNG, scaled down to the panel's width at 2×.
fn decode_preview(png: &Path) -> Result<Arc<gpui::RenderImage>, String> {
    let bytes = std::fs::read(png).map_err(|e| format!("{}: {e}", png.display()))?;
    scale_png(&bytes, crate::workspace::PREVIEW_WIDTH).map(Arc::new).map_err(|e| format!("{}: {e:#}", png.display()))
}

/// PNG → BGRA scaled down to `width` (never up), as gpui draws it.
pub fn scale_png(png: &[u8], width: u32) -> anyhow::Result<gpui::RenderImage> {
    let img = image::load_from_memory_with_format(png, image::ImageFormat::Png)?;
    let width = width.min(img.width());
    let height = (img.height() as u64 * width as u64 / img.width().max(1) as u64) as u32;
    let mut data = img.thumbnail(width, height.max(1)).into_rgba8();
    for px in data.as_chunks_mut::<4>().0 {
        px.swap(0, 2);
    }
    Ok(gpui::RenderImage::new(vec![image::Frame::new(data)]))
}

fn send_state(ctx: &Ctx, tx: &Sender<Ev>) {
    let (state, model) = sync::state(&ctx.project.root);
    let _ = tx.send(Ev::SyncState(state, model));
}

fn summary(b: BuildResult, serial: String, launch: Option<adb::Launch>, debug: Option<JdwpForward>) -> RunSummary {
    RunSummary {
        success: b.success,
        cancelled: b.cancelled,
        duration_ms: b.duration_ms,
        problems: b.problems,
        app_id: b.application_id,
        serial,
        launch_ms: launch.and_then(|l| l.total_time_ms).filter(|ms| *ms > 0),
        debug,
    }
}

/// Build the APK for the device, install, then `am start -D` with a JDWP forward (as `rusty run
/// --debug` does).
fn debug_run(ctx: &Ctx, cfg: &Config, serial: Option<&str>, cancel: &AtomicBool, on_line: &mut dyn FnMut(&str, &Line)) -> anyhow::Result<RunSummary> {
    let device = ops::pick_device(ctx, serial)?;
    let opts = Opts { kind: OutputKind::Apk, device_api: device.api, device_abi: device.abi.clone(), ..cfg.opts() };
    let (b, _) = ops::build(ctx, &opts, cancel, on_line)?;
    if !b.success || cancel.load(Ordering::Relaxed) {
        return Ok(summary(b, device.serial, None, None));
    }
    let app_id = b.application_id.clone().context("no application id: the build listed no output-metadata.json")?;
    adb::install(&ctx.env, &device.serial, &b.apks, &app_id)?;
    let (launch, fwd) = adb::launch_debug(&ctx.env, &device.serial, &app_id, None)?;
    Ok(summary(b, device.serial, Some(launch), Some(fwd)))
}

/// The footprint chips from the ledger, every 2 s.
fn memory_loop(sup: Arc<Supervisor>, daemon: Arc<AtomicU32>, tx: Sender<Ev>) {
    loop {
        let all: Vec<_> = sup.entries().into_iter().filter_map(|e| Some((e.kind, e.pid, kiln_proc::footprint(e.pid)?))).collect();
        let (chips, others) = mem_chips(&all, daemon.load(Ordering::Relaxed));
        if tx.send(Ev::Mem(chips, others)).is_err() {
            return;
        }
        thread::sleep(Duration::from_secs(2));
    }
}

/// Split the shared ledger's (kind, pid, bytes) into this project's chips (its Gradle daemon
/// `ours`, emulators, logcat) and the other Kiln daemons as (count, bytes): other projects'
/// Gradle daemons, and every Kotlin daemon, which Kiln does not tie to a project.
pub fn mem_chips(all: &[(Kind, u32, u64)], ours: u32) -> (Vec<(Kind, u64)>, (usize, u64)) {
    let (mut chips, mut others) = (Vec::new(), (0, 0));
    for &(kind, pid, bytes) in all {
        match kind {
            Kind::GradleDaemon if pid == ours => chips.push((kind, bytes)),
            Kind::GradleDaemon | Kind::KotlinDaemon => others = (others.0 + 1, others.1 + bytes),
            Kind::Emulator | Kind::Logcat => chips.push((kind, bytes)),
            _ => {}
        }
    }
    (chips, others)
}

/// The Gradle daemon named by the newest log in the folder of `build_log` (builds and syncs
/// log there).
fn last_daemon(build_log: &Path) -> Option<u32> {
    let logs = std::fs::read_dir(build_log.parent()?).ok()?.filter_map(|e| Some(e.ok()?.path()));
    let newest = logs.filter(|p| p.extension().is_some_and(|x| x == "log")).max()?;
    let text = String::from_utf8_lossy(&std::fs::read(newest).ok()?).into_owned();
    text.lines().rev().find_map(|l| match kiln_android::build::parse_line(l) {
        Line::Daemon(pid) => Some(pid),
        _ => None,
    })
}

fn mock_device() -> Device {
    Device {
        serial: "emulator-5554".into(),
        state: "device".into(),
        model: Some("Pixel 9".into()),
        api: Some(36),
        abi: Some("arm64-v8a".into()),
        avd: None,
    }
}

const MOCK_DAEMON: u32 = 101;

fn mock_memory(no_emulator: bool, daemon: Arc<AtomicU32>, tx: Sender<Ev>) {
    let mut all = vec![
        (Kind::GradleDaemon, MOCK_DAEMON, 746 << 20),
        (Kind::GradleDaemon, 102, 512 << 20),
        (Kind::KotlinDaemon, 103, 312 << 20),
        (Kind::Emulator, 104, 1700 << 20),
        (Kind::Logcat, 105, 3 << 20),
    ];
    all.retain(|e| !(no_emulator && e.0 == Kind::Emulator));
    loop {
        let (chips, others) = mem_chips(&all, daemon.load(Ordering::Relaxed));
        if tx.send(Ev::Mem(chips, others)).is_err() {
            return;
        }
        thread::sleep(Duration::from_secs(2));
    }
}

fn mock_run(m: Mock, root: &Path, cancel: &AtomicBool, tx: Sender<Ev>) {
    let start = Instant::now();
    let tasks = ["preBuild", "generateDebugBuildConfig", "processDebugResources", "compileDebugKotlin", "dexBuilderDebug", "packageDebug", "assembleDebug"];
    for i in 0..36 {
        if cancel.load(Ordering::Relaxed) {
            let _ = tx.send(Ev::RunDone(Ok(RunSummary { success: false, cancelled: true, duration_ms: start.elapsed().as_millis() as u64, problems: vec![], app_id: None, serial: String::new(), launch_ms: None, debug: None })));
            return;
        }
        thread::sleep(Duration::from_millis(150));
        let path = format!(":app:{}", tasks[i * tasks.len() / 36]);
        let _ = tx.send(Ev::BuildLine { text: format!("> Task {path}"), task: Some(path), problem: None });
    }
    let fail = m == Mock::Fail;
    let problems = if fail {
        let file = root.join("app/src/main/java/dev/kiln/hello/MainActivity.kt");
        let p = Problem { severity: Severity::Error, file: Some(file), line: Some(9), col: Some(9), message: "Unresolved reference 'Logg'.".into(), source: "kotlinc".into() };
        let _ = tx.send(Ev::BuildLine { text: format!("e: {}:9:9 {}", p.file.as_ref().unwrap().display(), p.message), task: None, problem: Some(p.clone()) });
        vec![p]
    } else {
        vec![]
    };
    let _ = tx.send(Ev::BuildLine { text: if fail { "BUILD FAILED in 5s" } else { "BUILD SUCCESSFUL in 5s" }.into(), task: None, problem: None });
    let _ = tx.send(Ev::BuildFinished(!fail));
    thread::sleep(Duration::from_millis(600));
    let _ = tx.send(Ev::RunDone(Ok(RunSummary {
        success: !fail,
        cancelled: false,
        duration_ms: start.elapsed().as_millis() as u64,
        problems,
        app_id: Some("dev.kiln.hello".into()),
        serial: "emulator-5554".into(),
        launch_ms: (!fail).then_some(848),
        debug: None,
    })));
}

fn mock_logcat(stop: &AtomicBool, tx: Sender<Ev>) {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.);
    let entry = |dt: f64, tag: &str, msg: &str| Entry { epoch: now + dt, uid: "u0_a149".into(), pid: 2020, tid: 2020, level: 'I', tag: tag.into(), msg: msg.into() };
    let _ = tx.send(Ev::Log(entry(0., "KilnHello", "onCreate")));
    let _ = tx.send(Ev::Log(entry(0.155, "ActivityTaskManager", "Displayed dev.kiln.hello/.MainActivity: +848ms")));
    // `KILN_MOCK_LOGCAT_RATE=<lines/s>`: a child-output flood for the editor bench (gate G0).
    let rate: usize = std::env::var("KILN_MOCK_LOGCAT_RATE").ok().and_then(|r| r.parse().ok()).unwrap_or(0);
    let mut n = 0;
    while !stop.load(Ordering::Relaxed) {
        if rate == 0 {
            thread::sleep(Duration::from_millis(200));
            continue;
        }
        thread::sleep(Duration::from_millis(50));
        for _ in 0..rate / 20 {
            n += 1;
            let _ = tx.send(Ev::Log(entry(n as f64 / rate as f64, "KilnFlood", &format!("line {n}: the quick brown fox jumps over the lazy dog"))));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// Only this project's Gradle daemon is a chip; other projects' and Kotlin daemons are
    /// counted apart; emulator and logcat chips stay.
    #[test]
    fn memory_chips_keep_other_daemons_apart() {
        let all = [
            (Kind::GradleDaemon, 10, 700),
            (Kind::GradleDaemon, 11, 500),
            (Kind::KotlinDaemon, 12, 300),
            (Kind::Emulator, 13, 1700),
            (Kind::Logcat, 14, 3),
            (Kind::Gradle, 15, 90),
        ];
        assert_eq!(mem_chips(&all, 10), (vec![(Kind::GradleDaemon, 700), (Kind::Emulator, 1700), (Kind::Logcat, 3)], (2, 800)));
        assert_eq!(mem_chips(&all, 0), (vec![(Kind::Emulator, 1700), (Kind::Logcat, 3)], (3, 1500)), "no build yet");
        assert_eq!(mem_chips(&all, 15).1, (3, 1500), "a pid of another kind is not the daemon");
    }

    #[test]
    fn last_daemon_reads_the_newest_log() {
        let dir = std::env::temp_dir().join(format!("kiln-app-daemonlog-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("100.log"), "KILN-DAEMON 7\n").unwrap();
        std::fs::write(dir.join("200.log"), "> Task :a\nKILN-DAEMON 8\nKILN-DAEMON 9\nBUILD SUCCESSFUL\n").unwrap();
        assert_eq!(last_daemon(&dir.join("100.log")), Some(9));
        std::fs::write(dir.join("300.log"), "FAILURE\n").unwrap();
        assert_eq!(last_daemon(&dir.join("100.log")), None, "the newest run never reached Gradle");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// sdkmanager's licence framing from a fake script; the "UI" thread answers or drops the
    /// dialog, and the script records what it read.
    #[test]
    fn licences_go_through_the_ui() {
        let dir = std::env::temp_dir().join(format!("kiln-app-licence-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("sdkmanager");
        let dashes = "-".repeat(39);
        std::fs::write(&script, format!("#!/bin/sh\nfor i in 1 2; do\nprintf 'License lic-%s:\\n{dashes}\\nTerms %s\\n{dashes}\\nAccept? (y/N): ' $i $i\nread a\necho \"answer $i: $a\"\ndone\n")).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let ui = thread::spawn(move || {
            let mut seen = Vec::new();
            for ev in rx {
                if let Ev::SdkLicence { id, text, reply } = ev {
                    seen.push((id.clone(), text));
                    // The first is accepted by the "user"; the second dialog goes away unanswered.
                    if id == "lic-1" {
                        reply.send(true).unwrap();
                    }
                }
            }
            seen
        });
        let mut lines = Vec::new();
        let status = sdk::run_with_licences(std::process::Command::new(&script), &mut |id, text| ask_licence(&tx, id, text), &mut |l| lines.push(l.to_string())).unwrap();
        drop(tx);
        assert!(status.success());
        assert_eq!(lines, ["answer 1: y", "answer 2: n"]);
        assert_eq!(ui.join().unwrap(), [("lic-1".to_string(), "Terms 1".to_string()), ("lic-2".to_string(), "Terms 2".to_string())]);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
