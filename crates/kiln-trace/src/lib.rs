//! Tracing: where every second goes.
//!
//! Kiln injects [`INIT_SCRIPT`] into every Gradle run. It prints `KILN-TASK <path> <startMs>
//! <endMs> <result>` per task and `KILN-DAEMON <pid>` once per build. Kiln's own steps (build,
//! install, launch) and the task lines go into one Chrome-trace JSON per run, written to
//! `<project>/.kiln/traces/<timestamp>.json` (Perfetto opens it). The last 50 are kept.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub const INIT_SCRIPT: &str = include_str!("kiln.init.gradle.kts");

const KEEP: usize = 50;

/// Write [`INIT_SCRIPT`] to `dir/kiln.init.gradle.kts` if missing or different; return its path.
pub fn install_init_script(dir: &Path) -> io::Result<PathBuf> {
    install_script(dir, "kiln.init.gradle.kts", INIT_SCRIPT)
}

/// Write `text` to `dir/name` unless it is already there: write a temp file, then rename, so a
/// Gradle run starting meanwhile never reads half a script. The temp name is unique per call,
/// because threads of one process (and parallel tests) may install at the same time.
pub fn install_script(dir: &Path, name: &str, text: &str) -> io::Result<PathBuf> {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let path = dir.join(name);
    if fs::read_to_string(&path).ok().as_deref() != Some(text) {
        fs::create_dir_all(dir)?;
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let tmp = dir.join(format!(".{name}.{}.{n}", std::process::id()));
        fs::write(&tmp, text)?;
        fs::rename(&tmp, &path)?;
    }
    Ok(path)
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TaskTiming {
    pub path: String,
    pub start_ms: u64,
    pub end_ms: u64,
    /// EXECUTED, UP-TO-DATE, FROM-CACHE, SKIPPED or FAILED (see kiln.init.gradle.kts).
    pub result: String,
}

/// Parse one `KILN-TASK` line.
pub fn parse_task_line(line: &str) -> Option<TaskTiming> {
    let mut it = line.split_whitespace();
    if it.next()? != "KILN-TASK" {
        return None;
    }
    let (path, start, end, result) = (it.next()?, it.next()?, it.next()?, it.next()?);
    if it.next().is_some() || !path.starts_with(':') {
        return None;
    }
    let (start_ms, end_ms) = (start.parse().ok()?, end.parse().ok()?);
    (end_ms >= start_ms).then(|| TaskTiming {
        path: path.into(),
        start_ms,
        end_ms,
        result: result.into(),
    })
}

/// Parse one `KILN-DAEMON <pid>` line.
pub fn parse_daemon_line(line: &str) -> Option<u32> {
    let mut it = line.split_whitespace();
    if it.next()? != "KILN-DAEMON" {
        return None;
    }
    let pid = it.next()?.parse().ok()?;
    it.next().is_none().then_some(pid)
}

/// One run's timeline.
#[derive(Default)]
pub struct Trace {
    events: Vec<Value>,
}

fn micros(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).unwrap_or_default().as_micros() as u64
}

impl Trace {
    pub fn new() -> Self {
        Self::default()
    }

    /// A complete span ("ph":"X"). `args` holds the exact command, RSS at start and end, etc.
    pub fn span(&mut self, name: &str, cat: &str, start: SystemTime, end: SystemTime, args: Value) {
        let (ts, end) = (micros(start), micros(end));
        let args = if args.is_null() { json!({}) } else { args };
        self.events.push(json!({
            "ph": "X", "name": name, "cat": cat, "ts": ts, "dur": end.saturating_sub(ts),
            "pid": 1, "tid": 1, "args": args,
        }));
    }

    /// Gradle tasks, on their own track (ms in, µs out).
    pub fn tasks(&mut self, tasks: &[TaskTiming]) {
        for t in tasks {
            self.events.push(json!({
                "ph": "X", "name": t.path, "cat": "gradle", "ts": t.start_ms * 1000,
                "dur": t.end_ms.saturating_sub(t.start_ms) * 1000,
                "pid": 1, "tid": 2, "args": { "result": t.result },
            }));
        }
    }

    /// Write `<root>/.kiln/traces/<timestamp>.json`, make sure `<root>/.kiln/.gitignore` holds
    /// `*`, keep the newest 50 traces, and return the path.
    pub fn write(&self, project_root: &Path) -> io::Result<PathBuf> {
        let kiln = project_root.join(".kiln");
        let dir = kiln.join("traces");
        fs::create_dir_all(&dir)?;
        let ignore = kiln.join(".gitignore");
        if !ignore.exists() {
            fs::write(&ignore, "*\n")?;
        }

        let thread = |tid, name| json!({"ph": "M", "name": "thread_name", "pid": 1, "tid": tid, "args": {"name": name}});
        let mut events = vec![thread(1, "kiln"), thread(2, "gradle tasks")];
        events.extend(self.events.iter().cloned());
        let body = serde_json::to_vec(&json!({"traceEvents": events, "displayTimeUnit": "ms"}))?;

        // Names sort by time; on a clash within the same ms, move to the next free ms.
        let mut t = SystemTime::now();
        let (path, mut file) = loop {
            let path = dir.join(format!("{}.json", file_stamp(t)));
            match fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(f) => break (path, f),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => t += Duration::from_millis(1),
                Err(e) => return Err(e),
            }
        };
        file.write_all(&body)?;

        let mut traces = trace_files(&dir);
        traces.sort();
        for old in &traces[..traces.len().saturating_sub(KEEP)] {
            let _ = fs::remove_file(old); // another Rusty Studio process may have pruned it already
        }
        Ok(path)
    }
}

fn trace_files(dir: &Path) -> Vec<PathBuf> {
    let Ok(rd) = fs::read_dir(dir) else {
        return Vec::new();
    };
    rd.filter_map(|e| Some(e.ok()?.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .collect()
}

/// `YYYYmmdd-HHMMSS-mmm` in UTC.
fn file_stamp(t: SystemTime) -> String {
    let ms = t.duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64;
    let (secs, ms) = (ms / 1000, ms % 1000);
    let (days, sod) = (secs / 86_400, secs % 86_400);
    // Howard Hinnant's civil_from_days, for days >= 0.
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z % 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + u64::from(m <= 2);
    format!(
        "{y:04}{m:02}{d:02}-{:02}{:02}{:02}-{ms:03}",
        sod / 3600,
        sod / 60 % 60,
        sod % 60
    )
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Summary {
    pub path: PathBuf,
    pub total_ms: u64,
    /// The ten slowest spans and tasks, slowest first: (name, ms).
    pub slowest: Vec<(String, u64)>,
}

/// The newest trace under `<root>/.kiln/traces`, if any.
pub fn latest(project_root: &Path) -> Option<PathBuf> {
    trace_files(&project_root.join(".kiln").join("traces"))
        .into_iter()
        .max()
}

pub fn summarize(trace: &Path) -> io::Result<Summary> {
    let v: Value = serde_json::from_slice(&fs::read(trace)?)?;
    let mut spans: Vec<(String, u64, u64)> = v["traceEvents"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|e| e["ph"] == "X")
        .filter_map(|e| {
            Some((
                e["name"].as_str()?.to_string(),
                e["ts"].as_u64()?,
                e["dur"].as_u64()?,
            ))
        })
        .collect();
    let start = spans.iter().map(|s| s.1).min().unwrap_or(0);
    let end = spans.iter().map(|s| s.1 + s.2).max().unwrap_or(0);
    spans.sort_by_key(|s| std::cmp::Reverse(s.2));
    Ok(Summary {
        path: trace.to_path_buf(),
        total_ms: (end - start) / 1000,
        slowest: spans
            .into_iter()
            .take(10)
            .map(|(n, _, dur)| (n, dur / 1000))
            .collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("kiln-trace-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn task_line() {
        let t = parse_task_line(
            "  KILN-TASK :app:compileDebugKotlin 1765747812157 1765747814466 TaskSuccessResult\r",
        )
        .unwrap();
        assert_eq!(t.path, ":app:compileDebugKotlin");
        assert_eq!((t.start_ms, t.end_ms), (1765747812157, 1765747814466));
        assert_eq!(t.result, "TaskSuccessResult");
        for bad in [
            "KILN-TASK :a 1 2",
            "KILN-TASK :a 1 2 R extra",
            "KILN-TASK :a x 2 R",
            "KILN-TASK :a 3 2 R",
            "KILN-TASK a 1 2 R",
            "KILN-TASKS :a 1 2 R",
            "> Task :a",
            "",
        ] {
            assert_eq!(parse_task_line(bad), None, "{bad}");
        }
    }

    #[test]
    fn daemon_line() {
        assert_eq!(parse_daemon_line("KILN-DAEMON 12345"), Some(12345));
        assert_eq!(parse_daemon_line("\t KILN-DAEMON 7 "), Some(7));
        for bad in [
            "KILN-DAEMON",
            "KILN-DAEMON x",
            "KILN-DAEMON 1 2",
            "KILN-DAEMONS 1",
            "KILN-DAEMON -1",
        ] {
            assert_eq!(parse_daemon_line(bad), None, "{bad}");
        }
    }

    #[test]
    fn stamps() {
        let at = |ms| file_stamp(UNIX_EPOCH + Duration::from_millis(ms));
        assert_eq!(at(0), "19700101-000000-000");
        assert_eq!(at(1765747812157), "20251214-213012-157");
        assert_eq!(at(1_709_164_800_000), "20240229-000000-000");
        assert_eq!(at(951_782_400_000), "20000229-000000-000");
        assert_eq!(at(951_782_400_000 - 1), "20000228-235959-999");
    }

    #[test]
    fn retention_keeps_newest_50() {
        let root = tmp("retention");
        let mut paths = Vec::new();
        for _ in 0..52 {
            paths.push(Trace::new().write(&root).unwrap());
        }
        let mut left = trace_files(&root.join(".kiln/traces"));
        left.sort();
        assert_eq!(left, paths[2..]);
        assert_eq!(latest(&root).as_ref(), paths.last());
        assert_eq!(
            fs::read_to_string(root.join(".kiln/.gitignore")).unwrap(),
            "*\n"
        );
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn summarize_round_trip() {
        let root = tmp("summary");
        let t0 = UNIX_EPOCH + Duration::from_secs(1_765_747_810);
        let mut trace = Trace::new();
        trace.span(
            "build",
            "kiln",
            t0,
            t0 + Duration::from_millis(4000),
            json!({"cmd": "gradlew"}),
        );
        trace.span(
            "launch",
            "kiln",
            t0 + Duration::from_millis(4500),
            t0 + Duration::from_millis(5000),
            Value::Null,
        );
        let task = |p: &str, s, e| TaskTiming {
            path: p.into(),
            start_ms: s,
            end_ms: e,
            result: "TaskSuccessResult".into(),
        };
        trace.tasks(&[
            task(":app:compileDebugKotlin", 1765747812157, 1765747814466),
            task(":app:packageDebug", 1765747814466, 1765747814616),
        ]);
        let path = trace.write(&root).unwrap();

        let v: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(v["displayTimeUnit"], "ms");
        assert_eq!(v["traceEvents"][3]["tid"], 1);
        assert_eq!(v["traceEvents"][4]["args"]["result"], "TaskSuccessResult");

        let s = summarize(&path).unwrap();
        assert_eq!(s.total_ms, 5000);
        let names: Vec<_> = s.slowest.iter().map(|(n, ms)| (n.as_str(), *ms)).collect();
        assert_eq!(
            names,
            [
                ("build", 4000),
                (":app:compileDebugKotlin", 2309),
                ("launch", 500),
                (":app:packageDebug", 150)
            ]
        );
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn concurrent_installs_all_succeed() {
        let dir = std::env::temp_dir().join(format!("kiln-install-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let hs: Vec<_> = (0..16)
            .map(|i| {
                let dir = dir.clone();
                std::thread::spawn(move || install_script(&dir, "s.kts", if i % 2 == 0 { "a" } else { "b" }).map(|_| ()))
            })
            .collect();
        for h in hs {
            h.join().unwrap().unwrap();
        }
        let left = fs::read_dir(&dir).unwrap().count();
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(left, 1, "temp files left behind");
    }
}
