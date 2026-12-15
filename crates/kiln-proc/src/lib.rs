//! Child-process supervisor.
//!
//! Every process Kiln starts (gradlew, adb logcat, the emulator) is spawned here, leads its own
//! process group, and is written to a ledger *before* the spawn returns. A ledger entry is keyed
//! by `(pid, start_time)`: a pid alone never proves ownership. Processes Kiln did not spawn but
//! caused (the Gradle and Kotlin daemons) are recorded with [`Supervisor::adopt`].
//!
//! The ledger is shared by every Kiln process of this user (the CLI, the app, `rusty mcp`), so
//! every read-modify-write holds an `flock` on `ledger.json.lock` and replaces the ledger by an
//! fsynced rename, so a crash leaves the old or the new ledger, never half of each.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::mem::{MaybeUninit, size_of};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

pub mod instance;

/// What a ledger entry is. Persistent kinds outlive the Kiln process that started them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Kind {
    Gradle,
    GradleDaemon,
    KotlinDaemon,
    Emulator,
    Logcat,
    Adb,
    /// jdtls, kotlin-lsp (kiln-lsp). Stopped with its owner, like every non-persistent kind.
    LanguageServer,
    /// The symbol index child (`rusty index serve`, kiln-index). Stopped with its owner.
    Indexer,
    /// A Compose preview render (`android preview render`, D13). Stopped with its window.
    Preview,
    /// Also what a kind written by a newer Kiln reads as, so the ledger stays readable.
    #[serde(other)]
    Other,
}

impl Kind {
    /// Daemons and emulators are adopted by the next Kiln process instead of being stopped.
    pub fn persistent(self) -> bool {
        matches!(
            self,
            Kind::GradleDaemon | Kind::KotlinDaemon | Kind::Emulator
        )
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    pub kind: Kind,
    pub pid: u32,
    /// Process start time in microseconds since the Unix epoch (PROC_PIDTBSDINFO).
    pub start_time: u64,
    pub exe: String,
    pub argv: Vec<String>,
    pub cwd: PathBuf,
    /// The Kiln process that owns this entry, as (pid, start_time).
    pub owner: (u32, u64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Signal {
    Int,
    Term,
    Hup,
    Kill,
}

/// gradlew: SIGINT, wait 10 s, then SIGKILL (spec, "Stop ladders").
pub const GRADLEW_LADDER: &[(Signal, Duration)] = &[
    (Signal::Int, Duration::from_secs(10)),
    (Signal::Kill, Duration::ZERO),
];
/// Generic children (logcat, daemons Kiln started): SIGTERM, wait 3 s, then SIGKILL.
pub const TERM_LADDER: &[(Signal, Duration)] = &[
    (Signal::Term, Duration::from_secs(3)),
    (Signal::Kill, Duration::ZERO),
];

/// How long to watch for exit after the final SIGKILL.
const KILL_GRACE: Duration = Duration::from_millis(500);
const POLL: Duration = Duration::from_millis(20);

pub struct Supervisor {
    ledger: PathBuf,
    owner: (u32, u64),
}

impl Supervisor {
    /// `~/Library/Application Support/Kiln/ledger.json`.
    pub fn default_ledger_path() -> PathBuf {
        let home = std::env::var_os("HOME").unwrap_or_default();
        PathBuf::from(home).join("Library/Application Support/Kiln/ledger.json")
    }

    /// Open the ledger. Entries whose `(pid, start_time)` still match a live process and whose
    /// owner is dead are reaped: persistent kinds are adopted, others are stopped. Entries that
    /// no longer match a live process are dropped.
    pub fn open(ledger: PathBuf) -> io::Result<Self> {
        if let Some(dir) = ledger.parent() {
            fs::create_dir_all(dir)?;
        }
        let me = std::process::id();
        let owner = (me, start_time(me).ok_or_else(io::Error::last_os_error)?);
        let sup = Supervisor { ledger, owner };
        // Claim orphans under the lock, so two Kiln processes opening at once don't both reap.
        let orphans = sup.with_ledger(|entries| {
            entries.retain(|e| is_live(e.pid, e.start_time));
            let mut orphans = Vec::new();
            for e in entries
                .iter_mut()
                .filter(|e| !is_live(e.owner.0, e.owner.1))
            {
                e.owner = owner;
                if !e.kind.persistent() {
                    orphans.push(e.pid);
                }
            }
            orphans
        })?;
        thread::scope(|s| {
            for pid in orphans {
                let sup = &sup;
                s.spawn(move || sup.stop(pid, TERM_LADDER));
            }
        });
        Ok(sup)
    }

    /// Spawn `cmd` as the leader of a new process group with a piped stdin (so the child sees
    /// EOF if Kiln dies), and record it in the ledger before returning.
    pub fn spawn(&self, kind: Kind, cmd: &mut Command) -> io::Result<Child> {
        let mut child = cmd.process_group(0).stdin(Stdio::piped()).spawn()?;
        let pid = child.id();
        let entry = Entry {
            kind,
            pid,
            // 0 never matches a live process, so an entry for an instantly-dead child is inert.
            start_time: start_time(pid).unwrap_or(0),
            exe: cmd.get_program().to_string_lossy().into_owned(),
            argv: std::iter::once(cmd.get_program())
                .chain(cmd.get_args())
                .map(|a| a.to_string_lossy().into_owned())
                .collect(),
            cwd: match cmd.get_current_dir() {
                Some(d) => d.to_path_buf(),
                None => std::env::current_dir().unwrap_or_default(),
            },
            owner: self.owner,
        };
        if let Err(e) = self.record(entry) {
            // Never leave a child running that the ledger doesn't know about.
            let _ = child.kill();
            let _ = child.wait();
            return Err(e);
        }
        Ok(child)
    }

    /// Record a live process Kiln caused but did not spawn (a Gradle or Kotlin daemon).
    pub fn adopt(&self, kind: Kind, pid: u32) -> io::Result<()> {
        let st = start_time(pid).ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, format!("pid {pid} is not running"))
        })?;
        let argv = argv(pid).unwrap_or_default();
        self.record(Entry {
            kind,
            pid,
            start_time: st,
            exe: exe_path(pid)
                .or_else(|| argv.first().cloned())
                .unwrap_or_default(),
            argv,
            cwd: PathBuf::new(), // ponytail: not read for adopted pids; add PROC_PIDVNODEPATHINFO if needed
            owner: self.owner,
        })
    }

    /// Remove an entry (the child exited and was waited on).
    pub fn forget(&self, pid: u32) {
        let _ = self.with_ledger(|entries| entries.retain(|e| e.pid != pid));
    }

    /// Walk the ladder against the process group of `pid` (or the pid alone when it is not a
    /// group leader) until it exits. Returns true if it is gone. Refuses pids not in the ledger.
    ///
    /// A child of this process is reaped with `waitpid`, so its `Child::wait` will then fail.
    pub fn stop(&self, pid: u32, ladder: &[(Signal, Duration)]) -> bool {
        self.stop_by(pid, ladder, None)
    }

    /// The ledger file this supervisor records into.
    pub fn ledger_path(&self) -> &Path {
        &self.ledger
    }

    /// Live entries, in spawn order.
    pub fn entries(&self) -> Vec<Entry> {
        let mut entries = self.with_ledger(|e| e.clone()).unwrap_or_default();
        entries.retain(|e| is_live(e.pid, e.start_time));
        entries
    }

    /// Stop every non-persistent entry this process owns, in parallel, within `timeout`.
    pub fn shutdown(&self, timeout: Duration) {
        let deadline = Instant::now() + timeout.saturating_sub(KILL_GRACE);
        let mine: Vec<Entry> = self
            .entries()
            .into_iter()
            .filter(|e| e.owner == self.owner && !e.kind.persistent())
            .collect();
        thread::scope(|s| {
            for e in mine {
                let ladder = if e.kind == Kind::Gradle {
                    GRADLEW_LADDER
                } else {
                    TERM_LADDER
                };
                s.spawn(move || self.stop_by(e.pid, ladder, Some(deadline)));
            }
        });
    }

    fn stop_by(&self, pid: u32, ladder: &[(Signal, Duration)], deadline: Option<Instant>) -> bool {
        let Ok(Some(entry)) = self.with_ledger(|es| es.iter().find(|e| e.pid == pid).cloned())
        else {
            return false;
        };
        if pid <= 1 || pid > i32::MAX as u32 {
            return false;
        }
        let gone = || exited(pid, entry.start_time);
        let group = unsafe { libc::getpgid(pid as libc::pid_t) } == pid as libc::pid_t;
        let mut done = gone();
        for (i, &(sig, wait)) in ladder.iter().enumerate() {
            if done {
                break;
            }
            let sig = match sig {
                Signal::Int => libc::SIGINT,
                Signal::Term => libc::SIGTERM,
                Signal::Hup => libc::SIGHUP,
                Signal::Kill => libc::SIGKILL,
            };
            // `gone()` just confirmed (pid, start_time), so this is still our process.
            unsafe {
                if group {
                    libc::killpg(pid as libc::pid_t, sig);
                } else {
                    libc::kill(pid as libc::pid_t, sig);
                }
            }
            let now = Instant::now();
            let mut until = now + wait;
            if let Some(d) = deadline {
                until = until.min(d.max(now));
            }
            if i == ladder.len() - 1 {
                until = until.max(now + KILL_GRACE);
            }
            loop {
                done = gone();
                if done || Instant::now() >= until {
                    break;
                }
                thread::sleep(POLL);
            }
        }
        if done {
            self.forget(pid);
        }
        done
    }

    fn record(&self, entry: Entry) -> io::Result<()> {
        self.with_ledger(|entries| {
            entries.retain(|e| e.pid != entry.pid);
            entries.push(entry);
        })
    }

    /// Read-modify-write under `flock(LOCK_EX)` on `ledger.json.lock`. Never call it from inside
    /// `f`: each call opens its own fd, so nesting deadlocks.
    fn with_ledger<R>(&self, f: impl FnOnce(&mut Vec<Entry>) -> R) -> io::Result<R> {
        // The lock lives on its own stable file, so ledger.json itself can be replaced by rename.
        let lock_file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.sibling(".lock"))?;
        lock(&lock_file)?;
        let before: Vec<Entry> = match fs::read(&self.ledger) {
            Ok(b) if b.trim_ascii().is_empty() => Vec::new(),
            Ok(b) => match serde_json::from_slice(&b) {
                Ok(v) => v,
                Err(e) => {
                    // Unknown ownership: set it aside and start empty, so nothing in it is ever
                    // signalled (its pids may have been reused).
                    let ts = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_secs();
                    let aside = self.sibling(&format!(".corrupt-{ts}"));
                    fs::rename(&self.ledger, &aside)?;
                    eprintln!("rusty: unreadable ledger ({e}) moved to {}", aside.display());
                    Vec::new()
                }
            },
            Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e),
        };
        let mut entries = before.clone();
        let r = f(&mut entries);
        if entries != before {
            let tmp = self.sibling(".tmp");
            let mut file = File::create(&tmp)?;
            file.write_all(&serde_json::to_vec_pretty(&entries)?)?;
            file.sync_all()?;
            fs::rename(&tmp, &self.ledger)?;
            if let Some(dir) = self.ledger.parent() {
                File::open(dir)?.sync_all()?;
            }
        }
        Ok(r) // the lock is released when `lock_file` closes
    }

    /// `ledger.json` + `suffix`, next to it.
    fn sibling(&self, suffix: &str) -> PathBuf {
        let mut p = self.ledger.clone().into_os_string();
        p.push(suffix);
        p.into()
    }
}

fn lock(file: &File) -> io::Result<()> {
    loop {
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } == 0 {
            return Ok(());
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
}

/// True once `pid` is no longer the process started at `start`. Reaps it if it is our child.
fn exited(pid: u32, start: u64) -> bool {
    let mut status = 0;
    match unsafe { libc::waitpid(pid as libc::pid_t, &mut status, libc::WNOHANG) } {
        // Our child, still running or dying. Gone only if it is a different process than the
        // entry names (recycled pid); a dying one is polled until waitpid reaps it.
        0 => bsdinfo(pid).is_some_and(|i| i.pbi_status != SZOMB && start_of(&i) != start),
        r if r == pid as libc::pid_t => true,
        _ => !is_live(pid, start), // not our child (ECHILD): judge by start time
    }
}

fn is_live(pid: u32, start: u64) -> bool {
    start != 0 && start_time(pid) == Some(start)
}

fn bsdinfo(pid: u32) -> Option<libc::proc_bsdinfo> {
    let mut info = MaybeUninit::<libc::proc_bsdinfo>::zeroed();
    let size = size_of::<libc::proc_bsdinfo>() as libc::c_int;
    let n = unsafe {
        libc::proc_pidinfo(
            pid as libc::c_int,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    (n == size).then(|| unsafe { info.assume_init() })
}

/// Process start time in microseconds since the epoch, or None if the pid is gone.
/// A zombie reports as gone.
pub fn start_time(pid: u32) -> Option<u64> {
    bsdinfo(pid)
        .filter(|i| i.pbi_status != SZOMB)
        .map(|i| start_of(&i))
}

const SZOMB: u32 = 5; // exited, waiting to be reaped

/// Live processes descended from `root` (children, theirs, and so on), by parent pid. One whose
/// parent already exited belongs to launchd and is not found.
pub fn descendants(root: u32) -> Vec<u32> {
    let parents: Vec<(u32, u32)> = all_pids().into_iter().filter_map(|p| Some((p, bsdinfo(p)?.pbi_ppid))).collect();
    let (mut out, mut todo) = (Vec::new(), vec![root]);
    while let Some(p) = todo.pop() {
        for &(c, parent) in &parents {
            if parent == p && c != p && !out.contains(&c) {
                out.push(c);
                todo.push(c);
            }
        }
    }
    out
}

/// The path of `pid`'s executable, if it is still running.
pub fn exe(pid: u32) -> Option<String> {
    exe_path(pid)
}

/// Whether one of `pid`'s arguments after argv[0] is exactly `arg` (a JVM main class, say).
pub fn has_arg(pid: u32, arg: &str) -> bool {
    argv(pid).is_some_and(|a| a.iter().skip(1).any(|s| s == arg))
}

fn start_of(i: &libc::proc_bsdinfo) -> u64 {
    i.pbi_start_tvsec * 1_000_000 + i.pbi_start_tvusec
}

fn rusage(pid: u32) -> Option<libc::rusage_info_v2> {
    let mut info = MaybeUninit::<libc::rusage_info_v2>::zeroed();
    let r = unsafe {
        libc::proc_pid_rusage(
            pid as libc::c_int,
            libc::RUSAGE_INFO_V2,
            info.as_mut_ptr().cast(),
        )
    };
    (r == 0).then(|| unsafe { info.assume_init() })
}

/// Physical footprint in bytes (what Activity Monitor shows), via proc_pid_rusage.
pub fn footprint(pid: u32) -> Option<u64> {
    rusage(pid).map(|r| r.ri_phys_footprint)
}

/// Resident set size in bytes.
pub fn rss(pid: u32) -> Option<u64> {
    rusage(pid).map(|r| r.ri_resident_size)
}

/// Pids of processes running `program` (the file name of argv[0], e.g. "java") with one argument
/// exactly equal to `arg` (e.g. a JVM main class). Exact matching keeps out shells and greps that
/// merely mention the name, which a substring match would adopt and could later stop.
pub fn find_by_arg(program: &str, arg: &str) -> Vec<u32> {
    all_pids()
        .into_iter()
        .filter(|&pid| {
            argv(pid).is_some_and(|a| {
                let exe = a.first().map(|p| std::path::Path::new(p).file_name());
                exe.is_some_and(|f| f == Some(program.as_ref())) && a.iter().skip(1).any(|s| s == arg)
            })
        })
        .collect()
}

fn all_pids() -> Vec<u32> {
    let n = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    if n <= 0 {
        return Vec::new();
    }
    let mut pids = vec![0 as libc::pid_t; n as usize + 64]; // headroom for processes born meanwhile
    let bytes = (pids.len() * size_of::<libc::pid_t>()) as libc::c_int;
    let n = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), bytes) };
    pids.truncate(n.max(0) as usize);
    pids.into_iter()
        .filter(|&p| p > 0)
        .map(|p| p as u32)
        .collect()
}

fn exe_path(pid: u32) -> Option<String> {
    let mut buf = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    let n = unsafe {
        libc::proc_pidpath(
            pid as libc::c_int,
            buf.as_mut_ptr().cast(),
            buf.len() as u32,
        )
    };
    (n > 0).then(|| String::from_utf8_lossy(&buf[..n as usize]).into_owned())
}

/// argv via sysctl KERN_PROCARGS2. Fails for other users' processes.
fn argv(pid: u32) -> Option<Vec<String>> {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid as libc::c_int];
    let mut size: libc::size_t = 0;
    let r = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            std::ptr::null_mut(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if r != 0 || size == 0 {
        return None;
    }
    let mut buf = vec![0u8; size];
    let r = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            buf.as_mut_ptr().cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if r != 0 {
        return None;
    }
    buf.truncate(size);
    parse_procargs(&buf)
}

/// Layout: argc (i32), exec path, NUL padding, then argc NUL-terminated args, then the env.
fn parse_procargs(buf: &[u8]) -> Option<Vec<String>> {
    let argc = i32::from_ne_bytes(buf.get(..4)?.try_into().ok()?);
    let rest = &buf[4..];
    let path_end = rest.iter().position(|&b| b == 0)?;
    let args_start = path_end + rest[path_end..].iter().position(|&b| b != 0)?;
    let args: Vec<String> = rest[args_start..]
        .split(|&b| b == 0)
        .take(argc.max(0) as usize)
        .map(|a| String::from_utf8_lossy(a).into_owned())
        .collect();
    (args.len() == argc as usize).then_some(args)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ledger(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("kiln-proc-test-{name}/ledger.json"));
        let _ = fs::remove_file(&p);
        p
    }

    fn sleep(secs: &str) -> Command {
        let mut c = Command::new("/bin/sleep");
        c.arg(secs);
        c
    }

    #[test]
    fn spawn_and_stop() {
        let sup = Supervisor::open(ledger("spawn")).unwrap();
        let pid = sup.spawn(Kind::Other, &mut sleep("30")).unwrap().id();
        let e = sup.entries().into_iter().find(|e| e.pid == pid).unwrap();
        assert_eq!(Some(e.start_time), start_time(pid));
        assert_eq!(e.argv, ["/bin/sleep", "30"]);
        assert_eq!(e.owner.0, std::process::id());
        assert_eq!(
            unsafe { libc::getpgid(pid as libc::pid_t) },
            pid as libc::pid_t
        );

        assert!(sup.stop(pid, TERM_LADDER));
        assert_eq!(start_time(pid), None);
        assert!(sup.entries().is_empty());
        // Not in the ledger any more: refused.
        assert!(!sup.stop(pid, TERM_LADDER));
    }

    #[test]
    fn shutdown_stops_own_children() {
        let sup = Supervisor::open(ledger("shutdown")).unwrap();
        let a = sup.spawn(Kind::Logcat, &mut sleep("30")).unwrap().id();
        let b = sup.spawn(Kind::Gradle, &mut sleep("30")).unwrap().id();
        let t = Instant::now();
        sup.shutdown(Duration::from_secs(5));
        assert!(t.elapsed() < Duration::from_secs(5));
        assert_eq!((start_time(a), start_time(b)), (None, None));
        assert!(sup.entries().is_empty());
    }

    #[test]
    fn open_reaps_dead_owner() {
        let path = ledger("reap");
        let sup = Supervisor::open(path.clone()).unwrap();
        let other = sup.spawn(Kind::Other, &mut sleep("30")).unwrap().id();
        let emu = sup.spawn(Kind::Emulator, &mut sleep("30")).unwrap().id();
        // Pretend a dead Kiln process owns both, plus an entry whose process is long gone.
        let mut entries = sup.entries();
        let mut stale = entries[0].clone();
        stale.pid = 0x7fff_fff0;
        entries.push(stale);
        for e in &mut entries {
            e.owner = (std::process::id(), 1);
        }
        fs::write(&path, serde_json::to_vec(&entries).unwrap()).unwrap();

        let sup2 = Supervisor::open(path).unwrap();
        assert_eq!(start_time(other), None, "non-persistent orphan stopped");
        let left = sup2.entries();
        assert_eq!(left.len(), 1);
        assert_eq!(
            (left[0].pid, left[0].owner),
            (emu, sup2.owner),
            "persistent orphan adopted"
        );
        assert!(sup2.stop(emu, TERM_LADDER));
    }

    #[test]
    fn open_skips_recycled_pid() {
        let path = ledger("reap-recycled");
        let sup = Supervisor::open(path.clone()).unwrap();
        let mut child = sleep("30").spawn().unwrap();
        sup.adopt(Kind::Other, child.id()).unwrap();
        let mut entries = sup.entries();
        entries[0].start_time += 1; // same pid, different process
        entries[0].owner = (std::process::id(), 1); // dead owner
        fs::write(&path, serde_json::to_vec(&entries).unwrap()).unwrap();

        let sup2 = Supervisor::open(path).unwrap();
        assert!(start_time(child.id()).is_some(), "must not be signalled");
        assert!(sup2.entries().is_empty());
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[test]
    fn corrupt_ledger_is_set_aside() {
        let path = ledger("corrupt");
        let dir = path.parent().unwrap().to_path_buf();
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mut child = sleep("30").spawn().unwrap();
        let st = start_time(child.id()).unwrap();
        // A valid-looking entry for a live process with a dead owner, then garbage.
        let text = format!(
            r#"[{{"kind":"Other","pid":{},"start_time":{st},"exe":"/bin/sleep","argv":[],"cwd":"/","owner":[{},1]}}] junk"#,
            child.id(),
            std::process::id()
        );
        fs::write(&path, &text).unwrap();

        let sup = Supervisor::open(path.clone()).unwrap();
        assert!(
            start_time(child.id()).is_some(),
            "corrupt ledger must kill nothing"
        );
        assert!(sup.entries().is_empty());
        let aside: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| n.starts_with("ledger.json.corrupt-"))
            .collect();
        assert_eq!(aside.len(), 1);
        assert_eq!(fs::read_to_string(dir.join(&aside[0])).unwrap(), text);
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[test]
    fn adopt_records_argv() {
        let sup = Supervisor::open(ledger("adopt")).unwrap();
        let mut child = sleep("30").spawn().unwrap();
        sup.adopt(Kind::KotlinDaemon, child.id()).unwrap();
        let e = &sup.entries()[0];
        assert_eq!((e.kind, e.exe.as_str()), (Kind::KotlinDaemon, "/bin/sleep"));
        assert_eq!(e.argv, ["/bin/sleep", "30"]);
        assert!(sup.stop(child.id(), TERM_LADDER));
        assert!(child.wait().is_err(), "already reaped by stop");
        assert!(sup.adopt(Kind::Other, 0x7fff_fff0).is_err());
    }

    #[test]
    fn stop_skips_recycled_pid() {
        let path = ledger("recycled");
        let sup = Supervisor::open(path.clone()).unwrap();
        let mut child = sleep("30").spawn().unwrap();
        let pid = child.id();
        sup.adopt(Kind::Other, pid).unwrap();
        let mut entries = sup.entries();
        entries[0].start_time += 1; // same pid, different process
        fs::write(&path, serde_json::to_vec(&entries).unwrap()).unwrap();
        assert!(sup.stop(pid, TERM_LADDER));
        assert!(start_time(pid).is_some(), "must not be signalled");
        assert!(sup.entries().is_empty());
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[test]
    fn unknown_kind_reads_as_other() {
        let k: Vec<Kind> = serde_json::from_str(r#"["LanguageServer","FutureKind"]"#).unwrap();
        assert_eq!(k, [Kind::LanguageServer, Kind::Other]);
    }

    #[test]
    fn memory_of_self() {
        let me = std::process::id();
        assert!(footprint(me).unwrap() > 0);
        assert!(rss(me).unwrap() > 0);
        assert!(start_time(me).is_some());
    }

    #[test]
    fn finds_by_exact_arg() {
        let sup = Supervisor::open(ledger("argv")).unwrap();
        let pid = sup.spawn(Kind::Other, &mut sleep("31337")).unwrap().id();
        // A shell that only mentions the argument is not a match.
        let mut sh = Command::new("/bin/sh");
        sh.args(["-c", "exec /bin/sleep 31338 # 31337"]);
        let shell = sup.spawn(Kind::Other, &mut sh).unwrap().id();
        let found = find_by_arg("sleep", "31337");
        assert!(found.contains(&pid));
        assert!(!found.contains(&shell));
        assert!(!find_by_arg("sh", "31337").contains(&pid));
        assert!(sup.stop(pid, TERM_LADDER));
        assert!(sup.stop(shell, TERM_LADDER));
        assert!(!find_by_arg("sleep", "31337").contains(&pid));
    }

    #[test]
    fn procargs_layout() {
        let mut buf = 2i32.to_ne_bytes().to_vec();
        buf.extend_from_slice(b"/bin/sleep\0\0\0\0sleep\x0031337\0PATH=/bin\0");
        assert_eq!(parse_procargs(&buf).unwrap(), ["sleep", "31337"]);
        assert_eq!(parse_procargs(&buf[..20]), None);
    }
}
