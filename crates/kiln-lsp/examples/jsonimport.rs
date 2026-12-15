//! Spike (memory lever 4): can kotlin-lsp take a project model as JSON instead of running its
//! own Gradle import? docs/report.md, "Memory levers".
//!
//!   jsonimport export <jdk> <root>   Gradle import as usual, then `exportWorkspace` writes
//!                                    <root>/workspace.json from the server's own model
//!   jsonimport json <jdk> <root> [<dir>]   a server told to import <root> with the `json`
//!                                    build tool, from <dir>/workspace.json (default <root>)
//!
//! Both open app/src/main/java/**/MainActivity.kt, print the time to first diagnostics, hover
//! and completion on the class name, every Gradle daemon the server started (its descendants)
//! and its footprint after 20 s idle. `<jdk>` is the project JDK (`rusty env`).

use std::path::{Path, PathBuf};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use kiln_lsp::servers::{self, Server};
use kiln_lsp::{Client, Event, Pos, file_uri};
use kiln_proc::Supervisor;
use serde_json::json;

fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let (mode, jdk, root) = (a[0].as_str(), PathBuf::from(&a[1]), Path::new(&a[2]).canonicalize().unwrap());
    let sup = Arc::new(Supervisor::open(std::env::temp_dir().join("kiln-jsonimport/ledger.json")).unwrap());
    let file = main_activity(&root.join("app/src/main/java")).expect("MainActivity.kt");
    let text = std::fs::read_to_string(&file).unwrap();
    let launch = servers::Launch { trigger: Some(file.clone()), ..Default::default() };
    let mut spec = servers::spec_with(Server::KotlinLsp, &root, &servers::servers_dir(), (&jdk, 21), &launch).unwrap();
    let uri = file_uri(&root);
    if mode == "json" {
        // kotlin-vscode's initializationOptions: a build tool per folder, and the projects.
        let from = a.get(3).map_or(uri.clone(), |d| file_uri(&Path::new(d).canonicalize().unwrap()));
        spec.initialization_options = json!({"buildTools": {uri.clone(): "json"}, "projects": [{"type": "json", "path": from}], "defaultSdk": jdk});
    }
    let t0 = Instant::now();
    let mut c = Client::start(spec, &root, sup.clone()).unwrap();
    println!("pid {}  initialize {:.1} s  commands {}", c.pid(), t0.elapsed().as_secs_f64(), c.capabilities["executeCommandProvider"]["commands"]);
    let seen: Seen = Arc::default();
    pump(c.take_events().unwrap(), seen.clone(), t0);
    let daemons: Arc<Mutex<Vec<u32>>> = Arc::default();
    let (pid, d2) = (c.pid(), daemons.clone());
    thread::spawn(move || loop {
        for p in kiln_proc::descendants(pid) {
            if kiln_proc::has_arg(p, "org.gradle.launcher.daemon.bootstrap.GradleDaemon") && !d2.lock().unwrap().contains(&p) {
                println!("Gradle daemon {p} under the server at {:.1} s", t0.elapsed().as_secs_f64());
                d2.lock().unwrap().push(p);
            }
        }
        thread::sleep(Duration::from_millis(500));
    });
    let furi = file_uri(&file);
    c.did_open(&furi, "kotlin", 1, &text);
    // Ready: diagnostics, then 15 s without progress.
    let end = Instant::now() + Duration::from_secs(300);
    while Instant::now() < end {
        let s = seen.lock().unwrap();
        if s.0.is_some() && s.1.is_none_or(|t| t.elapsed() > Duration::from_secs(15)) {
            break;
        }
        drop(s);
        thread::sleep(Duration::from_millis(200));
    }
    println!("first diagnostics {:?} s", seen.lock().unwrap().0);
    let (line, col) = text.lines().enumerate().find_map(|(i, l)| l.find("class ").map(|c| (i, c + 6))).unwrap();
    let pos = Pos { line: line as u32, character: col as u32 };
    let t = Instant::now();
    let h = c.hover(&furi, pos, Duration::from_secs(30)).ok().flatten();
    println!("hover {:.0} ms  {:?}", t.elapsed().as_secs_f64() * 1e3, h.as_deref().and_then(|h| h.lines().find(|l| !l.starts_with("```"))));
    // `super.onCreate` resolves only with android.jar on the classpath.
    if let Some((l, ln)) = text.lines().enumerate().find(|(_, l)| l.contains("super.")) {
        let p = Pos { line: l as u32, character: (ln.find("super.").unwrap() + 6) as u32 };
        let d = c.definition(&furi, p, Duration::from_secs(30)).unwrap_or_default();
        println!("definition of `{}` -> {:?}", ln.trim(), d.first().map(|l| &l.uri));
    }
    if mode == "export" {
        let r = c.request("workspace/executeCommand", json!({"command": "exportWorkspace", "arguments": [root]})).wait(Duration::from_secs(60));
        println!("exportWorkspace -> {r:?}; workspace.json exists: {}", root.join("workspace.json").exists());
    }
    thread::sleep(Duration::from_secs(20));
    println!("footprint {} MB  rss {} MB", kiln_proc::footprint(pid).unwrap_or(0) >> 20, kiln_proc::rss(pid).unwrap_or(0) >> 20);
    for n in &seen.lock().unwrap().2 {
        println!("note: {n}");
    }
    println!("diagnostics: {:?}", seen.lock().unwrap().0);
    let ds = daemons.lock().unwrap().clone();
    println!("server gone: {}; its daemons {ds:?}", c.shutdown());
}

fn main_activity(dir: &Path) -> Option<PathBuf> {
    for e in std::fs::read_dir(dir).ok()?.flatten() {
        let p = e.path();
        if p.is_dir() {
            if let Some(f) = main_activity(&p) {
                return Some(f);
            }
        } else if p.file_name().is_some_and(|n| n == "MainActivity.kt") {
            return Some(p);
        }
    }
    None
}

type Seen = Arc<Mutex<(Option<f64>, Option<Instant>, Vec<String>)>>;

fn pump(rx: Receiver<Event>, seen: Seen, t0: Instant) {
    thread::spawn(move || {
        for e in rx {
            let mut s = seen.lock().unwrap();
            match e {
                Event::Diagnostics { diagnostics, .. } => {
                    s.0.get_or_insert(t0.elapsed().as_secs_f64());
                    for d in diagnostics.iter().take(3) {
                        s.2.push(format!("diagnostic {}:{} {}", d.range.start.line + 1, d.range.start.character + 1, d.message.lines().next().unwrap_or("")));
                    }
                }
                Event::Progress { value, .. } => {
                    s.1 = Some(Instant::now());
                    if let Some(t) = value["title"].as_str() {
                        s.2.push(format!("progress {:.1} s {t}", t0.elapsed().as_secs_f64()));
                    }
                }
                Event::Log { level, message } if level <= 2 => s.2.push(format!("log {level}: {}", message.lines().next().unwrap_or(""))),
                Event::Notification { method, params } => s.2.push(format!("{method} {:.1} s {}", t0.elapsed().as_secs_f64(), params.to_string().chars().take(200).collect::<String>())),
                _ => {}
            }
        }
    });
}
