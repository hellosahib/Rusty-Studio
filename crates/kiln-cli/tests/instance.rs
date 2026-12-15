//! `rusty instance` and `rusty mcp` against a primary this test serves, under a throwaway HOME so
//! the real Application Support directory (and any running Kiln) is never touched.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex};

use kiln_proc::instance::{Handler, Instance, serve};
use serde_json::{Value, json};

struct Primary(Mutex<Vec<Value>>);

impl Handler for Primary {
    fn open(&self, _: &Path) -> Result<(), String> {
        Ok(())
    }
    fn mcp(&self, _: &Path, allow: &Value, msg: &Value) -> Result<Option<Value>, String> {
        self.0.lock().unwrap().push(msg.clone());
        Ok(msg.get("id").map(|id| json!({"jsonrpc": "2.0", "id": id, "result": {"from": "primary", "allow": allow}})))
    }
}

fn kiln(home: &Path, args: &[&str], stdin: &str) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_rusty"))
        .args(args)
        .env("HOME", home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(stdin.as_bytes()).unwrap();
    child.wait_with_output().unwrap()
}

#[test]
fn instance_and_mcp_forwarding() {
    // /tmp, not $TMPDIR: the socket path must fit in sun_path's 104 bytes.
    let home = PathBuf::from(format!("/tmp/kh-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    let project = home.join("p");
    std::fs::create_dir_all(&project).unwrap();

    let out = kiln(&home, &["instance"], "");
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "no Rusty Studio instance running\n");

    let dir = home.join("Library/Application Support/Kiln");
    let Instance::Primary(l) = Instance::acquire_in(&dir).unwrap() else { panic!() };
    let primary = Arc::new(Primary(Mutex::new(vec![])));
    let h: Arc<dyn Handler> = primary.clone();
    std::thread::spawn(move || serve(l, h));

    let out = kiln(&home, &["instance"], "");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{text}");
    assert!(text.starts_with(&format!("Rusty Studio instance: pid {}, ping ", std::process::id())), "{text}");

    let input = [
        json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "tap", "arguments": {"x": 1, "y": 2}}}),
        json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "swipe", "arguments": {"x1": 1, "y1": 2, "x2": 3, "y2": 4}}}),
    ]
    .map(|v| format!("{v}\n"))
    .concat();
    let p = project.to_str().unwrap();
    let out = kiln(&home, &["mcp", "--project", p, "--allow-first-build"], &input);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let replies: Vec<Value> = String::from_utf8_lossy(&out.stdout).lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(replies.len(), 3);
    // Forwarded, with the client's opt-ins on the wire.
    assert_eq!(replies[0]["result"]["from"], "primary");
    assert_eq!(replies[0]["result"]["allow"], json!({"device_input": false, "gradle_tasks": false, "first_build": true, "create_project": false}));
    // Refused by the client's own gate: answered locally, never forwarded.
    for r in &replies[1..] {
        assert_eq!(r["result"]["isError"], true);
        assert!(r["result"]["content"][0]["text"].as_str().unwrap().contains("--allow-device-input"));
    }
    let seen = primary.0.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0]["method"], "ping");
    let _ = std::fs::remove_dir_all(&home);
}
