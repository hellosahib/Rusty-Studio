//! Kiln's MCP server. JSON-RPC 2.0 over two transports:
//!
//! - stdio (`rusty mcp --project <path>`), for `claude mcp add`;
//! - Streamable HTTP on 127.0.0.1 at a random port, inside the app. Every request must carry
//!   `Authorization: Bearer <token>`; any request with an `Origin` header, or whose `Host` is not
//!   `127.0.0.1:<port>`, is rejected (403). The token and port go to
//!   `~/Library/Application Support/Kiln/mcp.json` (mode 0600), deleted on stop.
//!
//! Tools return parsed results and paths, never raw logs. Default caps: logcat ≤ 200 lines and
//! requires a package, tag or query filter; diagnostics and lint ≤ 50, errors first; the UI tree
//! ≤ 300 nodes; screenshots JPEG q70 ≤ 1280 px; test failures ≤ 20. Device and app text is
//! untrusted, and the tool descriptions say so.
//!
//! Safety: every tool carries readOnly/destructive/idempotent hints. UI input, arbitrary Gradle
//! tasks, create_project and any side-effecting call on a project Kiln never built need an opt-in
//! flag ([`Allow`], [`gate`]); in the app, the user's click on an approval card stands in for the
//! flags the app lacks ([`Approver`], whose module doc has the rule per transport). Every call and
//! every approval decision is appended to `<root>/.kiln/command-log.jsonl`.

use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, Write};
use std::path::Path;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use kiln_android::Ctx;
use serde_json::{Map, Value, json};

mod approve;
mod http;
mod tools;
pub use approve::{Answer, Approver, Ask, SESSION_TOOLS};
use approve::{Decision, Policy};
pub use http::{Handler, HttpServer, check_request, mcp_json_path, serve_http_with};
pub use tools::{
    Allow, BadCall, Call, DIAGNOSTICS_MAX, Done, LOGCAT_MAX_LINES, NEEDS_APP, Outcome, Ran, SHOW_DIFF_MAX, TEST_FAILURES_MAX,
    TYPE_TEXT_MAX, UI_MAX_NODES, exec, gate, parse_call, project_file, tools,
};

/// Runs the calls only the app can ([`Call::needs_app`]: open_file, show_diff) in its window.
pub type Ui = Arc<dyn Fn(Call) -> Outcome + Send + Sync>;

pub const PROTOCOL_VERSION: &str = "2025-06-18";
/// Revisions we answer with as-is when the client asks for them.
pub const SUPPORTED_VERSIONS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];

/// Handle one JSON-RPC message with no opt-ins; None for notifications.
pub fn handle(ctx: &Ctx, msg: &Value) -> Option<Value> {
    handle_with(ctx, Allow::default(), msg)
}

/// Handle one JSON-RPC message. Every tools/call lands in `<root>/.kiln/command-log.jsonl`.
pub fn handle_with(ctx: &Ctx, allow: Allow, msg: &Value) -> Option<Value> {
    handle_at(&ctx.project.root, &Policy::flags(allow), msg, &|c| exec(ctx, c))
}

/// Where `rusty mcp` puts its client's `clientInfo.name` in a forwarded tools/call
/// (`params._meta`), so the app's card can say who asks. Display only, like the name itself.
pub const CLIENT_META: &str = "dev.kiln/client";

/// The primary's side of a message `rusty mcp` forwarded over kiln.sock (`kiln_proc::instance`),
/// handled on `ctx`, with `ui` running the calls that need the window. The client's opt-ins
/// (`client`, as sent) must allow a call first, and a refusal there stays a refusal; then the
/// app's own flags (`own`) or, failing them, the user's click on `approver`'s card. So
/// forwarding never relaxes a gate. Err when `project` is not `ctx`'s project; the client then
/// runs the message itself.
pub fn handle_forwarded(
    ctx: &Ctx,
    own: Allow,
    approver: Option<&Approver>,
    project: &Path,
    client: &Value,
    msg: &Value,
    ui: &Ui,
) -> Result<Option<Value>, String> {
    if project.canonicalize().ok().as_deref() != Some(ctx.project.root.as_path()) {
        return Err(format!("Rusty Studio has {} open, not {}", ctx.project.root.display(), project.display()));
    }
    let name = msg["params"]["_meta"][CLIENT_META].as_str().map(|n| n.chars().take(60).collect());
    let policy = Policy { client_flags: Some(Allow::from_json(client)), allow: own, approver, client: name };
    Ok(handle_at(&ctx.project.root, &policy, msg, &|c| if c.needs_app() { ui(c) } else { exec(ctx, c) }))
}

/// The app's HTTP server: `ui` runs the calls that need the app's window, and `approver` asks
/// the user about calls `allow` doesn't cover.
pub fn handle_ui(ctx: &Ctx, allow: Allow, msg: &Value, ui: &Ui, approver: Option<&Approver>) -> Option<Value> {
    if let (Some(a), Some("initialize")) = (approver, msg["method"].as_str())
        && let Some(n) = msg["params"]["clientInfo"]["name"].as_str()
    {
        a.saw_http_client(n);
    }
    let policy = Policy { client_flags: None, allow, approver, client: approver.and_then(Approver::http_client) };
    handle_at(&ctx.project.root, &policy, msg, &|c| if c.needs_app() { ui(c) } else { exec(ctx, c) })
}

fn handle_at(root: &Path, policy: &Policy, msg: &Value, exec: &dyn Fn(Call) -> Outcome) -> Option<Value> {
    dispatch(msg, &|name, args| {
        let built = root.join(".kiln/last-build.json").exists();
        let (result, record) = call_checked(name, args, exec, &|c| policy.check(name, c, built), policy.client.as_deref())?;
        // A log we cannot write never fails the call; stderr is free in both transports.
        if let Err(e) = append_log(root, record) {
            eprintln!("rusty mcp: command log: {e}");
        }
        Some(result)
    })
}

/// One tools/call: validate, gate, run. The MCP result and the command-log record; None for an
/// unknown tool.
pub fn call_tool(
    name: &str,
    args: &Map<String, Value>,
    allow: Allow,
    built: bool,
    exec: &dyn Fn(Call) -> Outcome,
) -> Option<(Value, Value)> {
    call_checked(name, args, exec, &|_| (None, gate(name, allow, built)), None)
}

/// [`call_tool`] with the gate as `check`, which sees the parsed call. An approval decision and
/// the client it was asked for land in the record too.
fn call_checked(
    name: &str,
    args: &Map<String, Value>,
    exec: &dyn Fn(Call) -> Outcome,
    check: &dyn Fn(&Call) -> Decision,
    client: Option<&str>,
) -> Option<(Value, Value)> {
    let mut approval = None;
    let call = match parse_call(name, args) {
        Err(BadCall::UnknownTool) => return None,
        Err(BadCall::Args(m)) => Err(m),
        Ok(c) => {
            let (a, r) = check(&c);
            approval = a;
            r.map(|()| c)
        }
    };
    let ran = call.map_err(|m| (m, None)).and_then(|c| {
        exec(c).map_err(|e| (format!("{e:#}"), e.downcast_ref::<Ran>().map(|r| r.0.clone())))
    });
    let (result, command, ok, err) = match ran {
        Ok(d) => (tool_result(&d), d.command, !d.failed, None),
        Err((m, command)) => (text_error(&m), command, false, Some(m)),
    };
    let mut record = json!({"tool": name, "args": args, "command": command, "ok": ok, "error": err});
    if let Some(a) = approval {
        record["approval"] = json!(a);
        record["client"] = json!(client);
    }
    Some((result, record))
}

fn tool_result(d: &Done) -> Value {
    let mut content = Vec::new();
    if let Some(jpeg) = &d.image {
        content.push(json!({"type": "image", "data": base64(jpeg), "mimeType": "image/jpeg"}));
    }
    content.push(json!({"type": "text", "text": d.value.to_string()}));
    json!({"content": content, "structuredContent": d.value, "isError": d.failed})
}

/// Append `record` with a `ts` (epoch ms) to `<root>/.kiln/command-log.jsonl`.
/// ponytail: the log grows without bound; rotate when someone's gets big.
fn append_log(root: &Path, mut record: Value) -> io::Result<()> {
    let ms = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64;
    record["ts"] = json!(ms);
    let dir = root.join(".kiln");
    fs::create_dir_all(&dir)?;
    let ignore = dir.join(".gitignore");
    if !ignore.exists() {
        fs::write(&ignore, "*\n")?;
    }
    let mut line = record.to_string();
    line.push('\n');
    // One write per record, O_APPEND: concurrent HTTP calls never interleave within a line.
    OpenOptions::new().create(true).append(true).open(dir.join("command-log.jsonl"))?.write_all(line.as_bytes())
}

/// Standard base64 with padding (RFC 4648).
fn base64(bytes: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for c in bytes.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            out.push(if i <= c.len() { A[(n >> (18 - 6 * i) & 63) as usize] as char } else { '=' });
        }
    }
    out
}

/// Runs one tools/call: the MCP result, or None for an unknown tool.
pub type ToolFn<'a> = dyn Fn(&str, &Map<String, Value>) -> Option<Value> + 'a;

/// The protocol, with tools/call injected: `tool(name, args)` is the call's result, None for an
/// unknown tool (tests run it without a device or project).
pub fn dispatch(msg: &Value, tool: &ToolFn) -> Option<Value> {
    let Some(obj) = msg.as_object() else {
        return Some(error(&Value::Null, -32600, "expected a JSON-RPC object (batches are not supported)"));
    };
    let id = obj.get("id");
    let Some(method) = obj.get("method").and_then(Value::as_str) else {
        // A response to a request we never send, or garbage.
        return match id {
            Some(_) if obj.contains_key("result") || obj.contains_key("error") => None,
            _ => Some(error(id.unwrap_or(&Value::Null), -32600, "missing method")),
        };
    };
    let id = id?; // notifications get no reply, known or not
    if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Some(error(id, -32600, "jsonrpc must be \"2.0\""));
    }
    let params = obj.get("params").cloned().unwrap_or_else(|| json!({}));
    let result = match method {
        "initialize" => {
            let asked = params.get("protocolVersion").and_then(Value::as_str);
            let version = asked.filter(|v| SUPPORTED_VERSIONS.contains(v)).unwrap_or(PROTOCOL_VERSION);
            json!({
                "protocolVersion": version,
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "rusty", "version": env!("CARGO_PKG_VERSION")},
            })
        }
        "ping" => json!({}),
        "tools/list" => tools(),
        "tools/call" => {
            let Some(name) = params.get("name").and_then(Value::as_str) else {
                return Some(error(id, -32602, "tools/call needs a tool `name`"));
            };
            let empty = Map::new();
            let args = match params.get("arguments") {
                None | Some(Value::Null) => &empty,
                Some(Value::Object(a)) => a,
                Some(_) => return Some(error(id, -32602, "`arguments` must be an object")),
            };
            match tool(name, args) {
                None => return Some(error(id, -32602, &format!("unknown tool `{name}`"))),
                Some(r) => r,
            }
        }
        _ => return Some(error(id, -32601, &format!("method not found: {method}"))),
    };
    Some(json!({"jsonrpc": "2.0", "id": id, "result": result}))
}

fn text_error(msg: &str) -> Value {
    json!({"content": [{"type": "text", "text": msg}], "isError": true})
}

fn error(id: &Value, code: i64, msg: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": msg}})
}

pub(crate) fn parse_error() -> Value {
    error(&Value::Null, -32700, "parse error")
}

/// Serve newline-delimited JSON-RPC on stdin/stdout until EOF, with no opt-ins.
pub fn serve_stdio(ctx: Arc<Ctx>) -> anyhow::Result<()> {
    serve_stdio_with(ctx, Allow::default())
}

pub fn serve_stdio_with(ctx: Arc<Ctx>, allow: Allow) -> anyhow::Result<()> {
    serve_lines(io::stdin().lock(), &mut io::stdout(), &|m| handle_with(&ctx, allow, m))
}

/// `rusty mcp` on stdio, sharing a running Kiln app's devices and state. Each message is sent to
/// the app over the kiln.sock in `dir` (a connection per message, so an app started later is
/// picked up) with `allow`, which the app enforces too. A tools/call that `allow` refuses is
/// answered and logged here, never sent. With no app, or when the app declines (another project),
/// the message runs here on `local()`'s Ctx, opened on first use. A message the app received but
/// whose reply was lost is an error: it is never run twice.
pub fn serve_stdio_forwarding(dir: &Path, root: &Path, allow: Allow, local: &dyn Fn() -> anyhow::Result<Arc<Ctx>>) -> anyhow::Result<()> {
    let ctx = std::cell::OnceCell::new();
    let client = std::cell::RefCell::new(None::<String>);
    let here = |msg: &Value| -> Option<Value> {
        if ctx.get().is_none() {
            match local() {
                Ok(c) => _ = ctx.set(c),
                Err(e) => return msg.get("id").map(|id| error(id, -32603, &format!("{e:#}"))),
            }
        }
        handle_with(ctx.get()?, allow, msg)
    };
    serve_lines(io::stdin().lock(), &mut io::stdout(), &|m| {
        if let Some(n) = (m["method"] == "initialize").then(|| m["params"]["clientInfo"]["name"].as_str()).flatten() {
            *client.borrow_mut() = Some(n.to_string());
        }
        forward(dir, root, allow, client.borrow().as_deref(), m, &here)
    })
}

fn forward(dir: &Path, root: &Path, allow: Allow, client: Option<&str>, msg: &Value, here: &dyn Fn(&Value) -> Option<Value>) -> Option<Value> {
    let tool = (msg.get("method").and_then(Value::as_str) == Some("tools/call"))
        .then(|| msg["params"]["name"].as_str())
        .flatten();
    if let Some(name) = tool
        && gate(name, allow, root.join(".kiln/last-build.json").exists()).is_err()
    {
        // Refused before exec, so exec never runs.
        return handle_at(root, &Policy::flags(allow), msg, &|_| Err(anyhow::anyhow!("refused")));
    }
    let Ok(Some(mut c)) = kiln_proc::instance::Client::connect_in(dir) else { return here(msg) };
    let mut sent = msg.clone();
    if let (Some(_), Some(n), Some(params)) = (tool, client, sent.get_mut("params").and_then(Value::as_object_mut)) {
        let meta = params.entry("_meta").or_insert_with(|| json!({}));
        if let Some(m) = meta.as_object_mut() {
            m.insert(CLIENT_META.into(), json!(n));
        }
    }
    if c.send(&json!({"mcp": sent, "project": root, "allow": allow.to_json()})).is_err() {
        return here(msg);
    }
    match c.recv() {
        // A running Kiln that declines (another or no project open): reads run here, but a side
        // effect is refused, so nothing acts without a click while Kiln is on screen.
        Ok(r) if r.get("error").is_some() => match (tool, msg.get("id")) {
            (Some(name), Some(id)) if !tools::read_only(name) => {
                let why = r["error"].as_str().unwrap_or("Rusty Studio declined the call");
                let text = format!("{name} was not run: Rusty Studio is running and {why}. Open this project in Rusty Studio (rusty open <path>) to approve it there, or quit Rusty Studio to use the --allow flags alone.");
                let args = &msg["params"]["arguments"];
                let record = json!({"tool": name, "args": args, "command": null, "ok": false, "error": text, "approval": "declined", "client": client});
                if let Err(e) = append_log(root, record) {
                    eprintln!("rusty mcp: command log: {e}");
                }
                Some(json!({"jsonrpc": "2.0", "id": id, "result": text_error(&text)}))
            }
            _ => here(msg),
        },
        Ok(r) => r.get("mcp").filter(|v| !v.is_null()).cloned(),
        Err(e) => msg.get("id").map(|id| error(id, -32603, &format!("Rusty Studio went away during the call: {e}"))),
    }
}

/// One message per line in, one reply per line out. stdout carries nothing else.
fn serve_lines(input: impl BufRead, out: &mut impl Write, handler: &dyn Fn(&Value) -> Option<Value>) -> anyhow::Result<()> {
    for line in input.lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let reply = match serde_json::from_str::<Value>(&line) {
            Ok(m) => handler(&m),
            Err(_) => Some(parse_error()),
        };
        if let Some(r) = reply {
            writeln!(out, "{r}")?;
            out.flush()?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: Allow = Allow { device_input: true, gradle_tasks: true, first_build: true, create_project: true };

    fn no_exec(_: Call) -> Outcome {
        panic!("exec must not run")
    }

    fn d(msg: &Value, exec: &dyn Fn(Call) -> Outcome) -> Option<Value> {
        dispatch(msg, &|n, a| call_tool(n, a, ALL, true, exec).map(|r| r.0))
    }

    fn call(method: &str, params: Value) -> Value {
        d(&json!({"jsonrpc": "2.0", "id": 7, "method": method, "params": params}), &no_exec).unwrap()
    }

    #[test]
    fn initialize_negotiates_version() {
        let r = call("initialize", json!({"protocolVersion": "2025-03-26", "capabilities": {}}));
        assert_eq!(r["id"], 7);
        assert_eq!(r["result"]["protocolVersion"], "2025-03-26");
        assert_eq!(r["result"]["capabilities"], json!({"tools": {}}));
        assert_eq!(r["result"]["serverInfo"]["name"], "rusty");
        let r = call("initialize", json!({"protocolVersion": "1999-01-01"}));
        assert_eq!(r["result"]["protocolVersion"], PROTOCOL_VERSION);
    }

    #[test]
    fn notifications_get_no_reply() {
        let n = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
        assert_eq!(d(&n, &no_exec), None);
        let unknown = json!({"jsonrpc": "2.0", "method": "notifications/whatever"});
        assert_eq!(d(&unknown, &no_exec), None);
        let response = json!({"jsonrpc": "2.0", "id": 1, "result": {}});
        assert_eq!(d(&response, &no_exec), None);
    }

    #[test]
    fn protocol_errors() {
        assert_eq!(call("ping", json!({}))["result"], json!({}));
        assert_eq!(call("resources/list", json!({}))["error"]["code"], -32601);
        assert_eq!(call("tools/call", json!({}))["error"]["code"], -32602);
        assert_eq!(call("tools/call", json!({"name": "rm_rf"}))["error"]["code"], -32602);
        assert_eq!(call("tools/call", json!({"name": "build", "arguments": 3}))["error"]["code"], -32602);
        assert_eq!(d(&json!([1]), &no_exec).unwrap()["error"]["code"], -32600);
        let r = call("tools/call", json!({"name": "logcat", "arguments": {"level": "E"}}));
        assert_eq!(r["result"]["isError"], true);
        assert!(r["result"]["content"][0]["text"].as_str().unwrap().contains("package"));
    }

    #[test]
    fn tool_results_carry_text_and_structure() {
        let msg = json!({"jsonrpc": "2.0", "id": "a", "method": "tools/call",
            "params": {"name": "diagnostics", "arguments": {"max": 999}}});
        let exec = |c: Call| -> Outcome {
            let Call::Diagnostics { max } = c else { panic!() };
            Ok(Done { value: json!({"max": max}), ..Default::default() })
        };
        let r = d(&msg, &exec).unwrap();
        assert_eq!(r["id"], "a");
        assert_eq!(r["result"]["structuredContent"], json!({"max": 50}));
        assert_eq!(r["result"]["content"], json!([{"type": "text", "text": r#"{"max":50}"#}]));
        assert_eq!(r["result"]["isError"], false);

        let failing = |_: Call| -> Outcome { Err(anyhow::anyhow!("no online device")) };
        let r = d(&msg, &failing).unwrap();
        assert_eq!(r["result"]["isError"], true);
        assert_eq!(r["result"]["content"][0]["text"], "no online device");
    }

    #[test]
    fn screenshot_is_image_content_and_never_logged() {
        let args = Map::new();
        let exec = |_: Call| -> Outcome {
            Ok(Done { value: json!({"path": "/s.jpg"}), command: Some("adb screencap".into()), image: Some(b"\xff\xd8jpeg".to_vec()), failed: false })
        };
        let (r, rec) = call_tool("screenshot", &args, Allow::default(), false, &exec).unwrap();
        assert_eq!(r["content"][0], json!({"type": "image", "data": base64(b"\xff\xd8jpeg"), "mimeType": "image/jpeg"}));
        assert_eq!(r["content"][1]["type"], "text");
        assert!(!r["content"][1]["text"].as_str().unwrap().contains(&base64(b"\xff\xd8jpeg")));
        assert_eq!(rec, json!({"tool": "screenshot", "args": {}, "command": "adb screencap", "ok": true, "error": null}));
    }

    #[test]
    fn refusals_are_results_and_logged() {
        let args = json!({"x": 1, "y": 2});
        let (r, rec) = call_tool("tap", args.as_object().unwrap(), Allow::default(), true, &no_exec).unwrap();
        assert_eq!(r["isError"], true);
        assert!(r["content"][0]["text"].as_str().unwrap().contains("--allow-device-input"));
        assert_eq!((rec["ok"].as_bool(), rec["command"].is_null(), rec["args"]["x"].as_u64()), (Some(false), true, Some(1)));
        // A failed build is a result, not a protocol error, and logs ok: false with its command.
        let exec = |_: Call| -> Outcome { Ok(Done { value: json!({}), failed: true, command: Some("gradlew".into()), image: None }) };
        let (r, rec) = call_tool("build", &Map::new(), Allow::default(), true, &exec).unwrap();
        assert_eq!((r["isError"].as_bool(), rec["ok"].as_bool(), rec["command"].as_str()), (Some(true), Some(false), Some("gradlew")));
        assert!(call_tool("nope", &Map::new(), ALL, true, &no_exec).is_none());
    }

    #[test]
    fn failed_commands_are_logged() {
        use anyhow::Context;
        let exec = |_: Call| -> Outcome { Err(anyhow::anyhow!("device offline")).context(Ran("adb -s e input tap 1 2".into())) };
        let args = json!({"x": 1, "y": 2});
        let (r, rec) = call_tool("tap", args.as_object().unwrap(), ALL, true, &exec).unwrap();
        assert_eq!(r["content"][0]["text"], "`adb -s e input tap 1 2` failed: device offline");
        assert_eq!((rec["command"].as_str(), rec["ok"].as_bool()), (Some("adb -s e input tap 1 2"), Some(false)));
    }

    #[test]
    fn command_log_appends_lines() {
        let root = std::env::temp_dir().join(format!("kiln-mcp-log-{}", std::process::id()));
        append_log(&root, json!({"tool": "a"})).unwrap();
        append_log(&root, json!({"tool": "b"})).unwrap();
        let text = fs::read_to_string(root.join(".kiln/command-log.jsonl")).unwrap();
        let recs: Vec<Value> = text.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!((recs[0]["tool"].as_str(), recs[1]["tool"].as_str()), (Some("a"), Some("b")));
        assert!(recs[0]["ts"].as_u64().unwrap() > 1_700_000_000_000);
        assert_eq!(fs::read_to_string(root.join(".kiln/.gitignore")).unwrap(), "*\n");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn base64_rfc4648_vectors() {
        let v = [("", ""), ("f", "Zg=="), ("fo", "Zm8="), ("foo", "Zm9v"), ("foob", "Zm9vYg=="), ("fooba", "Zm9vYmE="), ("foobar", "Zm9vYmFy")];
        for (i, o) in v {
            assert_eq!(base64(i.as_bytes()), o);
        }
        assert_eq!(base64(&[0xfb, 0xff]), "+/8=");
    }

    /// A project and Ctx in a temp dir; no SDK, JDK or device is ever used.
    fn temp_ctx(name: &str) -> Arc<Ctx> {
        let dir = std::env::temp_dir().join(format!("km-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("app")).unwrap();
        fs::write(dir.join("settings.gradle.kts"), "include(\":app\")\n").unwrap();
        fs::write(dir.join("app/build.gradle.kts"), "plugins { id(\"com.android.application\") }\n").unwrap();
        let root = dir.canonicalize().unwrap();
        let env = kiln_android::env::Env {
            sdk: root.join("no-sdk"),
            sdk_source: "test".into(),
            java_home: root.join("no-jdk"),
            java_version: 21,
            java_source: "test".into(),
            warnings: vec![],
            vars: vec![],
        };
        let sup = Arc::new(kiln_proc::Supervisor::open(root.join("ledger.json")).unwrap());
        Arc::new(Ctx { env, project: kiln_android::project::open(&root).unwrap(), sup, offline: false })
    }

    /// Without the app open_file and show_diff say they need it; with it they reach its `ui`,
    /// and every other tool still runs as before.
    #[test]
    fn ui_tools_need_the_app() {
        let ctx = temp_ctx("ui");
        let msg = |name: &str, args: Value| json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": name, "arguments": args}});
        let open = msg("open_file", json!({"path": "app/build.gradle.kts", "line": 1}));
        let diff = msg("show_diff", json!({"path": "app/build.gradle.kts", "new_text": "x\n"}));
        for m in [&open, &diff] {
            let r = handle_with(&ctx, Allow::default(), m).unwrap();
            assert_eq!(r["result"]["isError"], true);
            assert!(r["result"]["content"][0]["text"].as_str().unwrap().contains("needs the Rusty Studio app"), "{r}");
        }
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let s = seen.clone();
        let ui: Ui = Arc::new(move |c| {
            s.lock().unwrap().push(format!("{c:?}"));
            Ok(Done { value: json!({"shown": true}), ..Default::default() })
        });
        let r = handle_ui(&ctx, Allow::default(), &diff, &ui, None).unwrap();
        assert_eq!(r["result"]["structuredContent"], json!({"shown": true}));
        assert_eq!(handle_ui(&ctx, Allow::default(), &open, &ui, None).unwrap()["result"]["isError"], false);
        // get_trace is not the app's: exec answers (there are no traces here).
        let r = handle_ui(&ctx, Allow::default(), &msg("get_trace", json!({})), &ui, None).unwrap();
        assert_eq!(r["result"]["isError"], true);
        assert_eq!(seen.lock().unwrap().len(), 2);
        let _ = fs::remove_dir_all(&ctx.project.root);
    }

    /// A primary that serves `ctx` with `own` opt-ins, asks `approver`, and counts what reaches it.
    struct App {
        ctx: Arc<Ctx>,
        own: Allow,
        approver: Option<Approver>,
        seen: std::sync::Mutex<Vec<Value>>,
    }
    impl kiln_proc::instance::Handler for App {
        fn open(&self, _: &Path) -> Result<(), String> {
            Err("no".into())
        }
        fn mcp(&self, project: &Path, allow: &Value, msg: &Value) -> Result<Option<Value>, String> {
            self.seen.lock().unwrap().push(msg.clone());
            let ui: Ui = Arc::new(|_| Ok(Done { value: json!({"shown": true}), ..Default::default() }));
            handle_forwarded(&self.ctx, self.own, self.approver.as_ref(), project, allow, msg, &ui)
        }
    }

    #[test]
    fn forwarding_keeps_the_gates() {
        use kiln_proc::instance::{Instance, serve};
        let ctx = temp_ctx("fwd");
        let root = ctx.project.root.clone();
        let dir = root.join("i");
        let here = |m: &Value| Some(json!({"here": m["id"]}));
        let tap = |id: u32| json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": "tap", "arguments": {"x": 1, "y": 2}}});
        let text = |r: Option<Value>| r.unwrap()["result"]["content"][0]["text"].as_str().unwrap_or_default().to_string();

        // No app: in-process.
        let ping = json!({"jsonrpc": "2.0", "id": 1, "method": "ping"});
        assert_eq!(forward(&dir, &root, Allow::default(), None, &ping, &here), Some(json!({"here": 1})));

        let Instance::Primary(l) = Instance::acquire_in(&dir).unwrap() else { panic!() };
        let app = Arc::new(App { ctx: ctx.clone(), own: Allow::default(), approver: None, seen: Default::default() });
        let handler: Arc<dyn kiln_proc::instance::Handler> = app.clone();
        std::thread::spawn(move || serve(l, handler));

        assert_eq!(forward(&dir, &root, Allow::default(), None, &ping, &here), Some(json!({"jsonrpc": "2.0", "id": 1, "result": {}})));
        let note = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
        assert_eq!(forward(&dir, &root, Allow::default(), None, &note, &here), None);
        assert_eq!(app.seen.lock().unwrap().len(), 2);

        // Refused by the client's own flags: answered here, never sent.
        assert!(text(forward(&dir, &root, Allow::default(), None, &tap(2), &here)).contains("--allow-device-input"));
        assert_eq!(app.seen.lock().unwrap().len(), 2);
        // Allowed by the client, but the app does not allow it: the app refuses.
        let client = Allow { device_input: true, gradle_tasks: true, first_build: true, create_project: true };
        assert!(text(forward(&dir, &root, client, None, &tap(3), &here)).contains("--allow-device-input"));
        assert_eq!(app.seen.lock().unwrap().len(), 3);
        let log = fs::read_to_string(root.join(".kiln/command-log.jsonl")).unwrap();
        assert_eq!(log.lines().filter(|l| l.contains("\"tap\"")).count(), 2, "both refusals logged");

        // Another project: the app declines; a read runs here, a side effect is refused.
        let other = temp_ctx("fwd-other").project.root.clone();
        assert_eq!(forward(&dir, &other, Allow::default(), None, &ping, &here), Some(json!({"here": 1})));
        assert_eq!(app.seen.lock().unwrap().len(), 4);
        let refused = text(forward(&dir, &other, client, None, &tap(4), &here));
        assert!(refused.contains("tap was not run: Rusty Studio is running"), "{refused}");
        let log = fs::read_to_string(other.join(".kiln/command-log.jsonl")).unwrap();
        assert!(log.contains("\"approval\":\"declined\""), "{log}");
        assert_eq!(app.seen.lock().unwrap().len(), 5);
        let _ = fs::remove_dir_all(other);
        let _ = fs::remove_dir_all(root);
    }

    /// Over kiln.sock to an app with an approval card: the client's flags first, then the click;
    /// the decision and the client's name land in the command log. create_project is the probe
    /// because running it touches only a temp folder (never a device or Gradle).
    #[test]
    fn forwarded_calls_ask_the_app_user() {
        use kiln_proc::instance::{Instance, serve};
        let ctx = temp_ctx("fwd-ask");
        let root = ctx.project.root.clone();
        let dir = root.join("i");
        let answer = Arc::new(std::sync::Mutex::new(Answer::Deny));
        let asked = Arc::new(std::sync::Mutex::new(Vec::<Ask>::new()));
        let (a, q) = (answer.clone(), asked.clone());
        let approver = Approver::new(std::time::Duration::from_secs(5), move |ask, reply| {
            q.lock().unwrap().push(ask);
            let _ = reply.send(*a.lock().unwrap());
        });
        let Instance::Primary(l) = Instance::acquire_in(&dir).unwrap() else { panic!() };
        let app = Arc::new(App { ctx: ctx.clone(), own: Allow::default(), approver: Some(approver), seen: Default::default() });
        let handler: Arc<dyn kiln_proc::instance::Handler> = app.clone();
        std::thread::spawn(move || serve(l, handler));
        let here = |_: &Value| -> Option<Value> { panic!("must run in the app") };
        let target = root.join("made");
        let create = json!({"jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": {"name": "create_project",
            "arguments": {"template": "none", "name": "Made", "min_sdk": 24, "dir": target}}});
        let text = |r: Option<Value>| r.unwrap()["result"]["content"][0]["text"].as_str().unwrap_or_default().to_string();
        let all = Allow { device_input: true, gradle_tasks: true, first_build: true, create_project: true };

        // No client flag: refused by the client, never sent, nobody asked.
        let only_fb = Allow { first_build: true, ..Default::default() };
        assert!(text(forward(&dir, &root, only_fb, Some("cc"), &create, &here)).contains("--allow-create-project"));
        assert!(asked.lock().unwrap().is_empty() && app.seen.lock().unwrap().is_empty());
        // Client allows, user denies.
        assert!(text(forward(&dir, &root, all, Some("cc"), &create, &here)).contains("not approved in Rusty Studio"));
        assert!(!target.exists());
        // Read-only and the app's: open_file reaches the window's hook over the socket.
        let open = json!({"jsonrpc": "2.0", "id": 6, "method": "tools/call", "params": {"name": "open_file", "arguments": {"path": "settings.gradle.kts"}}});
        let r = forward(&dir, &root, Allow::default(), None, &open, &here).unwrap();
        assert_eq!(r["result"]["structuredContent"], json!({"shown": true}));
        // Client allows, user allows once: it runs (whatever create_project itself then says).
        *answer.lock().unwrap() = Answer::Once;
        assert!(!text(forward(&dir, &root, all, Some("cc"), &create, &here)).contains("not approved"));
        let ask = asked.lock().unwrap()[0].clone();
        assert_eq!((ask.tool.as_str(), ask.client.as_deref(), ask.first_build), ("create_project", Some("cc"), true));
        let log = fs::read_to_string(root.join(".kiln/command-log.jsonl")).unwrap();
        let recs: Vec<Value> = log.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        let decided: Vec<_> = recs.iter().filter_map(|r| Some((r["approval"].as_str()?, r["client"].as_str()?))).collect();
        assert_eq!(decided, [("denied", "cc"), ("once", "cc")]);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn http_side_asks_and_learns_the_client() {
        let ctx = temp_ctx("http-ask");
        let ui: Ui = Arc::new(|_| unreachable!());
        let approver = Approver::new(std::time::Duration::from_secs(5), |_, reply| _ = reply.send(Answer::Deny));
        let init = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"clientInfo": {"name": "claude-code"}}});
        handle_ui(&ctx, Allow::default(), &init, &ui, Some(&approver)).unwrap();
        let task = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "run_gradle_task", "arguments": {"task": "clean"}}});
        let r = handle_ui(&ctx, Allow::default(), &task, &ui, Some(&approver)).unwrap();
        assert!(r["result"]["content"][0]["text"].as_str().unwrap().contains("not approved in Rusty Studio"));
        let log = fs::read_to_string(ctx.project.root.join(".kiln/command-log.jsonl")).unwrap();
        assert!(log.contains(r#""approval":"denied""#) && log.contains(r#""client":"claude-code""#), "{log}");
        let _ = fs::remove_dir_all(&ctx.project.root);
    }

    #[test]
    fn allow_wire_form() {
        let a = Allow { device_input: true, gradle_tasks: false, first_build: true, create_project: false };
        assert_eq!(Allow::from_json(&a.to_json()), a);
        assert_eq!(Allow::from_json(&json!({"device_input": "yes", "gradle_tasks": 1})), Allow::default());
        assert_eq!(a.and(Allow { device_input: true, ..Default::default() }), Allow { device_input: true, ..Default::default() });
    }

    #[test]
    fn stdio_lines() {
        let input = b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n\n{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\nnot json\n";
        let mut out = Vec::new();
        serve_lines(&input[..], &mut out, &|m| d(m, &no_exec)).unwrap();
        let lines: Vec<Value> = String::from_utf8(out).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0], json!({"jsonrpc": "2.0", "id": 1, "result": {}}));
        assert_eq!(lines[1]["error"]["code"], -32700);
    }
}
