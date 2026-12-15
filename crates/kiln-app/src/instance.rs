//! One Kiln per user (`kiln_proc::instance`): the first plain launch serves kiln.sock, later
//! launches and `rusty <path>` hand it a folder to open, and `rusty mcp` forwards its tool calls.
//! The socket threads reach the window through two process-wide slots, because the window's
//! state (and its channel) is rebuilt whenever a project closes.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use kiln_android::Ctx;
use kiln_mcp::{Allow, Approver, Ui};
use kiln_proc::instance::{Handler, Instance};
use serde_json::Value;

/// Folders `rusty <path>` asked to open; the window takes them on its next pump.
pub static OPEN: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
/// The open project's MCP side, for forwarded calls; None when no project is open.
pub static FORWARD: Mutex<Option<Forward>> = Mutex::new(None);

#[derive(Clone)]
pub struct Forward {
    pub ctx: Arc<Ctx>,
    pub ui: Ui,
    pub approver: Arc<Approver>,
}

pub struct AppHandler {
    pub open: &'static Mutex<Vec<PathBuf>>,
    pub forward: &'static Mutex<Option<Forward>>,
}

impl Handler for AppHandler {
    /// Checked here so the caller hears "not a Gradle project" at once; the window then opens it
    /// (through the unsaved-changes dialog if needed) and comes to the front.
    fn open(&self, path: &Path) -> Result<(), String> {
        if !path.is_absolute() {
            return Err(format!("{} is not an absolute path", path.display()));
        }
        if !path.is_dir() {
            return Err(format!("{} is not a folder", path.display()));
        }
        kiln_android::project::open(path).map_err(|e| e.to_string())?;
        self.open.lock().unwrap_or_else(|e| e.into_inner()).push(path.to_path_buf());
        Ok(())
    }

    fn mcp(&self, project: &Path, allow: &Value, msg: &Value) -> Result<Option<Value>, String> {
        let f = self.forward.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let f = f.ok_or("no project is open in Rusty Studio")?;
        // The app has no opt-in flags of its own: the user's click stands in for them.
        kiln_mcp::handle_forwarded(&f.ctx, Allow::default(), Some(&f.approver), project, allow, msg, &f.ui)
    }
}

/// What `main` should do after asking for the instance.
#[derive(Debug, PartialEq)]
pub enum Role {
    /// Run the window (this process serves kiln.sock, or single instance is unavailable).
    Run,
    /// Another Kiln took the request: exit 0.
    HandedOff,
    /// Another Kiln answered but refused or failed: print it, exit 1.
    Failed(String),
}

/// Become the instance in `dir` and serve it, or hand `project` (absolute) to the one running;
/// with no project, just ping it so it is known to be alive.
pub fn start(dir: &Path, project: Option<&Path>) -> Role {
    match Instance::acquire_in(dir) {
        Ok(Instance::Primary(listener)) => {
            let handler = Arc::new(AppHandler { open: &OPEN, forward: &FORWARD });
            // serve never returns: the thread keeps the lock for the process lifetime.
            std::thread::Builder::new().name("kiln-instance".into()).spawn(move || kiln_proc::instance::serve(listener, handler)).ok();
            Role::Run
        }
        Ok(Instance::Secondary(mut c)) => {
            let r = match project {
                Some(p) => c.open(p).map(|()| format!("handed {} to the running Rusty Studio", p.display())),
                None => c.ping().map(|pid| format!("Rusty Studio is already running (pid {pid})")),
            };
            match r {
                Ok(msg) => {
                    eprintln!("kiln-app: {msg}");
                    Role::HandedOff
                }
                Err(e) => Role::Failed(format!("the running Rusty Studio: {e}")),
            }
        }
        Err(e) => {
            // A broken lock folder must not keep Kiln from starting.
            eprintln!("kiln-app: single instance unavailable: {e}");
            Role::Run
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kiln_proc::instance::Client;
    use serde_json::json;

    /// Short: sun_path is 104 bytes.
    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("ka-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d.canonicalize().unwrap()
    }

    fn leak<T>(v: T) -> &'static T {
        Box::leak(Box::new(v))
    }

    fn gradle_project(d: &Path) -> PathBuf {
        let p = d.join("proj");
        std::fs::create_dir_all(&p).unwrap();
        std::fs::write(p.join("settings.gradle.kts"), "rootProject.name = \"p\"\n").unwrap();
        p
    }

    /// The primary serves ping, open (Gradle projects only, queued for the window) and mcp
    /// (refused until a project is open, so `rusty mcp` runs the call itself).
    #[test]
    fn primary_serves_open_ping_and_mcp() {
        let d = dir("serve");
        let Instance::Primary(l) = Instance::acquire_in(&d.join("i")).unwrap() else { panic!() };
        let (open, forward) = (leak(Mutex::new(Vec::new())), leak(Mutex::new(None)));
        let handler = Arc::new(AppHandler { open, forward });
        std::thread::spawn(move || kiln_proc::instance::serve(l, handler));
        let mut c = Client::connect_in(&d.join("i")).unwrap().unwrap();
        assert_eq!(c.ping().unwrap(), std::process::id());
        let proj = gradle_project(&d);
        c.open(&proj).unwrap();
        assert_eq!(*open.lock().unwrap(), [proj]);
        assert!(c.open(&d).unwrap_err().to_string().contains("isn't a Gradle project"));
        assert!(c.open(Path::new("rel")).unwrap_err().to_string().contains("absolute"));
        assert_eq!(open.lock().unwrap().len(), 1);
        let ping = json!({"jsonrpc": "2.0", "id": 1, "method": "ping"});
        let r = c.request(&json!({"mcp": ping, "project": d, "allow": {}})).unwrap();
        assert_eq!(r["error"], "no project is open in Rusty Studio");
        let _ = std::fs::remove_dir_all(d);
    }

    /// A second launch hands its project over (or pings) and is told to exit; a refused open
    /// is a failure, not a silent exit 0.
    #[test]
    fn secondary_hands_off() {
        let d = dir("hand");
        let i = d.join("i");
        // This test's own primary, with its own slots (`start` would use the process's).
        let Instance::Primary(l) = Instance::acquire_in(&i).unwrap() else { panic!() };
        let open = leak(Mutex::new(Vec::new()));
        let handler = Arc::new(AppHandler { open, forward: leak(Mutex::new(None)) });
        std::thread::spawn(move || kiln_proc::instance::serve(l, handler));

        let proj = gradle_project(&d);
        assert_eq!(start(&i, Some(&proj)), Role::HandedOff);
        assert_eq!(*open.lock().unwrap(), [proj]);
        assert_eq!(start(&i, None), Role::HandedOff);
        assert!(matches!(start(&i, Some(&d)), Role::Failed(e) if e.contains("isn't a Gradle project")));
        assert_eq!(open.lock().unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(d);
    }
}
