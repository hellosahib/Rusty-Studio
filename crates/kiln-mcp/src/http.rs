//! Loopback HTTP transport. A strict, minimal HTTP/1.1 reader on std's TcpListener rather than
//! a server crate: one POST shape is all MCP needs, and the Origin/Host/token checks stay in plain
//! view (decisions.md D6). One thread per connection, `Connection: close`, since a build call can
//! hold its connection for minutes.

use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::Context;
use kiln_android::Ctx;
use serde_json::{Value, json};

const MAX_HEAD: usize = 16 * 1024;
const MAX_HEADERS: usize = 64;
const MAX_BODY: usize = 4 * 1024 * 1024;
const IO_TIMEOUT: Duration = Duration::from_secs(10);

/// One JSON-RPC message in, the reply out (None for notifications).
pub type Handler = Arc<dyn Fn(&Value) -> Option<Value> + Send + Sync>;

pub struct HttpServer {
    pub addr: SocketAddr,
    pub token: String,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    mcp_json: Option<PathBuf>,
}

impl HttpServer {
    /// Bind 127.0.0.1:0, write mcp.json, serve on a background thread, with no opt-ins.
    pub fn start(ctx: Arc<Ctx>) -> anyhow::Result<Self> {
        Self::start_with(ctx, crate::Allow::default())
    }

    pub fn start_with(ctx: Arc<Ctx>, allow: crate::Allow) -> anyhow::Result<Self> {
        Self::start_handler(Arc::new(move |m| crate::handle_with(&ctx, allow, m)))
    }

    /// The app's server: `ui` runs open_file and show_diff in its window, and `approver` asks
    /// the user about the calls `allow` doesn't cover.
    pub fn start_with_ui(ctx: Arc<Ctx>, allow: crate::Allow, ui: crate::Ui, approver: Arc<crate::Approver>) -> anyhow::Result<Self> {
        Self::start_handler(Arc::new(move |m| crate::handle_ui(&ctx, allow, m, &ui, Some(&approver))))
    }

    fn start_handler(handler: Handler) -> anyhow::Result<Self> {
        let path = mcp_json_path();
        if let Some(pid) = live_owner(&path) {
            anyhow::bail!("another Rusty Studio MCP server (pid {pid}) owns {}", path.display());
        }
        let mut server = serve_http_with(handler)?;
        let pid = std::process::id();
        let info = json!({
            "port": server.addr.port(),
            "token": server.token,
            "pid": pid,
            "start_time": kiln_proc::start_time(pid).unwrap_or(0),
        });
        if let Err(e) = write_private(&path, info.to_string().as_bytes()) {
            server.stop();
            return Err(e).with_context(|| format!("writing {}", path.display()));
        }
        server.mcp_json = Some(path);
        Ok(server)
    }

    /// Stop serving and delete mcp.json.
    pub fn stop(mut self) {
        self.stop_mut();
    }

    fn stop_mut(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(self.addr); // wake accept()
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        if let Some(p) = self.mcp_json.take() {
            let _ = fs::remove_file(p);
        }
    }
}

/// Serve `handler` on 127.0.0.1 at a random port with a fresh token; no mcp.json. The app and
/// tests use this directly; [`HttpServer::start`] wraps it.
pub fn serve_http_with(handler: Handler) -> anyhow::Result<HttpServer> {
    let token = new_token()?;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let addr = listener.local_addr()?;
    let stop = Arc::new(AtomicBool::new(false));
    let thread = {
        let (stop, token) = (stop.clone(), token.clone());
        std::thread::Builder::new().name("kiln-mcp-http".into()).spawn(move || {
            for conn in listener.incoming() {
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(conn) = conn else { continue };
                let (handler, token) = (handler.clone(), token.clone());
                let _ = std::thread::Builder::new()
                    .name("kiln-mcp-conn".into())
                    .spawn(move || serve_conn(conn, addr.port(), &token, &*handler));
            }
        })?
    };
    Ok(HttpServer { addr, token, stop, thread: Some(thread), mcp_json: None })
}

/// `$HOME/Library/Application Support/Kiln/mcp.json`.
pub fn mcp_json_path() -> PathBuf {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    home.join("Library/Application Support/Kiln/mcp.json")
}

/// The pid in an existing mcp.json, when that pid is still alive with the recorded start time.
fn live_owner(path: &Path) -> Option<u32> {
    let v: Value = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
    let pid = u32::try_from(v["pid"].as_u64()?).ok()?;
    let started = v["start_time"].as_u64()?;
    (pid != std::process::id() && kiln_proc::start_time(pid) == Some(started)).then_some(pid)
}

/// Write `bytes` to a fresh 0600 file. `mode` only applies on creation, so any old file goes
/// first and `create_new` refuses a file someone slipped in between.
fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    match fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    OpenOptions::new().write(true).create_new(true).mode(0o600).open(path)?.write_all(bytes)
}

fn new_token() -> io::Result<String> {
    let mut bytes = [0u8; 32];
    fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// Origin and Host validation, separated for tests: Ok when there is no Origin header and the
/// Host is exactly `127.0.0.1:<port>` and the bearer token matches.
pub fn check_request(
    origin: Option<&str>,
    host: Option<&str>,
    authorization: Option<&str>,
    port: u16,
    token: &str,
) -> Result<(), u16> {
    if origin.is_some() || host != Some(format!("127.0.0.1:{port}").as_str()) {
        return Err(403);
    }
    let presented = authorization
        .and_then(|a| a.split_once(' '))
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
        .map(|(_, t)| t.trim());
    match presented {
        Some(t) if !token.is_empty() && same(t.as_bytes(), token.as_bytes()) => Ok(()),
        _ => Err(401),
    }
}

/// Constant-time for equal lengths.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn serve_conn(conn: TcpStream, port: u16, token: &str, handler: &(dyn Fn(&Value) -> Option<Value> + Send + Sync)) {
    let _ = conn.set_read_timeout(Some(IO_TIMEOUT));
    let _ = conn.set_write_timeout(Some(IO_TIMEOUT));
    let mut reader = BufReader::new(&conn);
    let (status, body) = respond(&mut reader, port, token, handler);
    let _ = write_response(&mut &conn, status, &body);
}

struct Head {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
}

impl Head {
    fn get(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str())
    }
}

/// Read and answer one request: (status, JSON body or empty).
fn respond(r: &mut impl BufRead, port: u16, token: &str, handler: &dyn Fn(&Value) -> Option<Value>) -> (u16, Vec<u8>) {
    let head = match read_head(r) {
        Ok(h) => h,
        Err(code) => return (code, vec![]),
    };
    if let Err(code) = check_request(head.get("origin"), head.get("host"), head.get("authorization"), port, token) {
        return (code, vec![]);
    }
    if head.path != "/" && head.path != "/mcp" {
        return (404, vec![]);
    }
    if head.method != "POST" {
        return (405, vec![]);
    }
    if head.get("transfer-encoding").is_some() {
        return (501, vec![]);
    }
    let is_json = head.get("content-type").is_some_and(|c| c.to_ascii_lowercase().starts_with("application/json"));
    if !is_json {
        return (415, vec![]);
    }
    let Some(len) = head.get("content-length") else { return (411, vec![]) };
    let len = match len.parse::<usize>() {
        Ok(n) if len.bytes().all(|b| b.is_ascii_digit()) => n,
        _ => return (400, vec![]),
    };
    if len > MAX_BODY {
        return (413, vec![]);
    }
    let mut body = vec![0; len];
    if r.read_exact(&mut body).is_err() {
        return (400, vec![]);
    }
    match serde_json::from_slice::<Value>(&body) {
        Err(_) => (400, crate::parse_error().to_string().into_bytes()),
        Ok(msg) => match handler(&msg) {
            Some(reply) => (200, reply.to_string().into_bytes()),
            None => (202, vec![]),
        },
    }
}

fn read_head(r: &mut impl BufRead) -> Result<Head, u16> {
    let mut budget = MAX_HEAD;
    let request_line = read_line(r, &mut budget)?;
    let mut parts = request_line.split(' ');
    let (Some(method), Some(path), Some("HTTP/1.1"), None) = (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(400);
    };
    let mut headers: Vec<(String, String)> = Vec::new();
    loop {
        let line = read_line(r, &mut budget)?;
        if line.is_empty() {
            break;
        }
        // Obsolete line folding, a name with spaces, or no colon: reject rather than guess.
        let Some((name, value)) = line.split_once(':') else { return Err(400) };
        if headers.len() == MAX_HEADERS || name.is_empty() || name.contains(|c: char| c.is_ascii_whitespace()) {
            return Err(400);
        }
        let name = name.to_ascii_lowercase();
        // Two values for a header we decide on would let a proxy and us disagree.
        let unique = ["host", "origin", "authorization", "content-length", "content-type", "transfer-encoding"];
        if unique.contains(&name.as_str()) && headers.iter().any(|(n, _)| *n == name) {
            return Err(400);
        }
        headers.push((name, value.trim().to_string()));
    }
    Ok(Head { method: method.to_string(), path: path.to_string(), headers })
}

/// One CRLF- (or LF-) terminated line, charged against the header budget.
fn read_line(r: &mut impl BufRead, budget: &mut usize) -> Result<String, u16> {
    let mut buf = Vec::new();
    let n = r.take(*budget as u64).read_until(b'\n', &mut buf).map_err(|_| 400u16)?;
    if !buf.ends_with(b"\n") {
        return Err(if n == *budget { 431 } else { 400 });
    }
    *budget -= n;
    buf.pop();
    if buf.ends_with(b"\r") {
        buf.pop();
    }
    String::from_utf8(buf).map_err(|_| 400)
}

fn write_response(w: &mut impl Write, status: u16, body: &[u8]) -> io::Result<()> {
    let reason = match status {
        200 => "OK",
        202 => "Accepted",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        411 => "Length Required",
        413 => "Content Too Large",
        415 => "Unsupported Media Type",
        431 => "Request Header Fields Too Large",
        _ => "Not Implemented",
    };
    let mut head = format!("HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n", body.len());
    if !body.is_empty() {
        head.push_str("Content-Type: application/json\r\n");
    }
    match status {
        401 => head.push_str("WWW-Authenticate: Bearer\r\n"),
        405 => head.push_str("Allow: POST\r\n"),
        _ => {}
    }
    head.push_str("\r\n");
    w.write_all(head.as_bytes())?;
    w.write_all(body)?;
    w.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "abc123";
    const OK_AUTH: Option<&str> = Some("Bearer abc123");

    #[test]
    fn check_request_matrix() {
        let host = Some("127.0.0.1:4000");
        assert_eq!(check_request(None, host, OK_AUTH, 4000, TOKEN), Ok(()));
        assert_eq!(check_request(None, host, Some("bearer abc123"), 4000, TOKEN), Ok(()));
        // Any Origin is rejected, even a local one, even with a good token.
        assert_eq!(check_request(Some("http://127.0.0.1:4000"), host, OK_AUTH, 4000, TOKEN), Err(403));
        assert_eq!(check_request(Some("null"), host, OK_AUTH, 4000, TOKEN), Err(403));
        // Host must be exactly 127.0.0.1:<port>.
        for bad in [None, Some("localhost:4000"), Some("127.0.0.1"), Some("127.0.0.1:4001"), Some("[::1]:4000"), Some("evil.com")] {
            assert_eq!(check_request(None, bad, OK_AUTH, 4000, TOKEN), Err(403), "{bad:?}");
        }
        for bad in [None, Some(""), Some("Bearer"), Some("Bearer "), Some("Bearer abc124"), Some("Bearer abc1234"), Some("Basic abc123"), Some("abc123")] {
            assert_eq!(check_request(None, host, bad, 4000, TOKEN), Err(401), "{bad:?}");
        }
        assert_eq!(check_request(None, host, Some("Bearer "), 4000, ""), Err(401));
    }

    fn echo(m: &Value) -> Option<Value> {
        m.get("id").map(|id| json!({"id": id}))
    }

    fn raw(req: &str) -> (u16, String) {
        let (status, body) = respond(&mut req.as_bytes(), 4000, TOKEN, &echo);
        (status, String::from_utf8(body).unwrap())
    }

    fn post(extra: &str, body: &str) -> String {
        format!(
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:4000\r\nAuthorization: Bearer abc123\r\nContent-Type: application/json\r\n{extra}Content-Length: {}\r\n\r\n{body}",
            body.len()
        )
    }

    #[test]
    fn http_parsing_and_routing() {
        assert_eq!(raw(&post("", r#"{"id":1}"#)), (200, r#"{"id":1}"#.into()));
        assert_eq!(raw(&post("", r#"{"method":"n"}"#)).0, 202);
        assert_eq!(raw(&post("", "{oops")).0, 400);
        assert_eq!(raw(&post("Origin: http://127.0.0.1:4000\r\n", "{}")).0, 403);
        assert_eq!(raw(&post("Host: 127.0.0.1:4000\r\n", "{}")).0, 400); // duplicate Host
        assert_eq!(raw(&post("Transfer-Encoding: chunked\r\n", "{}")).0, 501);
        assert_eq!(raw(&post(" folded\r\n", "{}")).0, 400);
        assert_eq!(raw("GET /mcp HTTP/1.1\r\nHost: 127.0.0.1:4000\r\nAuthorization: Bearer abc123\r\n\r\n").0, 405);
        assert_eq!(raw("GET /mcp HTTP/1.1\r\nHost: 127.0.0.1:4000\r\n\r\n").0, 401);
        assert_eq!(raw("POST /x HTTP/1.1\r\nHost: 127.0.0.1:4000\r\nAuthorization: Bearer abc123\r\n\r\n").0, 404);
        assert_eq!(raw("POST / HTTP/1.1\r\nHost: 127.0.0.1:4000\r\nAuthorization: Bearer abc123\r\nContent-Type: application/json\r\n\r\n").0, 411);
        assert_eq!(raw("POST / HTTP/1.0\r\n\r\n").0, 400);
        assert_eq!(raw("POST / HTTP/1.1\r\nHost: 127.0.0.1:4000").0, 400); // truncated
        let huge = format!("POST / HTTP/1.1\r\nX: {}\r\n\r\n", "a".repeat(MAX_HEAD));
        assert_eq!(raw(&huge).0, 431);
        let big = "POST / HTTP/1.1\r\nHost: 127.0.0.1:4000\r\nAuthorization: Bearer abc123\r\nContent-Type: application/json\r\nContent-Length: 99999999\r\n\r\n";
        assert_eq!(raw(big).0, 413);
        let plain = post("", "{}").replace("application/json", "text/plain");
        assert_eq!(raw(&plain).0, 415);
    }

    #[test]
    fn http_server_over_a_socket() {
        let server = serve_http_with(Arc::new(echo)).unwrap();
        assert_eq!(server.token.len(), 64);
        let port = server.addr.port();
        let send = |req: String| {
            let mut s = TcpStream::connect(server.addr).unwrap();
            s.write_all(req.as_bytes()).unwrap();
            let mut out = String::new();
            s.read_to_string(&mut out).unwrap();
            out
        };
        let body = r#"{"jsonrpc":"2.0","id":3,"method":"ping"}"#;
        let ok = send(format!(
            "POST / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            server.token,
            body.len()
        ));
        assert!(ok.starts_with("HTTP/1.1 200 OK\r\n"), "{ok}");
        assert!(ok.contains("Content-Type: application/json\r\n"));
        assert!(ok.ends_with(r#"{"id":3}"#));
        let unauth = send(format!("POST / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"));
        assert!(unauth.starts_with("HTTP/1.1 401 "), "{unauth}");
        let addr = server.addr;
        server.stop();
        assert!(TcpStream::connect(addr).is_err());
    }

    #[test]
    fn private_file_is_0600_and_replaced() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("kiln-mcp-test-{}", std::process::id()));
        let path = dir.join("sub/mcp.json");
        write_private(&path, b"old").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        write_private(&path, b"new").unwrap();
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(fs::read(&path).unwrap(), b"new");
        fs::remove_dir_all(dir).unwrap();
    }
}
