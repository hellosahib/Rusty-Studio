//! The index child's protocol: one JSON object per line on stdin, one reply per line on stdout.
//!
//! Request `{"id": 1, "method": "complete", "params": {...}}` → `{"id": 1, "result": {...}}` or
//! `{"id": 1, "error": "..."}`. A message without an id gets no reply. Methods: `open`,
//! `project`, `changed`, `deleted`, `complete`, `definition`, `outline`, `symbols`, `stats`,
//! `shutdown`. EOF on stdin (Kiln gone) saves the cache and exits. Nothing else is written to
//! stdout.

use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

use kiln_proc::{Kind, Signal, Supervisor};
use serde_json::{Value, json};

use crate::{Index, Options};

fn strs(v: &Value) -> Vec<PathBuf> {
    v.as_array().into_iter().flatten().filter_map(Value::as_str).map(PathBuf::from).collect()
}

fn items(hits: Vec<crate::Hit>) -> Value {
    json!({ "items": hits })
}

fn handle(ix: &mut Option<Index>, method: &str, p: &Value) -> Result<Value, String> {
    let limit = p["limit"].as_u64().unwrap_or(50) as usize;
    let open = |opts: Options, extra: Value| -> (Index, Value) {
        let i = Index::open(&opts);
        let v = json!({ "report": i.report, "stats": i.stats(), "roots": opts.roots, "jars": opts.jars, "notes": extra });
        (i, v)
    };
    if method == "open" || method == "project" {
        let (mut opts, notes) = if method == "project" {
            let root = p["root"].as_str().ok_or("params.root is required")?;
            crate::project::options(Path::new(root))
        } else {
            (Options { roots: strs(&p["roots"]), jars: strs(&p["jars"]), ..Options::default() }, Vec::new())
        };
        opts.cache_dir = p["cache_dir"].as_str().map(PathBuf::from);
        opts.no_cache = p["no_cache"].as_bool().unwrap_or(false);
        // Save and drop the old table first, so a reopen never holds two (measured: +21 MB peak).
        if let Some(mut old) = ix.take() {
            old.save();
        }
        let (i, v) = open(opts, json!(notes));
        *ix = Some(i);
        return Ok(v);
    }
    let Some(i) = ix.as_mut() else { return Err("no project: send `open` or `project` first".into()) };
    let file = || p["file"].as_str().map(PathBuf::from).ok_or("params.file is required");
    Ok(match method {
        "changed" => json!({ "updated": strs(&p["paths"]).iter().filter(|f| i.file_changed(f)).count() }),
        "deleted" => json!({ "removed": strs(&p["paths"]).iter().filter(|f| i.file_deleted(f)).count() }),
        "complete" => {
            let imports: Vec<String> = p["imports"].as_array().into_iter().flatten().filter_map(Value::as_str).map(String::from).collect();
            items(i.complete_in(p["prefix"].as_str().ok_or("params.prefix is required")?, limit, p["project_only"].as_bool().unwrap_or(false), &imports))
        }
        "symbols" => items(i.symbols(p["query"].as_str().ok_or("params.query is required")?, limit)),
        "outline" => items(i.outline(&file()?)),
        "definition" => {
            let f = file()?;
            let text = p["text"].as_str();
            match (p["name"].as_str(), p["line"].as_u64(), p["col"].as_u64()) {
                (Some(n), _, _) => items(i.definition(n, &f, text)),
                (None, Some(l), Some(c)) => items(i.definition_at(&f, text, l as u32, c as u32)),
                _ => return Err("definition needs params.name, or params.line and params.col".into()),
            }
        }
        "stats" => json!(i.stats()),
        m => return Err(format!("unknown method `{m}`")),
    })
}

/// Serve requests until `shutdown` or EOF.
pub fn serve(input: impl BufRead, mut out: impl Write) -> io::Result<()> {
    let mut ix: Option<Index> = None;
    for line in input.lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let (id, r) = match serde_json::from_str::<Value>(&line) {
            Ok(msg) => {
                let method = msg["method"].as_str().unwrap_or_default();
                if method == "shutdown" {
                    if let Some(i) = ix.as_mut() {
                        i.save();
                    }
                    if let Some(id) = msg.get("id") {
                        writeln!(out, "{}", json!({ "id": id, "result": null }))?;
                        out.flush()?;
                    }
                    return Ok(());
                }
                let t = Instant::now();
                let r = handle(&mut ix, method, &msg["params"]).map(|mut v| {
                    if let Some(o) = v.as_object_mut() {
                        o.insert("ms".into(), json!(t.elapsed().as_secs_f64() * 1e3));
                    }
                    v
                });
                (msg.get("id").cloned(), r)
            }
            Err(e) => (Some(Value::Null), Err(format!("not JSON: {e}"))),
        };
        if let Some(id) = id {
            let reply = match r {
                Ok(v) => json!({ "id": id, "result": v }),
                Err(e) => json!({ "id": id, "error": e }),
            };
            writeln!(out, "{reply}")?;
            out.flush()?;
        }
    }
    if let Some(i) = ix.as_mut() {
        i.save();
    }
    Ok(())
}

/// The index child, spawned through the supervisor so the ledger records it (`Kind::Indexer`;
/// not persistent, so it stops with its owner). Calls block; run them off the UI thread.
pub struct Client {
    child: Child,
    stdin: ChildStdin,
    out: BufReader<ChildStdout>,
    next: u64,
}

impl Client {
    /// `<kiln_exe> index serve`.
    pub fn spawn(sup: &Supervisor, kiln_exe: &Path) -> io::Result<Client> {
        let mut cmd = Command::new(kiln_exe);
        cmd.args(["index", "serve"]).stdout(Stdio::piped()).stderr(Stdio::null());
        let mut child = sup.spawn(Kind::Indexer, &mut cmd)?;
        let stdin = child.stdin.take().ok_or_else(|| io::Error::other("no stdin"))?;
        let out = BufReader::new(child.stdout.take().ok_or_else(|| io::Error::other("no stdout"))?);
        Ok(Client { child, stdin, out, next: 1 })
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// One request and its reply's `result`; a reply with `error` is an `Err`.
    pub fn call(&mut self, method: &str, params: Value) -> io::Result<Value> {
        let id = self.next;
        self.next += 1;
        writeln!(self.stdin, "{}", json!({ "id": id, "method": method, "params": params }))?;
        self.stdin.flush()?;
        let mut line = String::new();
        loop {
            line.clear();
            if self.out.read_line(&mut line)? == 0 {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "the indexer exited"));
            }
            let v: Value = serde_json::from_str(&line).map_err(io::Error::other)?;
            if v["id"] == json!(id) {
                return match v.get("error") {
                    Some(e) => Err(io::Error::other(e.as_str().unwrap_or("error").to_string())),
                    None => Ok(v["result"].clone()),
                };
            }
        }
    }

    /// Ask it to save and exit; after 3 s, the supervisor's ladder. The ledger entry goes.
    pub fn shutdown(mut self, sup: &Supervisor) {
        let _ = writeln!(self.stdin, "{}", json!({ "id": 0, "method": "shutdown" }));
        let _ = self.stdin.flush();
        let deadline = Instant::now() + Duration::from_secs(3);
        let pid = self.pid();
        while Instant::now() < deadline {
            if let Ok(Some(_)) = self.child.try_wait() {
                sup.forget(pid);
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        sup.stop(pid, &[(Signal::Term, Duration::from_secs(3)), (Signal::Kill, Duration::from_secs(1))]);
        sup.forget(pid);
    }
}
