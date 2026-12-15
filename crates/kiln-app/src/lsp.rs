//! Language servers for the editor (spec "Language intelligence", "LSP client"). kotlin-lsp
//! serves .kt and jdtls serves .java inside a synced source set. Each starts at the first open
//! (or edit) of such a file, never at project open, and is stopped by pid after [`IDLE`] without
//! use; the next open or edit starts it again and re-sends every open buffer.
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
use kiln_lsp::{Change, Client, Diagnostic, Event, Pos, ServerSpec};
use kiln_proc::Supervisor;
use serde_json::Value;

use crate::buffer::Buffer;
use crate::services::Ev;

/// Spec: both servers stop after 15 minutes idle.
pub const IDLE: Duration = Duration::from_secs(15 * 60);
const HOVER_TIMEOUT: Duration = Duration::from_secs(5);
const COMPLETION_TIMEOUT: Duration = Duration::from_secs(2);
const DEFINITION_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Debug, PartialEq)]
pub enum State {
    Starting,
    /// `$/progress` work is running (import, indexing).
    Indexing,
    Ready,
    /// Stopped after [`IDLE`]; the next open or edit starts it.
    Idle,
    Failed(String),
    /// Not installed, or no JDK: the reason, with the CLI command that fixes it.
    Missing(String),
}

/// What a worker reports to the UI.
pub enum LspEv {
    /// initialize returned; `full` is a server that wants whole documents on every change.
    Up { server: Server, pid: u32, full: bool },
    Event { server: Server, ev: Event },
    /// The worker ended: stopped (None), or failed to start or crashed (the reason).
    Down { server: Server, error: Option<String> },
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
    pub sent: Instant,
    rx: Receiver<anyhow::Result<Value>>,
}

/// Builds the launch spec for a server, triggered by opening `file`; Err is the state to show.
pub type SpecFn = Box<dyn Fn(Server, &Path) -> Result<ServerSpec, State>>;

#[derive(Default)]
struct Slot {
    state: Option<State>,
    tx: Option<Sender<Cmd>>,
    worker: Option<JoinHandle<()>>,
    pid: Option<u32>,
    full: bool,
    used: Option<Instant>,
    progress: HashSet<String>,
    footprint: Option<u64>,
}

pub struct Lsp {
    root: PathBuf,
    ui: Sender<Ev>,
    sup: Option<Arc<Supervisor>>,
    slots: [Slot; 2],
    /// Buffers a server has (didOpen sent): server and LSP version.
    docs: HashMap<PathBuf, Server>,
    /// Buffer versions last seen, so an edit (not a cursor move) can restart a stopped server.
    seen: HashMap<PathBuf, u64>,
    /// Opened by the user since the last sync: these attach even unedited.
    wanted: HashSet<PathBuf>,
    pub diags: HashMap<PathBuf, (Server, Vec<Diagnostic>)>,
    pending: Vec<Req>,
    spec: Option<SpecFn>,
    pub idle: Duration,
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

/// Each module's default variant and its source roots, for jdtls (`kiln lsp bench` does the same).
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
pub fn real_spec(root: PathBuf, jdk: (PathBuf, u32), model: Option<Model>) -> SpecFn {
    Box::new(move |server, file| {
        let dir = servers::servers_dir();
        match servers::status(server, &dir, Some((&jdk.0, jdk.1))) {
            Status::Installed { .. } => {}
            Status::NeedsDownload { .. } => return Err(State::Missing(format!("not installed · kiln lsp install {}", server.name()))),
            Status::NoJdk { need } => return Err(State::Missing(format!("needs a JDK {need}"))),
        }
        let java = (server == Server::Jdtls).then(|| servers::java_project(&model.as_ref().map(java_modules).unwrap_or_default()));
        let launch = servers::Launch { heap_mb: None, java, trigger: Some(file.to_path_buf()) };
        servers::spec_with(server, &root, &dir, (&jdk.0, jdk.1), &launch).map_err(|e| State::Failed(format!("{e:#}")))
    })
}

impl Lsp {
    pub fn new(ui: Sender<Ev>) -> Self {
        Self {
            root: PathBuf::new(),
            ui,
            sup: None,
            slots: Default::default(),
            docs: HashMap::new(),
            seen: HashMap::new(),
            wanted: HashSet::new(),
            diags: HashMap::new(),
            pending: Vec::new(),
            spec: None,
            idle: IDLE,
        }
    }

    /// The project and how to launch servers for it. Until this is called nothing starts.
    pub fn configure(&mut self, root: &Path, spec: SpecFn) {
        self.root = root.to_path_buf();
        self.spec = Some(spec);
    }

    pub fn configured(&self) -> bool {
        self.spec.is_some()
    }

    /// The user opened `path` (tree, Problems, definition, MCP): it attaches at the next sync.
    pub fn want(&mut self, path: &Path) {
        self.wanted.insert(path.to_path_buf());
    }

    pub fn state(&self, s: Server) -> Option<&State> {
        self.slots[ix(s)].state.as_ref()
    }

    pub fn pid(&self, s: Server) -> Option<u32> {
        self.slots[ix(s)].pid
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
    pub fn sync<'a>(&mut self, bufs: impl Iterator<Item = &'a mut Buffer>, model: Option<&Model>) {
        let mut open = HashSet::new();
        for b in bufs {
            let Some(server) = server_for(&b.path, model) else { continue };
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
        let spec = match spec(server, file) {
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
        let (me, ui, root) = (tx.clone(), self.ui.clone(), self.root.clone());
        let worker = thread::Builder::new().name(format!("lsp-{}", server.name())).spawn(move || work(server, spec, root, sup, rx, me, ui));
        let slot = &mut self.slots[ix(server)];
        match worker {
            Ok(w) => {
                *slot = Slot { state: Some(State::Starting), tx: Some(tx), worker: Some(w), used: Some(Instant::now()), ..Default::default() };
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

    /// Ask the server of `b` at char position `at`; false when no server has it (the next sync
    /// attaches it).
    pub fn ask(&mut self, ask: Ask, b: &Buffer, at: (usize, usize)) -> bool {
        let Some(&server) = self.docs.get(&b.path) else {
            self.want(&b.path);
            return false;
        };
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
        self.pending.push(Req { ask, path: b.path.clone(), at, version: b.version, sent: Instant::now(), rx });
        true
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
        match e {
            LspEv::Up { server, pid, full } => {
                eprintln!("kiln-app: {} up (pid {pid})", server.name());
                let slot = &mut self.slots[ix(server)];
                (slot.pid, slot.full) = (Some(pid), full);
                slot.state = Some(if slot.progress.is_empty() { State::Ready } else { State::Indexing });
            }
            LspEv::Event { server, ev } => match ev {
                Event::Diagnostics { uri, diagnostics, .. } => {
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
                        slot.state = Some(if slot.progress.is_empty() { State::Ready } else { State::Indexing });
                    }
                }
                Event::Log { level: 1, message } => eprintln!("kiln-app: {}: {}", server.name(), message.lines().next().unwrap_or("")),
                _ => {}
            },
            LspEv::Down { server, error } => {
                let slot = &mut self.slots[ix(server)];
                if let Some(w) = slot.worker.take() {
                    let _ = w.join();
                }
                let idle = slot.state == Some(State::Idle);
                *slot = Slot { state: Some(match error {
                    Some(e) => State::Failed(e),
                    None if idle => State::Idle,
                    None => State::Idle,
                }), ..Default::default() };
                self.forget(server);
            }
        }
    }

    /// Drop what a stopped server had: its buffers re-open when it starts again.
    fn forget(&mut self, server: Server) {
        self.docs.retain(|_, s| *s != server);
        self.diags.retain(|_, (s, _)| *s != server);
        self.pending.retain(|_| true);
    }

    /// Every tick: stop servers idle for [`Self::idle`], and refresh their memory every ~2 s.
    pub fn tick(&mut self, now: Instant, ticks: u32) {
        for s in Server::ALL {
            let slot = &mut self.slots[ix(s)];
            if slot.tx.is_some() && slot.used.is_some_and(|u| now.saturating_duration_since(u) >= self.idle) {
                eprintln!("kiln-app: {} idle for {} s: stopping pid {:?}", s.name(), self.idle.as_secs(), slot.pid);
                self.stop(s, State::Idle);
            } else if ticks.is_multiple_of(40) {
                slot.footprint = slot.pid.and_then(kiln_proc::footprint);
            }
        }
    }

    /// shutdown, exit, then the stop ladder by pid; the worker reports Down when it is gone.
    pub fn stop(&mut self, s: Server, state: State) {
        let slot = &mut self.slots[ix(s)];
        if let Some(tx) = slot.tx.take() {
            let _ = tx.send(Cmd::Stop);
        }
        slot.state = Some(state);
        self.forget(s);
    }

    /// Quit: stop every server and wait for them (each stop ladder ends within 8 s).
    pub fn shutdown(&mut self) {
        for s in Server::ALL {
            self.stop(s, State::Idle);
        }
        for slot in &mut self.slots {
            if let Some(w) = slot.worker.take() {
                let _ = w.join();
            }
        }
        if let Some(sup) = self.sup.take() {
            sup.shutdown(Duration::from_secs(3));
        }
    }

    /// Footer chips: text and whether it is a failure.
    pub fn chips(&self) -> Vec<(String, bool)> {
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

/// ponytail: a ledger of its own, like `kiln lsp`: binaries built before Kind::LanguageServer
/// set the shared ledger aside as corrupt when it holds one. Share it once all are rebuilt.
fn ledger() -> PathBuf {
    std::env::temp_dir().join("kiln-lsp/app-ledger.json")
}

fn work(server: Server, spec: ServerSpec, root: PathBuf, sup: Arc<Supervisor>, rx: Receiver<Cmd>, me: Sender<Cmd>, ui: Sender<Ev>) {
    let down = |error| drop(ui.send(Ev::Lsp(LspEv::Down { server, error })));
    let mut client = match Client::start(spec, &root, sup) {
        Ok(c) => c,
        Err(e) => {
            let msg = format!("{e:#}");
            eprintln!("kiln-app: {} failed to start: {msg}", server.name());
            return down(Some(msg.lines().next().unwrap_or("").to_string()));
        }
    };
    let _ = ui.send(Ev::Lsp(LspEv::Up { server, pid: client.pid(), full: client.sync_kind() == 1 }));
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
    for cmd in rx.iter() {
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
            Cmd::Event(ev) => drop(ui.send(Ev::Lsp(LspEv::Event { server, ev }))),
            Cmd::Stop => break,
        }
    }
    let pid = client.pid();
    let gone = client.shutdown();
    eprintln!("kiln-app: {} stopped (pid {pid} {})", server.name(), if gone { "gone" } else { "STILL RUNNING" });
    down(None)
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::Receiver;

    fn fake_spec(dir: &Path, script: Value) -> SpecFn {
        let path = dir.join("script.json");
        std::fs::write(&path, script.to_string()).unwrap();
        // kiln-lsp's fake server binary, built for kiln-lsp's tests; cargo puts it beside ours.
        let bin = std::env::current_exe().unwrap().parent().unwrap().parent().unwrap().join("kiln-fake-lsp");
        Box::new(move |_, _| Ok(ServerSpec { name: "fake".into(), program: bin.clone(), args: vec![path.to_string_lossy().into_owned()], ..Default::default() }))
    }

    /// Feed worker events into the hub until `f` holds or 10 s pass.
    fn pump(lsp: &mut Lsp, rx: &Receiver<Ev>, mut f: impl FnMut(&mut Lsp) -> bool) {
        let end = Instant::now() + Duration::from_secs(10);
        while !f(lsp) {
            assert!(Instant::now() < end, "timed out");
            if let Ok(Ev::Lsp(e)) = rx.recv_timeout(Duration::from_millis(50)) {
                lsp.on_event(e);
            }
        }
    }

    fn model_with(dir: &Path) -> Model {
        let m: kiln_android::sync::Module = kiln_android::sync::Module {
            path: ":core".into(),
            kind: "LIBRARY".into(),
            namespace: None,
            variants: vec![],
            sources: vec![dir.join("core/src/main/java")],
            res: vec![],
            manifest: None,
            source_sets: vec![],
        };
        Model { agp: None, modules: vec![m], errors: vec![] }
    }

    #[test]
    fn which_server() {
        let dir = Path::new("/p");
        let model = model_with(dir);
        assert_eq!(server_for(Path::new("/p/app/A.kt"), None), Some(Server::KotlinLsp));
        assert_eq!(server_for(Path::new("/p/core/src/main/java/a/B.java"), Some(&model)), Some(Server::Jdtls));
        assert_eq!(server_for(Path::new("/p/core/src/test/java/a/BTest.java"), Some(&model)), None, "not a model source set");
        assert_eq!(server_for(Path::new("/p/core/src/main/java/a/B.java"), None), None, "no model, no jdtls");
        assert_eq!(server_for(Path::new("/p/build.gradle.kts"), None), None);
        assert_eq!(char_col("a😀b", 3), 2);
        assert_eq!(char_col("a😀b", 2), 1, "inside the emoji floors");
        assert_eq!(char_col("ab", 9), 2);
    }

    /// The fake server: not started on a passive open, started on an explicit one; diagnostics
    /// map to Problems; multi-cursor edits go out as ordered incremental changes; idle stops the
    /// process by pid; the next edit restarts it and re-opens the buffer.
    #[test]
    fn lifecycle_with_the_fake_server() {
        let dir = std::env::temp_dir().join(format!("kiln-app-lsp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("Main.kt");
        let uri = kiln_lsp::file_uri(&file);
        let range = |l, a, b| serde_json::json!({"start": {"line": l, "character": a}, "end": {"line": l, "character": b}});
        let diags = serde_json::json!({"uri": uri, "version": 0, "diagnostics": [
            {"range": range(1, 4, 9), "severity": 1, "message": "Unresolved reference: greet", "source": "fake"},
            {"range": range(0, 0, 1), "severity": 3, "message": "info only"}]});
        let script = serde_json::json!({"echo": true, "steps": [
            {"on": "initialize", "reply": {"capabilities": {"textDocumentSync": 2, "hoverProvider": true}}},
            {"on": "textDocument/didOpen", "notify": [{"method": "textDocument/publishDiagnostics", "params": diags}]},
            {"on": "textDocument/hover", "reply": {"contents": "fun greet()"}},
            {"on": "shutdown", "reply": null},
            {"on": "initialize", "reply": {"capabilities": {"textDocumentSync": 2}}},
            {"on": "shutdown", "reply": null}]});
        let (tx, rx) = channel();
        let mut lsp = Lsp::new(tx);
        lsp.configure(&dir, fake_spec(&dir, script));
        let mut b = Buffer::from_str(&file, "val x = 1\nval greet = 2\n");

        // Opened at project open (never asked for): nothing starts, even on a later sync.
        lsp.sync(std::iter::once(&mut b), None);
        lsp.sync(std::iter::once(&mut b), None);
        assert_eq!(lsp.state(Server::KotlinLsp), None);

        lsp.want(&file);
        lsp.sync(std::iter::once(&mut b), None);
        assert_eq!(lsp.state(Server::KotlinLsp), Some(&State::Starting));
        pump(&mut lsp, &rx, |l| l.state(Server::KotlinLsp) == Some(&State::Ready) && !l.problems().is_empty());
        let pid = lsp.pid(Server::KotlinLsp).unwrap();
        let p = lsp.problems();
        assert_eq!(p.len(), 1, "the information item stays out of Problems");
        assert_eq!((p[0].line, p[0].col, p[0].source.as_str(), p[0].severity), (Some(2), Some(5), "kotlin-lsp", Severity::Error));
        assert!(lsp.chips()[0].0.starts_with("kotlin-lsp ready"), "{:?}", lsp.chips());

        // Two cursors typing: the changes the server gets replay to the buffer's text.
        let before = b.rope.to_string();
        b.set_sels(&[(4, 4), (14, 14)]);
        b.command(Instant::now(), |b| b.insert("é"));
        let sent: Vec<Change> = b.lsp_changes_peek();
        lsp.sync(std::iter::once(&mut b), None);
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0].range.unwrap().start, Pos { line: 1, character: 4 }, "the later cursor first");
        assert_eq!(sent[1].range.unwrap().start, Pos { line: 0, character: 4 });
        assert_ne!(before, b.rope.to_string());

        assert!(lsp.ask(Ask::Hover, &b, (1, 5)));
        let mut hover = None;
        pump(&mut lsp, &rx, |l| {
            hover = l.replies().pop().or(hover.take());
            hover.is_some()
        });
        let (req, v) = hover.unwrap();
        assert_eq!((req.ask, req.at), (Ask::Hover, (1, 5)));
        assert_eq!(kiln_lsp::hover_text(&v.unwrap()).as_deref(), Some("fun greet()"));

        // Idle: stopped by pid, chip says so, buffers forgotten.
        lsp.idle = Duration::ZERO;
        lsp.tick(Instant::now(), 1);
        assert_eq!(lsp.state(Server::KotlinLsp), Some(&State::Idle));
        lsp.idle = IDLE;
        pump(&mut lsp, &rx, |l| l.slots[1].worker.is_none());
        assert_eq!(kiln_proc::start_time(pid), None, "pid {pid} still running");
        assert_eq!(lsp.chips()[0].0, "kotlin-lsp idle · stopped");
        assert!(lsp.problems().is_empty());

        // A cursor move does not restart it; an edit does, and the buffer is opened again.
        lsp.sync(std::iter::once(&mut b), None);
        assert_eq!(lsp.state(Server::KotlinLsp), Some(&State::Idle));
        b.command(Instant::now(), |b| b.insert("x"));
        lsp.sync(std::iter::once(&mut b), None);
        assert_eq!(lsp.state(Server::KotlinLsp), Some(&State::Starting));
        pump(&mut lsp, &rx, |l| l.state(Server::KotlinLsp) == Some(&State::Ready));
        let pid2 = lsp.pid(Server::KotlinLsp).unwrap();
        assert_ne!(pid, pid2);
        assert!(lsp.docs.contains_key(&file));
        lsp.shutdown();
        assert_eq!(kiln_proc::start_time(pid2), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_server_chip() {
        let (tx, _rx) = channel();
        let mut lsp = Lsp::new(tx);
        lsp.configure(Path::new("/p"), Box::new(|s, _| Err(State::Missing(format!("not installed · kiln lsp install {}", s.name())))));
        let mut b = Buffer::from_str(Path::new("/p/A.kt"), "x");
        lsp.want(&b.path.clone());
        lsp.sync(std::iter::once(&mut b), None);
        assert_eq!(lsp.chips(), [("kotlin-lsp not installed · kiln lsp install kotlin-lsp".to_string(), true)]);
        // Edits do not retry a missing server; only an open does.
        b.insert("y");
        lsp.sync(std::iter::once(&mut b), None);
        assert!(lsp.docs.is_empty());
    }
}
