//! Kiln's MCP server. JSON-RPC 2.0 over two transports:
//!
//! - stdio (`kiln mcp --project <path>`), for `claude mcp add`;
//! - Streamable HTTP on 127.0.0.1 at a random port, inside the app. Every request must carry
//!   `Authorization: Bearer <token>`; any request with an `Origin` header, or whose `Host` is not
//!   `127.0.0.1:<port>`, is rejected (403). The token and port go to
//!   `~/Library/Application Support/Kiln/mcp.json` (mode 0600), deleted on stop.
//!
//! Tools return parsed results and paths, never raw logs. Default caps: logcat ≤ 200 lines and
//! requires a package or tag filter; diagnostics ≤ 50, errors first. Device and app text is
//! untrusted, and the tool descriptions say so.

use std::net::SocketAddr;
use std::sync::Arc;

use kiln_android::Ctx;
use serde_json::Value;

pub const PROTOCOL_VERSION: &str = "2025-06-18";
pub const LOGCAT_MAX_LINES: usize = 200;
pub const DIAGNOSTICS_MAX: usize = 50;

/// The tools/list result.
pub fn tools() -> Value {
    todo!()
}

/// Handle one JSON-RPC message; None for notifications.
pub fn handle(_ctx: &Ctx, _msg: &Value) -> Option<Value> {
    todo!()
}

/// Serve newline-delimited JSON-RPC on stdin/stdout until EOF.
pub fn serve_stdio(_ctx: Arc<Ctx>) -> anyhow::Result<()> {
    todo!()
}

pub struct HttpServer {
    pub addr: SocketAddr,
    pub token: String,
}

impl HttpServer {
    /// Bind 127.0.0.1:0, write mcp.json, serve on a background thread.
    pub fn start(_ctx: Arc<Ctx>) -> anyhow::Result<Self> {
        todo!()
    }

    /// Stop serving and delete mcp.json.
    pub fn stop(self) {
        todo!()
    }
}

/// Origin and Host validation, separated for tests: Ok when there is no Origin header and the
/// Host is exactly `127.0.0.1:<port>` and the bearer token matches.
pub fn check_request(
    _origin: Option<&str>,
    _host: Option<&str>,
    _authorization: Option<&str>,
    _port: u16,
    _token: &str,
) -> Result<(), u16> {
    todo!()
}
