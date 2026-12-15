//! The Android toolchain, driven through its own CLIs: environment detection, Gradle builds,
//! adb install and launch, logcat, and the emulator. Every child goes through `kiln-proc`.
//!
//! [`ops`] is the one surface the CLI, the MCP server and the app call.

use std::io::{self, BufRead, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::Arc;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use kiln_proc::Supervisor;

pub mod adb;
pub mod adbsock;
pub mod avd;
pub mod build;
pub mod delta;
pub mod device;
pub mod emulator;
pub mod env;
pub mod lint;
pub mod logcat;
pub mod newproject;
pub mod ops;
pub mod pairing;
pub mod preview;
pub mod project;
pub mod res;
pub mod sdk;
pub mod signing;
pub mod sync;
pub mod testrun;
mod xml;

/// Everything an operation needs.
#[derive(Clone)]
pub struct Ctx {
    pub env: env::Env,
    pub project: project::Project,
    pub sup: Arc<Supervisor>,
    /// Pass `--offline` to every Gradle run (build, sync, deps, tests, lint).
    pub offline: bool,
}

impl Ctx {
    /// Detect the environment for `root` and open the project.
    pub fn open(root: &Path, sup: Arc<Supervisor>) -> anyhow::Result<Self> {
        let root = root.canonicalize()?;
        let project = project::open(&root)?;
        let env = env::detect(&root)?;
        Ok(Ctx { env, project, sup, offline: false })
    }
}

/// `~/Library/Caches/Kiln`.
pub(crate) fn cache_dir() -> PathBuf {
    home().join("Library/Caches/Kiln")
}

pub(crate) fn home() -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
}

/// Run a short-lived command to completion, killing it after `timeout`. Stdin is null.
pub(crate) fn output_timeout(cmd: &mut Command, timeout: Duration) -> io::Result<Output> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let (mut out, mut err) = (child.stdout.take().unwrap(), child.stderr.take().unwrap());
    let (tx, rx) = mpsc::channel();
    let tx2 = tx.clone();
    std::thread::spawn(move || {
        let mut b = Vec::new();
        let _ = out.read_to_end(&mut b);
        let _ = tx.send((true, b));
    });
    std::thread::spawn(move || {
        let mut b = Vec::new();
        let _ = err.read_to_end(&mut b);
        let _ = tx2.send((false, b));
    });
    let deadline = Instant::now() + timeout;
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let (mut got, mut exited_at) = (0, None::<Instant>);
    while got < 2 {
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok((is_out, b)) => {
                *if is_out { &mut stdout } else { &mut stderr } = b;
                got += 1;
            }
            Err(_) if child.try_wait()?.is_some() => {
                // A grandchild (say, the adb server it just started) may keep a pipe open.
                if exited_at.get_or_insert_with(Instant::now).elapsed() > Duration::from_millis(500)
                {
                    break;
                }
            }
            Err(_) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                let name = cmd.get_program().to_string_lossy().into_owned();
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("{name} timed out"),
                ));
            }
            Err(_) => {}
        }
    }
    let status = child.wait()?;
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

/// Read `r` line by line (lossy UTF-8, so one bad byte never ends the stream) into `tx`.
pub(crate) fn pump_lines(r: impl Read, tx: mpsc::Sender<String>) {
    let mut r = io::BufReader::new(r);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match r.read_until(b'\n', &mut buf) {
            Ok(0) | Err(_) => return,
            Ok(_) => {
                let s = String::from_utf8_lossy(&buf);
                if tx
                    .send(s.trim_end_matches(['\n', '\r']).to_string())
                    .is_err()
                {
                    return;
                }
            }
        }
    }
}

/// Read a `key=value` from Java-properties text (with `\:` and `\\` unescaped).
pub(crate) fn property(text: &str, key: &str) -> Option<String> {
    text.lines().find_map(|l| {
        let l = l.trim_start();
        let rest = l.strip_prefix(key)?.trim_start();
        let v = rest.strip_prefix('=').or_else(|| rest.strip_prefix(':'))?;
        let mut out = String::new();
        let mut chars = v.trim().chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                out.extend(chars.next());
            } else {
                out.push(c);
            }
        }
        Some(out)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn properties_unescape() {
        let t = "# c\nsdk.dir=/Users/x/Library/Android/sdk\nwin=C\\:\\\\sdk\n";
        assert_eq!(
            property(t, "sdk.dir").unwrap(),
            "/Users/x/Library/Android/sdk"
        );
        assert_eq!(property(t, "win").unwrap(), "C:\\sdk");
        assert_eq!(property(t, "nope"), None);
        assert_eq!(property("sdk.dirx=1", "sdk.dir"), None);
    }

    #[test]
    fn timeout_kills() {
        let e = output_timeout(
            Command::new("/bin/sleep").arg("5"),
            Duration::from_millis(100),
        );
        assert_eq!(e.unwrap_err().kind(), io::ErrorKind::TimedOut);
        let o =
            output_timeout(Command::new("/bin/echo").arg("hi"), Duration::from_secs(5)).unwrap();
        assert_eq!(o.stdout, b"hi\n");
    }
}
