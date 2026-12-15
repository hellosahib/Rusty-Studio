//! A scripted LSP server (spec M1 "scripted LSP") for tests and `rusty lsp check --fake`.
//!
//! Script (JSON):
//! ```json
//! {"echo": true, "steps": [
//!   {"on": "initialize", "reply": {"capabilities": {"textDocumentSync": 2}}},
//!   {"on": "textDocument/didOpen", "notify": [{"method": "textDocument/publishDiagnostics", "params": {}}]},
//!   {"on": "textDocument/hover", "hold": "textDocument/completion", "reply": {"contents": "x"}},
//!   {"on": "textDocument/definition", "stall": true},
//!   {"on": "textDocument/references", "exit": 3}
//! ]}
//! ```
//! Each incoming message uses the first unused step whose `on` matches its method. A step may
//! send `notify` notifications and `request` server requests (ids "fake-1", …) before its
//! `reply` or `error`; `hold` delays the reply until a message of that method has been handled
//! (out-of-order replies); `stall` never replies, except RequestCancelled after
//! `$/cancelRequest`; `exit` exits at once (a crash mid-request). Unscripted requests get a null
//! result. Replies to server requests come back as `fake/response` notifications, cancels as
//! `fake/cancelled`, and with `echo` every client notification as `fake/received`. Everything
//! one incoming message causes is written in a single write (coalesced frames).

use std::io::{Read, Write};

use serde_json::{Value, json};

use crate::rpc;

pub fn main(mut args: impl Iterator<Item = String>) -> i32 {
    let Some(path) = args.next() else {
        eprintln!("usage: kiln-fake-lsp <script.json>");
        return 2;
    };
    let script = match std::fs::read(&path).map(|b| serde_json::from_slice::<Value>(&b)) {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => {
            eprintln!("fake-lsp: {path}: {e}");
            return 2;
        }
        Err(e) => {
            eprintln!("fake-lsp: {path}: {e}");
            return 2;
        }
    };
    serve(&script, std::io::stdin().lock(), std::io::stdout().lock())
}

/// Serve `script` until `exit`, a scripted crash, or EOF. Returns the exit code.
pub fn serve(script: &Value, input: impl Read, mut output: impl Write) -> i32 {
    let echo = script["echo"].as_bool().unwrap_or(false);
    let mut steps: Vec<Option<&Value>> =
        script["steps"].as_array().map_or(Vec::new(), |s| s.iter().map(Some).collect());
    let mut held: Vec<(String, Value)> = Vec::new(); // (method that releases it, reply)
    let mut stalled: Vec<Value> = Vec::new();
    let mut server_ids = 0;
    let mut code = None;
    let _ = rpc::read_loop(input, |msg| {
        let mut out: Vec<Value> = Vec::new();
        match rpc::classify(&msg) {
            rpc::Msg::Response { .. } => out.push(rpc::notification("fake/response", msg.clone())),
            rpc::Msg::Notification { method: "exit", .. } => code = Some(0),
            rpc::Msg::Notification { method: "$/cancelRequest", params } => {
                let id = &params["id"];
                if let Some(i) = stalled.iter().position(|s| s == id) {
                    let id = stalled.remove(i);
                    out.push(rpc::error_response(&id, rpc::REQUEST_CANCELLED, "cancelled"));
                }
                out.push(rpc::notification("fake/cancelled", params.clone()));
            }
            rpc::Msg::Request { .. } | rpc::Msg::Notification { .. } => {
                let method = msg["method"].as_str().unwrap_or("");
                let id = msg.get("id");
                if echo && id.is_none() {
                    out.push(rpc::notification("fake/received", msg.clone()));
                }
                let step = steps
                    .iter_mut()
                    .find(|s| s.is_some_and(|s| s["on"] == method))
                    .and_then(Option::take);
                if let Some(step) = step {
                    if let Some(c) = step["exit"].as_i64() {
                        code = Some(c as i32);
                        return false;
                    }
                    for n in step["notify"].as_array().into_iter().flatten() {
                        out.push(rpc::notification(n["method"].as_str().unwrap_or(""), n["params"].clone()));
                    }
                    for r in step["request"].as_array().into_iter().flatten() {
                        server_ids += 1;
                        out.push(rpc::request(
                            format!("fake-{server_ids}"),
                            r["method"].as_str().unwrap_or(""),
                            r["params"].clone(),
                        ));
                    }
                }
                if let Some(id) = id {
                    let step = step.unwrap_or(&Value::Null);
                    let reply = match &step["error"] {
                        Value::Null => rpc::response(id, step["reply"].clone()),
                        e => rpc::error_response(
                            id,
                            e["code"].as_i64().unwrap_or(-32603),
                            e["message"].as_str().unwrap_or(""),
                        ),
                    };
                    if step["stall"].as_bool() == Some(true) {
                        stalled.push(id.clone());
                    } else if let Some(m) = step["hold"].as_str() {
                        held.push((m.to_string(), reply));
                    } else {
                        out.push(reply);
                    }
                }
                // Replies held for this method go out right after its own.
                let (ready, rest): (Vec<_>, Vec<_>) = held.drain(..).partition(|(m, _)| m == method);
                held = rest;
                out.extend(ready.into_iter().map(|(_, r)| r));
            }
            rpc::Msg::Invalid => {}
        }
        let bytes: Vec<u8> = out.iter().flat_map(rpc::frame).collect();
        if !bytes.is_empty() && output.write_all(&bytes).and_then(|_| output.flush()).is_err() {
            code = Some(1);
        }
        code.is_none()
    });
    code.unwrap_or(0)
}

/// The script `rusty lsp check --fake` and the tests run: every feature the client uses.
pub fn demo_script() -> Value {
    let range = json!({"start": {"line": 0, "character": 4}, "end": {"line": 0, "character": 9}});
    json!({"echo": true, "steps": [
        {"on": "initialize", "reply": {"capabilities": {
            "textDocumentSync": {"openClose": true, "change": 2, "save": true},
            "hoverProvider": true, "completionProvider": {}, "definitionProvider": true},
            "serverInfo": {"name": "kiln-fake-lsp"}}},
        {"on": "initialized",
         "request": [
            {"method": "workspace/configuration", "params": {"items": [{"section": "fake.answer"}, {"section": "missing"}]}},
            {"method": "client/registerCapability", "params": {"registrations": []}},
            {"method": "window/workDoneProgress/create", "params": {"token": "import"}},
            {"method": "fake/unknownRequest", "params": {}}],
         "notify": [
            {"method": "$/progress", "params": {"token": "import", "value": {"kind": "begin", "title": "Importing"}}},
            {"method": "window/logMessage", "params": {"type": 3, "message": "fake server ready"}},
            {"method": "$/progress", "params": {"token": "import", "value": {"kind": "end"}}}]},
        {"on": "textDocument/didOpen", "notify": [{"method": "textDocument/publishDiagnostics", "params": {
            "uri": "file:///fake/Main.kt", "version": 1,
            "diagnostics": [{"range": range, "severity": 1, "message": "Unresolved reference: greet", "source": "fake", "code": "UNRESOLVED"}]}}]},
        {"on": "textDocument/didChange", "notify": [{"method": "textDocument/publishDiagnostics", "params": {
            "uri": "file:///fake/Main.kt", "version": 2, "diagnostics": []}}]},
        {"on": "textDocument/hover", "hold": "textDocument/completion",
         "reply": {"contents": {"kind": "markdown", "value": "```kotlin\nfun greet(): String\n```"}}},
        {"on": "textDocument/completion", "reply": {"isIncomplete": false, "items": [
            {"label": "greet", "kind": 3, "detail": "fun greet(): String", "insertText": "greet()"}]}},
        {"on": "textDocument/definition", "reply": [{"uri": "file:///fake/Greeter.kt", "range": range}]},
        {"on": "textDocument/definition", "stall": true},
        {"on": "shutdown", "reply": null}
    ]})
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(script: Value, msgs: &[Value]) -> (i32, Vec<Value>) {
        let input: Vec<u8> = msgs.iter().flat_map(rpc::frame).collect();
        let mut out = Vec::new();
        let code = serve(&script, &input[..], &mut out);
        let mut got = Vec::new();
        rpc::read_loop(&out[..], |v| {
            got.push(v);
            true
        })
        .unwrap();
        (code, got)
    }

    #[test]
    fn holds_stalls_and_exits() {
        let script = json!({"steps": [
            {"on": "a", "hold": "b", "reply": "A"},
            {"on": "b", "reply": "B"},
            {"on": "c", "stall": true},
            {"on": "d", "exit": 7}]});
        let (code, got) = run(script, &[
            rpc::request(1, "a", Value::Null),
            rpc::request(2, "b", Value::Null),
            rpc::request(3, "c", Value::Null),
            rpc::notification("$/cancelRequest", json!({"id": 3})),
            rpc::request(4, "unscripted", Value::Null),
            rpc::request(5, "d", Value::Null),
            rpc::request(6, "never", Value::Null),
        ]);
        assert_eq!(code, 7);
        let ids: Vec<_> = got.iter().map(|m| m["id"].clone()).collect();
        assert_eq!(ids, [json!(2), json!(1), json!(3), Value::Null, json!(4)]);
        assert_eq!(got[2]["error"]["code"], rpc::REQUEST_CANCELLED);
        assert_eq!(got[3]["method"], "fake/cancelled");
        assert_eq!(got[4]["result"], Value::Null);
    }
}
