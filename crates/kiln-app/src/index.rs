//! The Rust symbol index in the app (spec "Language intelligence": the index always runs, for
//! instant open and as the fallback; its answers are badged). One `rusty index serve` child per
//! open project, started once the environment is in and stopped with the project.
//!
//! A worker thread owns the [`Client`]: requests go in order over a channel and each answers on
//! its own channel, which the UI polls; nothing on the UI thread waits for the child.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use kiln_index::serve::Client;
use kiln_proc::Supervisor;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::xmlcomplete::Item;

/// Spec G5: over 64 MB resident per project fails. A cold index leaves the child at ~95 MB RSS
/// (parse workers' freed memory); a fresh child opening warm from the cache sits at ~30 MB.
const RSS_LINE: u64 = 64 << 20;

pub type Reply = std::io::Result<Value>;

enum Cmd {
    Project,
    Call(&'static str, Value, Sender<Reply>),
    Stop,
}

#[derive(Clone, Debug, PartialEq)]
pub enum State {
    /// The first `project` is running (a cold index on a first open).
    Indexing,
    Ready,
    Failed(String),
}

struct Shared {
    state: State,
    pid: Option<u32>,
}

pub struct Index {
    tx: Sender<Cmd>,
    shared: Arc<Mutex<Shared>>,
    worker: Option<JoinHandle<()>>,
    footprint: Option<u64>,
    mem_at: Option<Instant>,
}

/// A symbol from the child (kiln_index::Hit's JSON). Lines are 0-based, columns are bytes.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct Sym {
    pub name: String,
    pub kind: String,
    pub fqn: String,
    pub container: String,
    pub sig: String,
    pub path: String,
    pub line: Option<u32>,
    pub col: Option<u32>,
}

/// The `items` of a reply.
pub fn syms(v: &Value) -> Vec<Sym> {
    v["items"].as_array().into_iter().flatten().filter_map(|i| Sym::deserialize(i).ok()).collect()
}

/// The `rusty` binary: beside this executable (Kiln.app/Contents/MacOS, or a cargo target
/// folder), else on PATH.
pub fn kiln_exe() -> Option<PathBuf> {
    let here = std::env::current_exe().ok()?.parent()?.join("rusty");
    if here.is_file() {
        return Some(here);
    }
    std::env::split_paths(&std::env::var_os("PATH")?).map(|d| d.join("rusty")).find(|p| p.is_file())
}

/// Ask the index rather than the language server: the file's server doesn't answer yet
/// ([`crate::lsp::Lsp::answers`]: not started, starting, first indexing, failed, missing) or
/// doesn't have this buffer yet.
pub fn use_index(answers: bool, attached: bool) -> bool {
    !(attached && answers)
}

/// Restart the child after this `project` when it is over the RSS line, unless it is a fresh
/// child whose open was warm (nothing parsed, every jar cached): restarting would not help.
/// Over the line means a cold parse, or a re-open in the same child (old and new tables were
/// both alive for a moment: a 10k-file tree goes from 30 to 52 MB).
fn restart_after(rss: Option<u64>, report: &Value, fresh: bool) -> bool {
    let n = |k: &str| report[k].as_u64().unwrap_or(0);
    rss.is_some_and(|r| r > RSS_LINE) && (!fresh || n("parsed") > 0 || n("jars") > n("jars_cached"))
}

/// An index symbol for the completion popup: the kind marker the LSP items use, the signature
/// after the name, and where it lives.
pub fn item(s: &Sym) -> Item {
    let lsp_kind = match s.kind.as_str() {
        "class" | "object" | "annotation" | "typealias" => 7,
        "interface" => 8,
        "enum" => 13,
        "function" => 3,
        "constructor" => 4,
        "property" => 10,
        "field" => 5,
        "local" => 6,
        "enum_entry" => 20,
        _ => 0,
    };
    // `fun greet(name: String): String` → `(name: String): String`; a class keeps its header.
    // The name right before `(` first: a receiver may contain it (`fun TextScope.Text(…)`).
    let call = s.sig.find(&format!("{}(", s.name)).map(|i| &s.sig[i + s.name.len()..]);
    let tail = call.or_else(|| s.sig.split_once(s.name.as_str()).map(|(_, t)| t.trim())).filter(|t| t.starts_with('(') || t.starts_with(':'));
    let at = if s.container.is_empty() { &s.fqn } else { &s.container };
    let detail = match tail {
        Some(t) => format!("{t}  {at}"),
        None => format!("  {at}"),
    };
    Item { label: s.name.clone(), insert: s.name.clone(), detail, kind: crate::editor::kind_mark(Some(lsp_kind)) }
}

/// A char column for the index's byte column on `line`.
pub fn char_col(line: &str, byte: u32) -> usize {
    line.char_indices().take_while(|(b, _)| *b < byte as usize).count()
}

/// The index's byte column for a char column on `line`.
pub fn byte_col(line: &str, col: usize) -> u32 {
    line.chars().take(col).map(char::len_utf8).sum::<usize>() as u32
}

impl Index {
    /// Start the child for `root` off the UI thread and index it. `cache_dir` None is the
    /// shared cache (`~/Library/Caches/kiln/index`).
    pub fn start(sup: Arc<Supervisor>, exe: PathBuf, root: &Path, cache_dir: Option<PathBuf>) -> Self {
        let (tx, rx) = channel();
        let shared = Arc::new(Mutex::new(Shared { state: State::Indexing, pid: None }));
        let s = shared.clone();
        let params = json!({ "root": root, "cache_dir": cache_dir });
        let worker = thread::Builder::new().name("index".into()).spawn(move || work(sup, exe, params, rx, s)).ok();
        let _ = tx.send(Cmd::Project);
        Self { tx, shared, worker, footprint: None, mem_at: None }
    }

    pub fn state(&self) -> State {
        self.shared.lock().unwrap_or_else(|e| e.into_inner()).state.clone()
    }

    pub fn pid(&self) -> Option<u32> {
        self.shared.lock().unwrap_or_else(|e| e.into_inner()).pid
    }

    /// One request; the answer arrives on the receiver (an error once the child is gone).
    pub fn call(&self, method: &'static str, params: Value) -> Receiver<Reply> {
        let (reply, rx) = channel();
        let _ = self.tx.send(Cmd::Call(method, params, reply));
        rx
    }

    /// Re-read the project: new files, deleted files, a branch switch, new jars after a sync.
    pub fn refresh(&self) {
        let _ = self.tx.send(Cmd::Project);
    }

    /// Saved files (not waited for).
    pub fn changed(&self, paths: &[&Path]) {
        drop(self.call("changed", json!({ "paths": paths })));
    }

    /// Refresh the footprint every 2 s. True when the chip may have changed.
    pub fn tick(&mut self, now: Instant) -> bool {
        if self.mem_at.is_some_and(|t| now.saturating_duration_since(t) < Duration::from_secs(2)) {
            return false;
        }
        self.mem_at = Some(now);
        let f = self.pid().and_then(kiln_proc::footprint);
        std::mem::replace(&mut self.footprint, f) != f
    }

    /// The footer chip: "Indexing…" while the first index builds, then its memory.
    pub fn chip(&self) -> (String, bool) {
        match self.state() {
            State::Indexing => ("Indexing…".into(), false),
            State::Ready => (format!("index · {}", self.footprint.map_or("–".into(), crate::workspace::human)), false),
            State::Failed(e) => (format!("index failed: {e}"), true),
        }
    }

    /// Ask the child to save and exit, waiting up to `wait` for it (a cold index in progress
    /// can't be interrupted; the supervisor's shutdown takes what is left).
    pub fn shutdown(&mut self, wait: Duration) {
        let _ = self.tx.send(Cmd::Stop);
        let Some(w) = self.worker.take() else { return };
        let end = Instant::now() + wait;
        while !w.is_finished() && Instant::now() < end {
            thread::sleep(Duration::from_millis(20));
        }
        if w.is_finished() {
            let _ = w.join();
        }
    }
}

/// Project closed or switched: the worker stops the child in the background.
impl Drop for Index {
    fn drop(&mut self) {
        let _ = self.tx.send(Cmd::Stop);
    }
}

fn work(sup: Arc<Supervisor>, exe: PathBuf, project: Value, rx: Receiver<Cmd>, shared: Arc<Mutex<Shared>>) {
    let set = |state: State, pid: Option<u32>| {
        let mut s = shared.lock().unwrap_or_else(|e| e.into_inner());
        (s.state, s.pid) = (state, pid);
    };
    let spawn = || {
        let c = Client::spawn(&sup, &exe);
        if let Ok(c) = &c {
            eprintln!("kiln-app: index child started (pid {})", c.pid());
        }
        c
    };
    let mut client = match spawn() {
        Ok(c) => Some(c),
        Err(e) => {
            eprintln!("kiln-app: index child failed to start ({}): {e}", exe.display());
            set(State::Failed(e.to_string()), None);
            None
        }
    };
    let gone = || std::io::Error::other("the indexer stopped");
    // `project` calls this child has answered.
    let mut opens = 0;
    for cmd in rx.iter() {
        let Some(c) = client.as_mut() else {
            match cmd {
                Cmd::Call(_, _, reply) => drop(reply.send(Err(gone()))),
                Cmd::Stop => break,
                Cmd::Project => {}
            }
            continue;
        };
        let res = match cmd {
            Cmd::Stop => break,
            Cmd::Call(method, params, reply) => {
                let r = c.call(method, params);
                let failed = r.as_ref().err().map(|e| e.kind() == std::io::ErrorKind::UnexpectedEof || e.kind() == std::io::ErrorKind::BrokenPipe);
                let _ = reply.send(r);
                if failed == Some(true) { Err(gone()) } else { Ok(()) }
            }
            Cmd::Project => {
                let t = Instant::now();
                opens += 1;
                c.call("project", project.clone()).map(|v| {
                    let rss = kiln_proc::rss(c.pid());
                    let r = &v["report"];
                    eprintln!(
                        "kiln-app: index ready in {} ms: {} files ({} parsed), {} jars ({} cached), rss {}",
                        t.elapsed().as_millis(),
                        r["files"],
                        r["parsed"],
                        r["jars"],
                        r["jars_cached"],
                        rss.map_or("?".into(), crate::workspace::human)
                    );
                    restart_after(rss, r, opens == 1)
                })
                .and_then(|restart| {
                    if restart && let Some(old) = client.take() {
                        // The cache is written; a fresh child opens it warm in ~0.1 s.
                        old.shutdown(&sup);
                        let mut fresh = spawn()?;
                        let t = Instant::now();
                        fresh.call("project", project.clone())?;
                        eprintln!("kiln-app: index child restarted warm in {} ms, rss {}", t.elapsed().as_millis(), kiln_proc::rss(fresh.pid()).map_or("?".into(), crate::workspace::human));
                        client = Some(fresh);
                        opens = 1;
                    }
                    Ok(())
                })
            }
        };
        match res {
            Ok(()) => set(State::Ready, client.as_ref().map(Client::pid)),
            Err(e) => {
                eprintln!("kiln-app: index child: {e}");
                set(State::Failed(e.to_string()), None);
                if let Some(c) = client.take() {
                    c.shutdown(&sup);
                }
            }
        }
    }
    if let Some(c) = client {
        let pid = c.pid();
        c.shutdown(&sup);
        eprintln!("kiln-app: index child stopped (pid {pid})");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn index_or_server() {
        assert!(use_index(false, false), "no server");
        assert!(use_index(false, true), "not answering yet");
        assert!(!use_index(true, true));
        assert!(use_index(true, false), "answering, but this buffer isn't open in it yet");
    }

    #[test]
    fn restart_when_over_the_line() {
        let cold = json!({"parsed": 10000, "jars": 1, "jars_cached": 1});
        let warm = json!({"parsed": 0, "jars": 1, "jars_cached": 1});
        let new_jar = json!({"parsed": 0, "jars": 2, "jars_cached": 1});
        assert!(restart_after(Some(95 << 20), &cold, true));
        assert!(restart_after(Some(95 << 20), &new_jar, true));
        assert!(!restart_after(Some(95 << 20), &warm, true), "a fresh child's warm open: restarting would not help");
        assert!(restart_after(Some(95 << 20), &warm, false), "a re-open in the same child");
        assert!(!restart_after(Some(30 << 20), &cold, true));
        assert!(!restart_after(None, &cold, false));
    }

    #[test]
    fn symbols_to_popup_items() {
        let v = json!({"items": [
            {"name": "greet", "kind": "function", "fqn": "a.Greeter.greet", "pkg": "a", "container": "Greeter", "sig": "fun greet(name: String): String", "path": "/p/A.kt", "line": 2, "col": 8, "library": false, "source": "index", "vis": "public"},
            {"name": "Greeter", "kind": "class", "fqn": "a.Greeter", "sig": "class Greeter", "path": "/p/A.kt", "line": 1, "col": 6},
            {"name": "getString", "kind": "function", "fqn": "android.os.BaseBundle.getString", "container": "BaseBundle", "sig": "public String getString(String)", "path": "/sdk/android.jar"},
            {"name": "RED", "kind": "enum_entry", "fqn": "a.Color.RED", "container": "Color", "sig": "RED"},
        ]});
        let s = syms(&v);
        assert_eq!((s[0].line, s[0].col, s[2].line), (Some(2), Some(8), None));
        let items: Vec<(String, String, &str)> = s.iter().map(item).map(|i| (i.label, i.detail, i.kind)).collect();
        assert_eq!(
            items,
            [
                ("greet".into(), "(name: String): String  Greeter".into(), "f"),
                ("Greeter".into(), "  a.Greeter".into(), "C"),
                ("getString".into(), "(String)  BaseBundle".into(), "f"),
                ("RED".into(), "  Color".into(), "c"),
            ]
        );
        let ext = Sym { name: "Text".into(), sig: "fun TextScope.Text(text: String, color: Color = ...): Unit".into(), container: "a".into(), ..Default::default() };
        assert_eq!(item(&ext).detail, "(text: String, color: Color = ...): Unit  a");
        let kinds = ["class", "interface", "enum", "object", "annotation", "typealias", "function", "constructor", "property", "field", "enum_entry", "local"];
        let marks: Vec<&str> = kinds.iter().map(|k| item(&Sym { kind: k.to_string(), ..Default::default() }).kind).collect();
        assert_eq!(marks, ["C", "C", "C", "C", "C", "C", "f", "f", "v", "v", "c", "v"]);
        // Byte columns (the index) against char columns (the editor).
        assert_eq!((char_col("é = greet", 5), byte_col("é = greet", 4)), (4, 5));
    }
}
