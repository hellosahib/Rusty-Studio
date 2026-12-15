//! Does kotlin-lsp (or jdtls) share one process across projects? The measurement behind D9
//! (docs/report.md, "Many projects open at once"). Each project needs `<pkg>/Probe.kt` beside
//! its MainActivity.kt, line 5 being `fun probe<TAG>(m: MainActivity) = Only`.
//!
//!   multiroot shared <jdk> <data> <root>...    one server, folders added one at a time, then
//!                                                isolation, then all but the first removed
//!   multiroot separate <jdk> <data> <a> <b>    one server per project, side by side
//!   multiroot swap <jdk> <data> <a> <b>        ready on a; remove a, add b: time to b's answer
//!   multiroot restart <jdk> <data> <root>      a fresh server on a warm data folder
//!   multiroot init <jdk> <data> <root>...      one server given every folder in `initialize`
//!   multiroot jdtls <jdk> <data> <dir>...      jdtls, plain Java folders added one at a time
//!
//! `<jdk>` is the project JDK (`rusty env`); `<data>` the server's --system-path (jdtls: -data).
//! Memory is sampled after `jcmd GC.run`. Writes nothing in the projects.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use kiln_lsp::servers::{self, Server};
use kiln_lsp::{Client, Event, Pos, file_uri};
use kiln_proc::Supervisor;
use serde_json::{Value, json};

#[derive(Default)]
struct Seen {
    /// uri -> latest diagnostics' messages
    diags: HashMap<String, Vec<String>>,
    progress: HashSet<String>,
    last_progress: Option<Instant>,
    /// Server-to-client requests other than the ones kiln-lsp answers.
    notes: Vec<String>,
}

fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let (mode, jdk, data) = (a[0].as_str(), PathBuf::from(&a[1]), PathBuf::from(&a[2]));
    let roots: Vec<PathBuf> = a[3..].iter().map(|r| Path::new(r).canonicalize().unwrap()).collect();
    let sup = Arc::new(Supervisor::open(std::env::temp_dir().join("kiln-multiroot/ledger.json")).unwrap());
    let daemons0 = gradle_daemons();
    match mode {
        "shared" => shared(&sup, &jdk, &data, &roots),
        "separate" => {
            let a = start(&sup, &jdk, &data.join("a"), &roots[0]);
            let b = start(&sup, &jdk, &data.join("b"), &roots[1]);
            add(&a, &roots[0], 0, "a");
            add(&b, &roots[1], 0, "b");
            let (ma, mb) = (mem(&a), mem(&b));
            println!("separate  a {}  b {}  sum RSS {} MB footprint {} MB", ma.1, mb.1, ma.0.0 + mb.0.0, ma.0.1 + mb.0.1);
            stop(a);
            stop(b);
        }
        "swap" => {
            let s = start(&sup, &jdk, &data, &roots[0]);
            add(&s, &roots[0], 0, "first");
            mem(&s);
            folders(&s.0, &[], &[&roots[0]]);
            add(&s, &roots[1], 0, "swap");
            println!("{}", mem(&s).1);
            isolation(&s, &roots[1..2], &roots[..1]);
            stop(s);
        }
        "restart" => {
            let s = start(&sup, &jdk, &data, &roots[0]);
            add(&s, &roots[0], 0, "restart");
            println!("{}", mem(&s).1);
            stop(s);
        }
        "jdtls" => jdtls(&sup, &data, &roots),
        "init" => init_many(&sup, &jdk, &data, &roots),
        "caps" => {
            let s = start(&sup, &jdk, &data, &roots[0]);
            println!("{}", serde_json::to_string_pretty(&s.0.capabilities).unwrap());
            stop(s);
        }
        _ => panic!("mode"),
    }
    let new: Vec<u32> = gradle_daemons().into_iter().filter(|p| !daemons0.contains(p)).collect();
    println!("Gradle daemons started meanwhile: {new:?} (all now: {:?})", gradle_daemons());
    sup.shutdown(Duration::from_secs(5));
}

type Srv = (Client, Arc<Mutex<Seen>>, Instant);

fn start(sup: &Arc<Supervisor>, jdk: &Path, data: &Path, root: &Path) -> Srv {
    let launch = servers::Launch { trigger: Some(probe(root)), ..Default::default() };
    let mut spec = servers::spec_with(Server::KotlinLsp, root, &servers::servers_dir(), (jdk, 21), &launch).unwrap();
    // One system path for every folder, as a shared server would have.
    let i = spec.args.iter().position(|x| x == "--system-path").unwrap();
    spec.args[i + 1] = data.to_string_lossy().into_owned();
    let t = Instant::now();
    let mut c = Client::start(spec, root, sup.clone()).unwrap();
    println!("kotlin-lsp pid {} initialize {:.1} s  workspaceFolders cap {}", c.pid(), t.elapsed().as_secs_f64(), c.capabilities["workspace"]["workspaceFolders"]);
    let seen = Arc::new(Mutex::new(Seen::default()));
    pump(c.take_events().unwrap(), seen.clone());
    (c, seen, t)
}

fn pump(rx: Receiver<Event>, seen: Arc<Mutex<Seen>>) {
    thread::spawn(move || {
        for e in rx {
            let mut s = seen.lock().unwrap();
            match e {
                Event::Diagnostics { uri, diagnostics, .. } => {
                    s.diags.insert(uri, diagnostics.iter().map(|d| d.message.lines().next().unwrap_or("").to_string()).collect());
                }
                Event::Progress { token, value } => {
                    match value["kind"].as_str() {
                        Some("begin") => drop(s.progress.insert(token.to_string())),
                        Some("end") => drop(s.progress.remove(&token.to_string())),
                        _ => {}
                    }
                    s.last_progress = Some(Instant::now());
                }
                Event::Log { level: 1, message } => s.notes.push(format!("error log: {}", message.lines().next().unwrap_or(""))),
                Event::Notification { method, params } if method.starts_with("intellij/") => {
                    let text = params.get("message").or(params.get("text")).and_then(Value::as_str).map_or_else(|| params.to_string(), str::to_string);
                    s.notes.push(format!("{method}: {}", text.chars().take(300).collect::<String>().replace('\n', " | ")))
                }
                _ => {}
            }
        }
    });
}

fn probe(root: &Path) -> PathBuf {
    walk(&root.join("app/src/main")).into_iter().find(|p| p.ends_with("Probe.kt")).unwrap()
}

fn walk(d: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for e in std::fs::read_dir(d).into_iter().flatten().flatten() {
        let p = e.path();
        if p.is_dir() { out.extend(walk(&p)) } else { out.push(p) }
    }
    out
}

fn folders(c: &Client, added: &[&Path], removed: &[&Path]) {
    let f = |p: &&Path| json!({"uri": file_uri(p), "name": p.file_name().unwrap().to_string_lossy()});
    c.notify("workspace/didChangeWorkspaceFolders", json!({"event": {"added": added.iter().map(f).collect::<Vec<_>>(), "removed": removed.iter().map(f).collect::<Vec<_>>()}}));
}

/// Add `root` (unless it is the server's first), open its Probe.kt, wait for the first
/// diagnostics and then for the import to settle (no progress for 5 s and MainActivity resolved,
/// or 300 s). Prints the times.
fn add(s: &Srv, root: &Path, n: usize, label: &str) {
    let (c, seen, _) = s;
    let notes0 = seen.lock().unwrap().notes.len();
    let t = Instant::now();
    if n > 0 || label == "swap" {
        folders(c, &[root], &[]);
    }
    let file = probe(root);
    let uri = file_uri(&file);
    let text = std::fs::read_to_string(&file).unwrap();
    c.did_open(&uri, "kotlin", 1, &text);
    let line = text.lines().nth(4).unwrap();
    let at = Pos { line: 4, character: line.find("MainActivity").unwrap() as u32 + 2 };
    let (mut first, mut resolved) = (None, None);
    let deadline = t + Duration::from_secs(300);
    while Instant::now() < deadline && resolved.is_none() {
        thread::sleep(Duration::from_millis(500));
        if first.is_none() && seen.lock().unwrap().diags.contains_key(&uri) {
            first = Some(t.elapsed());
        }
        // Resolved: MainActivity's definition is this project's own file (same package, other file).
        let defs = c.definition(&uri, at, Duration::from_secs(20)).unwrap_or_default();
        if defs.iter().any(|d| d.uri.starts_with(&file_uri(root)) && d.uri.ends_with("MainActivity.kt")) {
            resolved = Some(t.elapsed());
        }
    }
    // Then quiet progress for 5 s (or 120 s more).
    let end = Instant::now() + Duration::from_secs(120);
    while Instant::now() < end {
        let s = seen.lock().unwrap();
        if s.progress.is_empty() && s.last_progress.is_none_or(|l| l.elapsed() > Duration::from_secs(5)) {
            break;
        }
        drop(s);
        thread::sleep(Duration::from_millis(500));
    }
    let s = seen.lock().unwrap();
    println!(
        "{label} {}: first diagnostics {}  definition resolved {}  settled {:.1} s  diags {:?}",
        root.file_name().unwrap().to_string_lossy(),
        secs(first),
        secs(resolved),
        t.elapsed().as_secs_f64(),
        s.diags.get(&uri).cloned().unwrap_or_default(),
    );
    for n in &s.notes[notes0..] {
        println!("    {n}");
    }
}

fn secs(d: Option<Duration>) -> String {
    d.map_or("never".into(), |d| format!("{:.1} s", d.as_secs_f64()))
}

/// ((RSS MB, footprint MB), line) after a full GC.
fn mem(s: &Srv) -> ((u64, u64), String) {
    let pid = s.0.pid();
    let jcmd = servers::servers_dir().join("kotlin-lsp-271.3588.0/kotlin-server-271.3588.0/jbr/Contents/Home/bin/jcmd");
    let _ = std::process::Command::new(&jcmd).args([&pid.to_string(), "GC.run"]).output();
    thread::sleep(Duration::from_secs(3));
    let heap = std::process::Command::new(&jcmd).args([&pid.to_string(), "GC.heap_info"]).output().map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default();
    let used = heap.lines().find(|l| l.contains("used")).map(|l| l.trim().to_string()).unwrap_or_default();
    let (rss, fp) = (kiln_proc::rss(pid).unwrap_or(0) >> 20, kiln_proc::footprint(pid).unwrap_or(0) >> 20);
    let line = format!("memory pid {pid}: RSS {rss} MB  footprint {fp} MB  heap {used}");
    println!("{line}");
    ((rss, fp), line)
}

fn shared(sup: &Arc<Supervisor>, jdk: &Path, data: &Path, roots: &[PathBuf]) {
    let s = start(sup, jdk, data, &roots[0]);
    for (i, r) in roots.iter().enumerate() {
        add(&s, r, i, &format!("folder {}", i + 1));
        mem(&s);
    }
    isolation(&s, roots, &[]);
    let rest: Vec<&Path> = roots[1..].iter().map(PathBuf::as_path).collect();
    folders(&s.0, &[], &rest);
    for r in &rest {
        s.0.did_close(&file_uri(&probe(r)));
    }
    thread::sleep(Duration::from_secs(30));
    println!("after removing {} folder(s), 30 s:", rest.len());
    mem(&s);
    isolation(&s, &roots[..1], &roots[1..]);
    stop(s);
}

/// In each of `roots`: complete `Only` (only its own `Only<TAG>` may come back) and go to
/// MainActivity's definition (must be its own file, even where two projects share the class).
fn isolation(s: &Srv, roots: &[PathBuf], gone: &[PathBuf]) {
    let all: Vec<&PathBuf> = roots.iter().chain(gone).collect();
    for r in roots {
        let file = probe(r);
        let uri = file_uri(&file);
        let text = std::fs::read_to_string(&file).unwrap();
        let line = text.lines().nth(4).unwrap();
        let end = Pos { line: 4, character: line.len() as u32 };
        let t = Instant::now();
        let items = s.0.completion(&uri, end, Duration::from_secs(60)).unwrap_or_default();
        let only: Vec<String> = items.iter().map(|i| i.label.clone()).filter(|l| l.starts_with("Only")).collect();
        let ms = t.elapsed().as_millis();
        let col = line.find("MainActivity").unwrap() as u32 + 2;
        let defs = s.0.definition(&uri, Pos { line: 4, character: col }, Duration::from_secs(60)).unwrap_or_default();
        let home = |u: &str| all.iter().find(|r| u.starts_with(&file_uri(r))).map(|r| r.file_name().unwrap().to_string_lossy().into_owned());
        let own = defs.iter().all(|d| home(&d.uri).as_deref() == r.file_name().map(|n| n.to_string_lossy()).as_deref());
        println!(
            "isolation {}: completion {} ms Only* {:?}  definition {:?}  {}",
            r.file_name().unwrap().to_string_lossy(),
            ms,
            only,
            defs.iter().map(|d| home(&d.uri).unwrap_or_else(|| d.uri.clone())).collect::<Vec<_>>(),
            if own && !defs.is_empty() { "OWN" } else { "CROSS OR NONE" }
        );
    }
}

fn stop(s: Srv) {
    let pid = s.0.pid();
    println!("shutdown pid {pid}: {}", if s.0.shutdown() { "gone" } else { "STILL RUNNING" });
}

fn gradle_daemons() -> Vec<u32> {
    kiln_proc::find_by_arg("java", "org.gradle.launcher.daemon.bootstrap.GradleDaemon")
}

/// jdtls: one Java folder, then the next, as plain (invisible) projects.
fn jdtls(sup: &Arc<Supervisor>, data: &Path, dirs: &[PathBuf]) {
    let sdir = servers::servers_dir();
    let jdk25 = servers::jdk25(&sdir).unwrap();
    let mut spec = servers::spec_with(Server::Jdtls, &dirs[0], &sdir, (&jdk25, 25), &servers::Launch::default()).unwrap();
    let i = spec.args.iter().position(|x| x == "-data").unwrap();
    spec.args[i + 1] = data.to_string_lossy().into_owned();
    spec.root = None;
    let mut c = Client::start(spec, &dirs[0], sup.clone()).unwrap();
    let pid = c.pid();
    println!("jdtls pid {pid}");
    let seen = Arc::new(Mutex::new(Seen::default()));
    pump(c.take_events().unwrap(), seen.clone());
    let jcmd = jdk25.join("bin/jcmd");
    for (n, d) in dirs.iter().enumerate() {
        if n > 0 {
            folders(&c, &[d], &[]);
        }
        let file = walk(d).into_iter().find(|p| p.extension().is_some_and(|e| e == "java")).unwrap();
        let t = Instant::now();
        c.did_open(&file_uri(&file), "java", 1, &std::fs::read_to_string(&file).unwrap());
        while Instant::now() < t + Duration::from_secs(120) {
            thread::sleep(Duration::from_millis(200));
            let s = seen.lock().unwrap();
            if s.diags.contains_key(&file_uri(&file)) && s.progress.is_empty() && s.last_progress.is_none_or(|l| l.elapsed() > Duration::from_secs(5)) {
                break;
            }
        }
        let _ = std::process::Command::new(&jcmd).args([&pid.to_string(), "GC.run"]).output();
        thread::sleep(Duration::from_secs(3));
        println!("jdtls {} folder(s): first diagnostics after {:.1} s  RSS {} MB  footprint {} MB", n + 1, t.elapsed().as_secs_f64(), kiln_proc::rss(pid).unwrap_or(0) >> 20, kiln_proc::footprint(pid).unwrap_or(0) >> 20);
    }
    println!("shutdown jdtls: {}", if c.shutdown() { "gone" } else { "STILL RUNNING" });
}

/// kotlin-lsp does not handle didChangeWorkspaceFolders (its log: "Notification handler for
/// workspace/didChangeWorkspaceFolders is not found"), so the only way to give it several
/// projects is the folder list in `initialize`. kiln-lsp's Client sends one folder, so this is a
/// bare client: initialize with every root, open each Probe.kt, wait for each to resolve.
fn init_many(sup: &Arc<Supervisor>, jdk: &Path, data: &Path, roots: &[PathBuf]) {
    use std::io::Write;
    use std::sync::mpsc::{Sender, channel};
    let launch = servers::Launch { trigger: Some(probe(&roots[0])), ..Default::default() };
    let mut spec = servers::spec_with(Server::KotlinLsp, &roots[0], &servers::servers_dir(), (jdk, 21), &launch).unwrap();
    let i = spec.args.iter().position(|x| x == "--system-path").unwrap();
    spec.args[i + 1] = data.to_string_lossy().into_owned();
    let mut cmd = std::process::Command::new(&spec.program);
    cmd.args(&spec.args).envs(spec.env.iter().map(|(k, v)| (k, v))).current_dir(&roots[0]).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::null());
    let mut child = sup.spawn(kiln_proc::Kind::LanguageServer, &mut cmd).unwrap();
    let pid = child.id();
    let stdin = Arc::new(Mutex::new(child.stdin.take().unwrap()));
    let out = child.stdout.take().unwrap();
    let waiting: Arc<Mutex<HashMap<i64, Sender<Value>>>> = Arc::default();
    let diags: Arc<Mutex<HashMap<String, Vec<String>>>> = Arc::default();
    let send = {
        let stdin = stdin.clone();
        move |m: Value| drop(stdin.lock().unwrap().write_all(&kiln_lsp::rpc::frame(&m)))
    };
    {
        let (waiting, diags, send) = (waiting.clone(), diags.clone(), send.clone());
        thread::spawn(move || {
            let _ = kiln_lsp::rpc::read_loop(out, |m| {
                if let Some(id) = m.get("id").filter(|_| m.get("method").is_none()).and_then(Value::as_i64) {
                    if let Some(tx) = waiting.lock().unwrap().remove(&id) {
                        let _ = tx.send(m["result"].clone());
                    }
                } else if let (Some(id), Some(method)) = (m.get("id"), m["method"].as_str()) {
                    let result = if method == "workspace/configuration" { json!(vec![Value::Null; m["params"]["items"].as_array().map_or(0, Vec::len)]) } else { Value::Null };
                    send(json!({"jsonrpc": "2.0", "id": id, "result": result}));
                } else if m["method"] == "textDocument/publishDiagnostics" {
                    let msgs = m["params"]["diagnostics"].as_array().into_iter().flatten().map(|d| d["message"].as_str().unwrap_or("").to_string()).collect();
                    diags.lock().unwrap().insert(m["params"]["uri"].as_str().unwrap_or("").to_string(), msgs);
                }
                true
            });
        });
    }
    let next = std::sync::atomic::AtomicI64::new(1);
    let request = |method: &str, params: Value, timeout: Duration| -> Option<Value> {
        let id = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let (tx, rx) = channel();
        waiting.lock().unwrap().insert(id, tx);
        send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        rx.recv_timeout(timeout).ok()
    };
    let t0 = Instant::now();
    let wf: Vec<Value> = roots.iter().map(|r| json!({"uri": file_uri(r), "name": r.file_name().unwrap().to_string_lossy()})).collect();
    let caps = json!({"workspace": {"configuration": true, "workspaceFolders": true}, "window": {"workDoneProgress": true}});
    request("initialize", json!({"processId": std::process::id(), "rootUri": file_uri(&roots[0]), "workspaceFolders": wf, "capabilities": caps}), Duration::from_secs(60)).expect("initialize");
    send(json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}));
    println!("init with {} folders: pid {pid}, initialize {:.1} s", roots.len(), t0.elapsed().as_secs_f64());
    for r in roots {
        let f = probe(r);
        let text = std::fs::read_to_string(&f).unwrap();
        send(json!({"jsonrpc": "2.0", "method": "textDocument/didOpen", "params": {"textDocument": {"uri": file_uri(&f), "languageId": "kotlin", "version": 1, "text": text}}}));
    }
    let at = |f: &Path| {
        let line = std::fs::read_to_string(f).unwrap().lines().nth(4).unwrap().to_string();
        (json!({"line": 4, "character": line.find("MainActivity").unwrap() + 2}), json!({"line": 4, "character": line.len()}))
    };
    let mut pending: Vec<&PathBuf> = roots.iter().collect();
    while !pending.is_empty() && t0.elapsed() < Duration::from_secs(400) {
        thread::sleep(Duration::from_secs(1));
        pending.retain(|r| {
            let f = probe(r);
            let d = request("textDocument/definition", json!({"textDocument": {"uri": file_uri(&f)}, "position": at(&f).0}), Duration::from_secs(20));
            let own = d.as_ref().and_then(Value::as_array).is_some_and(|a| a.iter().any(|l| l["uri"].as_str().or(l["targetUri"].as_str()).is_some_and(|u| u.starts_with(&file_uri(r)) && u.ends_with("MainActivity.kt"))));
            if own {
                println!("  {} resolved at {:.1} s", r.file_name().unwrap().to_string_lossy(), t0.elapsed().as_secs_f64());
            }
            !own
        });
    }
    for r in &pending {
        println!("  {} NEVER resolved; diagnostics {:?}", r.file_name().unwrap().to_string_lossy(), diags.lock().unwrap().get(&file_uri(&probe(r))));
    }
    thread::sleep(Duration::from_secs(10));
    let jcmd = servers::servers_dir().join("kotlin-lsp-271.3588.0/kotlin-server-271.3588.0/jbr/Contents/Home/bin/jcmd");
    let _ = std::process::Command::new(&jcmd).args([&pid.to_string(), "GC.run"]).output();
    thread::sleep(Duration::from_secs(3));
    let heap = std::process::Command::new(&jcmd).args([&pid.to_string(), "GC.heap_info"]).output().map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default();
    println!("memory: RSS {} MB  footprint {} MB  {}", kiln_proc::rss(pid).unwrap_or(0) >> 20, kiln_proc::footprint(pid).unwrap_or(0) >> 20, heap.lines().find(|l| l.contains("used")).unwrap_or("").trim());
    for r in roots {
        let f = probe(r);
        let (def_at, end) = at(&f);
        let items = request("textDocument/completion", json!({"textDocument": {"uri": file_uri(&f)}, "position": end}), Duration::from_secs(60)).unwrap_or_default();
        let list = items.get("items").cloned().unwrap_or(items);
        let only: Vec<&str> = list.as_array().into_iter().flatten().filter_map(|i| i["label"].as_str()).filter(|l| l.starts_with("Only")).collect();
        let d = request("textDocument/definition", json!({"textDocument": {"uri": file_uri(&f)}, "position": def_at}), Duration::from_secs(20)).unwrap_or_default();
        let homes: Vec<String> = d.as_array().into_iter().flatten().filter_map(|l| l["uri"].as_str().or(l["targetUri"].as_str())).map(|u| roots.iter().find(|r| u.starts_with(&file_uri(r))).map_or(u.to_string(), |r| r.file_name().unwrap().to_string_lossy().into_owned())).collect();
        println!("  isolation {}: Only* {only:?}  definition in {homes:?}  diagnostics {:?}", r.file_name().unwrap().to_string_lossy(), diags.lock().unwrap().get(&file_uri(&f)));
    }
    let _ = request("shutdown", Value::Null, Duration::from_secs(5));
    send(json!({"jsonrpc": "2.0", "method": "exit"}));
    thread::sleep(Duration::from_secs(2));
    println!("shutdown pid {pid}: {}", if sup.stop(pid, kiln_proc::TERM_LADDER) { "gone" } else { "STILL RUNNING" });
    let _ = child.wait();
}
