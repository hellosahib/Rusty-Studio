//! `rusty instance`, `rusty open <path>` and the stdio `rusty mcp`, which forwards to a running Kiln app over kiln.sock.
//! Neither ever takes the instance lock: only the app does (`kiln_proc::instance`).

use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use kiln_android::Ctx;
use kiln_proc::instance::{Client, default_dir};

/// Whether a Kiln app is running, with its pid and a ping. False (exit 1) when none is.
pub fn status() -> anyhow::Result<bool> {
    let Some(mut c) = Client::connect_in(&default_dir())? else {
        println!("no Rusty Studio instance running");
        return Ok(false);
    };
    let t = Instant::now();
    let pid = c.ping()?;
    println!("Rusty Studio instance: pid {pid}, ping {:.2} ms", t.elapsed().as_secs_f64() * 1000.0);
    Ok(true)
}

/// `rusty <path>` / `rusty open <path>`: the running app opens the folder (asking about unsaved
/// files first) and comes to the front. False (exit 1) when no Kiln app runs.
pub fn open(path: &Path) -> anyhow::Result<bool> {
    let abs = std::path::absolute(path)?;
    let abs = abs.canonicalize().unwrap_or(abs);
    let Some(mut c) = Client::connect_in(&default_dir())? else {
        println!("no Rusty Studio running");
        return Ok(false);
    };
    c.open(&abs)?;
    println!("opened {} in Rusty Studio", abs.display());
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
