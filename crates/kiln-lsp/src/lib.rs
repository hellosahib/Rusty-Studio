//! LSP client for language servers run as supervised children (no async runtime, D2).
//!
//! Threads per server: one reader (routes responses, answers server requests, surfaces
//! notifications as [`Event`]s), one writer (so a reply to the server never waits behind a large
//! `didOpen`), and one stderr drain that keeps the last lines for crash reports.
//!
//! Positions are LSP positions: 0-based lines and UTF-16 columns (see [`utf16_col`]).

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow, bail};
use kiln_proc::{Kind, Supervisor, TERM_LADDER};
use serde_json::{Value, json};

pub mod download;
pub mod fake;
pub mod rpc;
pub mod servers;

/// How to launch a server. `settings` answers `workspace/configuration` (by dotted section) and
/// is sent once with `workspace/didChangeConfiguration` after `initialized`.
#[derive(Clone, Debug, Default)]
pub struct ServerSpec {
    pub name: String,
    pub program: PathBuf,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub initialization_options: Value,
    pub settings: Value,
    /// The folder to open instead of the project (jdtls opens a project Kiln generates).
    pub root: Option<PathBuf>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Pos {
    pub line: u32,
    /// UTF-16 code units from the start of the line.
    pub character: u32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Range {
    pub start: Pos,
    pub end: Pos,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Location {
    pub uri: String,
    pub range: Range,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Diagnostic {
    pub range: Range,
    /// 1 error, 2 warning, 3 information, 4 hint.
    pub severity: Option<u8>,
    pub message: String,
    pub source: Option<String>,
    pub code: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CompletionItem {
    pub label: String,
    /// LSP CompletionItemKind.
    pub kind: Option<u8>,
    pub detail: Option<String>,
    /// What to insert: the text edit's text, else insertText, else the label.
    pub insert_text: String,
}

/// An edit for `didChange`. `range: None` replaces the whole document.
#[derive(Clone, Debug, PartialEq)]
pub struct Change {
    pub range: Option<Range>,
    pub text: String,
}

impl Change {
    /// Replace `start..end` (UTF-16 columns) with `text`.
    pub fn new(start: Pos, end: Pos, text: impl Into<String>) -> Self {
        Change { range: Some(Range { start, end }), text: text.into() }
    }
    pub fn full(text: impl Into<String>) -> Self {
        Change { range: None, text: text.into() }
    }
}

/// Server-to-client traffic the editor cares about.
#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    Diagnostics { uri: String, version: Option<i64>, diagnostics: Vec<Diagnostic> },
    /// window/logMessage and window/showMessage; level 1 error … 4 log.
    Log { level: u8, message: String },
    /// $/progress, raw (begin/report/end are in `value.kind`).
    Progress { token: Value, value: Value },
    Notification { method: String, params: Value },
    /// The server's stdout closed: it exited or crashed.
    Exited,
}

/// A JSON-RPC error the server replied with.
#[derive(Debug)]
pub struct LspError {
    pub code: i64,
    pub message: String,
}

impl std::fmt::Display for LspError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "server error {}: {}", self.code, self.message)
    }
}
impl std::error::Error for LspError {}

type Reply = Result<Value, LspError>;

struct Shared {
    out: Sender<Vec<u8>>,
    pending: Mutex<HashMap<i64, Sender<Reply>>>,
    /// Set under the `pending` lock once the reader has stopped: later requests fail at once.
    closed: AtomicBool,
    next_id: AtomicI64,
}

impl Shared {
    fn send(&self, msg: &Value) {
        // A failed send means the writer is gone (server exited); the reader reports that.
        let _ = self.out.send(rpc::frame(msg));
    }
}

/// A request in flight. Wait on it, poll it, or cancel it.
pub struct Pending {
    id: i64,
    method: String,
    rx: Receiver<Reply>,
    shared: Arc<Shared>,
}

impl Pending {
    /// Block up to `timeout`. On timeout the request is cancelled (`$/cancelRequest`) and its
    /// late reply is dropped.
    pub fn wait(self, timeout: Duration) -> anyhow::Result<Value> {
        match self.rx.recv_timeout(timeout) {
            Ok(r) => Ok(r?),
            Err(RecvTimeoutError::Timeout) => {
                let m = self.method.clone();
                self.cancel();
                bail!("{m} timed out after {} ms", timeout.as_millis())
            }
            Err(RecvTimeoutError::Disconnected) => bail!("{}: the server exited", self.method),
        }
    }

    /// The reply if it has arrived (for a UI that polls each frame).
    pub fn try_take(&self) -> Option<anyhow::Result<Value>> {
        match self.rx.try_recv() {
            Ok(r) => Some(r.map_err(Into::into)),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => {
                Some(Err(anyhow!("{}: the server exited", self.method)))
            }
        }
    }

    pub fn cancel(self) {
        // Forget it first, so a reply racing the cancel is dropped by the reader.
        self.shared.pending.lock().unwrap().remove(&self.id);
        self.shared.send(&rpc::notification("$/cancelRequest", json!({"id": self.id})));
    }
}

/// A running language server.
pub struct Client {
    shared: Arc<Shared>,
    sup: Arc<Supervisor>,
    pid: u32,
    events: Option<Receiver<Event>>,
    stderr: Arc<Mutex<VecDeque<String>>>,
    /// The server's `capabilities` from its initialize reply.
    pub capabilities: Value,
    stopped: bool,
    /// Import daemons found under this server before it was asked to exit.
    imports: Vec<u32>,
    started: Instant,
}

/// Main classes of the daemons a server's own Gradle import starts (kotlin-lsp, jdtls).
const IMPORT_DAEMONS: [(&str, Kind); 2] = [
    ("org.gradle.launcher.daemon.bootstrap.GradleDaemon", Kind::GradleDaemon),
    ("org.jetbrains.kotlin.daemon.KotlinCompileDaemon", Kind::KotlinDaemon),
];

/// Per ledger: how many servers are running, and the import daemons adopted from stopped ones,
/// kept while a running server may reuse them.
static IMPORTS: Mutex<BTreeMap<PathBuf, (usize, Vec<u32>)>> = Mutex::new(BTreeMap::new());

/// The last `$/progress` from any server of this process: imports report through it.
static PROGRESS_AT: Mutex<Option<Instant>> = Mutex::new(None);

const INIT_TIMEOUT: Duration = Duration::from_secs(60);
/// Spec "Stop ladders": LSP shutdown 3 s, exit 2 s, then SIGTERM to the group 3 s, SIGKILL.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(3);
const EXIT_TIMEOUT: Duration = Duration::from_secs(2);
const STDERR_LINES: usize = 50;

impl Client {
    /// Spawn the server through the supervisor (`Kind::LanguageServer`, so the ledger owns its
    /// pid), then run initialize / initialized for `root`.
    pub fn start(spec: ServerSpec, root: &Path, sup: Arc<Supervisor>) -> anyhow::Result<Client> {
        let root = spec.root.as_deref().unwrap_or(root);
        let mut cmd = Command::new(&spec.program);
        cmd.args(&spec.args)
            .envs(spec.env.iter().map(|(k, v)| (k, v)))
            .current_dir(root)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = sup
            .spawn(Kind::LanguageServer, &mut cmd)
            .with_context(|| format!("starting {} ({})", spec.name, spec.program.display()))?;
        let pid = child.id();
        let (stdin, stdout, stderr) =
            (child.stdin.take().unwrap(), child.stdout.take().unwrap(), child.stderr.take().unwrap());
        // The supervisor reaps the child by pid; `child` itself is not waited on.
        drop(child);

        let (out_tx, out_rx) = mpsc::channel::<Vec<u8>>();
        thread::Builder::new().name(format!("lsp-write-{}", spec.name)).spawn(move || {
            use std::io::Write;
            let mut stdin = stdin;
            for bytes in out_rx {
                if stdin.write_all(&bytes).and_then(|_| stdin.flush()).is_err() {
                    break;
                }
            }
        })?;

        let tail = Arc::new(Mutex::new(VecDeque::new()));
        let tail2 = tail.clone();
        thread::Builder::new().name(format!("lsp-stderr-{}", spec.name)).spawn(move || {
            for line in BufReader::new(stderr).split(b'\n').map_while(Result::ok) {
                let mut t = tail2.lock().unwrap();
                if t.len() == STDERR_LINES {
                    t.pop_front();
                }
                t.push_back(String::from_utf8_lossy(&line).into_owned());
            }
        })?;

        let shared = Arc::new(Shared {
            out: out_tx,
            pending: Mutex::new(HashMap::new()),
            closed: AtomicBool::new(false),
            next_id: AtomicI64::new(1),
        });
        let (ev_tx, ev_rx) = mpsc::channel();
        let reader_shared = shared.clone();
        let settings = spec.settings.clone();
        thread::Builder::new().name(format!("lsp-read-{}", spec.name)).spawn(move || {
            let _ = rpc::read_loop(stdout, |msg| {
                route(&reader_shared, &settings, &ev_tx, &msg);
                true
            });
            // Dropping the senders fails every caller still waiting.
            let mut pending = reader_shared.pending.lock().unwrap();
            reader_shared.closed.store(true, Ordering::Relaxed);
            pending.clear();
            drop(pending);
            let _ = ev_tx.send(Event::Exited);
        })?;

        let mut client = Client {
            shared,
            sup,
            pid,
            events: Some(ev_rx),
            stderr: tail,
            capabilities: Value::Null,
            stopped: false,
            imports: Vec::new(),
            started: Instant::now(),
        };
        IMPORTS.lock().unwrap().entry(client.sup.ledger_path().to_path_buf()).or_default().0 += 1;
        let root_uri = file_uri(root);
        let name = root.file_name().map_or("root".into(), |n| n.to_string_lossy().into_owned());
        let init = client
            .request(
                "initialize",
                json!({
                    "processId": std::process::id(),
                    "clientInfo": {"name": "Rusty Studio", "version": env!("CARGO_PKG_VERSION")},
                    "rootUri": root_uri,
                    "rootPath": root,
                    "workspaceFolders": [{"uri": root_uri, "name": name}],
                    "initializationOptions": spec.initialization_options,
                    "capabilities": client_capabilities(),
                }),
            )
            .wait(INIT_TIMEOUT)
            .with_context(|| {
                format!("{} initialize; stderr: {}", spec.name, client.stderr_tail().join("\n"))
            })?;
        client.capabilities = init.get("capabilities").cloned().unwrap_or(Value::Null);
        client.notify("initialized", json!({}));
        if !spec.settings.is_null() {
            client.notify("workspace/didChangeConfiguration", json!({"settings": spec.settings}));
        }
        Ok(client)
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// The event stream (diagnostics, logs, progress, exit). Taken once.
    pub fn take_events(&mut self) -> Option<Receiver<Event>> {
        self.events.take()
    }

    /// The server's last stderr lines.
    pub fn stderr_tail(&self) -> Vec<String> {
        self.stderr.lock().unwrap().iter().cloned().collect()
    }

    /// The server's textDocumentSync kind: 0 none, 1 full, 2 incremental. Send
    /// [`Change::full`] when it is 1.
    pub fn sync_kind(&self) -> u8 {
        let s = &self.capabilities["textDocumentSync"];
        s.as_u64().or_else(|| s["change"].as_u64()).unwrap_or(0) as u8
    }

    pub fn request(&self, method: &str, params: Value) -> Pending {
        let id = self.shared.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel();
        let mut pending = self.shared.pending.lock().unwrap();
        // After the server exited nothing would ever answer: leave tx dropped so waits fail now.
        if !self.shared.closed.load(Ordering::Relaxed) {
            pending.insert(id, tx);
        }
        drop(pending);
        self.shared.send(&rpc::request(id, method, params));
        Pending { id, method: method.to_string(), rx, shared: self.shared.clone() }
    }

    pub fn notify(&self, method: &str, params: Value) {
        self.shared.send(&rpc::notification(method, params));
    }

    pub fn did_open(&self, uri: &str, language_id: &str, version: i64, text: &str) {
        self.notify(
            "textDocument/didOpen",
            json!({"textDocument": {"uri": uri, "languageId": language_id, "version": version, "text": text}}),
        );
    }

    pub fn did_change(&self, uri: &str, version: i64, changes: &[Change]) {
        let changes: Vec<Value> = changes
            .iter()
            .map(|c| match c.range {
                Some(r) => json!({"range": range_json(r), "text": c.text}),
                None => json!({"text": c.text}),
            })
            .collect();
        self.notify(
            "textDocument/didChange",
            json!({"textDocument": {"uri": uri, "version": version}, "contentChanges": changes}),
        );
    }

    pub fn did_save(&self, uri: &str, text: Option<&str>) {
        let mut p = json!({"textDocument": {"uri": uri}});
        if let Some(t) = text {
            p["text"] = t.into();
        }
        self.notify("textDocument/didSave", p);
    }

    pub fn did_close(&self, uri: &str) {
        self.notify("textDocument/didClose", json!({"textDocument": {"uri": uri}}));
    }

    /// Hover text (markdown or plain), None when the server has nothing.
    pub fn hover(&self, uri: &str, pos: Pos, timeout: Duration) -> anyhow::Result<Option<String>> {
        let v = self.request("textDocument/hover", position_params(uri, pos)).wait(timeout)?;
        Ok(hover_text(&v))
    }

    pub fn completion(&self, uri: &str, pos: Pos, timeout: Duration) -> anyhow::Result<Vec<CompletionItem>> {
        let v = self.request("textDocument/completion", position_params(uri, pos)).wait(timeout)?;
        Ok(completion_items(&v))
    }

    pub fn definition(&self, uri: &str, pos: Pos, timeout: Duration) -> anyhow::Result<Vec<Location>> {
        let v = self.request("textDocument/definition", position_params(uri, pos)).wait(timeout)?;
        Ok(locations(&v))
    }

    /// shutdown (3 s), exit, wait 2 s, then the supervisor's SIGTERM/SIGKILL ladder by pid.
    /// Returns whether the process is gone.
    pub fn shutdown(mut self) -> bool {
        self.adopt_imports();
        let _ = self.request("shutdown", Value::Null).wait(SHUTDOWN_TIMEOUT);
        self.notify("exit", Value::Null);
        let deadline = Instant::now() + EXIT_TIMEOUT;
        // A zombie counts as gone: stop() below reaps it.
        while kiln_proc::start_time(self.pid).is_some() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        self.kill()
    }

    fn kill(&mut self) -> bool {
        self.stopped = true;
        self.adopt_imports();
        let gone = self.sup.stop(self.pid, TERM_LADDER);
        let idle = {
            let mut all = IMPORTS.lock().unwrap();
            let (running, daemons) = all.entry(self.sup.ledger_path().to_path_buf()).or_default();
            *running = running.saturating_sub(1);
            daemons.append(&mut self.imports);
            if *running == 0 { std::mem::take(daemons) } else { Vec::new() }
        };
        for pid in idle {
            self.sup.stop(pid, TERM_LADDER);
        }
        gone
    }

    /// Stop the Gradle and Kotlin daemons this server's import started (its descendants), and
    /// those kept from stopped servers, once imports have been quiet for `quiet`: this server
    /// started and every server of this process reported `$/progress` longer ago than that, no
    /// gradlew of the ledger runs (a build may be on the daemon), and the daemon has no client
    /// connected (a build or import from elsewhere). A daemon it merely reused is no descendant
    /// and is left alone. The next import or build starts a daemon cold. Returns the pids stopped.
    pub fn stop_idle_imports(&mut self, quiet: Duration) -> Vec<u32> {
        let recent = |t: Instant| t.elapsed() < quiet;
        if recent(self.started) || PROGRESS_AT.lock().unwrap().is_some_and(recent) {
            return Vec::new();
        }
        let mut pids: Vec<(u32, Kind)> = kiln_proc::descendants(self.pid)
            .into_iter()
            .filter_map(|pid| IMPORT_DAEMONS.iter().find(|(main, _)| kiln_proc::has_arg(pid, main)).map(|(_, k)| (pid, *k)))
            .collect();
        let held = IMPORTS.lock().unwrap().get(self.sup.ledger_path()).map(|(_, d)| d.clone()).unwrap_or_default();
        pids.extend(held.into_iter().map(|p| (p, Kind::GradleDaemon)));
        if pids.is_empty() || self.sup.entries().iter().any(|e| e.kind == Kind::Gradle) {
            return Vec::new();
        }
        let mut stopped = Vec::new();
        for (pid, kind) in pids {
            if connected(pid) {
                continue;
            }
            let known = self.sup.entries().iter().any(|e| e.pid == pid);
            if (known || self.sup.adopt(kind, pid).is_ok()) && self.sup.stop(pid, TERM_LADDER) {
                stopped.push(pid);
            }
        }
        if let Some((_, held)) = IMPORTS.lock().unwrap().get_mut(self.sup.ledger_path()) {
            held.retain(|p| !stopped.contains(p));
        }
        stopped
    }

    /// A server's Gradle import starts daemons that Gradle detaches from the server's process
    /// group, so the group's stop misses them, and once the server exits they belong to launchd.
    /// While it runs they are ours by parentage (D5): record them in the ledger (so `rusty
    /// daemons` lists them) and stop them when the ledger's last server stops, since until then
    /// another server's import may reuse them.
    /// ponytail: a server that crashes takes its daemons' parentage with it; they then live to
    /// Gradle's own idle timeout (3 h).
    fn adopt_imports(&mut self) {
        if !self.imports.is_empty() {
            return;
        }
        for pid in kiln_proc::descendants(self.pid) {
            let kind = IMPORT_DAEMONS.iter().find(|(main, _)| kiln_proc::has_arg(pid, main)).map(|(_, k)| *k);
            if let Some(kind) = kind
                && self.sup.adopt(kind, pid).is_ok()
            {
                self.imports.push(pid);
            }
        }
    }
}

impl Drop for Client {
    /// A client dropped without `shutdown` (a panic, a crash restart) still leaves no process.
    fn drop(&mut self) {
        if !self.stopped {
            self.kill();
        }
    }
}

/// Whether `pid` has an established TCP connection: a Gradle daemon has one while a client
/// (gradlew, an IDE's import) is connected, and none while idle. Unknown counts as connected.
/// ponytail: spawns lsof; libproc's socket fd info would avoid the process if this runs often.
fn connected(pid: u32) -> bool {
    let out = Command::new("lsof").args(["-nP", "-a", "-p", &pid.to_string(), "-iTCP", "-sTCP:ESTABLISHED"]).output();
    // lsof exits 1 when nothing matches.
    out.map_or(true, |o| !String::from_utf8_lossy(&o.stdout).trim().is_empty())
}

fn client_capabilities() -> Value {
    json!({
        "general": {"positionEncodings": ["utf-16"]},
        "textDocument": {
            "synchronization": {"dynamicRegistration": false, "didSave": true, "willSave": false},
            "hover": {"contentFormat": ["markdown", "plaintext"]},
            "completion": {
                "completionItem": {"snippetSupport": false, "labelDetailsSupport": true, "completionItemKind": {"valueSet": (1..=25).collect::<Vec<u8>>()}, "documentationFormat": ["markdown", "plaintext"]},
                "contextSupport": true
            },
            "definition": {"linkSupport": true},
            "publishDiagnostics": {"versionSupport": true, "relatedInformation": false}
        },
        "workspace": {
            "configuration": true,
            "workspaceFolders": true,
            "didChangeConfiguration": {"dynamicRegistration": false}
        },
        "window": {"workDoneProgress": true}
    })
}

/// One message from the server: route a response, answer a request, surface a notification.
fn route(shared: &Shared, settings: &Value, events: &Sender<Event>, msg: &Value) {
    match rpc::classify(msg) {
        rpc::Msg::Response { id, result } => {
            let Some(tx) = id.as_i64().and_then(|id| shared.pending.lock().unwrap().remove(&id)) else {
                return; // cancelled or timed out: dropped
            };
            let _ = tx.send(result.cloned().map_err(|e| LspError {
                code: e["code"].as_i64().unwrap_or(0),
                message: e["message"].as_str().unwrap_or("").to_string(),
            }));
        }
        rpc::Msg::Request { id, method, params } => {
            let reply = match method {
                "workspace/configuration" => {
                    let items = params["items"].as_array().map_or(&[][..], |v| v);
                    let out: Vec<Value> = items
                        .iter()
                        .map(|i| section(settings, i["section"].as_str().unwrap_or("")))
                        .collect();
                    rpc::response(id, out.into())
                }
                "client/registerCapability"
                | "client/unregisterCapability"
                | "window/workDoneProgress/create" => rpc::response(id, Value::Null),
                "window/showMessageRequest" => {
                    let _ = events.send(log_event(params));
                    rpc::response(id, Value::Null)
                }
                _ => rpc::error_response(id, rpc::METHOD_NOT_FOUND, &format!("Rusty Studio does not handle {method}")),
            };
            shared.send(&reply);
        }
        rpc::Msg::Notification { method, params } => {
            let ev = match method {
                "textDocument/publishDiagnostics" => Event::Diagnostics {
                    uri: params["uri"].as_str().unwrap_or("").to_string(),
                    version: params["version"].as_i64(),
                    diagnostics: params["diagnostics"]
                        .as_array()
                        .map_or(Vec::new(), |d| d.iter().map(diagnostic).collect()),
                },
                "window/logMessage" | "window/showMessage" => log_event(params),
                "$/progress" => {
                    *PROGRESS_AT.lock().unwrap() = Some(Instant::now());
                    Event::Progress { token: params["token"].clone(), value: params["value"].clone() }
                }
                _ => Event::Notification { method: method.to_string(), params: params.clone() },
            };
            let _ = events.send(ev);
        }
        rpc::Msg::Invalid => {}
    }
}

fn log_event(params: &Value) -> Event {
    Event::Log {
        level: params["type"].as_u64().unwrap_or(4) as u8,
        message: params["message"].as_str().unwrap_or("").to_string(),
    }
}

/// `settings` at a dotted section ("java.configuration"); the whole value for "".
fn section(settings: &Value, section: &str) -> Value {
    section
        .split('.')
        .filter(|s| !s.is_empty())
        .try_fold(settings, |v, k| v.get(k))
        .cloned()
        .unwrap_or(Value::Null)
}

/// `{textDocument, position}`, the params of hover, completion and definition.
pub fn position_params(uri: &str, pos: Pos) -> Value {
    json!({"textDocument": {"uri": uri}, "position": pos_json(pos)})
}

fn pos_json(p: Pos) -> Value {
    json!({"line": p.line, "character": p.character})
}

fn range_json(r: Range) -> Value {
    json!({"start": pos_json(r.start), "end": pos_json(r.end)})
}

fn pos_of(v: &Value) -> Pos {
    Pos { line: v["line"].as_u64().unwrap_or(0) as u32, character: v["character"].as_u64().unwrap_or(0) as u32 }
}

fn range_of(v: &Value) -> Range {
    Range { start: pos_of(&v["start"]), end: pos_of(&v["end"]) }
}

fn diagnostic(v: &Value) -> Diagnostic {
    Diagnostic {
        range: range_of(&v["range"]),
        severity: v["severity"].as_u64().map(|s| s as u8),
        message: v["message"].as_str().unwrap_or("").to_string(),
        source: v["source"].as_str().map(String::from),
        code: match &v["code"] {
            Value::String(s) => Some(s.clone()),
            Value::Number(n) => Some(n.to_string()),
            _ => None,
        },
    }
}

/// A hover reply: MarkupContent, MarkedString, or an array of MarkedStrings.
pub fn hover_text(v: &Value) -> Option<String> {
    fn marked(m: &Value) -> Option<String> {
        match m {
            Value::String(s) => Some(s.clone()),
            Value::Object(o) => {
                let text = o.get("value")?.as_str()?;
                Some(match o.get("language").and_then(Value::as_str) {
                    Some(lang) => format!("```{lang}\n{text}\n```"),
                    None => text.to_string(),
                })
            }
            _ => None,
        }
    }
    let text = match &v["contents"] {
        Value::Array(a) => a.iter().filter_map(marked).collect::<Vec<_>>().join("\n\n"),
        c => marked(c)?,
    };
    (!text.trim().is_empty()).then_some(text)
}

/// A completion reply: CompletionItem[] or CompletionList.
pub fn completion_items(v: &Value) -> Vec<CompletionItem> {
    let items = v.as_array().or_else(|| v["items"].as_array()).map_or(&[][..], |a| a);
    items
        .iter()
        .map(|i| {
            let label = i["label"].as_str().unwrap_or("").to_string();
            let edit = i["textEdit"]["newText"].as_str();
            CompletionItem {
                insert_text: edit.or(i["insertText"].as_str()).unwrap_or(&label).to_string(),
                kind: i["kind"].as_u64().map(|k| k as u8),
                detail: i["detail"].as_str().map(String::from),
                label,
            }
        })
        .collect()
}

/// A definition reply: Location, Location[] or LocationLink[].
pub fn locations(v: &Value) -> Vec<Location> {
    let one = |l: &Value| {
        let uri = l.get("targetUri").or(l.get("uri"))?.as_str()?.to_string();
        let r = l.get("targetSelectionRange").or(l.get("range"))?;
        Some(Location { uri, range: range_of(r) })
    };
    match v {
        Value::Array(a) => a.iter().filter_map(one).collect(),
        Value::Null => Vec::new(),
        l => one(l).into_iter().collect(),
    }
}

/// The UTF-16 column of byte offset `byte` in `line` (clamped to the line, floored to a char).
pub fn utf16_col(line: &str, byte: usize) -> u32 {
    let mut b = byte.min(line.len());
    while !line.is_char_boundary(b) {
        b -= 1;
    }
    line[..b].encode_utf16().count() as u32
}

/// The UTF-16 column of the `chars`-th char of `line`.
pub fn utf16_col_from_chars(line: &str, chars: usize) -> u32 {
    line.chars().take(chars).map(char::len_utf16).sum::<usize>() as u32
}

/// `file://` URI for an absolute path, percent-encoding everything but unreserved bytes and `/`.
pub fn file_uri(path: &Path) -> String {
    let mut s = String::from("file://");
    for &b in path.as_os_str().as_encoded_bytes() {
        if b.is_ascii_alphanumeric() || b"-._~/".contains(&b) {
            s.push(b as char);
        } else {
            s.push_str(&format!("%{b:02X}"));
        }
    }
    s
}

/// The path of a `file://` URI.
pub fn uri_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?.as_bytes();
    let mut out = Vec::with_capacity(rest.len());
    let mut i = 0;
    while i < rest.len() {
        if rest[i] == b'%' {
            let hex = std::str::from_utf8(rest.get(i + 1..i + 3)?).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(rest[i]);
            i += 1;
        }
    }
    use std::os::unix::ffi::OsStringExt;
    Some(PathBuf::from(std::ffi::OsString::from_vec(out)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf16_columns() {
        let line = "a€😀b"; // € is 3 bytes / 1 unit, 😀 is 4 bytes / 2 units
        assert_eq!(utf16_col(line, 0), 0);
        assert_eq!(utf16_col(line, 1), 1);
        assert_eq!(utf16_col(line, 4), 2);
        assert_eq!(utf16_col(line, 8), 4);
        assert_eq!(utf16_col(line, 6), 2, "inside 😀 floors to its start");
        assert_eq!(utf16_col(line, 99), 5);
        assert_eq!(utf16_col_from_chars(line, 3), 4);
        assert_eq!(utf16_col_from_chars(line, 9), 5);
    }

    #[test]
    fn uris_round_trip() {
        let p = Path::new("/tmp/My Project/é#1.kt");
        let u = file_uri(p);
        assert_eq!(u, "file:///tmp/My%20Project/%C3%A9%231.kt");
        assert_eq!(uri_path(&u).unwrap(), p);
        assert_eq!(uri_path("http://x"), None);
    }

    #[test]
    fn result_shapes() {
        assert_eq!(hover_text(&json!({"contents": {"kind": "markdown", "value": "**x**"}})).unwrap(), "**x**");
        assert_eq!(
            hover_text(&json!({"contents": ["a", {"language": "kotlin", "value": "val x"}]})).unwrap(),
            "a\n\n```kotlin\nval x\n```"
        );
        assert_eq!(hover_text(&json!({"contents": ""})), None);
        assert_eq!(hover_text(&Value::Null), None);

        let list = completion_items(&json!({"isIncomplete": false, "items": [
            {"label": "foo", "kind": 2, "textEdit": {"newText": "foo()", "range": {}}},
            {"label": "bar", "insertText": "bar2"}, {"label": "baz"}]}));
        let texts: Vec<_> = list.iter().map(|c| c.insert_text.as_str()).collect();
        assert_eq!(texts, ["foo()", "bar2", "baz"]);
        assert_eq!(list[0].kind, Some(2));
        assert_eq!(completion_items(&json!([{"label": "a"}])).len(), 1);

        let r = json!({"start": {"line": 1, "character": 2}, "end": {"line": 1, "character": 5}});
        let loc = Location { uri: "file:///a".into(), range: range_of(&r) };
        assert_eq!(locations(&json!({"uri": "file:///a", "range": r})), std::slice::from_ref(&loc));
        assert_eq!(
            locations(&json!([{"targetUri": "file:///a", "targetRange": {}, "targetSelectionRange": r}])),
            [loc]
        );
        assert!(locations(&Value::Null).is_empty());
    }

    #[test]
    fn config_sections() {
        let s = json!({"java": {"configuration": {"runtimes": [1]}}});
        assert_eq!(section(&s, "java.configuration"), json!({"runtimes": [1]}));
        assert_eq!(section(&s, ""), s);
        assert_eq!(section(&s, "kotlin"), Value::Null);
    }
}
