//! Git through the `git` CLI: no libgit2, no network (no fetch, pull or push, ever).
//!
//! Every call runs `git -C <top> --no-pager -c core.quotepath=false -c log.showSignature=false`
//! with `LC_ALL=C`, `GIT_TERMINAL_PROMPT=0` and stdin closed, so output parses the same in every
//! locale and nothing ever waits on a prompt. Reads add `--no-optional-locks` (GIT_OPTIONAL_LOCKS=0)
//! so polling never contends with the user's own git in a terminal.
//!
//! Write safety (spec "Git write safety"): a write that meets another process's `*.lock` is
//! retried 5 times at 200 ms, then fails with "Git busy". Kiln never deletes a lock file, never
//! passes `--force`, `--discard-changes`, `--amend` or `--no-verify`, and lets git itself decide
//! whether a switch would overwrite local changes.
//!
//! Paths in [`Status`] are relative to the repository's top level ([`Repo::top`]), as git prints
//! them; every method takes either such a path or an absolute one inside the repository.

use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

/// Reads that take longer than this are killed (they hold no lock, so that is safe). Writes are
/// never killed: a killed `git commit` would leave its index.lock behind.
const READ_LIMIT: Duration = Duration::from_secs(15);
const LOCK_RETRIES: usize = 5;
const LOCK_WAIT: Duration = Duration::from_millis(200);

#[derive(Clone, Debug)]
pub struct Repo {
    /// The working tree's top level, as `git rev-parse --show-toplevel` prints it.
    pub top: PathBuf,
    git: PathBuf,
    /// The environment git and its hooks run with: the user's login environment when the caller
    /// has one (gpg, node or ktlint from Homebrew for hooks), else this process's own.
    env: Option<Env>,
}

/// A captured environment, shared by every git call of a repository.
pub type Env = std::sync::Arc<Vec<(String, String)>>;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Status {
    /// None when HEAD is detached.
    pub branch: Option<String>,
    /// HEAD's commit; None before the first commit.
    pub oid: Option<String>,
    pub upstream: Option<String>,
    pub ahead: u32,
    pub behind: u32,
    pub files: Vec<File>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct File {
    /// Relative to [`Repo::top`].
    pub path: PathBuf,
    /// A rename's or copy's source.
    pub orig: Option<PathBuf>,
    /// Index and worktree state as porcelain v2 prints them: '.', 'M', 'T', 'A', 'D', 'R', 'C',
    /// 'U'; both '?' for an untracked file.
    pub x: char,
    pub y: char,
    /// Unmerged (a `u` record): DD, AU, UD, UA, DU, AA or UU.
    pub conflict: bool,
}

impl File {
    pub fn untracked(&self) -> bool {
        self.x == '?'
    }

    /// Has changes in the index (the Staged list).
    pub fn staged(&self) -> bool {
        !self.conflict && !self.untracked() && self.x != '.'
    }

    /// Has changes in the working tree, is untracked or is conflicted (the Changes list).
    pub fn unstaged(&self) -> bool {
        self.conflict || self.y != '.'
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Change {
    Added,
    Modified,
    Deleted,
}

/// One `-U0` hunk, in working-file lines (0-based). Added and Modified cover `start..start+len`.
/// Deleted lines sit just above line `start` (which may equal the file's line count when the
/// end was deleted); `len` is how many were removed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Hunk {
    pub change: Change,
    pub start: usize,
    pub len: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Branch {
    pub name: String,
    pub current: bool,
}

impl Repo {
    /// The repository `dir` is in (any folder of its working tree).
    pub fn open(dir: &Path) -> io::Result<Repo> {
        Repo::open_with_env(dir, None)
    }

    /// As `open`, running git with `env` (git itself is looked up on that env's PATH).
    pub fn open_with_env(dir: &Path, env: Option<Env>) -> io::Result<Repo> {
        let path = env.as_ref().and_then(|v| v.iter().find(|(k, _)| k == "PATH").map(|(_, p)| p.clone()));
        let probe = Repo { top: dir.to_path_buf(), git: exe(path.map(Into::into)), env };
        let top = probe.read(probe.cmd(false).args(["rev-parse", "--show-toplevel"]))?;
        Ok(Repo { top: PathBuf::from(top.trim_end_matches('\n')), ..probe })
    }

    /// `path` relative to the top level. Relative paths are taken as already top-relative. An
    /// absolute path outside the top level is retried with its folder's symlinks resolved
    /// (macOS's /var is /private/var); the file itself is never resolved, so a symlink stays
    /// itself rather than becoming its target.
    pub fn rel(&self, path: &Path) -> io::Result<PathBuf> {
        if path.is_relative() {
            return Ok(path.to_path_buf());
        }
        if let Ok(r) = path.strip_prefix(&self.top) {
            return Ok(r.to_path_buf());
        }
        let real = path.parent().and_then(|d| d.canonicalize().ok()).zip(path.file_name()).map(|(d, n)| d.join(n));
        real.as_deref()
            .and_then(|r| r.strip_prefix(&self.top).ok())
            .map(Path::to_path_buf)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, format!("{} is outside the repository {}", path.display(), self.top.display())))
    }

    fn rels(&self, paths: &[PathBuf]) -> io::Result<Vec<PathBuf>> {
        paths.iter().map(|p| self.rel(p)).collect()
    }

    pub fn status(&self) -> io::Result<Status> {
        let out = self.read(self.cmd(false).args(["status", "--porcelain=v2", "-z", "--branch", "--untracked-files=all"]))?;
        Ok(parse_status(&out))
    }

    /// The working file against HEAD, for gutter markers. Empty for an untracked file, a binary
    /// one, and before the first commit.
    pub fn diff_hunks(&self, path: &Path) -> io::Result<Vec<Hunk>> {
        let rel = self.rel(path)?;
        let mut c = self.cmd(false);
        c.env("GIT_LITERAL_PATHSPECS", "1").args(["diff", "--no-color", "--no-ext-diff", "--no-textconv", "-U0", "HEAD", "--"]).arg(&rel);
        match self.read(&mut c) {
            Ok(out) => Ok(parse_hunks(&out)),
            Err(_) if !self.has_head() => Ok(Vec::new()),
            Err(e) => Err(e),
        }
    }

    /// The two texts the diff view compares: HEAD → index when `staged`, else index → working
    /// file. A side that doesn't exist (a new, deleted or untracked file) is empty.
    // ponytail: a staged rename shows as a whole new file; pass the source path if that matters.
    pub fn file_diff(&self, path: &Path, staged: bool) -> io::Result<(String, String)> {
        let rel = self.rel(path)?;
        let blob = |rev: &str| {
            let spec = format!("{rev}:{}", rel.display());
            self.read(self.cmd(false).args(["cat-file", "blob", &spec])).unwrap_or_default()
        };
        Ok(if staged {
            (blob("HEAD"), blob(""))
        } else {
            let work = fs::read(self.top.join(&rel)).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default();
            (blob(""), work)
        })
    }

    /// `git add -- <paths>` (a deleted file stages its removal).
    pub fn stage(&self, paths: &[PathBuf]) -> io::Result<String> {
        let rels = self.rels(paths)?;
        if rels.is_empty() {
            return Ok(String::new());
        }
        self.write(|| {
            let mut c = self.cmd(true);
            c.env("GIT_LITERAL_PATHSPECS", "1").args(["add", "--"]).args(&rels);
            c
        })
    }

    /// `git restore --staged -- <paths>`; before the first commit (no HEAD to restore from),
    /// `git reset -q -- <paths>`. The working tree is never touched.
    pub fn unstage(&self, paths: &[PathBuf]) -> io::Result<String> {
        let rels = self.rels(paths)?;
        if rels.is_empty() {
            return Ok(String::new());
        }
        let args: &[&str] = if self.has_head() { &["restore", "--staged", "--"] } else { &["reset", "-q", "--"] };
        self.write(|| {
            let mut c = self.cmd(true);
            c.env("GIT_LITERAL_PATHSPECS", "1").args(args).args(&rels);
            c
        })
    }

    /// Commit what is staged. Hooks run; when one fails, its output is the error. Returns git's
    /// summary line ("[main 1a2b3c4] message").
    pub fn commit(&self, message: &str) -> io::Result<String> {
        if message.trim().is_empty() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "the commit message is empty"));
        }
        let out = self.write(|| {
            let mut c = self.cmd(true);
            c.arg("commit").arg(format!("--message={message}"));
            c
        })?;
        Ok(out.lines().find(|l| l.starts_with('[')).unwrap_or(&out).to_string())
    }

    /// Local branches, in git's order (by name).
    pub fn branches(&self) -> io::Result<Vec<Branch>> {
        let out = self.read(self.cmd(false).args(["for-each-ref", "--format=%(HEAD)%(refname:short)", "refs/heads"]))?;
        Ok(out
            .lines()
            .filter_map(|l| {
                let mut ch = l.chars();
                let mark = ch.next()?;
                Some(Branch { name: ch.as_str().to_string(), current: mark == '*' })
            })
            .collect())
    }

    /// `git switch --no-guess <branch>`. Git refuses when local changes would be overwritten; its
    /// message is the error.
    pub fn switch(&self, branch: &str) -> io::Result<String> {
        if branch.is_empty() || branch.starts_with('-') {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("not a branch name: `{branch}`")));
        }
        self.write(|| {
            let mut c = self.cmd(true);
            c.args(["switch", "--no-guess", branch]);
            c
        })
    }

    fn has_head(&self) -> bool {
        self.read(self.cmd(false).args(["rev-parse", "--verify", "-q", "HEAD"])).is_ok()
    }

    fn cmd(&self, write: bool) -> Command {
        let mut c = Command::new(&self.git);
        if let Some(env) = &self.env {
            c.env_clear().envs(env.iter().map(|(k, v)| (k, v)));
        }
        c.arg("-C").arg(&self.top).args(["--no-pager", "-c", "core.quotepath=false", "-c", "log.showSignature=false"]);
        if !write {
            c.arg("--no-optional-locks").env("GIT_OPTIONAL_LOCKS", "0");
        }
        // Inherited GIT_DIR and friends (say, Kiln started from a git hook) would point at
        // another repository.
        for v in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_COMMON_DIR", "GIT_OBJECT_DIRECTORY", "GIT_NAMESPACE", "GIT_PREFIX"] {
            c.env_remove(v);
        }
        c.env("LC_ALL", "C").env("GIT_TERMINAL_PROMPT", "0").env("GIT_PAGER", "cat").stdin(Stdio::null());
        c
    }

    /// Run a read; its stdout, or stdout and stderr as the error.
    fn read(&self, cmd: &mut Command) -> io::Result<String> {
        let o = output_within(cmd, READ_LIMIT)?;
        if o.status.success() {
            Ok(String::from_utf8_lossy(&o.stdout).into_owned())
        } else {
            Err(io::Error::other(joined(&o)))
        }
    }

    /// Run a write, retrying while another process holds a lock git needs.
    fn write(&self, make: impl Fn() -> Command) -> io::Result<String> {
        let mut lock = String::new();
        for attempt in 0..=LOCK_RETRIES {
            if attempt > 0 {
                thread::sleep(LOCK_WAIT);
            }
            let o = make().output()?;
            let text = joined(&o);
            if o.status.success() {
                return Ok(text);
            }
            match locked(&text) {
                Some(l) => lock = l.to_string(),
                None => return Err(io::Error::other(text)),
            }
        }
        // ponytail: git doesn't say which process holds the lock; `lsof <lock>` could name it.
        Err(io::Error::new(io::ErrorKind::WouldBlock, format!("Git busy: another git process holds {lock} (Rusty Studio never deletes it)")))
    }
}

/// The lock file named by git's "Unable to create '<path>.lock': File exists." error.
fn locked(text: &str) -> Option<&str> {
    let rest = &text[text.find("Unable to create '")? + 18..];
    let path = &rest[..rest.find('\'')?];
    (path.ends_with(".lock") && rest.contains("File exists")).then_some(path)
}

fn joined(o: &Output) -> String {
    let (out, err) = (String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
    [out.trim(), err.trim()].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join("\n")
}

/// `git` on PATH, else /usr/bin/git (the Command Line Tools shim).
/// `git` on `path` (default: this process's PATH), else /usr/bin/git.
fn exe(path: Option<std::ffi::OsString>) -> PathBuf {
    path.or_else(|| std::env::var_os("PATH"))
        .and_then(|p| std::env::split_paths(&p).map(|d| d.join("git")).find(|f| f.is_file()))
        .unwrap_or_else(|| "/usr/bin/git".into())
}

fn output_within(cmd: &mut Command, limit: Duration) -> io::Result<Output> {
    let mut child = cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
    let drain = |mut r: Box<dyn Read + Send>| {
        thread::spawn(move || {
            let mut v = Vec::new();
            let _ = r.read_to_end(&mut v);
            v
        })
    };
    let out = drain(Box::new(child.stdout.take().expect("piped")));
    let err = drain(Box::new(child.stderr.take().expect("piped")));
    let deadline = Instant::now() + limit;
    let status = loop {
        if let Some(s) = child.try_wait()? {
            break s;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::new(io::ErrorKind::TimedOut, "git timed out"));
        }
        thread::sleep(Duration::from_millis(5));
    };
    Ok(Output { status, stdout: out.join().unwrap_or_default(), stderr: err.join().unwrap_or_default() })
}

/// `git status --porcelain=v2 -z --branch` output.
pub fn parse_status(out: &str) -> Status {
    let mut s = Status::default();
    let mut recs = out.split('\0');
    while let Some(rec) = recs.next() {
        if let Some(h) = rec.strip_prefix("# ") {
            let (k, v) = h.split_once(' ').unwrap_or((h, ""));
            match k {
                "branch.oid" => s.oid = (v != "(initial)").then(|| v.to_string()),
                "branch.head" => s.branch = (v != "(detached)").then(|| v.to_string()),
                "branch.upstream" => s.upstream = Some(v.to_string()),
                "branch.ab" => {
                    for n in v.split(' ') {
                        if let Some(a) = n.strip_prefix('+') {
                            s.ahead = a.parse().unwrap_or(0);
                        } else if let Some(b) = n.strip_prefix('-') {
                            s.behind = b.parse().unwrap_or(0);
                        }
                    }
                }
                _ => {}
            }
            continue;
        }
        // Field counts per record type; the path is last and may hold spaces.
        let (n, conflict) = match rec.as_bytes().first() {
            Some(b'1') => (9, false),
            Some(b'2') => (10, false),
            Some(b'u') => (11, true),
            Some(b'?') => {
                s.files.push(File { path: rec[2..].into(), orig: None, x: '?', y: '?', conflict: false });
                continue;
            }
            _ => continue,
        };
        let f: Vec<&str> = rec.splitn(n, ' ').collect();
        let mut xy = f.get(1).copied().unwrap_or("..").chars();
        let (Some(x), Some(y), Some(path)) = (xy.next(), xy.next(), f.get(n - 1).filter(|_| f.len() == n)) else { continue };
        // -z puts a rename's source in its own NUL-terminated field.
        let orig = (n == 10).then(|| recs.next().map(PathBuf::from)).flatten();
        s.files.push(File { path: path.into(), orig, x, y, conflict });
    }
    s
}

/// The `@@ -a,b +c,d @@` headers of a `-U0` diff.
pub fn parse_hunks(diff: &str) -> Vec<Hunk> {
    let range = |r: &str| -> Option<(usize, usize)> {
        match r.split_once(',') {
            Some((a, n)) => Some((a.parse().ok()?, n.parse().ok()?)),
            None => Some((r.parse().ok()?, 1)),
        }
    };
    diff.lines()
        .filter_map(|l| {
            let (old, rest) = l.strip_prefix("@@ -")?.split_once(" +")?;
            let ((_, removed), (start, added)) = (range(old)?, range(rest.split(' ').next()?)?);
            Some(match (removed, added) {
                (0, n) => Hunk { change: Change::Added, start: start.saturating_sub(1), len: n },
                // +c,0: removed after new line c (1-based), so above 0-based line c.
                (r, 0) => Hunk { change: Change::Deleted, start, len: r },
                (_, n) => Hunk { change: Change::Modified, start: start.saturating_sub(1), len: n },
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_records() {
        let out = "# branch.oid 1234\0# branch.head main\0# branch.upstream origin/main\0# branch.ab +2 -1\0\
            1 .M N... 100644 100644 100644 aaa aaa src/my file.kt\0\
            2 R. N... 100644 100644 100644 bbb bbb R100 new name.kt\0old name.kt\0\
            u UU N... 100644 100644 100644 100644 c1 c2 c3 both.kt\0\
            1 A. N... 000000 100644 100644 000 ddd added.kt\0\
            ? untracked dir/x.txt\0";
        let s = parse_status(out);
        assert_eq!((s.branch.as_deref(), s.oid.as_deref(), s.upstream.as_deref(), s.ahead, s.behind), (Some("main"), Some("1234"), Some("origin/main"), 2, 1));
        let f = |p: &str| s.files.iter().find(|f| f.path == Path::new(p)).unwrap();
        assert_eq!(s.files.len(), 5);
        assert_eq!((f("src/my file.kt").x, f("src/my file.kt").y), ('.', 'M'));
        assert!(f("src/my file.kt").unstaged() && !f("src/my file.kt").staged());
        assert_eq!(f("new name.kt").orig.as_deref(), Some(Path::new("old name.kt")));
        assert!(f("new name.kt").staged());
        assert!(f("both.kt").conflict && f("both.kt").unstaged() && !f("both.kt").staged());
        assert!(f("untracked dir/x.txt").untracked() && f("untracked dir/x.txt").unstaged());
        assert!(f("added.kt").staged());

        let s = parse_status("# branch.oid (initial)\0# branch.head (detached)\0");
        assert_eq!((s.oid, s.branch, s.ahead), (None, None, 0));
    }

    #[test]
    fn hunk_headers() {
        let d = "diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -2 +2 @@ a\n-b\n+B\n@@ -3,0 +4,2 @@ c\n+d\n+e\n@@ -7,3 +8,0 @@\n-x\n@@ -0,0 +1 @@\n";
        let h = |change, start, len| Hunk { change, start, len };
        assert_eq!(parse_hunks(d), [h(Change::Modified, 1, 1), h(Change::Added, 3, 2), h(Change::Deleted, 8, 3), h(Change::Added, 0, 1)]);
        assert_eq!(parse_hunks(""), []);
    }

    #[test]
    fn lock_message() {
        let t = "fatal: Unable to create '/r/.git/index.lock': File exists.\n\nAnother git process seems to be running";
        assert_eq!(locked(t), Some("/r/.git/index.lock"));
        assert_eq!(locked("fatal: pathspec 'x' did not match any files"), None);
    }

    /// A throwaway repository in the temp dir, configured locally only (never the global config).
    struct Temp(PathBuf);

    impl Temp {
        fn new(name: &str) -> (Temp, Repo) {
            let dir = std::env::temp_dir().join(format!("kiln-git-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            let dir = dir.canonicalize().unwrap();
            let t = Temp(dir.clone());
            t.git(&["init", "-q", "-b", "main"]);
            let hooks = dir.join(".git/hooks").display().to_string();
            for (k, v) in [("user.name", "Kiln Test"), ("user.email", "test@example.invalid"), ("commit.gpgsign", "false"), ("core.hooksPath", hooks.as_str())] {
                t.git(&["config", k, v]);
            }
            (t, Repo::open(&dir).unwrap())
        }

        fn git(&self, args: &[&str]) -> String {
            let o = Command::new(exe(None)).arg("-C").arg(&self.0).args(args).env_remove("GIT_DIR").env_remove("GIT_INDEX_FILE").env("LC_ALL", "C").output().unwrap();
            assert!(o.status.success() || args[0] == "merge", "git {args:?}: {}", joined(&o));
            String::from_utf8_lossy(&o.stdout).into_owned()
        }

        fn write(&self, rel: &str, text: &str) {
            fs::write(self.0.join(rel), text).unwrap();
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn status_hunks_stage_unstage_commit() {
        let (t, r) = Temp::new("roundtrip");
        // Before the first commit: no hunks, and unstage falls back to reset.
        t.write("f.txt", "a\nb\nc\n");
        t.write("g.txt", "g\n");
        r.stage(&["f.txt".into()]).unwrap();
        assert!(r.status().unwrap().files.iter().any(|f| f.path == Path::new("f.txt") && f.x == 'A'));
        assert_eq!(r.diff_hunks(Path::new("f.txt")).unwrap(), []);
        r.unstage(&["f.txt".into()]).unwrap();
        assert!(r.status().unwrap().files.iter().all(|f| f.untracked()));
        r.stage(&[t.0.join("f.txt"), t.0.join("g.txt")]).unwrap();
        assert!(r.commit("initial").unwrap().starts_with("[main (root-commit) "));

        t.write("f.txt", "a\nB\nc\nd\n");
        t.git(&["mv", "g.txt", "h.txt"]);
        t.write("new file.txt", "n\n");
        let s = r.status().unwrap();
        assert_eq!(s.branch.as_deref(), Some("main"));
        let find = |s: &Status, p: &str| s.files.iter().find(|f| f.path == Path::new(p)).cloned().unwrap();
        assert_eq!((find(&s, "f.txt").x, find(&s, "f.txt").y), ('.', 'M'));
        assert_eq!(find(&s, "h.txt").orig.as_deref(), Some(Path::new("g.txt")));
        assert!(find(&s, "new file.txt").untracked());

        let h = r.diff_hunks(&t.0.join("f.txt")).unwrap();
        assert_eq!(h, [Hunk { change: Change::Modified, start: 1, len: 1 }, Hunk { change: Change::Added, start: 3, len: 1 }]);
        assert_eq!(r.file_diff(Path::new("f.txt"), false).unwrap(), ("a\nb\nc\n".into(), "a\nB\nc\nd\n".into()));
        assert_eq!(r.file_diff(Path::new("new file.txt"), false).unwrap(), (String::new(), "n\n".into()));

        r.stage(&["f.txt".into(), "new file.txt".into()]).unwrap();
        let s = r.status().unwrap();
        assert!(find(&s, "f.txt").staged() && !find(&s, "f.txt").unstaged());
        assert_eq!(r.file_diff(Path::new("f.txt"), true).unwrap(), ("a\nb\nc\n".into(), "a\nB\nc\nd\n".into()));
        r.unstage(&["new file.txt".into()]).unwrap();
        assert!(find(&r.status().unwrap(), "new file.txt").untracked());

        assert_eq!(r.commit("  \n").unwrap_err().kind(), io::ErrorKind::InvalidInput);
        let line = r.commit("change f").unwrap();
        assert!(line.starts_with("[main ") && line.ends_with("change f"), "{line}");
        let s = r.status().unwrap();
        assert!(s.files.iter().all(|f| !f.staged()), "{s:?}");
        // Deleting the end of the file: a Deleted marker below the last line.
        t.write("f.txt", "a\nB\n");
        assert_eq!(r.diff_hunks(Path::new("f.txt")).unwrap(), [Hunk { change: Change::Deleted, start: 2, len: 2 }]);
        // Nothing staged: git's own refusal (on stdout) is the error.
        assert!(r.commit("again").unwrap_err().to_string().contains("no changes added to commit"));
    }

    #[test]
    fn failing_hook_output_is_the_error() {
        let (t, r) = Temp::new("hook");
        t.write("f.txt", "a\n");
        r.stage(&["f.txt".into()]).unwrap();
        let hook = t.0.join(".git/hooks/pre-commit");
        fs::write(&hook, "#!/bin/sh\necho 'lint says no' >&2\nexit 1\n").unwrap();
        let mut perm = fs::metadata(&hook).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perm, 0o755);
        fs::set_permissions(&hook, perm).unwrap();
        assert!(r.commit("blocked").unwrap_err().to_string().contains("lint says no"));
        assert_eq!(r.status().unwrap().oid, None);
    }

    /// Hooks see the environment the repo was opened with (the user's login env in the app),
    /// not this process's.
    #[test]
    fn hooks_run_with_the_given_env() {
        let (t, r) = Temp::new("hookenv");
        t.write("f.txt", "a\n");
        r.stage(&["f.txt".into()]).unwrap();
        let hook = t.0.join(".git/hooks/pre-commit");
        fs::write(&hook, "#!/bin/sh\n[ \"$KILN_LOGIN_MARK\" = yes ] || { echo 'no login env' >&2; exit 1; }\n").unwrap();
        let mut perm = fs::metadata(&hook).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perm, 0o755);
        fs::set_permissions(&hook, perm).unwrap();
        assert!(r.commit("plain").unwrap_err().to_string().contains("no login env"));
        let mut vars: Vec<(String, String)> = std::env::vars().filter(|(k, _)| !k.starts_with("GIT_")).collect();
        vars.push(("KILN_LOGIN_MARK".into(), "yes".into()));
        let with = Repo::open_with_env(&t.0, Some(std::sync::Arc::new(vars))).unwrap();
        with.commit("with env").unwrap();
        assert!(with.status().unwrap().oid.is_some());
    }

    #[test]
    fn conflict_and_switch_refusal() {
        let (t, r) = Temp::new("switch");
        t.write("f.txt", "base\n");
        r.stage(&["f.txt".into()]).unwrap();
        r.commit("base").unwrap();
        t.git(&["switch", "-q", "-c", "other"]);
        t.write("f.txt", "other\n");
        r.stage(&["f.txt".into()]).unwrap();
        r.commit("other").unwrap();
        r.switch("main").unwrap();
        assert_eq!(r.branches().unwrap(), [Branch { name: "main".into(), current: true }, Branch { name: "other".into(), current: false }]);

        // A local change that `other` would overwrite: git refuses and the change stays.
        t.write("f.txt", "mine\n");
        let e = r.switch("other").unwrap_err().to_string();
        assert!(e.contains("would be overwritten"), "{e}");
        assert_eq!(fs::read_to_string(t.0.join("f.txt")).unwrap(), "mine\n");
        assert_eq!(r.status().unwrap().branch.as_deref(), Some("main"));
        assert!(r.switch("--discard-changes").is_err());

        // Commit it, merge `other`: a conflict.
        r.stage(&["f.txt".into()]).unwrap();
        r.commit("mine").unwrap();
        t.git(&["merge", "-q", "other"]);
        let s = r.status().unwrap();
        assert_eq!(s.files.len(), 1);
        assert!(s.files[0].conflict && (s.files[0].x, s.files[0].y) == ('U', 'U'));
    }

    #[test]
    fn busy_lock_is_retried_then_reported_and_kept() {
        let (t, r) = Temp::new("lock");
        t.write("f.txt", "a\n");
        let lock = t.0.join(".git/index.lock");
        fs::write(&lock, "").unwrap();
        let t0 = Instant::now();
        let e = r.stage(&["f.txt".into()]).unwrap_err();
        assert!(e.to_string().starts_with("Git busy") && e.to_string().contains("index.lock"), "{e}");
        assert!(t0.elapsed() >= LOCK_WAIT * LOCK_RETRIES as u32);
        assert!(lock.exists());
        // Released meanwhile: the retry goes through.
        let l2 = lock.clone();
        let h = thread::spawn(move || {
            thread::sleep(Duration::from_millis(300));
            fs::remove_file(l2).unwrap();
        });
        r.stage(&["f.txt".into()]).unwrap();
        h.join().unwrap();
    }

    #[test]
    fn nested_project_root() {
        let (t, _) = Temp::new("nested");
        fs::create_dir_all(t.0.join("proj/app")).unwrap();
        t.write("proj/app/A.kt", "x\n");
        let r = Repo::open(&t.0.join("proj")).unwrap();
        assert_eq!(r.top, t.0);
        assert_eq!(r.rel(&t.0.join("proj/app/A.kt")).unwrap(), Path::new("proj/app/A.kt"));
        // Through /var rather than /private/var, and a file that no longer exists.
        let alias = PathBuf::from(t.0.to_string_lossy().replacen("/private/var/", "/var/", 1));
        assert_eq!(r.rel(&alias.join("proj/gone.kt")).unwrap(), Path::new("proj/gone.kt"));
        assert!(r.rel(Path::new("/etc/hosts")).is_err());
        // A symlink is staged as itself, not as its target.
        std::os::unix::fs::symlink("app/A.kt", t.0.join("proj/link.kt")).unwrap();
        assert_eq!(r.rel(&alias.join("proj/link.kt")).unwrap(), Path::new("proj/link.kt"));
        assert_eq!(r.status().unwrap().files[0].path, Path::new("proj/app/A.kt"));
    }
}
