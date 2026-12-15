//! The shell behind the Terminal tab: a PTY (`openpty`), the child as a session leader with the
//! slave as its controlling terminal, and one std thread that reads the master into the grid.
//!
//! The shell is recorded in the shared ledger as `Kind::Other` through `Supervisor::adopt`:
//! `Supervisor::spawn` can't be used, because it makes the child a process-group leader (so
//! `setsid` fails) and pipes its stdin.

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::Duration;

use kiln_proc::{Kind, Signal, Supervisor};

use super::grid::Term;

/// Spec, "Stop ladders": SIGHUP, 3 s, then SIGKILL (to the shell's process group).
const LADDER: &[(Signal, Duration)] = &[(Signal::Hup, Duration::from_secs(3)), (Signal::Kill, Duration::from_secs(1))];

/// The login shell for the captured environment: `$SHELL` (else /bin/zsh) as a login shell
/// (argv[0] starts with '-') in `root`, with TERM and COLORTERM set. `cmd` arrives with the
/// environment already in it (`kiln_android::env::Env::command`).
pub fn login_shell(vars: &[(String, String)], root: &Path, mut cmd: impl FnMut(&str) -> Command) -> Command {
    let shell = vars.iter().find(|(k, _)| k == "SHELL").map(|(_, v)| v.as_str()).filter(|s| !s.is_empty()).unwrap_or("/bin/zsh");
    let name = Path::new(shell).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "zsh".into());
    let mut c = cmd(shell);
    c.arg0(format!("-{name}")).current_dir(root).env("PWD", root);
    c
}

pub struct Session {
    pub pid: u32,
    master: File,
    /// Input for the writer thread: a write to the PTY blocks while the program doesn't read,
    /// and must never block the UI thread.
    input: mpsc::Sender<Vec<u8>>,
    /// Taken by the stop, so it runs once.
    sup: Option<Arc<Supervisor>>,
}

impl Session {
    /// Start `cmd` on a new PTY of `cols` × `rows`. Output goes into `term`; `wake` runs after
    /// each read and once more after the exit line is written.
    pub fn start(mut cmd: Command, cols: u16, rows: u16, term: Arc<Mutex<Term>>, sup: Arc<Supervisor>, wake: impl Fn() + Send + 'static) -> io::Result<Self> {
        let (master, slave) = open_pty(cols, rows)?;
        cmd.env("TERM", "xterm-256color").env("COLORTERM", "truecolor").env("TERM_PROGRAM", "Kiln").env_remove("TERM_PROGRAM_VERSION");
        // An app started from the Finder often has no locale; zsh then shows é as <00e9>.
        if !cmd.get_envs().any(|(k, v)| v.is_some() && matches!(k.to_str(), Some("LANG" | "LC_ALL" | "LC_CTYPE"))) {
            cmd.env("LC_CTYPE", "UTF-8");
        }
        cmd.stdin(Stdio::from(slave.try_clone()?)).stdout(Stdio::from(slave.try_clone()?)).stderr(Stdio::from(slave));
        // SAFETY: setsid and ioctl are async-signal-safe; nothing here allocates.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = cmd.spawn()?;
        // The parent's slave copies must go, or the reader never sees the shell hang up.
        drop(cmd);
        let pid = child.id();
        if let Err(e) = sup.adopt(Kind::Other, pid) {
            eprintln!("kiln-app: terminal: ledger: {e}");
        }
        let mut reader = master.try_clone()?;
        let mut writer = master.try_clone()?;
        let (input, rx) = mpsc::channel::<Vec<u8>>();
        // Ends when the session and the reader have dropped their senders, or the PTY is gone.
        thread::Builder::new().name("terminal-input".into()).spawn(move || {
            for bytes in rx {
                if writer.write_all(&bytes).is_err() {
                    break;
                }
            }
        })?;
        let replies_tx = input.clone();
        let sup2 = sup.clone();
        thread::Builder::new().name("terminal".into()).spawn(move || {
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        let replies = {
                            let mut t = term.lock().unwrap_or_else(|e| e.into_inner());
                            t.feed(&buf[..n]);
                            std::mem::take(&mut t.grid.replies)
                        };
                        if !replies.is_empty() {
                            let _ = replies_tx.send(replies);
                        }
                        wake();
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    // EIO: every slave fd is closed, the shell has gone.
                    Err(_) => break,
                }
            }
            // Fails when a stop already reaped it (the session is gone by then anyway).
            let code = child.wait().ok().map(|s| {
                use std::os::unix::process::ExitStatusExt;
                s.code().unwrap_or_else(|| 128 + s.signal().unwrap_or(0))
            });
            sup2.forget(pid);
            // Back to the primary screen and plain modes, whatever the last program left on.
            let reset = "\x1b[?1049l\x1b[?1l\x1b[?25h\x1b[?2004l\x1b[0m\r\n";
            let line = match code {
                // Ends with a line break, so the next shell's prompt starts at column 0 (zsh marks
                // a partial line with an inverse "%").
                Some(n) => format!("{reset}[process exited {n}] — press Return to restart\r\n"),
                None => format!("{reset}[process exited] — press Return to restart\r\n"),
            };
            let mut t = term.lock().unwrap_or_else(|e| e.into_inner());
            t.feed(line.as_bytes());
            t.exited = Some(code.unwrap_or(-1));
            drop(t);
            wake();
        })?;
        Ok(Session { pid, master, input, sup: Some(sup) })
    }

    pub fn write(&self, bytes: &[u8]) {
        let _ = self.input.send(bytes.to_vec());
    }

    /// Stop the shell now, on this thread: quit, where a thread could be cut short by exit.
    /// Takes milliseconds for a shell that honours SIGHUP.
    pub fn hang_up(&mut self) {
        if let Some(sup) = self.sup.take() {
            sup.stop(self.pid, LADDER);
        }
    }

    pub fn resize(&self, cols: u16, rows: u16) {
        let ws = libc::winsize { ws_row: rows, ws_col: cols, ws_xpixel: 0, ws_ypixel: 0 };
        // SAFETY: a valid fd and a winsize that outlives the call. The kernel sends SIGWINCH.
        unsafe { libc::ioctl(self.master.as_raw_fd(), libc::TIOCSWINSZ, &ws) };
    }
}

impl Drop for Session {
    /// SIGHUP the shell's group, SIGKILL after 3 s, off the caller's thread (closing or
    /// switching a project). Quit calls `hang_up` first.
    fn drop(&mut self) {
        if let Some(sup) = self.sup.take() {
            let pid = self.pid;
            thread::spawn(move || sup.stop(pid, LADDER));
        }
    }
}

/// A master and slave pair of `cols` × `rows`, both close-on-exec (the child gets the slave
/// through dup2, which clears the flag).
fn open_pty(cols: u16, rows: u16) -> io::Result<(File, File)> {
    let (mut m, mut s) = (0, 0);
    let mut ws = libc::winsize { ws_row: rows, ws_col: cols, ws_xpixel: 0, ws_ypixel: 0 };
    // SAFETY: out-pointers to locals; name and termios may be null.
    if unsafe { libc::openpty(&mut m, &mut s, std::ptr::null_mut(), std::ptr::null_mut(), &mut ws) } < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: openpty returned two fresh fds that nothing else owns.
    let (m, s) = unsafe { (OwnedFd::from_raw_fd(m), OwnedFd::from_raw_fd(s)) };
    // ponytail: another thread's fork between openpty and here could inherit these; openpty has
    // no O_CLOEXEC variant on macOS.
    for fd in [&m, &s] {
        unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) };
    }
    Ok((File::from(m), File::from(s)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::grid::Color;
    use std::sync::mpsc;
    use std::time::Instant;

    fn sup(tag: &str) -> Arc<Supervisor> {
        let dir = std::env::temp_dir().join(format!("kiln-term-{tag}-{}", std::process::id()));
        Arc::new(Supervisor::open(dir.join("ledger.json")).unwrap())
    }

    /// Run `script` under /bin/sh on a PTY; wait until the exit line is in.
    fn run(script: &str, cols: u16, rows: u16, tag: &str) -> (Arc<Mutex<Term>>, Session) {
        let term = Arc::new(Mutex::new(Term::new(cols as usize, rows as usize, 100)));
        let (tx, rx) = mpsc::channel();
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", script]);
        let s = Session::start(cmd, cols, rows, term.clone(), sup(tag), move || {
            let _ = tx.send(());
        })
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while term.lock().unwrap().exited.is_none() {
            assert!(Instant::now() < deadline, "no exit");
            let _ = rx.recv_timeout(Duration::from_millis(100));
        }
        (term, s)
    }

    #[test]
    fn output_colour_and_exit_code() {
        let (term, _s) = run("printf 'a\\033[31mb\\033[0m\\n'; exit 3", 60, 5, "exit");
        let t = term.lock().unwrap();
        assert_eq!(t.exited, Some(3));
        assert_eq!(t.grid.text(0), "ab");
        assert_eq!((t.grid.line(0)[0].fg, t.grid.line(0)[1].fg, t.grid.line(0)[1].c), (Color::Default, Color::Idx(1), 'b'));
        assert_eq!(t.grid.text(2), "[process exited 3] — press Return to restart");
    }

    #[test]
    fn resize_reaches_the_shell() {
        // The shell waits for a line, so the resize lands before stty runs.
        let term = Arc::new(Mutex::new(Term::new(40, 5, 100)));
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "read x; stty size"]);
        let s = Session::start(cmd, 40, 5, term.clone(), sup("resize"), || {}).unwrap();
        s.resize(100, 30);
        s.write(b"go\r");
        let deadline = Instant::now() + Duration::from_secs(10);
        while term.lock().unwrap().exited.is_none() {
            assert!(Instant::now() < deadline, "no exit");
            thread::sleep(Duration::from_millis(20));
        }
        let t = term.lock().unwrap();
        assert!(t.grid.screen_text().iter().any(|l| l == "30 100"), "{:?}", t.grid.screen_text());
    }

    /// A big paste into a program that doesn't read stdin must not block the caller (the UI
    /// thread); dropping the session stops the shell and empties the ledger.
    #[test]
    fn write_never_blocks_and_drop_stops() {
        let term = Arc::new(Mutex::new(Term::new(40, 5, 100)));
        let sup = sup("drop");
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "sleep 30"]);
        let s = Session::start(cmd, 40, 5, term, sup.clone(), || {}).unwrap();
        let pid = s.pid;
        let t0 = Instant::now();
        s.write(&b"0123456789abcdef\n".repeat(1024));
        assert!(t0.elapsed() < Duration::from_millis(500), "write blocked for {:?}", t0.elapsed());
        assert_eq!(sup.entries().iter().map(|e| e.pid).collect::<Vec<_>>(), [pid]);
        drop(s);
        let deadline = Instant::now() + Duration::from_secs(2);
        while kiln_proc::start_time(pid).is_some() || !sup.entries().is_empty() {
            assert!(Instant::now() < deadline, "shell still running after the drop");
            thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn login_shell_uses_shell_and_root() {
        let vars = vec![("SHELL".to_string(), "/bin/bash".to_string())];
        let c = login_shell(&vars, Path::new("/tmp"), |s| Command::new(s));
        assert_eq!(c.get_program(), "/bin/bash");
        assert_eq!(c.get_current_dir(), Some(Path::new("/tmp")));
        assert_eq!(login_shell(&[], Path::new("/"), |s| Command::new(s)).get_program(), "/bin/zsh");
    }

    /// Debug-build numbers for the report (no rendering): `cargo test -p kiln-app -- --ignored
    /// --nocapture terminal_numbers`.
    #[test]
    #[ignore]
    fn terminal_numbers() {
        let me = std::process::id();
        let rss = || kiln_proc::rss(me).unwrap_or(0) as f64 / 1048576.;
        let before = rss();
        let term = Arc::new(Mutex::new(Term::new(120, 30, 5000)));
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "sleep 1; seq 1 10000; read x; seq 1 100000; exit 0"]);
        let s = Session::start(cmd, 120, 30, term.clone(), sup("numbers"), || {}).unwrap();
        thread::sleep(Duration::from_millis(500));
        let idle = rss();
        let until = |want: &str| {
            let deadline = Instant::now() + Duration::from_secs(60);
            loop {
                let t = term.lock().unwrap();
                if t.grid.screen_text().iter().any(|l| l == want) || t.exited.is_some() {
                    break;
                }
                drop(t);
                assert!(Instant::now() < deadline);
                thread::sleep(Duration::from_millis(5));
            }
        };
        until("10000");
        let after_seq = rss();
        let t0 = Instant::now();
        s.write(b"\r");
        until("100000");
        let dt = t0.elapsed();
        println!("rss before {before:.1} MB, idle terminal +{:.1} MB, after seq 1 10000 +{:.1} MB; seq 1 100000 in {dt:?}", idle - before, after_seq - before);
        // The login shell's own footprint (a separate process), started as the app starts it.
        let vars: Vec<(String, String)> = std::env::vars().collect();
        let cmd = login_shell(&vars, &std::env::temp_dir(), |sh| {
            let mut c = Command::new(sh);
            c.env_clear().envs(vars.iter().map(|(k, v)| (k, v)));
            c
        });
        let term = Arc::new(Mutex::new(Term::new(120, 30, 5000)));
        let mut s = Session::start(cmd, 120, 30, term, sup("zsh"), || {}).unwrap();
        thread::sleep(Duration::from_secs(3));
        println!("login shell rss {:.1} MB", kiln_proc::rss(s.pid).unwrap_or(0) as f64 / 1048576.);
        let t0 = Instant::now();
        s.hang_up();
        println!("hang-up took {:?}", t0.elapsed());
    }
}
