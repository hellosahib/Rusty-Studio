//! One Kiln instance per user (spec, "Transport hardening" and "App").
//!
//! The primary holds `flock` on `~/Library/Application Support/Kiln/lock` for its lifetime and
//! serves `kiln.sock` (mode 0600, same-uid peers only) next to it. Everyone else is a client.
//!
//! Protocol: one JSON object per line each way, one reply line per request line.
//!
//! | request                                          | reply                         |
//! |--------------------------------------------------|-------------------------------|
//! | `{"ping": {}}`                                   | `{"pid": <primary pid>}`      |
//! | `{"open": "<path>"}`                             | `{"ok": true}`                |
//! | `{"mcp": <json-rpc>, "project": "<root>", "allow": {…}}` | `{"mcp": <reply or null>}` |
//! | anything the primary cannot serve                | `{"error": "<why>"}`          |
//!
//! `allow` holds the client's `--allow-*` opt-ins. The primary enforces them first (a call they
//! refuse stays refused), then its own gate, which in the app is its flags or the user's click on
//! an approval card; so forwarding never relaxes a gate. An `error` reply means the request was
//! not carried out, so the client may run it itself.
//!
//! Only the app calls [`Instance::acquire`]; the CLI and `rusty mcp` only ever [`Client::connect`],
//! so a long-lived `rusty mcp` never holds the lock. The app, at startup:
//!
//! ```ignore
//! match kiln_proc::instance::Instance::acquire()? {
//!     Instance::Primary(listener) => {
//!         // The listener owns the lock: keep it for the process lifetime (serve never returns).
//!         std::thread::spawn(move || kiln_proc::instance::serve(listener, Arc::new(AppHandler { .. })));
//!     }
//!     Instance::Secondary(mut client) => {
//!         client.open(&project_path)?; // hand the path to the running app
//!         std::process::exit(0);
//!     }
//! }
//! // impl Handler for AppHandler (kiln-app's instance.rs): `mcp` is
//! //     kiln_mcp::handle_forwarded(&ctx, app_allow, Some(&approver), project, allow, msg, &ui)
//! // for the window whose ctx.project.root is `project`, else Err("not open").
//! ```

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const LOCK: &str = "lock";
const SOCK: &str = "kiln.sock";
/// A request line larger than this is refused (MCP messages are small; replies are not capped).
const MAX_LINE: u64 = 4 * 1024 * 1024;
/// How long a secondary waits for a primary that holds the lock but has not bound yet.
const BIND_WAIT: Duration = Duration::from_secs(2);
const PING_TIMEOUT: Duration = Duration::from_secs(5);

/// `~/Library/Application Support/Kiln`.
pub fn default_dir() -> PathBuf {
    let home = std::env::var_os("HOME").unwrap_or_default();
    PathBuf::from(home).join("Library/Application Support/Kiln")
}

pub enum Instance {
    /// This process is the instance: serve the listener with [`serve`].
    Primary(Listener),
    /// Another process is; talk to it.
    Secondary(Client),
}

/// The bound socket plus the lock. Dropping it releases the lock.
pub struct Listener {
    listener: UnixListener,
    _lock: File,
}

/// What the primary does with requests. Errors become `{"error": …}` replies.
pub trait Handler: Send + Sync {
    /// `rusty <path>` while the app runs: open that project.
    fn open(&self, path: &Path) -> Result<(), String>;
    /// One JSON-RPC message from `rusty mcp` for the project at `project`, with the client's
    /// opt-ins (`allow`, as sent). `Ok(None)` for a notification.
    fn mcp(&self, project: &Path, allow: &Value, msg: &Value) -> Result<Option<Value>, String>;
}

impl Instance {
    /// Become the instance or find it, in [`default_dir`].
    pub fn acquire() -> io::Result<Instance> {
        Self::acquire_in(&default_dir())
    }

    /// Lock `dir/lock` without blocking. Got it: any `dir/kiln.sock` is stale once a connect to
    /// it fails, so replace it with ours. Didn't: a live process holds it, so never touch the
    /// socket; connect to it (waiting briefly for a primary that is still binding).
    pub fn acquire_in(dir: &Path) -> io::Result<Instance> {
        fs::create_dir_all(dir)?;
        let lock = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.join(LOCK))?;
        if try_lock(&lock)? {
            let sock = dir.join(SOCK);
            if UnixStream::connect(&sock).is_ok() {
                return Err(io::Error::other(format!(
                    "{} answers, but no process holds {}",
                    sock.display(),
                    dir.join(LOCK).display()
                )));
            }
            // Bind under a temp name, restrict it, then rename over the stale socket: the
            // public path is never connectable with a wider mode.
            let tmp = dir.join(format!("{SOCK}.{}", std::process::id()));
            let _ = fs::remove_file(&tmp);
            let listener = UnixListener::bind(&tmp)?;
            fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))?;
            fs::rename(&tmp, &sock)?;
            return Ok(Instance::Primary(Listener { listener, _lock: lock }));
        }
        let deadline = Instant::now() + BIND_WAIT;
        loop {
            if let Some(c) = Client::connect_in(dir)? {
                return Ok(Instance::Secondary(c));
            }
            if Instant::now() >= deadline {
                return Err(io::Error::other(format!(
                    "another Rusty Studio holds {} but does not answer on {}",
                    dir.join(LOCK).display(),
                    dir.join(SOCK).display()
                )));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// `flock(LOCK_EX | LOCK_NB)`: true if we got it, false if another open file holds it.
fn try_lock(f: &File) -> io::Result<bool> {
    loop {
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(true);
        }
        let e = io::Error::last_os_error();
        match e.raw_os_error() {
            Some(libc::EWOULDBLOCK) => return Ok(false),
            Some(libc::EINTR) => continue,
            _ => return Err(e),
        }
    }
}

/// Serve requests forever, one thread per connection. Never returns, so the lock it owns is
/// held for as long as the thread runs.
pub fn serve(l: Listener, handler: Arc<dyn Handler>) -> ! {
    for conn in l.listener.incoming() {
        let Ok(conn) = conn else {
            // EMFILE and friends pass; giving up would drop the lock.
            std::thread::sleep(Duration::from_millis(100));
            continue;
        };
        if !same_user(&conn) {
            continue; // dropped: the 0600 mode should already have refused it
        }
        let handler = handler.clone();
        let _ = std::thread::Builder::new()
            .name("kiln-instance-conn".into())
            .spawn(move || serve_conn(conn, &*handler));
    }
    unreachable!("incoming() never ends")
}

fn same_user(s: &UnixStream) -> bool {
    let (mut uid, mut gid) = (0, 0);
    let r = unsafe { libc::getpeereid(s.as_raw_fd(), &mut uid, &mut gid) };
    r == 0 && uid == unsafe { libc::geteuid() }
}

fn serve_conn(conn: UnixStream, handler: &dyn Handler) {
    let Ok(mut out) = conn.try_clone() else { return };
    let mut r = BufReader::new(conn);
    let mut line = Vec::new();
    loop {
        line.clear();
        match (&mut r).take(MAX_LINE).read_until(b'\n', &mut line) {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        if !line.ends_with(b"\n") {
            // Over the cap (or EOF mid-line): answer once and hang up, there is no resync.
            let _ = writeln!(out, "{}", json!({"error": "request too large or truncated"}));
            return;
        }
        if line.trim_ascii().is_empty() {
            continue;
        }
        let reply = match serde_json::from_slice::<Value>(&line) {
            Ok(req) => answer(&req, handler),
            Err(e) => json!({"error": format!("bad request: {e}")}),
        };
        if writeln!(out, "{reply}").and_then(|()| out.flush()).is_err() {
            return;
        }
    }
}

fn answer(req: &Value, h: &dyn Handler) -> Value {
    let r = if req.get("ping").is_some() {
        Ok(json!({"pid": std::process::id()}))
    } else if let Some(p) = req.get("open") {
        match p.as_str() {
            Some(p) => h.open(Path::new(p)).map(|()| json!({"ok": true})),
            None => Err("`open` wants a path".into()),
        }
    } else if let Some(msg) = req.get("mcp") {
        match req.get("project").and_then(Value::as_str) {
            Some(p) => {
                let allow = req.get("allow").unwrap_or(&Value::Null);
                h.mcp(Path::new(p), allow, msg).map(|r| json!({"mcp": r}))
            }
            None => Err("`mcp` needs a `project`".into()),
        }
    } else {
        Err("unknown request".into())
    };
    r.unwrap_or_else(|e| json!({"error": e}))
}

/// A connection to the primary.
pub struct Client {
    r: BufReader<UnixStream>,
    w: UnixStream,
}

impl Client {
    /// The primary in [`default_dir`], or None when none is listening. Never takes the lock.
    pub fn connect() -> io::Result<Option<Client>> {
        Self::connect_in(&default_dir())
    }

    pub fn connect_in(dir: &Path) -> io::Result<Option<Client>> {
        match UnixStream::connect(dir.join(SOCK)) {
            Ok(w) => Ok(Some(Client { r: BufReader::new(w.try_clone()?), w })),
            Err(e) if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Send one request line. An error here means the primary never got the whole request.
    pub fn send(&mut self, req: &Value) -> io::Result<()> {
        writeln!(self.w, "{req}")?;
        self.w.flush()
    }

    /// Read the reply to the last [`send`](Self::send).
    pub fn recv(&mut self) -> io::Result<Value> {
        let mut line = String::new();
        if self.r.read_line(&mut line)? == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "Rusty Studio closed kiln.sock"));
        }
        serde_json::from_str(&line).map_err(io::Error::other)
    }

    pub fn request(&mut self, req: &Value) -> io::Result<Value> {
        self.send(req)?;
        self.recv()
    }

    /// The primary's pid, within 5 s.
    pub fn ping(&mut self) -> io::Result<u32> {
        self.r.get_ref().set_read_timeout(Some(PING_TIMEOUT))?;
        let r = self.request(&json!({"ping": {}}));
        self.r.get_ref().set_read_timeout(None)?;
        r?["pid"]
            .as_u64()
            .and_then(|p| u32::try_from(p).ok())
            .ok_or_else(|| io::Error::other("ping: no pid in the reply"))
    }

    /// Ask the primary to open `path`.
    pub fn open(&mut self, path: &Path) -> io::Result<()> {
        let r = self.request(&json!({"open": path}))?;
        match r["error"].as_str() {
            Some(e) => Err(io::Error::other(e.to_string())),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};

    /// Short: sun_path is 104 bytes and $TMPDIR is already about 50.
    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("ki-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        d
    }

    struct Echo;
    impl Handler for Echo {
        fn open(&self, path: &Path) -> Result<(), String> {
            if path.is_absolute() { Ok(()) } else { Err(format!("not absolute: {}", path.display())) }
        }
        fn mcp(&self, project: &Path, allow: &Value, msg: &Value) -> Result<Option<Value>, String> {
            if msg.get("id").is_none() {
                return Ok(None);
            }
            Ok(Some(json!({"project": project, "allow": allow, "echo": msg})))
        }
    }

    /// A socket file nobody listens on, like a crashed primary leaves. A child that
    /// `two_processes` forks at the same moment can hold the fd until its exec, so wait that out.
    fn stale_socket(d: &Path) {
        fs::create_dir_all(d).unwrap();
        drop(UnixListener::bind(d.join(SOCK)).unwrap());
        while UnixStream::connect(d.join(SOCK)).is_ok() {
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn primary(d: &Path) -> Listener {
        match Instance::acquire_in(d).unwrap() {
            Instance::Primary(l) => l,
            Instance::Secondary(_) => panic!("expected to be primary"),
        }
    }

    #[test]
    fn round_trips() {
        let d = dir("rt");
        let l = primary(&d);
        let mode = fs::metadata(d.join(SOCK)).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        std::thread::spawn(move || serve(l, Arc::new(Echo)));

        let mut c = Client::connect_in(&d).unwrap().unwrap();
        assert_eq!(c.ping().unwrap(), std::process::id());
        c.open(Path::new("/p")).unwrap();
        assert!(c.open(Path::new("rel")).unwrap_err().to_string().contains("not absolute"));
        let msg = json!({"jsonrpc": "2.0", "id": 1, "method": "ping"});
        let allow = json!({"device_input": true});
        let r = c.request(&json!({"mcp": msg, "project": "/p", "allow": allow})).unwrap();
        assert_eq!(r, json!({"mcp": {"project": "/p", "allow": allow, "echo": msg}}));
        // A notification still gets a reply line, so the client never blocks.
        let n = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
        assert_eq!(c.request(&json!({"mcp": n, "project": "/p"})).unwrap(), json!({"mcp": null}));
        assert!(c.request(&json!({"mcp": msg})).unwrap()["error"].is_string());
        assert!(c.request(&json!({"what": 1})).unwrap()["error"].is_string());
        // Garbage gets an error and the connection keeps working.
        c.w.write_all(b"{oops\n").unwrap();
        assert!(c.recv().unwrap()["error"].as_str().unwrap().starts_with("bad request"));
        assert_eq!(c.ping().unwrap(), std::process::id());

        // A second acquire in the same process is another open file: it is a secondary.
        let Instance::Secondary(mut s) = Instance::acquire_in(&d).unwrap() else { panic!() };
        assert_eq!(s.ping().unwrap(), std::process::id());
        let _ = fs::remove_dir_all(d);
    }

    #[test]
    fn no_primary() {
        let d = dir("none");
        assert!(Client::connect_in(&d).unwrap().is_none());
        stale_socket(&d);
        assert!(Client::connect_in(&d).unwrap().is_none());
        assert!(d.join(SOCK).exists());
        let _ = fs::remove_dir_all(d);
    }

    #[test]
    fn stale_socket_is_replaced() {
        let d = dir("stale");
        stale_socket(&d);
        let l = primary(&d);
        std::thread::spawn(move || serve(l, Arc::new(Echo)));
        assert_eq!(Client::connect_in(&d).unwrap().unwrap().ping().unwrap(), std::process::id());
        let _ = fs::remove_dir_all(d);
    }

    /// Run by `two_processes` in a child process; does nothing in a normal test run.
    #[test]
    #[ignore]
    fn primary_child() {
        let Some(d) = std::env::var_os("KILN_TEST_INSTANCE_DIR") else { return };
        let l = primary(Path::new(&d));
        std::thread::spawn(move || serve(l, Arc::new(Echo)));
        println!("ready");
        let _ = io::stdin().read_to_end(&mut Vec::new()); // until the parent kills us
    }

    #[test]
    fn two_processes() {
        let d = dir("two");
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "instance::tests::primary_child", "--ignored", "--nocapture"])
            .env("KILN_TEST_INSTANCE_DIR", &d)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut out = BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        while line.trim() != "ready" {
            line.clear();
            assert_ne!(out.read_line(&mut line).unwrap(), 0, "child exited before ready");
        }

        // The lock is held by a live process: we are a secondary and its socket stays put.
        let ino = || std::os::unix::fs::MetadataExt::ino(&fs::metadata(d.join(SOCK)).unwrap());
        let before = ino();
        let Instance::Secondary(mut c) = Instance::acquire_in(&d).unwrap() else { panic!("child holds the lock") };
        assert_eq!(c.ping().unwrap(), child.id());
        assert_eq!(ino(), before);
        drop(c);

        // SIGKILL: no cleanup runs, the socket file stays behind, the kernel drops the lock.
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(d.join(SOCK).exists());
        assert!(Client::connect_in(&d).unwrap().is_none());
        let l = primary(&d);
        assert_ne!(ino(), before, "stale socket replaced");
        std::thread::spawn(move || serve(l, Arc::new(Echo)));
        assert_eq!(Client::connect_in(&d).unwrap().unwrap().ping().unwrap(), std::process::id());
        let _ = fs::remove_dir_all(d);
    }
}
