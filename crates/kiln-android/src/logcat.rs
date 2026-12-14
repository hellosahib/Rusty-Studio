//! `adb logcat -v epoch,uid`: parsing and filtering in Kiln.

use std::collections::VecDeque;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use kiln_proc::{Kind, TERM_LADDER};
use serde::{Deserialize, Serialize};

use crate::{Ctx, adb, env, output_timeout, pump_lines};

/// `1797267612.157 10149  2020  2020 I KilnHello: onCreate`
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    pub epoch: f64,
    pub uid: String,
    pub pid: u32,
    pub tid: u32,
    pub level: char,
    pub tag: String,
    pub msg: String,
}

/// The spec's regex; a line that does not match continues the previous entry.
///
/// `^\s*(\d+\.\d+)\s+(\S+)\s+(\d+)\s+(\d+)\s+([VDIWEFA])\s+(.*?): (.*)$`, by hand. The tag is
/// trimmed: logcat pads short tags to 8 columns.
pub fn parse(line: &str) -> Option<Entry> {
    let mut rest = line.trim_start();
    let mut field = || {
        let end = rest.find(char::is_whitespace)?;
        let f = &rest[..end];
        rest = rest[end..].trim_start();
        Some(f)
    };
    let epoch = field()?;
    let (secs, frac) = epoch.split_once('.')?;
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if !digits(secs) || !digits(frac) {
        return None;
    }
    let uid = field()?.to_string();
    let pid = field().filter(|f| digits(f))?.parse().ok()?;
    let tid = field().filter(|f| digits(f))?.parse().ok()?;
    let level = field()
        .filter(|f| f.len() == 1 && "VDIWEFA".contains(*f))?
        .chars()
        .next()?;
    let (tag, msg) = rest.split_once(": ")?;
    Some(Entry {
        epoch: epoch.parse().ok()?,
        uid,
        pid,
        tid,
        level,
        tag: tag.trim_end().to_string(),
        msg: msg.to_string(),
    })
}

#[derive(Clone, Debug, Default)]
pub struct Filter {
    /// Keep only this app's pid; re-resolved with pidof when the app restarts.
    pub package: Option<String>,
    pub tag: Option<String>,
    /// Minimum level, one of VDIWEF.
    pub min_level: Option<char>,
}

fn rank(level: char) -> usize {
    "VDIWEFA".find(level).unwrap_or(0)
}

/// Turns raw lines into filtered entries. The package filter keeps the app's pids: the first
/// from pidof (asked at most once a second until it answers), and after a restart the new pid,
/// recognised by the app's uid, which a matched line taught us. Until the first pid is known,
/// entries wait in a bounded buffer, so the app's first lines are not lost to the rate limit.
struct Matcher<'a> {
    filter: &'a Filter,
    pids: Vec<u32>,
    uid: Option<String>,
    last_lookup: Option<Instant>,
    prev: Option<Entry>,
    pending: VecDeque<Entry>,
}

/// ponytail: lines older than this many entries before pidof answers are dropped.
const PENDING: usize = 5000;

impl<'a> Matcher<'a> {
    fn new(filter: &'a Filter) -> Self {
        Matcher {
            filter,
            pids: Vec::new(),
            uid: None,
            last_lookup: None,
            prev: None,
            pending: VecDeque::new(),
        }
    }

    /// The entries this line releases: none, itself, or buffered ones of a newly found pid too.
    fn line(&mut self, line: &str, pidof: &mut dyn FnMut() -> Option<u32>) -> Vec<Entry> {
        if line.starts_with("--------- ") {
            return Vec::new(); // "--------- beginning of main"
        }
        let e = match parse(line) {
            Some(e) => e,
            // A continuation: the previous entry's header with this text.
            None => match &self.prev {
                Some(p) => Entry {
                    msg: line.to_string(),
                    ..p.clone()
                },
                None => return Vec::new(),
            },
        };
        self.prev = Some(e.clone());
        if self
            .filter
            .min_level
            .is_some_and(|m| rank(e.level) < rank(m))
            || self.filter.tag.as_ref().is_some_and(|t| *t != e.tag)
        {
            return Vec::new();
        }
        if self.filter.package.is_none() {
            return vec![e];
        }
        if let Some(uid) = &self.uid {
            // A new pid with the app's uid is the app after a restart.
            if *uid != e.uid {
                return Vec::new();
            }
            if !self.pids.contains(&e.pid) {
                self.pids.push(e.pid);
            }
            return vec![e];
        }
        let mut out: Vec<Entry> = Vec::new();
        if !self.pids.contains(&e.pid)
            && self
                .last_lookup
                .is_none_or(|t| t.elapsed() >= Duration::from_secs(1))
        {
            self.last_lookup = Some(Instant::now());
            if let Some(pid) = pidof().filter(|p| !self.pids.contains(p)) {
                self.pids.push(pid);
                // Only a newly found pid can release buffered lines.
                let (mine, rest): (Vec<_>, Vec<_>) =
                    self.pending.drain(..).partition(|p| p.pid == pid);
                out = mine;
                self.pending = rest.into();
            }
        }
        if self.pids.contains(&e.pid) {
            out.push(e);
        } else {
            if self.pending.len() == PENDING {
                self.pending.pop_front();
            }
            self.pending.push_back(e);
        }
        if let Some(first) = out.first() {
            self.uid = Some(first.uid.clone());
            self.pending.clear();
        }
        out
    }
}

fn logcat_args(serial: &str, dump: bool) -> Vec<&str> {
    let mut a = vec!["-s", serial, "logcat", "-v", "epoch,uid"];
    if dump {
        a.push("-d");
    }
    a
}

/// Stream `adb -s <serial> logcat -v epoch,uid` (history included, so a line logged before
/// the stream attached still shows) through the supervisor, filtered. Calls `on_entry` until
/// it returns false or `stop` is set, then stops the logcat child.
pub fn stream(
    ctx: &Ctx,
    serial: &str,
    filter: &Filter,
    stop: &AtomicBool,
    on_entry: &mut dyn FnMut(Entry) -> bool,
) -> anyhow::Result<()> {
    let mut cmd = ctx.env.command(ctx.env.adb());
    cmd.args(logcat_args(serial, false))
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = ctx.sup.spawn(Kind::Logcat, &mut cmd)?;
    let pid = child.id();
    let (tx, rx) = mpsc::channel();
    let out = child.stdout.take().unwrap();
    std::thread::spawn(move || pump_lines(out, tx));

    let mut m = Matcher::new(filter);
    let app = filter.package.clone().unwrap_or_default();
    let mut pidof = || adb::pidof(&ctx.env, serial, &app);
    let ended = loop {
        if stop.load(Ordering::Relaxed) {
            break false;
        }
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(line) => {
                if !m.line(&line, &mut pidof).into_iter().all(&mut *on_entry) {
                    break false;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break true,
        }
    };
    if ended {
        let _ = child.wait();
        ctx.sup.forget(pid);
        // ponytail: no reconnect with -T <last epoch> yet; the caller restarts the stream.
        anyhow::bail!("logcat on {serial} ended (device gone?)");
    }
    // stop() reaps the child: never wait on or kill it afterwards.
    ctx.sup.stop(pid, TERM_LADDER);
    Ok(())
}

/// One-shot `logcat -d`, filtered, newest `max` entries (MCP).
pub fn dump(
    env: &env::Env,
    serial: &str,
    filter: &Filter,
    max: usize,
) -> anyhow::Result<Vec<Entry>> {
    let mut cmd = env.command(env.adb());
    cmd.args(logcat_args(serial, true));
    let out = output_timeout(&mut cmd, Duration::from_secs(30))?;
    anyhow::ensure!(
        out.status.success(),
        "adb logcat -d failed: {}",
        String::from_utf8_lossy(&out.stderr).trim()
    );
    let app = filter.package.clone().unwrap_or_default();
    let mut pidof = || adb::pidof(env, serial, &app);
    let mut m = Matcher::new(filter);
    let mut keep = VecDeque::with_capacity(max.min(4096));
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        for e in m.line(line, &mut pidof) {
            if keep.len() == max {
                keep.pop_front();
            }
            if max > 0 {
                keep.push_back(e);
            }
        }
    }
    Ok(keep.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn parses_sample() {
        let e = parse("1797267612.157 10149  2020  2020 I KilnHello: onCreate").unwrap();
        assert_eq!(e.epoch, 1797267612.157);
        assert_eq!(
            (e.uid.as_str(), e.pid, e.tid, e.level),
            ("10149", 2020, 2020, 'I')
        );
        assert_eq!((e.tag.as_str(), e.msg.as_str()), ("KilnHello", "onCreate"));
        // Padded tag, a colon in the message, an empty message, a named uid.
        let e = parse("  1797267612.200  root   612   640 W Zygote  : a: b").unwrap();
        assert_eq!(
            (e.uid.as_str(), e.tag.as_str(), e.msg.as_str()),
            ("root", "Zygote", "a: b")
        );
        assert_eq!(parse("1.0 1000 1 1 D x: ").unwrap().msg, "");
        for bad in [
            "--------- beginning of main",
            "\tat dev.kiln.Foo.bar(Foo.kt:3)",
            "1 1000 1 1 I t: m",
            "1.0 u 1 1 X t: m",
        ] {
            assert_eq!(parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn filters_follow_the_app() {
        let f = Filter {
            package: Some("dev.kiln.hello".into()),
            tag: None,
            min_level: Some('I'),
        };
        let mut m = Matcher::new(&f);
        let mut lookups = 0;
        let mut pidof = || {
            lookups += 1;
            Some(2020)
        };
        let mut run = |m: &mut Matcher, l: &str| {
            m.line(l, &mut pidof)
                .into_iter()
                .map(|e| (e.pid, e.msg))
                .collect::<Vec<_>>()
        };
        assert_eq!(run(&mut m, "--------- beginning of main"), []);
        assert_eq!(run(&mut m, "1.0 1000 500 500 I system: other app"), []);
        assert_eq!(
            run(&mut m, "1.1 10149 2020 2020 I KilnHello: onCreate"),
            [(2020, "onCreate".into())]
        );
        assert_eq!(
            run(&mut m, "1.2 10149 2020 2020 D KilnHello: too quiet"),
            []
        );
        // A stack trace line continues the previous entry.
        assert_eq!(
            run(&mut m, "1.3 10149 2020 2020 E AndroidRuntime: FATAL"),
            [(2020, "FATAL".into())]
        );
        let at = "\tat dev.kiln.hello.MainActivity.onCreate";
        assert_eq!(run(&mut m, at), [(2020, at.into())]);
        // Restart: a new pid with the app's uid is followed without another lookup.
        assert_eq!(
            run(&mut m, "2.0 10149 3030 3030 I KilnHello: onCreate"),
            [(3030, "onCreate".into())]
        );
        assert_eq!(run(&mut m, "2.1 1000 500 500 I system: other app"), []);
        drop(run);
        assert_eq!(lookups, 1);

        let tag = Filter {
            tag: Some("KilnHello".into()),
            ..Default::default()
        };
        let mut m = Matcher::new(&tag);
        let mut never = || -> Option<u32> { panic!("no package filter, no pidof") };
        assert_eq!(m.line("1.0 1 1 1 V KilnHello: x", &mut never).len(), 1);
        assert!(m.line("1.0 1 1 1 V Other: x", &mut never).is_empty());
    }

    /// The stream attaches before the app runs: its first lines arrive inside pidof's rate
    /// limit, wait in the buffer, and come out once a later lookup finds the pid.
    #[test]
    fn early_lines_wait_for_pidof() {
        let f = Filter {
            package: Some("dev.kiln.hello".into()),
            ..Default::default()
        };
        let mut m = Matcher::new(&f);
        let mut answers = vec![Some(3030), None]; // popped from the back: None first
        let mut pidof = || answers.pop().flatten();
        assert!(
            m.line("1.0 1000 500 500 I system: before the app", &mut pidof)
                .is_empty()
        );
        // Inside the rate limit: no lookup, buffered.
        assert!(
            m.line("1.1 10149 3030 3030 I KilnHello: onCreate", &mut pidof)
                .is_empty()
        );
        m.last_lookup = None; // a second passed
        let out: Vec<_> = m
            .line("1.2 10149 3030 3030 I KilnHello: onResume", &mut pidof)
            .into_iter()
            .map(|e| e.msg)
            .collect();
        assert_eq!(out, ["onCreate", "onResume"]);
        assert_eq!(m.uid.as_deref(), Some("10149"));
        assert!(m.pending.is_empty());
    }

    /// Against a real device when one is online: devices() fills api/abi, dump honours max.
    #[test]
    fn live_dump() {
        let Ok(env) = crate::env::detect(Path::new(env!("CARGO_MANIFEST_DIR"))) else {
            return;
        };
        let Some(d) = adb::devices(&env)
            .ok()
            .and_then(|ds| ds.into_iter().find(|d| d.state == "device"))
        else {
            eprintln!("skipped: no device online");
            return;
        };
        assert!(d.api.is_some() && d.abi.is_some(), "{d:?}");
        let all = dump(&env, &d.serial, &Filter::default(), 50).unwrap();
        assert!(all.len() <= 50);
        let warn = Filter {
            min_level: Some('W'),
            ..Default::default()
        };
        assert!(
            dump(&env, &d.serial, &warn, 20)
                .unwrap()
                .iter()
                .all(|e| "WEFA".contains(e.level))
        );
    }
}
