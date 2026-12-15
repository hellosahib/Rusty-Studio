//! `kiln instance` and the stdio `kiln mcp`, which forwards to a running Kiln app over kiln.sock.
//! Neither ever takes the instance lock: only the app does (`kiln_proc::instance`).

use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use kiln_android::Ctx;
use kiln_proc::instance::{Client, default_dir};

/// Whether a Kiln app is running, with its pid and a ping. False (exit 1) when none is.
pub fn status() -> anyhow::Result<bool> {
    let Some(mut c) = Client::connect_in(&default_dir())? else {
        println!("no Kiln instance running");
        return Ok(false);
    };
    let t = Instant::now();
    let pid = c.ping()?;
    println!("Kiln instance: pid {pid}, ping {:.2} ms", t.elapsed().as_secs_f64() * 1000.0);
    Ok(true)
}

/// MCP on stdio. With no app up the project opens now, so a bad `--project` fails at start.
pub fn mcp(root: &Path, allow: kiln_mcp::Allow, open: &dyn Fn() -> anyhow::Result<Ctx>) -> anyhow::Result<bool> {
    let dir = default_dir();
    let eager = match Client::connect_in(&dir)? {
        Some(_) => None,
        None => Some(Arc::new(open()?)),
    };
    let local = || match &eager {
        Some(c) => Ok(c.clone()),
        None => open().map(Arc::new),
    };
    // stdout belongs to JSON-RPC; default signal handling, so a client's SIGTERM ends us.
    kiln_mcp::serve_stdio_forwarding(&dir, root, allow, &local)?;
    Ok(true)
}
