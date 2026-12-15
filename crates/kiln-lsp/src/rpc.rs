//! LSP base protocol: `Content-Length` framed JSON-RPC 2.0.

use std::io::{self, Read, Write};

use serde_json::{Value, json};

/// Splits a byte stream into message bodies, however the reads were cut.
#[derive(Default)]
pub struct Framer {
    buf: Vec<u8>,
}

impl Framer {
    pub fn push(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    /// The next complete body, None until one has fully arrived. A header block without a
    /// usable `Content-Length` is an error: the stream can't be resynchronised after it.
    pub fn next_body(&mut self) -> io::Result<Option<Vec<u8>>> {
        let Some(end) = self.buf.windows(4).position(|w| w == b"\r\n\r\n") else {
            return Ok(None);
        };
        let headers = String::from_utf8_lossy(&self.buf[..end]);
        let len = headers
            .split("\r\n")
            .filter_map(|l| l.split_once(':'))
            .find(|(k, _)| k.trim().eq_ignore_ascii_case("content-length"))
            .and_then(|(_, v)| v.trim().parse::<usize>().ok())
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, format!("bad LSP header: {headers:?}"))
            })?;
        let start = end + 4;
        if self.buf.len() < start + len {
            return Ok(None);
        }
        let body = self.buf[start..start + len].to_vec();
        self.buf.drain(..start + len);
        Ok(Some(body))
    }
}

/// Header and body in one buffer, so one write puts a whole message on the pipe.
pub fn frame(msg: &Value) -> Vec<u8> {
    let body = msg.to_string();
    trace('>', &body);
    let mut out = format!("Content-Length: {}\r\n\r\n", body.len()).into_bytes();
    out.extend_from_slice(body.as_bytes());
    out
}

/// Read messages from `r` until EOF, a read error, a framing error, or `on_msg` returns false;
/// bodies that are not JSON are skipped.
pub fn read_loop(mut r: impl Read, mut on_msg: impl FnMut(Value) -> bool) -> io::Result<()> {
    let mut framer = Framer::default();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = match r.read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        framer.push(&buf[..n]);
        while let Some(body) = framer.next_body()? {
            trace('<', &String::from_utf8_lossy(&body));
            if let Ok(v) = serde_json::from_slice(&body)
                && !on_msg(v)
            {
                return Ok(());
            }
        }
    }
}

/// Opt-in wire trace for debugging a server: with `KILN_LSP_TRACE=<file>` set, every message
/// sent (`>`) and received (`<`) is appended to that file, one per line. It holds source text, so
/// it is never on by default.
fn trace(dir: char, body: &str) {
    if let Some(path) = std::env::var_os("KILN_LSP_TRACE") {
        let line = format!("{dir} {body}\n");
        let _ = std::fs::OpenOptions::new().create(true).append(true).open(path).and_then(|mut f| f.write_all(line.as_bytes()));
    }
}

pub fn write(w: &mut impl Write, msg: &Value) -> io::Result<()> {
    w.write_all(&frame(msg))?;
    w.flush()
}

/// What a decoded message is.
pub enum Msg<'a> {
    Request { id: &'a Value, method: &'a str, params: &'a Value },
    Notification { method: &'a str, params: &'a Value },
    Response { id: &'a Value, result: Result<&'a Value, &'a Value> },
    Invalid,
}

pub fn classify(v: &Value) -> Msg<'_> {
    static NULL: Value = Value::Null;
    let params = v.get("params").unwrap_or(&NULL);
    match (v.get("id"), v.get("method").and_then(Value::as_str)) {
        (Some(id), Some(method)) => Msg::Request { id, method, params },
        (None, Some(method)) => Msg::Notification { method, params },
        (Some(id), None) => Msg::Response {
            id,
            result: match v.get("error") {
                Some(e) => Err(e),
                None => Ok(v.get("result").unwrap_or(&NULL)),
            },
        },
        (None, None) => Msg::Invalid,
    }
}

pub fn request(id: impl Into<Value>, method: &str, params: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id.into(), "method": method, "params": params})
}

pub fn notification(method: &str, params: Value) -> Value {
    json!({"jsonrpc": "2.0", "method": method, "params": params})
}

pub fn response(id: &Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

pub fn error_response(id: &Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

pub const METHOD_NOT_FOUND: i64 = -32601;
pub const REQUEST_CANCELLED: i64 = -32800;

#[cfg(test)]
mod tests {
    use super::*;

    fn bodies(chunks: &[&[u8]]) -> Vec<String> {
        let mut f = Framer::default();
        let mut out = Vec::new();
        for c in chunks {
            f.push(c);
            while let Some(b) = f.next_body().unwrap() {
                out.push(String::from_utf8(b).unwrap());
            }
        }
        out
    }

    #[test]
    fn split_reads() {
        let all = [frame(&json!({"a": "é"})), frame(&json!([1]))].concat();
        // One byte at a time, through the header, the separator and a multibyte char.
        let chunks: Vec<&[u8]> = all.chunks(1).collect();
        assert_eq!(bodies(&chunks), [r#"{"a":"é"}"#, "[1]"]);
        // Cut right after the header.
        let at = all.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
        assert_eq!(bodies(&[&all[..at], &all[at..]]), [r#"{"a":"é"}"#, "[1]"]);
    }

    #[test]
    fn coalesced_reads_and_headers() {
        let two = b"content-length: 2\r\nContent-Type: application/vscode-jsonrpc; charset=utf-8\r\n\r\n{}Content-Length:3\r\n\r\n[1]";
        assert_eq!(bodies(&[two]), ["{}", "[1]"]);
        let mut f = Framer::default();
        f.push(b"Content-Type: x\r\n\r\n{}");
        assert!(f.next_body().is_err());
    }

    #[test]
    fn classifies() {
        assert!(matches!(classify(&request(1, "m", Value::Null)), Msg::Request { method: "m", .. }));
        assert!(matches!(classify(&notification("n", json!({}))), Msg::Notification { method: "n", .. }));
        assert!(matches!(
            classify(&error_response(&json!("x"), 1, "no")),
            Msg::Response { result: Err(_), .. }
        ));
        assert!(matches!(classify(&json!({"id": 2})), Msg::Response { result: Ok(Value::Null), .. }));
    }
}
