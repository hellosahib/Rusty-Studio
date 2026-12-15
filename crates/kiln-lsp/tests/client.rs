//! The client against the scripted fake server, through a real supervisor (temp ledger).

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::Receiver;
use std::time::Duration;

use kiln_lsp::{Change, Client, Event, Pos, ServerSpec, fake};
use kiln_proc::Supervisor;
use serde_json::{Value, json};

const T: Duration = Duration::from_secs(5);

fn setup(name: &str, script: &Value) -> (PathBuf, Arc<Supervisor>, ServerSpec) {
    let dir = std::env::temp_dir().join(format!("kiln-lsp-it-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let script_path = dir.join("script.json");
    std::fs::write(&script_path, script.to_string()).unwrap();
    let sup = Arc::new(Supervisor::open(dir.join("ledger.json")).unwrap());
    let spec = ServerSpec {
        name: "fake".into(),
        program: env!("CARGO_BIN_EXE_kiln-fake-lsp").into(),
        args: vec![script_path.to_string_lossy().into_owned()],
        settings: json!({"fake": {"answer": 42}}),
        ..Default::default()
    };
    (dir, sup, spec)
}

/// The next event that `f` accepts, skipping others.
fn wait_for<T>(rx: &Receiver<Event>, mut f: impl FnMut(&Event) -> Option<T>) -> T {
    loop {
        let e = rx.recv_timeout(T).expect("event");
        if let Some(t) = f(&e) {
            return t;
        }
    }
}

fn received(rx: &Receiver<Event>, method: &str) -> Value {
    wait_for(rx, |e| match e {
        Event::Notification { method: m, params } if m == "fake/received" && params["method"] == method => {
            Some(params["params"].clone())
        }
        _ => None,
    })
}

#[test]
fn full_lifecycle() {
    let (dir, sup, spec) = setup("life", &fake::demo_script());
    let mut c = Client::start(spec, &dir, sup.clone()).unwrap();
    let pid = c.pid();
    let entry = sup.entries().into_iter().find(|e| e.pid == pid).expect("ledger owns the pid");
    assert_eq!(entry.kind, kiln_proc::Kind::LanguageServer);
    assert_eq!(c.sync_kind(), 2);
    let rx = c.take_events().unwrap();

    // Server requests sent on `initialized`, answered by the client.
    let mut replies = Vec::new();
    while replies.len() < 4 {
        if let Event::Notification { method, params } = rx.recv_timeout(T).unwrap()
            && method == "fake/response"
        {
            replies.push(params);
        }
    }
    let by_id = |id: &str| replies.iter().find(|r| r["id"] == id).unwrap().clone();
    assert_eq!(by_id("fake-1")["result"], json!([42, null]), "workspace/configuration per item");
    assert_eq!(by_id("fake-2")["result"], Value::Null);
    assert_eq!(by_id("fake-3")["result"], Value::Null);
    assert_eq!(by_id("fake-4")["error"]["code"], -32601);

    let uri = "file:///fake/Main.kt";
    c.did_open(uri, "kotlin", 1, "val greet = 1\n");
    let d = wait_for(&rx, |e| match e {
        Event::Diagnostics { uri, version: Some(1), diagnostics } => Some((uri.clone(), diagnostics.clone())),
        _ => None,
    });
    assert_eq!(d.0, uri);
    assert_eq!(d.1[0].message, "Unresolved reference: greet");
    assert_eq!((d.1[0].severity, d.1[0].code.as_deref()), (Some(1), Some("UNRESOLVED")));
    assert_eq!(d.1[0].range.start, Pos { line: 0, character: 4 });

    // Incremental change: UTF-16 column after "€😀" is 3.
    let line = "€😀x";
    let col = kiln_lsp::utf16_col(line, "€😀".len());
    c.did_change(uri, 2, &[Change::new(Pos { line: 0, character: col }, Pos { line: 0, character: col + 1 }, "y")]);
    let p = received(&rx, "textDocument/didChange");
    assert_eq!(p["contentChanges"][0]["range"]["start"]["character"], 3);
    assert_eq!(p["contentChanges"][0]["text"], "y");
    assert_eq!(p["textDocument"]["version"], 2);
    assert!(wait_for(&rx, |e| match e {
        Event::Diagnostics { version: Some(2), diagnostics, .. } => Some(diagnostics.is_empty()),
        _ => None,
    }));

    // Out of order: hover's reply is held until completion has been answered.
    let pos = Pos { line: 0, character: 5 };
    let p = json!({"textDocument": {"uri": uri}, "position": {"line": 0, "character": 5}});
    let hover = c.request("textDocument/hover", p.clone());
    let completion = c.request("textDocument/completion", p);
    let comp = completion.wait(T).unwrap();
    assert_eq!(comp["items"][0]["label"], "greet");
    assert!(hover.wait(T).unwrap()["contents"]["value"].as_str().unwrap().contains("fun greet"));

    let defs = c.definition(uri, pos, T).unwrap();
    assert_eq!(defs[0].uri, "file:///fake/Greeter.kt");

    // The second definition stalls: timeout, then $/cancelRequest reaches the server.
    let t = std::time::Instant::now();
    let err = c.definition(uri, pos, Duration::from_millis(200)).unwrap_err();
    assert!(err.to_string().contains("timed out"), "{err}");
    assert!(t.elapsed() < Duration::from_secs(2));
    let cancelled = wait_for(&rx, |e| match e {
        Event::Notification { method, params } if method == "fake/cancelled" => Some(params["id"].clone()),
        _ => None,
    });
    assert!(cancelled.is_i64());

    c.did_save(uri, None);
    assert_eq!(received(&rx, "textDocument/didSave")["textDocument"]["uri"], uri);
    c.did_close(uri);
    received(&rx, "textDocument/didClose");

    assert!(c.shutdown());
    assert_eq!(kiln_proc::start_time(pid), None, "no process left");
    assert!(sup.entries().is_empty());
    wait_for(&rx, |e| (*e == Event::Exited).then_some(()));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn progress_and_logs_surface() {
    let (dir, sup, spec) = setup("events", &fake::demo_script());
    let mut c = Client::start(spec, &dir, sup).unwrap();
    let rx = c.take_events().unwrap();
    let mut seen = (false, false, false);
    while seen != (true, true, true) {
        match rx.recv_timeout(T).unwrap() {
            Event::Progress { value, .. } if value["kind"] == "begin" => seen.0 = true,
            Event::Progress { value, .. } if value["kind"] == "end" => seen.1 = true,
            Event::Log { level: 3, message } if message == "fake server ready" => seen.2 = true,
            _ => {}
        }
    }
    assert!(c.shutdown());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn crash_mid_request_fails_callers_and_drop_cleans_up() {
    let script = json!({"steps": [
        {"on": "initialize", "reply": {"capabilities": {"textDocumentSync": 1}}},
        {"on": "textDocument/hover", "exit": 3}]});
    let (dir, sup, spec) = setup("crash", &script);
    let mut c = Client::start(spec, &dir, sup.clone()).unwrap();
    let pid = c.pid();
    assert_eq!(c.sync_kind(), 1);
    let rx = c.take_events().unwrap();
    let err = c.hover("file:///x", Pos::default(), T).unwrap_err();
    assert!(err.to_string().contains("exited"), "{err}");
    wait_for(&rx, |e| (*e == Event::Exited).then_some(()));
    let t = std::time::Instant::now();
    assert!(c.hover("file:///x", Pos::default(), T).is_err());
    assert!(t.elapsed() < Duration::from_secs(1), "a request after the exit fails at once");
    drop(c); // never shut down: Drop reaps it through the supervisor
    assert_eq!(kiln_proc::start_time(pid), None);
    assert!(sup.entries().is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn failed_initialize_leaves_no_process() {
    let script = json!({"steps": [{"on": "initialize", "error": {"code": -32603, "message": "boom"}}]});
    let (dir, sup, spec) = setup("initfail", &script);
    let err = Client::start(spec, &dir, sup.clone()).err().unwrap();
    assert!(format!("{err:#}").contains("boom"), "{err:#}");
    assert!(sup.entries().is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn hung_server_is_stopped_by_the_ladder() {
    let (dir, sup, mut spec) = setup("hung", &json!({}));
    spec.program = "/bin/sh".into();
    // Answers initialize once it arrives (replying earlier races the request), then ignores
    // shutdown and exit: only the signal ladder stops it.
    spec.args = vec![
        "-c".into(),
        r#"read -r _; printf 'Content-Length: 53\r\n\r\n{"jsonrpc":"2.0","id":1,"result":{"capabilities":{}}}'; exec /bin/sleep 600"#.into(),
    ];
    let c = Client::start(spec, &dir, sup.clone()).unwrap();
    let pid = c.pid();
    assert!(c.shutdown());
    assert_eq!(kiln_proc::start_time(pid), None);
    assert!(sup.entries().is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

/// A server's Gradle import starts a daemon in a process group of its own, which the server's
/// stop (its group) misses. The client records it in the ledger, keeps it while another server
/// of the ledger runs (that one's import may reuse it), and stops it with the last server.
#[test]
fn import_daemons_stop_with_the_last_server() {
    let (dir, sup, spec) = setup("imports", &fake::demo_script());
    // sh starts the "daemon" (its own process group, like Gradle's), then execs the fake server.
    let daemon = r#"perl -e 'setpgrp(0,0); exec {"/bin/sh"} "sh", "-c", "sleep 60; :", "org.gradle.launcher.daemon.bootstrap.GradleDaemon"' & exec "$0" "$@""#;
    let mut args = vec!["-c".to_string(), daemon.to_string(), spec.program.to_string_lossy().into_owned()];
    args.extend(spec.args.clone());
    let importing = ServerSpec { program: "/bin/sh".into(), args, ..spec.clone() };
    let a = Client::start(importing, &dir, sup.clone()).unwrap();
    let b = Client::start(spec, &dir, sup.clone()).unwrap();
    let mut found = Vec::new();
    for _ in 0..250 {
        found = kiln_proc::descendants(a.pid()).into_iter().filter(|&p| kiln_proc::has_arg(p, "org.gradle.launcher.daemon.bootstrap.GradleDaemon")).collect();
        if !found.is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let [d] = found[..] else { panic!("the fake import daemon: {found:?}") };

    assert!(a.shutdown());
    let entry = sup.entries().into_iter().find(|e| e.pid == d).expect("the daemon is in the ledger");
    assert_eq!(entry.kind, kiln_proc::Kind::GradleDaemon);
    assert!(kiln_proc::start_time(d).is_some(), "kept while another server may reuse it");

    assert!(b.shutdown());
    assert!(kiln_proc::start_time(d).is_none(), "stopped with the last server");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Lever 1: once imports are quiet, a running server's import daemon is stopped by pid while the
/// server keeps running; not before (the server just started).
#[test]
fn idle_import_daemons_stop_while_the_server_runs() {
    let (dir, sup, spec) = setup("idle-imports", &fake::demo_script());
    let daemon = r#"perl -e 'setpgrp(0,0); exec {"/bin/sh"} "sh", "-c", "sleep 60; :", "org.gradle.launcher.daemon.bootstrap.GradleDaemon"' & exec "$0" "$@""#;
    let mut args = vec!["-c".to_string(), daemon.to_string(), spec.program.to_string_lossy().into_owned()];
    args.extend(spec.args.clone());
    let mut a = Client::start(ServerSpec { program: "/bin/sh".into(), args, ..spec }, &dir, sup.clone()).unwrap();
    let mut found = Vec::new();
    for _ in 0..250 {
        found = kiln_proc::descendants(a.pid()).into_iter().filter(|&p| kiln_proc::has_arg(p, "org.gradle.launcher.daemon.bootstrap.GradleDaemon")).collect();
        if !found.is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let [d] = found[..] else { panic!("the fake import daemon: {found:?}") };

    assert!(a.stop_idle_imports(Duration::from_secs(60)).is_empty(), "the server just started");
    assert!(kiln_proc::start_time(d).is_some());
    assert_eq!(a.stop_idle_imports(Duration::ZERO), [d]);
    assert!(kiln_proc::start_time(d).is_none(), "stopped");
    assert!(kiln_proc::start_time(a.pid()).is_some(), "the server runs on");
    assert!(!sup.entries().iter().any(|e| e.pid == d), "out of the ledger");
    assert!(a.stop_idle_imports(Duration::ZERO).is_empty(), "nothing left to stop");
    assert!(a.shutdown());
    let _ = std::fs::remove_dir_all(&dir);
}
