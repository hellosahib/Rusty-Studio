//! Language servers for the editor (spec "Language intelligence", "LSP client"). kotlin-lsp
//! serves .kt and jdtls serves .java inside a synced source set. Each starts at the first open
//! (or edit) of such a file, never at project open (a restored session's visible tab counts as
//! opened once a synced model exists), and is stopped by pid after settings.json's
//! `lsp_idle_minutes` without use; the next open or edit starts it again and re-sends every open
//! buffer. `kotlin_lsp_heap_mb` is kotlin-lsp's -Xmx from its next start.
//!
//! One worker thread per server owns its [`Client`]: it applies [`Cmd`]s in order and forwards
//! the server's events to the UI channel. The UI thread never blocks: requests come back on a
//! channel it polls each tick.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use kiln_android::build::{Problem, Severity};
use kiln_android::sync::Model;
use kiln_lsp::servers::{self, Server, Status};
use kiln_lsp::{Change, Client, Diagnostic, Event, ServerSpec};
use kiln_proc::Supervisor;
use serde_json::Value;

use crate::buffer::Buffer;
use crate::services::Ev;

/// `$/progress` quiet this long before the chip says ready: jdtls sends many short items at
/// start, and the chip would flicker between indexing and ready.
const SETTLE: Duration = Duration::from_millis(500);
const HOVER_TIMEOUT: Duration = Duration::from_secs(5);
const COMPLETION_TIMEOUT: Duration = Duration::from_secs(2);
const DEFINITION_TIMEOUT: Duration = Duration::from_secs(5);
/// A background window's servers stop after this long unused (D12), not `lsp_idle_minutes`.
pub const BACKGROUND_IDLE: Duration = Duration::from_secs(120);
/// Lever 1: import daemons stop once imports have been quiet this long.
const IMPORT_QUIET: Duration = Duration::from_secs(30);
/// How often a worker looks for idle import daemons.
const IMPORT_CHECK: Duration = Duration::from_secs(10);

/// D12's live cap (`cap` windows: settings.json `lsp_live_windows`, 2 by default): of the other
/// windows with servers running, by when each was last focused, those past the most recent
/// `cap - 1` (the focused window takes a place).
pub fn evict<T>(mut others: Vec<(T, Instant)>, cap: usize) -> Vec<T> {
    others.sort_by_key(|(_, t)| std::cmp::Reverse(*t));
    others.into_iter().skip(cap.saturating_sub(1)).map(|(w, _)| w).collect()
}

#[derive(Clone, Debug, PartialEq)]
pub enum State {
    Starting,
    /// `$/progress` work is running (import, indexing).
    Indexing,
    Ready,
    /// Stopped after [`Lsp::idle`]; the next open or edit starts it.
    Idle,
    Failed(String),
    /// Not installed, or no JDK: the reason, with the CLI command that fixes it.
    Missing(String),
}

/// What a worker reports to the UI.
/// `epoch` tells a stopped worker's late reports from the current one's.
pub enum LspEv {
    /// initialize returned; `full` is a server that wants whole documents on every change.
    Up { server: Server, epoch: u64, pid: u32, full: bool },
    Event { server: Server, epoch: u64, ev: Event },
    /// The worker ended: stopped (None), or failed to start or crashed (the reason).
    Down { server: Server, epoch: u64, error: Option<String> },
}

enum Cmd {
    Open { uri: String, version: i64, text: String },
    Change { uri: String, version: i64, changes: Vec<Change> },
    Save { uri: String },
    Close { uri: String },
    Request { method: &'static str, params: Value, timeout: Duration, reply: Sender<anyhow::Result<Value>> },
    Event(Event),
    Stop,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ask {
    Hover,
    Completion,
    Definition,
}

impl Ask {
    fn method(self) -> (&'static str, Duration) {
        match self {
            Ask::Hover => ("textDocument/hover", HOVER_TIMEOUT),
            Ask::Completion => ("textDocument/completion", COMPLETION_TIMEOUT),
            Ask::Definition => ("textDocument/definition", DEFINITION_TIMEOUT),
        }
    }
}

/// A request in flight: what was asked where, at which buffer version.
pub struct Req {
    pub ask: Ask,
    pub path: PathBuf,
    /// Char line and column, as the editor asked.
    pub at: (usize, usize),
    pub version: u64,
    rx: Receiver<anyhow::Result<Value>>,
}

/// Builds the launch spec for a server, triggered by opening `file`, with its heap cap in MB
/// (None: Kiln's default) and whether it shrinks its idle heap; Err is the state to show.
pub type SpecFn = Box<dyn Fn(Server, &Path, Option<&Model>, Option<u32>, bool) -> Result<ServerSpec, State>>;

#[derive(Default)]
struct Slot {
    state: Option<State>,
    tx: Option<Sender<Cmd>>,
    epoch: u64,
    pid: Option<u32>,
    full: bool,
    used: Option<Instant>,
    progress: HashSet<String>,
    /// The last `$/progress` (or the server coming up): Ready waits for [`SETTLE`] after it.
    progress_at: Option<Instant>,
    footprint: Option<u64>,
    /// When it started, until its first diagnostics are logged.
    started: Option<Instant>,
    /// It has published diagnostics since it came up: the short Indexing that follows each edit
    /// doesn't stop it answering. A settled gap is not enough: kotlin-lsp settles between its
    /// first Indexing runs and then imports the Gradle project for seconds, cancelling requests.
    ready_once: bool,
}

pub struct Lsp {
    root: PathBuf,
    ui: Sender<Ev>,
    sup: Option<Arc<Supervisor>>,
    slots: [Slot; 2],
    /// Workers, current and stopping; joined at quit.
    workers: Vec<JoinHandle<()>>,
    /// The synced model: which .java files jdtls serves, and what it is fed.
    pub model: Option<Model>,
    /// Buffers a server has (didOpen sent): server and LSP version.
    docs: HashMap<PathBuf, Server>,
    /// Buffer versions last seen, so an edit (not a cursor move) can restart a stopped server.
    seen: HashMap<PathBuf, u64>,
    /// Opened by the user since the last sync: these attach even unedited.
    wanted: HashSet<PathBuf>,
    /// The visible tab of a restored session: wanted once a synced model exists.
    restored: Option<PathBuf>,
    pub diags: HashMap<PathBuf, (Server, Vec<Diagnostic>)>,
    pending: Vec<Req>,
    spec: Option<SpecFn>,
    mem_at: Option<Instant>,
    /// Stop a server unused this long (settings.json `lsp_idle_minutes`).
    pub idle: Duration,
    /// kotlin-lsp's -Xmx (settings.json `kotlin_lsp_heap_mb`), read when it starts.
    pub kotlin_heap_mb: u32,
    /// settings.json `kotlin_lsp_shrink_heap`, read when kotlin-lsp starts.
    pub shrink_heap: bool,
    /// settings.json `lsp_stop_import_daemons`, read when a server starts.
    pub stop_imports: bool,
    /// The window is in the background: no server starts, and running ones stop after
    /// [`BACKGROUND_IDLE`] unused.
    pub background: bool,
}

fn ix(s: Server) -> usize {
    match s {
        Server::Jdtls => 0,
        Server::KotlinLsp => 1,
    }
}

/// The server for a file: kotlin-lsp for .kt; jdtls for .java inside a model source set.
pub fn server_for(path: &Path, model: Option<&Model>) -> Option<Server> {
    match path.extension()?.to_str()? {
        "kt" => Some(Server::KotlinLsp),
        "java" if model?.modules.iter().flat_map(|m| m.all_sources()).any(|d| path.starts_with(d)) => Some(Server::Jdtls),
        _ => None,
    }
}

/// Each module's default variant and its source roots, for jdtls (`rusty lsp bench` does the same).
pub fn java_modules(model: &Model) -> Vec<servers::JavaModule> {
    model
        .modules
        .iter()
        .filter_map(|m| {
            let v = m.default_variant()?;
            // AGP's default layout: <module>/src/main/AndroidManifest.xml.
            let dir = m.manifest.as_deref().and_then(|p| p.ancestors().nth(3)).map(Path::to_path_buf)?;
            Some(servers::JavaModule { dir, variant: v.name.clone(), sources: m.variant_sources(v).into_iter().map(Path::to_path_buf).collect() })
        })
        .collect()
}

/// The real servers: installed ones under Kiln's cache, jdtls fed from the model.
pub fn real_spec(root: PathBuf, jdk: (PathBuf, u32)) -> SpecFn {
    Box::new(move |server, file, model, heap_mb, shrink_heap| {
        let dir = servers::servers_dir();
        match servers::status(server, &dir, Some((&jdk.0, jdk.1))) {
            Status::Installed { .. } => {}
            Status::NeedsDownload { .. } => return Err(State::Missing(format!("not installed · rusty lsp install {}", server.name()))),
            Status::NoJdk { need } => return Err(State::Missing(format!("needs a JDK {need}"))),
        }
        let java = (server == Server::Jdtls).then(|| servers::java_project(&model.map(java_modules).unwrap_or_default()));
        let launch = servers::Launch { heap_mb, java, trigger: Some(file.to_path_buf()), shrink_heap };
        servers::spec_with(server, &root, &dir, (&jdk.0, jdk.1), &launch).map_err(|e| State::Failed(format!("{e:#}")))
    })
}

impl Lsp {
    pub fn new(ui: Sender<Ev>) -> Self {
        let mut lsp = Self {
            root: PathBuf::new(),
            ui,
            sup: None,
            slots: Default::default(),
            workers: Vec::new(),
            model: None,
            docs: HashMap::new(),
            seen: HashMap::new(),
            wanted: HashSet::new(),
            restored: None,
            diags: HashMap::new(),
            pending: Vec::new(),
            spec: None,
            mem_at: None,
            idle: Duration::ZERO,
            kotlin_heap_mb: 0,
            shrink_heap: false,
            stop_imports: false,
            background: false,
        };
        lsp.apply_settings(&crate::settings::Settings::default());
        lsp
    }

    /// From settings.json, now and on every reload. A running server keeps its heap until it
    /// next starts; the idle limit applies at once.
    pub fn apply_settings(&mut self, s: &crate::settings::Settings) {
        self.idle = Duration::from_secs(60 * u64::from(s.lsp_idle_minutes));
        self.kotlin_heap_mb = s.kotlin_lsp_heap_mb;
        self.shrink_heap = s.kotlin_lsp_shrink_heap;
        self.stop_imports = s.lsp_stop_import_daemons;
    }

    /// Record the servers in this ledger (the project's) instead of the hub's own.
    pub fn use_supervisor(&mut self, sup: Arc<Supervisor>) {
        self.sup = Some(sup);
    }

    /// The project and how to launch servers for it. Until this is called nothing starts.
    pub fn configure(&mut self, root: &Path, spec: SpecFn) {
        self.root = root.to_path_buf();
        self.spec = Some(spec);
    }

    /// The user opened `path` (tree, Problems, definition, MCP): it attaches at the next sync.
    pub fn want(&mut self, path: &Path) {
        self.wanted.insert(path.to_path_buf());
    }

    /// `path` is the visible tab of a restored session: as if opened, once a synced model
    /// exists. Background tabs stay passive until they are shown or edited.
    pub fn restored(&mut self, path: &Path) {
        let lang = path.extension().is_some_and(|e| e == "kt" || e == "java");
        self.restored = lang.then(|| path.to_path_buf());
    }

    pub fn state(&self, s: Server) -> Option<&State> {
        self.slots[ix(s)].state.as_ref()
    }

    pub fn pid(&self, s: Server) -> Option<u32> {
        self.slots[ix(s)].pid
    }

    /// `path` is open in its server (didOpen sent).
    /// `s` answers requests: Ready, or re-indexing after an edit once it has been Ready
    /// (kotlin-lsp reports Indexing after every keystroke burst; typed completion would never
    /// reach it).
    pub fn answers(&self, s: Server) -> bool {
        let slot = &self.slots[ix(s)];
        match slot.state {
            Some(State::Ready) => true,
            Some(State::Indexing) => slot.ready_once,
            _ => false,
        }
    }

    pub fn attached(&self, path: &Path) -> bool {
        self.docs.contains_key(path)
    }

    fn running(&self, s: Server) -> bool {
        self.slots[ix(s)].tx.is_some()
    }

    fn send(&mut self, s: Server, cmd: Cmd) {
        let slot = &mut self.slots[ix(s)];
        slot.used = Some(Instant::now());
        if let Some(tx) = &slot.tx {
            let _ = tx.send(cmd);
        }
    }

    /// Bring the servers in line with the open buffers: didOpen new ones (starting a server when
    /// needed), didChange edited ones, didClose closed ones.
    pub fn sync<'a>(&mut self, bufs: impl Iterator<Item = &'a mut Buffer>) {
        if self.model.is_some()
            && let Some(p) = self.restored.take()
        {
            self.wanted.insert(p);
        }
        let mut open = HashSet::new();
        for b in bufs {
            let Some(server) = server_for(&b.path, self.model.as_ref()) else { continue };
            open.insert(b.path.clone());
            let edited = self.seen.insert(b.path.clone(), b.version).is_some_and(|v| v != b.version);
            if self.docs.contains_key(&b.path) && self.running(server) {
                let changes = b.take_changes();
                if !changes.is_empty() {
                    let changes = if self.slots[ix(server)].full { vec![Change::full(b.rope.to_string())] } else { changes };
                    let uri = kiln_lsp::file_uri(&b.path);
                    self.send(server, Cmd::Change { uri, version: b.version as i64, changes });
                }
                continue;
            }
            let wanted = self.wanted.remove(&b.path);
            // A server that failed restarts only on an open; a stopped one on an open or an edit.
            let retry = match self.state(server) {
                Some(State::Missing(_) | State::Failed(_)) => wanted,
                _ => wanted || edited,
            };
            if retry && !self.running(server) && self.background {
                // D12: only the focused window starts servers; this one waits for its focus.
                self.wanted.insert(b.path.clone());
                continue;
            }
            if !retry || (!self.running(server) && !self.start(server, &b.path)) {
                continue;
            }
            b.track_changes();
            let uri = kiln_lsp::file_uri(&b.path);
            self.send(server, Cmd::Open { uri, version: b.version as i64, text: b.rope.to_string() });
            self.docs.insert(b.path.clone(), server);
        }
        let closed: Vec<PathBuf> = self.docs.keys().filter(|p| !open.contains(*p)).cloned().collect();
        for p in closed {
            let server = self.docs.remove(&p).expect("listed");
            self.send(server, Cmd::Close { uri: kiln_lsp::file_uri(&p) });
            self.diags.remove(&p);
            self.seen.remove(&p);
        }
    }

    fn start(&mut self, server: Server, file: &Path) -> bool {
        let Some(spec) = &self.spec else { return false };
        // jdtls keeps Kiln's cap; only kotlin-lsp's is a setting.
        let heap = (server == Server::KotlinLsp).then_some(self.kotlin_heap_mb);
        let spec = match spec(server, file, self.model.as_ref(), heap, server == Server::KotlinLsp && self.shrink_heap) {
            Ok(s) => s,
            Err(state) => {
                eprintln!("kiln-app: {} {state:?}", server.name());
                self.slots[ix(server)].state = Some(state);
                return false;
            }
        };
        let sup = match &self.sup {
            Some(s) => s.clone(),
            None => match Supervisor::open(ledger()) {
                Ok(s) => self.sup.insert(Arc::new(s)).clone(),
                Err(e) => {
                    self.slots[ix(server)].state = Some(State::Failed(format!("ledger: {e:#}")));
                    return false;
                }
            },
        };
        eprintln!("kiln-app: starting {} for {}", server.name(), file.display());
        let (tx, rx) = channel();
        // Process-wide: a hub dropped with its project shares the UI channel with the next one.
        static EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let epoch = EPOCH.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let (me, ui, root, imports) = (tx.clone(), self.ui.clone(), self.root.clone(), self.stop_imports);
        let worker = thread::Builder::new().name(format!("lsp-{}", server.name())).spawn(move || work(server, epoch, spec, root, sup, rx, me, ui, imports));
        self.workers.retain(|w| !w.is_finished());
        let slot = &mut self.slots[ix(server)];
        match worker {
            Ok(w) => {
                self.workers.push(w);
                let now = Some(Instant::now());
                *slot = Slot { state: Some(State::Starting), tx: Some(tx), epoch, used: now, started: now, ..Default::default() };
                true
            }
            Err(e) => {
                slot.state = Some(State::Failed(e.to_string()));
                false
            }
        }
    }

    pub fn did_save(&mut self, path: &Path) {
        if let Some(&s) = self.docs.get(path) {
            self.send(s, Cmd::Save { uri: kiln_lsp::file_uri(path) });
        }
    }

    /// Ask the server of `b` at char position `at`; false when no server has it. Asking never
    /// starts a server (a hover must not): [`Self::want`] and a sync do.
    pub fn ask(&mut self, ask: Ask, b: &Buffer, at: (usize, usize)) -> bool {
        let Some(&server) = self.docs.get(&b.path) else { return false };
        if !self.running(server) {
            return false;
        }
        // A newer ask of the same kind supersedes the old one: its reply is dropped.
        self.pending.retain(|r| r.ask != ask);
        let pos = b.lsp_pos(b.pos(at.0, at.1));
        let (method, timeout) = ask.method();
        let (reply, rx) = channel();
        let params = kiln_lsp::position_params(&kiln_lsp::file_uri(&b.path), pos);
        self.send(server, Cmd::Request { method, params, timeout, reply });
        self.pending.push(Req { ask, path: b.path.clone(), at, version: b.version, rx });
        true
    }

    /// A reply as if `b`'s server had answered an ask at `at`.
    #[cfg(test)]
    pub fn fake_reply(&mut self, ask: Ask, b: &Buffer, at: (usize, usize), reply: anyhow::Result<Value>) {
        let (tx, rx) = channel();
        tx.send(reply).unwrap();
        self.pending.push(Req { ask, path: b.path.clone(), at, version: b.version, rx });
    }

    /// Drop the reply to an ask of this kind still in flight.
    pub fn cancel(&mut self, ask: Ask) {
        self.pending.retain(|r| r.ask != ask);
    }

    /// Replies that have arrived.
    pub fn replies(&mut self) -> Vec<(Req, anyhow::Result<Value>)> {
        let mut done = Vec::new();
        let mut i = 0;
        while i < self.pending.len() {
            match self.pending[i].rx.try_recv() {
                Ok(r) => done.push((self.pending.remove(i), r)),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    let r = self.pending.remove(i);
                    done.push((r, Err(anyhow::anyhow!("the server stopped"))));
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => i += 1,
            }
        }
        done
    }

    pub fn on_event(&mut self, e: LspEv) {
        let (LspEv::Up { server, epoch, .. } | LspEv::Event { server, epoch, .. } | LspEv::Down { server, epoch, .. }) = &e;
        if *epoch != self.slots[ix(*server)].epoch {
            return; // from a worker since stopped
        }
        match e {
            LspEv::Up { server, pid, full, .. } => {
                eprintln!("kiln-app: {} up (pid {pid})", server.name());
                let slot = &mut self.slots[ix(server)];
                (slot.pid, slot.full) = (Some(pid), full);
                // Servers start indexing at once; tick says Ready once progress settles.
                (slot.state, slot.progress_at, slot.ready_once) = (Some(State::Indexing), Some(Instant::now()), false);
            }
            LspEv::Event { server, ev, .. } => match ev {
                Event::Diagnostics { uri, diagnostics, .. } => {
                    self.slots[ix(server)].ready_once = true;
                    if let Some(t) = self.slots[ix(server)].started.take() {
                        eprintln!("kiln-app: {} first diagnostics {} ms after start", server.name(), t.elapsed().as_millis());
                    }
                    if let Some(p) = kiln_lsp::uri_path(&uri) {
                        self.diags.insert(p, (server, diagnostics));
                    }
                }
                Event::Progress { token, value } => {
                    let slot = &mut self.slots[ix(server)];
                    let token = token.to_string();
                    match value["kind"].as_str() {
                        Some("begin") => drop(slot.progress.insert(token)),
                        Some("end") => drop(slot.progress.remove(&token)),
                        _ => {}
                    }
                    if matches!(slot.state, Some(State::Ready | State::Indexing)) {
                        (slot.state, slot.progress_at) = (Some(State::Indexing), Some(Instant::now()));
                    }
                }
                Event::Log { level: 1, message } => eprintln!("kiln-app: {}: {}", server.name(), message.lines().next().unwrap_or("")),
                _ => {}
            },
            LspEv::Down { server, error, .. } => {
                let state = error.map_or(State::Idle, State::Failed);
                self.slots[ix(server)] = Slot { state: Some(state), ..Default::default() };
                self.forget(server);
            }
        }
    }

    /// Drop what a stopped server had: its buffers re-open when it starts again.
    fn forget(&mut self, server: Server) {
        self.docs.retain(|_, s| *s != server);
        self.diags.retain(|_, (s, _)| *s != server);
    }

    /// Every tick: Ready once progress has settled, stop servers idle for [`Self::idle`], and
    /// refresh their memory every 2 s. True when a state changed.
    pub fn tick(&mut self, now: Instant) -> bool {
        let mut changed = false;
        let mem = self.mem_at.is_none_or(|t| now.saturating_duration_since(t) >= Duration::from_secs(2));
        if mem {
            self.mem_at = Some(now);
        }
        let idle = if self.background { self.idle.min(BACKGROUND_IDLE) } else { self.idle };
        for s in Server::ALL {
            let slot = &mut self.slots[ix(s)];
            if slot.state == Some(State::Indexing) && slot.progress.is_empty() && slot.progress_at.is_some_and(|t| now.saturating_duration_since(t) >= SETTLE) {
                slot.state = Some(State::Ready);
                changed = true;
            }
            if slot.tx.is_some() && slot.used.is_some_and(|u| now.saturating_duration_since(u) >= idle) {
                eprintln!("kiln-app: {} idle for {} s: stopping pid {}", s.name(), idle.as_secs(), slot.pid.unwrap_or_default());
                self.stop(s, State::Idle);
                changed = true;
            } else if mem {
                slot.footprint = slot.pid.and_then(kiln_proc::footprint);
            }
        }
        changed
    }

    /// shutdown, exit, then the stop ladder by pid; the worker reports Down when it is gone.
    pub fn stop(&mut self, s: Server, state: State) {
        let slot = &mut self.slots[ix(s)];
        if let Some(tx) = slot.tx.take() {
            let _ = tx.send(Cmd::Stop);
        }
        // Its late reports are ignored from here on.
        *slot = Slot { state: Some(state), ..Default::default() };
        self.forget(s);
    }

    /// Any server running (or starting)?
    pub fn live(&self) -> bool {
        Server::ALL.into_iter().any(|s| self.running(s))
    }

    /// Stop every server (D12's cap evicted this window); the next open or edit restarts them.
    pub fn stop_all(&mut self) {
        for s in Server::ALL {
            if !self.running(s) {
                continue;
            }
            eprintln!("kiln-app: {} stopped by the live cap (pid {})", s.name(), self.pid(s).unwrap_or_default());
            self.stop(s, State::Idle);
        }
    }

    /// Quit: stop every server and wait for them (each stop ladder ends within 8 s). Only these
    /// pids: the supervisor is shared with the process's other windows.
    pub fn shutdown(&mut self) {
        for s in Server::ALL {
            self.stop(s, State::Idle);
        }
        for w in self.workers.drain(..) {
            let _ = w.join();
        }
    }

    /// Footer chips: text and whether it is a failure.
    pub fn chips(&self) -> Vec<(String, bool)> {
        if self.restored.is_some() && self.slots.iter().all(|s| s.state.is_none()) {
            return vec![("Code intelligence starts after Sync".into(), false)];
        }
        Server::ALL
            .into_iter()
            .filter_map(|s| {
                let slot = &self.slots[ix(s)];
                let mem = slot.footprint.map(|b| format!(" · {}", crate::workspace::human(b))).unwrap_or_default();
                let (text, bad) = match slot.state.as_ref()? {
                    State::Starting => ("starting".to_string(), false),
                    State::Indexing => (format!("indexing{mem}"), false),
                    State::Ready => (format!("ready{mem}"), false),
                    State::Idle => ("idle · stopped".into(), false),
                    State::Failed(e) => (format!("failed: {}", e.lines().next().unwrap_or("")), true),
                    State::Missing(why) => (why.clone(), true),
                };
                Some((format!("{} {text}", s.name()), bad))
            })
            .collect()
    }

    /// Diagnostics as Problems rows, errors first, labelled by server. Information and hints are
    /// left to the editor's squiggles.
    pub fn problems(&self) -> Vec<Problem> {
        let mut out: Vec<Problem> = self
            .diags
            .iter()
            .flat_map(|(path, (s, ds))| ds.iter().map(move |d| (path, s, d)))
            .filter(|(_, _, d)| d.severity.unwrap_or(1) <= 2)
            .map(|(path, s, d)| Problem {
                severity: if d.severity.unwrap_or(1) == 1 { Severity::Error } else { Severity::Warning },
                file: Some(path.clone()),
                line: Some(d.range.start.line + 1),
                col: Some(d.range.start.character + 1),
                message: d.message.clone(),
                source: s.name().to_string(),
            })
            .collect();
        out.sort_by(|a, b| (a.severity != Severity::Error, &a.file, a.line).cmp(&(b.severity != Severity::Error, &b.file, b.line)));
        out
    }
}

/// A hub dropped with its project (another project opened) stops its servers; their workers
/// finish the stop ladder in the background.
impl Drop for Lsp {
    fn drop(&mut self) {
        for s in Server::ALL {
            self.stop(s, State::Idle);
        }
    }
}

/// Only without a project's supervisor (tests, `--lsp-check`): the window hands its servers the
/// shared ledger with [`Lsp::use_supervisor`], now that Kiln reads Kind::LanguageServer
/// (binaries built before it set a ledger holding one aside as corrupt).
fn ledger() -> PathBuf {
    std::env::temp_dir().join("kiln-lsp/app-ledger.json")
}

#[allow(clippy::too_many_arguments)]
fn work(server: Server, epoch: u64, spec: ServerSpec, root: PathBuf, sup: Arc<Supervisor>, rx: Receiver<Cmd>, me: Sender<Cmd>, ui: Sender<Ev>, stop_imports: bool) {
    let down = |error| drop(ui.send(Ev::Lsp(LspEv::Down { server, epoch, error })));
    let mut client = match Client::start(spec, &root, sup) {
        Ok(c) => c,
        Err(e) => {
            let msg = format!("{e:#}");
            eprintln!("kiln-app: {} failed to start: {msg}", server.name());
            return down(Some(msg.lines().next().unwrap_or("").to_string()));
        }
    };
    let _ = ui.send(Ev::Lsp(LspEv::Up { server, epoch, pid: client.pid(), full: client.sync_kind() == 1 }));
    if let Some(events) = client.take_events() {
        thread::spawn(move || {
            for e in events {
                if me.send(Cmd::Event(e)).is_err() {
                    break;
                }
            }
        });
    }
    let lang = server.language_id();
    let mut checked = Instant::now();
    loop {
        if stop_imports && checked.elapsed() >= IMPORT_CHECK {
            checked = Instant::now();
            for pid in client.stop_idle_imports(IMPORT_QUIET) {
                eprintln!("kiln-app: {} import quiet for {} s: stopped its Gradle daemon pid {pid}", server.name(), IMPORT_QUIET.as_secs());
            }
        }
        let cmd = match rx.recv_timeout(IMPORT_CHECK) {
            Ok(c) => c,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        };
        match cmd {
            Cmd::Open { uri, version, text } => client.did_open(&uri, lang, version, &text),
            Cmd::Change { uri, version, changes } => client.did_change(&uri, version, &changes),
            Cmd::Save { uri } => client.did_save(&uri, None),
            Cmd::Close { uri } => client.did_close(&uri),
            Cmd::Request { method, params, timeout, reply } => {
                let p = client.request(method, params);
                thread::spawn(move || drop(reply.send(p.wait(timeout))));
            }
            Cmd::Event(Event::Exited) => {
                let why = client.stderr_tail().into_iter().rev().find(|l| !l.trim().is_empty()).unwrap_or_else(|| "the server exited".into());
                // Dropping the client runs the stop ladder on whatever is left.
                return down(Some(format!("exited: {why}")));
            }
            Cmd::Event(ev) => drop(ui.send(Ev::Lsp(LspEv::Event { server, epoch, ev }))),
            Cmd::Stop => break,
        }
    }
    let pid = client.pid();
    let gone = client.shutdown();
    eprintln!("kiln-app: {} stopped (pid {pid} {})", server.name(), if gone { "gone" } else { "STILL RUNNING" });
    down(None)
}

/// What accepting `c` inserts. kotlin-lsp sends an empty edit and a
/// `jetbrains.kotlin.completion.apply` command that edits through workspace/applyEdit; without
/// that the label (its bare name) goes in.
/// ponytail: no executeCommand/applyEdit, so no auto-import or parentheses from kotlin-lsp.
pub fn insert_of(c: &kiln_lsp::CompletionItem) -> String {
    if c.insert_text.is_empty() { c.label.clone() } else { c.insert_text.clone() }
}

/// A char column for a UTF-16 column in `line`.
pub fn char_col(line: &str, utf16: u32) -> usize {
    let mut u = 0;
    line.chars().take_while(|c| {
        u += c.len_utf16() as u32;
        u <= utf16
    })
    .count()
}

/// `--lsp-check <file>:<line>:<col>`: open `file` through the hub with settings.json's server
/// keys, as the editor does, then
/// print the first diagnostics, a hover and a completion at the position (1-based) with their
/// timings; insert a line at the top (in memory only) and wait for the diagnostics to follow it
/// through an incremental didChange; stop the server and check its pid is gone. State changes
/// print as they happen. 0 when all held.
pub fn check(project: &Path, file: &Path, at: (usize, usize), fake: Option<PathBuf>) -> i32 {
    let t0 = Instant::now();
    let ms = || t0.elapsed().as_secs_f64() * 1000.;
    let (tx, rx) = channel();
    let mut lsp = Lsp::new(tx);
    // settings.json's server keys, as the app would start the server.
    lsp.apply_settings(&crate::settings::Store::open(crate::settings::support_dir().join("settings.json")).values);
    lsp.model = kiln_android::sync::state(project).1;
    let spec = match fake {
        Some(script) => fake_spec(std::env::current_exe().unwrap_or_default(), script),
        None => match kiln_android::env::detect(project) {
            Ok(e) => real_spec(project.to_path_buf(), (e.java_home, e.java_version)),
            Err(e) => {
                eprintln!("kiln-app: no project JDK: {e:#}");
                return 1;
            }
        },
    };
    lsp.configure(project, spec);
    let mut b = match Buffer::open(file) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("kiln-app: {}: {e}", file.display());
            return 1;
        }
    };
    lsp.want(&b.path);
    lsp.sync(std::iter::once(&mut b));
    let Some(server) = server_for(&b.path, lsp.model.as_ref()) else {
        eprintln!("kiln-app: no language server for {} (jdtls needs the file in a synced source set)", file.display());
        return 1;
    };
    if lsp.state(server) != Some(&State::Starting) {
        println!("{} {:?}", server.name(), lsp.state(server));
        return 1;
    }
    // Pump worker events until `f` holds; false on timeout or when the server went down.
    let mut last = None;
    let mut wait = |lsp: &mut Lsp, secs: u64, f: &mut dyn FnMut(&mut Lsp) -> bool| {
        let end = Instant::now() + Duration::from_secs(secs);
        loop {
            if last.as_ref() != lsp.state(server) {
                last = lsp.state(server).cloned();
                println!("state              {:>8.0} ms  {:?}", t0.elapsed().as_secs_f64() * 1000., last.as_ref().unwrap_or(&State::Idle));
            }
            if f(lsp) {
                return true;
            }
            if Instant::now() > end || matches!(lsp.state(server), Some(State::Failed(_) | State::Idle)) {
                return false;
            }
            if let Ok(Ev::Lsp(e)) = rx.recv_timeout(Duration::from_millis(20)) {
                lsp.on_event(e);
            }
            lsp.tick(Instant::now());
        }
    };
    let path = b.path.clone();
    let mut ok = wait(&mut lsp, 300, &mut |l| l.diags.contains_key(&path));
    let pid = lsp.pid(server);
    println!("{} pid {}", server.name(), pid.map_or("-".into(), |p| p.to_string()));
    match lsp.diags.get(&path) {
        Some((_, d)) => {
            println!("first diagnostics  {:>8.0} ms  {} item(s)", ms(), d.len());
            for d in d.iter().take(5) {
                println!("  {}:{} {}", d.range.start.line + 1, d.range.start.character + 1, d.message.lines().next().unwrap_or(""));
            }
        }
        None => println!("first diagnostics  none ({:?})", lsp.state(server)),
    }
    let pos = (at.0.saturating_sub(1), at.1.saturating_sub(1));
    for ask in [Ask::Hover, Ask::Completion] {
        // While a server still indexes it may answer empty: ask again, for up to a minute.
        let (asked, end) = (Instant::now(), Instant::now() + Duration::from_secs(60));
        let mut got = None;
        while got.is_none() && Instant::now() < end && lsp.ask(ask, &b, pos) {
            let mut reply = None;
            wait(&mut lsp, 10, &mut |l| {
                reply = reply.take().or_else(|| l.replies().pop());
                reply.is_some()
            });
            got = match reply.map(|(_, r)| r) {
                Some(Ok(v)) if ask == Ask::Hover => kiln_lsp::hover_text(&v).map(|t| t.lines().find(|l| !l.trim().is_empty() && !l.starts_with("```")).unwrap_or("").to_string()),
                // What Enter inserts, after the label where it differs.
                Some(Ok(v)) => Some(kiln_lsp::completion_items(&v)).filter(|i| !i.is_empty()).map(|i| {
                    let first: Vec<String> = i
                        .iter()
                        .take(5)
                        .map(|c| if insert_of(c) == c.label { c.label.clone() } else { format!("{} → {:?}", c.label, insert_of(c)) })
                        .collect();
                    format!("{} item(s): {}", i.len(), first.join(", "))
                }),
                Some(Err(e)) => {
                    eprintln!("kiln-app: {ask:?}: {e:#}");
                    None
                }
                None => None,
            };
            if got.is_none() {
                std::thread::sleep(Duration::from_millis(500));
            }
        }
        let ms = asked.elapsed().as_secs_f64() * 1000.;
        println!("{:<18} {:>8.0} ms  {}", format!("{ask:?}").to_lowercase(), ms, got.as_deref().unwrap_or("(none)"));
        ok &= got.is_some();
    }
    // didChange: a line inserted at the top moves every diagnostic down one line.
    let before = lsp.diags.get(&path).map(|(_, d)| d.clone()).unwrap_or_default();
    let t = Instant::now();
    b.command(t, |b| {
        b.set_cursor(0, 0, false);
        b.insert("\n");
    });
    lsp.sync(std::iter::once(&mut b));
    let moved = |d: &[Diagnostic]| d.iter().map(|d| d.range.start.line).collect::<Vec<_>>();
    let want: Vec<u32> = moved(&before).into_iter().map(|l| l + 1).collect();
    let followed = wait(&mut lsp, if want.is_empty() { 5 } else { 60 }, &mut |l| {
        l.diags.get(&path).is_some_and(|(_, d)| if want.is_empty() { *d != before } else { moved(d) == want })
    });
    println!(
        "after didChange    {:>8.0} ms  {}",
        t.elapsed().as_secs_f64() * 1000.,
        if followed { format!("diagnostics on lines {:?}", want.iter().map(|l| l + 1).collect::<Vec<_>>()) } else { "no matching diagnostics".into() }
    );
    ok &= followed || want.is_empty();
    let t = Instant::now();
    lsp.shutdown();
    let gone = pid.is_some_and(|p| kiln_proc::start_time(p).is_none());
    println!("stopped            {:>8.0} ms  pid {}", t.elapsed().as_secs_f64() * 1000., if gone { "gone" } else { "STILL RUNNING" });
    if ok && gone { 0 } else { 1 }
}

/// The scripted fake server as a spec: `kiln-app --fake-lsp <script>` (kiln-lsp's fake).
pub fn fake_spec(app: PathBuf, script: PathBuf) -> SpecFn {
    Box::new(move |_, _, _, _, _| {
        Ok(ServerSpec { name: "fake".into(), program: app.clone(), args: vec!["--fake-lsp".into(), script.to_string_lossy().into_owned()], ..Default::default() })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// This crate's app binary, which cargo builds for tests/lsp_check.rs, in the profile
    /// directory above the unit tests' executable.
    fn app() -> PathBuf {
        let exe = std::env::current_exe().unwrap();
        exe.ancestors().map(|d| d.join("kiln-app")).find(|p| p.is_file()).unwrap_or_default()
    }

    /// Feed worker events into the hub until `f` holds or 10 s pass. Returns the params of the
    /// client notifications the fake server echoed back as `fake/received`.
    fn pump(lsp: &mut Lsp, rx: &Receiver<Ev>, mut f: impl FnMut(&mut Lsp) -> bool) -> Vec<Value> {
        let end = Instant::now() + Duration::from_secs(10);
        let mut echoed = Vec::new();
        while !f(lsp) {
            assert!(Instant::now() < end, "timed out");
            lsp.tick(Instant::now());
            if let Ok(Ev::Lsp(e)) = rx.recv_timeout(Duration::from_millis(20)) {
                if let LspEv::Event { ev: Event::Notification { method, params }, .. } = &e
                    && method == "fake/received"
                {
                    echoed.push(params.clone());
                }
                lsp.on_event(e);
            }
        }
        echoed
    }

    fn model_with(dir: &Path) -> Model {
        let m = kiln_android::sync::Module {
            path: ":core".into(),
            kind: "LIBRARY".into(),
            namespace: None,
            variants: vec![],
            sources: vec![dir.join("core/src/main/java")],
            res: vec![],
            manifest: None,
            source_sets: vec![],
        };
        Model { modules: vec![m], ..Default::default() }
    }

    /// The focused window plus the most recently focused other one keep their servers.
    #[test]
    fn live_cap_evicts_the_least_recent() {
        let t = Instant::now();
        let at = |s| t + Duration::from_secs(s);
        assert_eq!(evict(vec![("a", at(1)), ("b", at(3)), ("c", at(2))], 2), ["c", "a"]);
        assert_eq!(evict(vec![("a", at(1))], 2), Vec::<&str>::new());
        assert_eq!(evict(Vec::<(u8, Instant)>::new(), 2), Vec::<u8>::new());
        // lsp_live_windows 1: only the focused window keeps its servers.
        assert_eq!(evict(vec![("a", at(1)), ("b", at(3))], 1), ["b", "a"]);
    }

    #[test]
    fn which_server() {
        let model = model_with(Path::new("/p"));
        assert_eq!(server_for(Path::new("/p/app/A.kt"), None), Some(Server::KotlinLsp));
        assert_eq!(server_for(Path::new("/p/core/src/main/java/a/B.java"), Some(&model)), Some(Server::Jdtls));
        assert_eq!(server_for(Path::new("/p/core/src/test/java/a/BTest.java"), Some(&model)), None, "not a model source set");
        assert_eq!(server_for(Path::new("/p/core/src/main/java/a/B.java"), None), None, "no model, no jdtls");
        assert_eq!(server_for(Path::new("/p/build.gradle.kts"), None), None);
        assert_eq!(char_col("a😀b", 3), 2);
        assert_eq!(char_col("a😀b", 2), 1, "inside the emoji floors");
        assert_eq!(char_col("ab", 9), 2);
        let item = |label: &str, insert: &str| kiln_lsp::CompletionItem { label: label.into(), insert_text: insert.into(), kind: None, detail: None };
        assert_eq!(insert_of(&item("ASSERT", "")), "ASSERT", "kotlin-lsp's empty edit");
        assert_eq!(insert_of(&item("run() : void", "run()")), "run()");
    }

    /// A background window's wanted file waits: its server starts once the window is focused.
    #[test]
    fn background_windows_start_no_server() {
        let dir = std::env::temp_dir().join(format!("kiln-app-lsp-bg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("A.kt");
        std::fs::write(dir.join("script.json"), json!({"steps": [{"on": "initialize", "reply": {"capabilities": {}}}, {"on": "shutdown", "reply": null}]}).to_string()).unwrap();
        let (tx, _rx) = channel();
        let mut lsp = Lsp::new(tx);
        lsp.configure(&dir, fake_spec(app(), dir.join("script.json")));
        let mut b = Buffer::from_str(&file, "val x = 1\n");
        lsp.background = true;
        lsp.want(&file);
        lsp.sync(std::iter::once(&mut b));
        lsp.sync(std::iter::once(&mut b));
        assert_eq!(lsp.state(Server::KotlinLsp), None);
        lsp.background = false;
        lsp.sync(std::iter::once(&mut b));
        assert_eq!(lsp.state(Server::KotlinLsp), Some(&State::Starting), "still wanted");
        lsp.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// With the fake server: a passive open starts nothing and an explicit one does;
    /// diagnostics map to Problems; two cursors' edits go out as ordered incremental changes;
    /// idle stops the process by pid; the next edit restarts it and re-opens the buffer.
    #[test]
    fn lifecycle_with_the_fake_server() {
        if !app().is_file() {
            return eprintln!("skipped: {} not built", app().display());
        }
        let dir = std::env::temp_dir().join(format!("kiln-app-lsp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("Main.kt");
        let uri = kiln_lsp::file_uri(&file);
        let range = |l, a, b| json!({"start": {"line": l, "character": a}, "end": {"line": l, "character": b}});
        let diags = json!({"uri": uri, "version": 0, "diagnostics": [
            {"range": range(1, 4, 9), "severity": 1, "message": "Unresolved reference: greet", "source": "fake"},
            {"range": range(0, 0, 1), "severity": 3, "message": "info only"}]});
        let progress = |kind| json!({"method": "$/progress", "params": {"token": "import", "value": {"kind": kind, "title": "Importing"}}});
        let script = json!({"echo": true, "steps": [
            {"on": "initialize", "reply": {"capabilities": {"textDocumentSync": 2, "hoverProvider": true}}},
            {"on": "initialized", "notify": [progress("begin")]},
            {"on": "textDocument/didOpen", "notify": [progress("end"), {"method": "textDocument/publishDiagnostics", "params": diags}]},
            {"on": "textDocument/hover", "reply": {"contents": "fun greet()"}},
            {"on": "shutdown", "reply": null}]});
        std::fs::write(dir.join("script.json"), script.to_string()).unwrap();
        let (tx, rx) = channel();
        let mut lsp = Lsp::new(tx);
        lsp.configure(&dir, fake_spec(app(), dir.join("script.json")));
        let mut b = Buffer::from_str(&file, "val x = 1\nval greet = 2\n");

        // Open but never asked for (the project's first file): nothing starts.
        lsp.sync(std::iter::once(&mut b));
        lsp.sync(std::iter::once(&mut b));
        assert_eq!(lsp.state(Server::KotlinLsp), None);

        // A hover on it does not start one either.
        assert!(!lsp.ask(Ask::Hover, &b, (0, 0)));
        lsp.sync(std::iter::once(&mut b));
        assert_eq!(lsp.state(Server::KotlinLsp), None);

        lsp.want(&file);
        lsp.sync(std::iter::once(&mut b));
        assert_eq!(lsp.state(Server::KotlinLsp), Some(&State::Starting));
        // $/progress begin and end: the chip says indexing, then ready.
        let mut states = vec![];
        pump(&mut lsp, &rx, |l| {
            let s = l.state(Server::KotlinLsp).cloned();
            if states.last() != Some(&s) {
                states.push(s.clone());
            }
            s == Some(State::Ready) && !l.problems().is_empty()
        });
        assert!(states.contains(&Some(State::Indexing)), "{states:?}");
        let pid = lsp.pid(Server::KotlinLsp).unwrap();
        let p = lsp.problems();
        assert_eq!(p.len(), 1, "information stays out of Problems: {p:?}");
        assert_eq!((p[0].line, p[0].col, p[0].source.as_str(), p[0].severity), (Some(2), Some(5), "kotlin-lsp", Severity::Error));
        assert!(lsp.chips()[0].0.starts_with("kotlin-lsp ready"), "{:?}", lsp.chips());

        // Two cursors type: the later one first, each range as it stood before its edit.
        b.set_sels(&[(4, 4), (14, 14)]);
        b.command(Instant::now(), |b| b.insert("é"));
        lsp.sync(std::iter::once(&mut b));
        let t0 = Instant::now();
        let echoed = pump(&mut lsp, &rx, |_| t0.elapsed() > Duration::from_millis(300));
        let change = echoed.iter().find(|m| m["method"] == "textDocument/didChange").expect("didChange");
        let cc = &change["params"]["contentChanges"];
        assert_eq!(cc[0], json!({"range": range(1, 4, 4), "text": "é"}));
        assert_eq!(cc[1], json!({"range": range(0, 4, 4), "text": "é"}));
        assert_eq!(change["params"]["textDocument"]["version"], json!(b.version));

        assert!(lsp.ask(Ask::Hover, &b, (1, 6)));
        let mut hover = None;
        pump(&mut lsp, &rx, |l| {
            hover = hover.take().or_else(|| l.replies().pop());
            hover.is_some()
        });
        let (req, v) = hover.unwrap();
        assert_eq!((req.ask, req.at), (Ask::Hover, (1, 6)));
        assert_eq!(kiln_lsp::hover_text(&v.unwrap()).as_deref(), Some("fun greet()"));

        // Idle: stopped by pid; the chip says so; its diagnostics go.
        let idle = lsp.idle;
        lsp.idle = Duration::ZERO;
        lsp.tick(Instant::now());
        lsp.idle = idle;
        assert_eq!(lsp.chips()[0].0, "kotlin-lsp idle · stopped");
        // Hovering a stopped server's file does not restart it.
        assert!(!lsp.ask(Ask::Hover, &b, (0, 0)));
        assert!(lsp.problems().is_empty());
        let end = Instant::now() + Duration::from_secs(10);
        while kiln_proc::start_time(pid).is_some() {
            assert!(Instant::now() < end, "pid {pid} still running");
            std::thread::sleep(Duration::from_millis(50));
        }

        // A sync without an edit leaves it stopped; an edit starts it and re-opens the buffer.
        lsp.sync(std::iter::once(&mut b));
        assert_eq!(lsp.state(Server::KotlinLsp), Some(&State::Idle));
        b.command(Instant::now(), |b| b.insert("x"));
        lsp.sync(std::iter::once(&mut b));
        assert_eq!(lsp.state(Server::KotlinLsp), Some(&State::Starting));
        pump(&mut lsp, &rx, |l| l.state(Server::KotlinLsp) == Some(&State::Ready) && !l.problems().is_empty());
        let pid2 = lsp.pid(Server::KotlinLsp).unwrap();
        assert_ne!(pid, pid2);
        lsp.shutdown();
        assert_eq!(kiln_proc::start_time(pid2), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Many short `$/progress` items: indexing until they have been quiet for [`SETTLE`].
    #[test]
    fn ready_after_progress_settles() {
        let (tx, _rx) = channel();
        let mut lsp = Lsp::new(tx);
        let slot = &mut lsp.slots[ix(Server::Jdtls)];
        slot.epoch = 7;
        let ev = |kind: &str| LspEv::Event { server: Server::Jdtls, epoch: 7, ev: Event::Progress { token: serde_json::json!("t"), value: serde_json::json!({"kind": kind}) } };
        lsp.on_event(LspEv::Up { server: Server::Jdtls, epoch: 7, pid: 1, full: false });
        let t0 = Instant::now();
        for _ in 0..5 {
            lsp.on_event(ev("begin"));
            lsp.on_event(ev("end"));
            assert!(!lsp.tick(t0), "no flip to ready between items");
            assert_eq!(lsp.state(Server::Jdtls), Some(&State::Indexing));
        }
        assert!(!lsp.tick(t0 + Duration::from_millis(100)));
        assert!(lsp.tick(Instant::now() + SETTLE));
        assert_eq!(lsp.state(Server::Jdtls), Some(&State::Ready));
        // Work still running never settles.
        assert!(lsp.answers(Server::Jdtls));
        lsp.on_event(ev("begin"));
        lsp.tick(Instant::now() + SETTLE * 4);
        assert_eq!(lsp.state(Server::Jdtls), Some(&State::Indexing));
        assert!(!lsp.answers(Server::Jdtls), "a settled gap at startup, then the Gradle import: the index answers");
        lsp.on_event(LspEv::Event { server: Server::Jdtls, epoch: 7, ev: Event::Diagnostics { uri: "file:///p/A.kt".into(), version: None, diagnostics: vec![] } });
        assert!(lsp.answers(Server::Jdtls), "re-indexing after an edit: it has published diagnostics, it still answers");
        // A restart is indexing from scratch: the index answers until it is ready again.
        lsp.on_event(LspEv::Up { server: Server::Jdtls, epoch: 7, pid: 2, full: false });
        assert!(!lsp.answers(Server::Jdtls));
    }

    /// settings.json reaches the hub: kotlin-lsp's heap at its start (jdtls keeps Kiln's cap),
    /// and the idle limit.
    #[test]
    fn settings_reach_the_servers() {
        let (tx, _rx) = channel();
        let mut lsp = Lsp::new(tx);
        assert_eq!((lsp.idle, lsp.kotlin_heap_mb), (Duration::from_secs(15 * 60), 1536));
        let asked = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let log = asked.clone();
        lsp.configure(Path::new("/p"), Box::new(move |s, _, _, heap, shrink| {
            log.borrow_mut().push((s, heap, shrink));
            Err(State::Missing("x".into()))
        }));
        let s = crate::settings::Settings { lsp_idle_minutes: 3, kotlin_lsp_heap_mb: 2048, kotlin_lsp_shrink_heap: true, lsp_stop_import_daemons: true, ..Default::default() };
        lsp.apply_settings(&s);
        assert_eq!((lsp.idle, lsp.stop_imports), (Duration::from_secs(180), true));
        let mut kt = Buffer::from_str(Path::new("/p/A.kt"), "x");
        lsp.want(Path::new("/p/A.kt"));
        lsp.sync(std::iter::once(&mut kt));
        lsp.model = Some(model_with(Path::new("/p")));
        let mut java = Buffer::from_str(Path::new("/p/core/src/main/java/B.java"), "x");
        lsp.want(&java.path.clone());
        lsp.sync(std::iter::once(&mut java));
        assert_eq!(*asked.borrow(), [(Server::KotlinLsp, Some(2048), true), (Server::Jdtls, None, false)]);
    }

    /// A restored session's visible tab starts its server once a model exists; before that
    /// the chip says why nothing runs.
    #[test]
    fn restored_tab_waits_for_the_model() {
        let (tx, _rx) = channel();
        let mut lsp = Lsp::new(tx);
        lsp.configure(Path::new("/p"), Box::new(|_, _, _, _, _| Err(State::Missing("spec asked".into()))));
        let mut a = Buffer::from_str(Path::new("/p/A.kt"), "x");
        let mut b = Buffer::from_str(Path::new("/p/B.kt"), "x");
        lsp.restored(&a.path.clone());
        lsp.sync([&mut a, &mut b].into_iter());
        assert_eq!(lsp.chips(), [("Code intelligence starts after Sync".to_string(), false)]);
        lsp.model = Some(model_with(Path::new("/p")));
        lsp.sync([&mut a, &mut b].into_iter());
        assert_eq!(lsp.chips(), [("kotlin-lsp spec asked".to_string(), true)], "the visible tab asked for its server");
        // Not a source file: nothing pending.
        lsp.restored(Path::new("/p/build.gradle.kts"));
        assert!(lsp.restored.is_none());
    }

    #[test]
    fn missing_server_chip() {
        let (tx, _rx) = channel();
        let mut lsp = Lsp::new(tx);
        lsp.configure(Path::new("/p"), Box::new(|s, _, _, _, _| Err(State::Missing(format!("not installed · rusty lsp install {}", s.name())))));
        let mut b = Buffer::from_str(Path::new("/p/A.kt"), "x");
        lsp.want(Path::new("/p/A.kt"));
        lsp.sync(std::iter::once(&mut b));
        assert_eq!(lsp.chips(), [("kotlin-lsp not installed · rusty lsp install kotlin-lsp".to_string(), true)]);
        // Edits do not retry a missing server; only an open does.
        b.insert("y");
        lsp.sync(std::iter::once(&mut b));
        assert!(lsp.docs.is_empty());
    }
}
