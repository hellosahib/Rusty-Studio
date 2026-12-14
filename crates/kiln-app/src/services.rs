//! Every call into kiln-android, kiln-proc and kiln-mcp, each on its own thread. Results come
//! back to the UI as [`Ev`] over one channel. `--mock <scenario>` swaps in canned data so the
//! UI can be checked without a device or Gradle.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use kiln_android::adb::Device;
use kiln_android::build::{Line, Problem, Severity};
use kiln_android::logcat::{Entry, Filter};
use kiln_android::{Ctx, adb, emulator, logcat, ops};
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
}

pub struct RunSummary {
    pub success: bool,
    pub cancelled: bool,
    pub duration_ms: u64,
    pub problems: Vec<Problem>,
    pub app_id: Option<String>,
    pub serial: String,
    pub launch_ms: Option<u32>,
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
    Log(Entry),
    Mem(Vec<(Kind, u64)>),
    Note(String),
}

pub struct Services {
    pub mock: Option<Mock>,
    pub ctx: Option<Arc<Ctx>>,
    root: PathBuf,
    tx: Sender<Ev>,
}

impl Services {
    pub fn new(mock: Option<Mock>, tx: Sender<Ev>) -> Self {
        Self { mock, ctx: None, root: PathBuf::new(), tx }
    }

    pub fn open(&mut self, root: &Path) {
        self.root = root.to_path_buf();
        let tx = self.tx.clone();
        let root = root.to_path_buf();
        if self.mock.is_some() {
            let _ = tx.send(Ev::Project { app_id: Some("dev.kiln.hello".into()), module: ":app".into() });
            let _ = tx.send(Ev::BuildTotal(36));
            self.devices();
            let no_emulator = self.mock == Some(Mock::NoDevice);
            thread::spawn(move || mock_memory(no_emulator, tx));
            return;
        }
        thread::spawn(move || {
            let opened = (|| -> anyhow::Result<Opened> {
                let sup = Arc::new(Supervisor::open(Supervisor::default_ledger_path())?);
                let ctx = Arc::new(Ctx::open(&root, sup)?);
                let mcp = match HttpServer::start(ctx.clone()) {
                    Ok(s) => {
                        eprintln!("kiln-app: MCP server on http://{}", s.addr);
                        Some(s)
                    }
                    Err(e) => {
                        eprintln!("kiln-app: MCP server failed: {e:#}");
                        None
                    }
                };
                Ok(Opened { ctx, mcp })
            })();
            let total = kiln_android::build::last(&root).map(|b| b.tasks.len()).filter(|n| *n > 0);
            if let Ok(o) = &opened {
                let ctx = o.ctx.clone();
                let tx2 = tx.clone();
                thread::spawn(move || memory_loop(ctx.sup.clone(), tx2));
                if let Ok(d) = adb::devices(&o.ctx.env) {
                    let _ = tx.send(Ev::Devices(d));
                }
            }
            if let Some(n) = total {
                let _ = tx.send(Ev::BuildTotal(n));
            }
            let _ = tx.send(Ev::Opened(opened.map_err(|e| format!("{e:#}"))));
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

    pub fn run(&self, serial: Option<String>, cancel: Arc<AtomicBool>) {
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
        thread::spawn(move || {
            let mut on_line = |raw: &str, line: &Line| {
                let (task, problem) = match line {
                    Line::Task(t) => (Some(t.path.clone()), None),
                    Line::Problem(p) => (None, Some(p.clone())),
                    Line::Finished { success } => {
                        let _ = tx.send(Ev::BuildFinished(*success));
                        (None, None)
                    }
                    _ => (None, None),
                };
                let _ = tx.send(Ev::BuildLine { text: raw.to_string(), task, problem });
            };
            let res = ops::run(&ctx, &Default::default(), serial.as_deref(), &cancel, &mut on_line).map(|r| RunSummary {
                success: r.build.success,
                cancelled: r.build.cancelled,
                duration_ms: r.build.duration_ms,
                problems: r.build.problems,
                app_id: r.build.application_id.or_else(|| ctx.project.application_id.clone()),
                serial: r.serial,
                launch_ms: r.launch.and_then(|l| l.total_time_ms).filter(|ms| *ms > 0),
            });
            let _ = tx.send(Ev::RunDone(res.map_err(|e| format!("{e:#}"))));
        });
    }

    pub fn logcat(&self, serial: String, package: String, stop: Arc<AtomicBool>) {
        let tx = self.tx.clone();
        if self.mock.is_some() {
            thread::spawn(move || mock_logcat(&stop, tx));
            return;
        }
        let Some(ctx) = self.ctx.clone() else { return };
        thread::spawn(move || {
            let filter = Filter { package: Some(package), ..Default::default() };
            if let Err(e) = logcat::stream(&ctx, &serial, &filter, &stop, &mut |e| tx.send(Ev::Log(e)).is_ok()) {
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

/// One footprint chip per daemon, emulator and logcat in the ledger, every 2 s.
fn memory_loop(sup: Arc<Supervisor>, tx: Sender<Ev>) {
    loop {
        let mem = sup
            .entries()
            .into_iter()
            .filter(|e| matches!(e.kind, Kind::GradleDaemon | Kind::KotlinDaemon | Kind::Emulator | Kind::Logcat))
            .filter_map(|e| Some((e.kind, kiln_proc::footprint(e.pid)?)))
            .collect();
        if tx.send(Ev::Mem(mem)).is_err() {
            return;
        }
        thread::sleep(Duration::from_secs(2));
    }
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

fn mock_memory(no_emulator: bool, tx: Sender<Ev>) {
    let mut mem = vec![(Kind::GradleDaemon, 746 << 20), (Kind::KotlinDaemon, 312 << 20), (Kind::Emulator, 1700 << 20), (Kind::Logcat, 3 << 20)];
    mem.retain(|(k, _)| !(no_emulator && *k == Kind::Emulator));
    while tx.send(Ev::Mem(mem.clone())).is_ok() {
        thread::sleep(Duration::from_secs(2));
    }
}

fn mock_run(m: Mock, root: &Path, cancel: &AtomicBool, tx: Sender<Ev>) {
    let start = Instant::now();
    let tasks = ["preBuild", "generateDebugBuildConfig", "processDebugResources", "compileDebugKotlin", "dexBuilderDebug", "packageDebug", "assembleDebug"];
    for i in 0..36 {
        if cancel.load(Ordering::Relaxed) {
            let _ = tx.send(Ev::RunDone(Ok(RunSummary { success: false, cancelled: true, duration_ms: start.elapsed().as_millis() as u64, problems: vec![], app_id: None, serial: String::new(), launch_ms: None })));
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
    })));
}

fn mock_logcat(stop: &AtomicBool, tx: Sender<Ev>) {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.);
    let entry = |dt: f64, tag: &str, msg: &str| Entry { epoch: now + dt, uid: "u0_a149".into(), pid: 2020, tid: 2020, level: 'I', tag: tag.into(), msg: msg.into() };
    let _ = tx.send(Ev::Log(entry(0., "KilnHello", "onCreate")));
    let _ = tx.send(Ev::Log(entry(0.155, "ActivityTaskManager", "Displayed dev.kiln.hello/.MainActivity: +848ms")));
    while !stop.load(Ordering::Relaxed) {
        thread::sleep(Duration::from_millis(200));
    }
}
