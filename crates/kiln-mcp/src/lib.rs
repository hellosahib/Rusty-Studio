//! Kiln's MCP server. JSON-RPC 2.0 over two transports:
//!
//! - stdio (`kiln mcp --project <path>`), for `claude mcp add`;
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
//! Safety: every tool carries readOnly/destructive/idempotent hints. Until Kiln can ask the user
//! per call, UI input and arbitrary Gradle tasks need an opt-in flag, and so does any
//! side-effecting call on a project Kiln never built (see [`Allow`], [`gate`]). Every call is
//! appended to `<root>/.kiln/command-log.jsonl`.

use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, Write};
use std::path::Path;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use kiln_android::Ctx;
use serde_json::{Map, Value, json};

mod http;
mod tools;
pub use http::{Handler, HttpServer, check_request, mcp_json_path, serve_http_with};
pub use tools::{
    Allow, BadCall, Call, DIAGNOSTICS_MAX, Done, LOGCAT_MAX_LINES, Outcome, Ran, TEST_FAILURES_MAX, TYPE_TEXT_MAX,
    UI_MAX_NODES, exec, gate, parse_call, tools,
};

pub const PROTOCOL_VERSION: &str = "2025-06-18";
/// Revisions we answer with as-is when the client asks for them.
pub const SUPPORTED_VERSIONS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];

/// Handle one JSON-RPC message with no opt-ins; None for notifications.
pub fn handle(ctx: &Ctx, msg: &Value) -> Option<Value> {
    handle_with(ctx, Allow::default(), msg)
}

/// Handle one JSON-RPC message. Every tools/call lands in `<root>/.kiln/command-log.jsonl`.
pub fn handle_with(ctx: &Ctx, allow: Allow, msg: &Value) -> Option<Value> {
    let root = &ctx.project.root;
    dispatch(msg, &|name, args| {
        let built = root.join(".kiln/last-build.json").exists();
        let (result, record) = call_tool(name, args, allow, built, &|c| exec(ctx, c))?;
        // A log we cannot write never fails the call; stderr is free in both transports.
        if let Err(e) = append_log(root, record) {
            eprintln!("kiln mcp: command log: {e}");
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
    let call = match parse_call(name, args) {
        Err(BadCall::UnknownTool) => return None,
        Err(BadCall::Args(m)) => Err(m),
        Ok(c) => gate(name, allow, built).map(|()| c),
    };
    let ran = call.map_err(|m| (m, None)).and_then(|c| {
        exec(c).map_err(|e| (format!("{e:#}"), e.downcast_ref::<Ran>().map(|r| r.0.clone())))
    });
    let (result, command, ok, err) = match ran {
        Ok(d) => (tool_result(&d), d.command, !d.failed, None),
        Err((m, command)) => (text_error(&m), command, false, Some(m)),
    };
    let record = json!({"tool": name, "args": args, "command": command, "ok": ok, "error": err});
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
                "serverInfo": {"name": "kiln", "version": env!("CARGO_PKG_VERSION")},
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

    const ALL: Allow = Allow { device_input: true, gradle_tasks: true, first_build: true };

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
        assert_eq!(r["result"]["serverInfo"]["name"], "kiln");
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
