//! `adb logcat -v epoch,uid` (or `-B`, binary): parsing, filtering, saved filters and stack
//! frames, in Kiln.

use std::collections::VecDeque;
use std::fs;
use std::io::{self, BufRead, Read};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::bail;
use kiln_proc::{Kind, TERM_LADDER};
use serde::{Deserialize, Serialize};

use crate::{Ctx, adb, env, output_timeout};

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
    lines: Lines,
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
            lines: Lines::default(),
            pending: VecDeque::new(),
        }
    }

    /// The entries this text line releases (see [`Matcher::entry`]).
    fn line(&mut self, line: &str, pidof: &mut dyn FnMut() -> Option<u32>) -> Vec<Entry> {
        match self.lines.entry(line) {
            Some(e) => self.entry(e, pidof),
            None => Vec::new(),
        }
    }

    /// The entries this one releases: none, itself, or buffered ones of a newly found pid too.
    fn entry(&mut self, e: Entry, pidof: &mut dyn FnMut() -> Option<u32>) -> Vec<Entry> {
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

/// Text lines to entries. A line that does not parse continues the previous entry's header;
/// "--------- beginning of main" lines are dropped.
#[derive(Default)]
struct Lines {
    prev: Option<Entry>,
}

impl Lines {
    fn entry(&mut self, line: &str) -> Option<Entry> {
        if line.starts_with("--------- ") {
            return None;
        }
        let e = match parse(line) {
            Some(e) => e,
            None => Entry {
                msg: line.to_string(),
                ..self.prev.clone()?
            },
        };
        self.prev = Some(e.clone());
        Some(e)
    }
}

/// Spec v2: `logcat -B` writes `logger_entry` records (v4: u16 len, u16 hdr_size, i32 pid,
/// u32 tid, u32 sec, u32 nsec, u32 lid, u32 uid), each followed by `len` bytes of payload:
/// priority byte, tag\0, message\0. Returns None at a clean end of stream. Records of the binary
/// buffers (events, stats, security) are skipped. A message keeps its newlines, where text mode
/// prints one line per message line.
pub fn read_binary(r: &mut impl Read) -> io::Result<Option<Entry>> {
    loop {
        let mut head = [0u8; 4];
        match r.read_exact(&mut head) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
            Err(e) => return Err(e),
        }
        let len = u16::from_le_bytes([head[0], head[1]]) as usize;
        let hdr_size = u16::from_le_bytes([head[2], head[3]]) as usize;
        // v3 has no uid (24 bytes), v4 has 28; anything else is not a logger_entry.
        if !(24..=128).contains(&hdr_size) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("not a logger_entry (hdr_size {hdr_size})"),
            ));
        }
        let mut rest = vec![0u8; hdr_size - 4 + len];
        r.read_exact(&mut rest)?;
        // Offsets into the header; `rest` starts after len and hdr_size.
        let u32_at = |off: usize| u32::from_le_bytes(rest[off - 4..off].try_into().unwrap());
        let (pid, tid, sec, nsec, lid) = (u32_at(4), u32_at(8), u32_at(12), u32_at(16), u32_at(20));
        let uid = if hdr_size >= 28 { u32_at(24) } else { 0 };
        // log_id: 2 events, 5 stats, 6 security carry binary payloads.
        if matches!(lid, 2 | 5 | 6) {
            continue;
        }
        let payload = &rest[hdr_size - 4..];
        let Some((&prio, text)) = payload.split_first() else {
            continue;
        };
        let mut parts = text.splitn(2, |b| *b == 0);
        let tag = String::from_utf8_lossy(parts.next().unwrap_or_default());
        let msg = parts.next().unwrap_or_default();
        let msg = msg.strip_suffix(&[0]).unwrap_or(msg);
        let msg = String::from_utf8_lossy(msg);
        return Ok(Some(Entry {
            // To the ms, as text mode prints it, so both modes key and join alike.
            epoch: sec as f64 + (nsec / 1_000_000) as f64 / 1000.0,
            uid: uid.to_string(),
            pid,
            tid,
            level: match prio {
                2 => 'V',
                3 => 'D',
                4 => 'I',
                5 => 'W',
                6 => 'E',
                7 => 'F',
                _ => '?',
            },
            tag: tag.into_owned(),
            msg: msg.trim_end_matches('\n').to_string(),
        }));
    }
}

fn dump_args(serial: &str) -> Vec<&str> {
    vec!["-s", serial, "logcat", "-v", "epoch,uid", "-d"]
}

/// `logcat -v epoch,uid` or `exec-out logcat -B` (raw bytes, no tty translation), plus
/// `-T <since>` when resuming.
fn stream_args(serial: &str, binary: bool, since: Option<&str>) -> Vec<String> {
    let mut a = vec!["-s", serial];
    if binary {
        a.extend(["exec-out", "logcat", "-B"]);
    } else {
        a.extend(["logcat", "-v", "epoch,uid"]);
    }
    let mut a: Vec<String> = a.into_iter().map(String::from).collect();
    if let Some(t) = since {
        a.extend(["-T".into(), t.into()]);
    }
    a
}

fn epoch_ms(e: &Entry) -> u64 {
    (e.epoch * 1000.0).round().max(0.0) as u64
}

/// Picks a stream up again after adb hits EOF. `logcat -T <t>` prints from `t` inclusive, to
/// the millisecond, so the reconnect asks for the last ms seen and drops what was already seen:
/// anything older, and the entries of that last ms (a multiset, so identical lines still count).
#[derive(Default)]
struct Resume {
    last_ms: Option<u64>,
    at_last: Vec<String>,
    skip: Option<Vec<String>>,
}

impl Resume {
    fn key(e: &Entry) -> String {
        format!("{} {} {} {}\0{}", e.pid, e.tid, e.level, e.tag, e.msg)
    }

    /// Whether to keep `e`, which the stream just produced.
    fn keep(&mut self, e: &Entry) -> bool {
        let ms = epoch_ms(e);
        if let (Some(skip), Some(last)) = (&mut self.skip, self.last_ms) {
            if ms < last {
                return false;
            }
            if ms == last {
                let key = Self::key(e);
                if let Some(i) = skip.iter().position(|k| *k == key) {
                    skip.swap_remove(i);
                    return false;
                }
            } else {
                self.skip = None;
            }
        }
        match self.last_ms {
            Some(last) if ms < last => {} // out of order across buffers: keep, don't track
            Some(last) if ms == last => self.at_last.push(Self::key(e)),
            _ => {
                self.last_ms = Some(ms);
                self.at_last = vec![Self::key(e)];
            }
        }
        true
    }

    /// The `-T` argument for the next connection; None before anything arrived (full history).
    fn reconnect(&mut self) -> Option<String> {
        let ms = self.last_ms?;
        self.skip = Some(self.at_last.clone());
        Some(format!("{}.{:03}", ms / 1000, ms % 1000))
    }
}

/// Read entries off a logcat child's stdout until EOF.
fn read_entries(out: impl Read, binary: bool, tx: mpsc::Sender<Entry>) {
    let mut r = io::BufReader::new(out);
    if binary {
        while let Ok(Some(e)) = read_binary(&mut r) {
            if tx.send(e).is_err() {
                return;
            }
        }
        return;
    }
    let (mut lines, mut buf) = (Lines::default(), Vec::new());
    loop {
        buf.clear();
        match r.read_until(b'\n', &mut buf) {
            Ok(0) | Err(_) => return,
            Ok(_) => {
                let line = String::from_utf8_lossy(&buf);
                if let Some(e) = lines.entry(line.trim_end_matches(['\n', '\r']))
                    && tx.send(e).is_err()
                {
                    return;
                }
            }
        }
    }
}

/// After this many failed reconnects in a row (device not online, or a connection that ended
/// without a single entry), the device is gone.
const MAX_FAILED_CONNECTS: u32 = 3;

/// `adb -s <serial> get-state` says `device`. `adb logcat` itself waits for an absent device
/// forever, so the reconnect asks first.
fn online(ctx: &Ctx, serial: &str) -> bool {
    let mut c = ctx.env.command(ctx.env.adb());
    c.args(["-s", serial, "get-state"]);
    output_timeout(&mut c, Duration::from_secs(5))
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).trim() == "device")
}

/// The stream loop behind [`stream`] and [`stream_query`]: entries that pass `filter` go to
/// `sink` as `Some`, and an idle 100 ms as `None`; `sink` returns false to stop. When adb hits
/// EOF the stream reconnects with `-T <last ms>`, without duplicates or gaps.
fn pump(
    ctx: &Ctx,
    serial: &str,
    binary: bool,
    filter: &Filter,
    stop: &AtomicBool,
    sink: &mut dyn FnMut(Option<Entry>) -> bool,
) -> anyhow::Result<()> {
    let mut m = Matcher::new(filter);
    let app = filter.package.clone().unwrap_or_default();
    let mut pidof = || adb::pidof(&ctx.env, serial, &app);
    let mut resume = Resume::default();
    let mut failures = 0;
    loop {
        let mut cmd = ctx.env.command(ctx.env.adb());
        cmd.args(stream_args(serial, binary, resume.reconnect().as_deref()))
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = ctx.sup.spawn(Kind::Logcat, &mut cmd)?;
        let pid = child.id();
        let (tx, rx) = mpsc::channel();
        let out = child.stdout.take().unwrap();
        std::thread::spawn(move || read_entries(out, binary, tx));
        let mut got = false;
        let ended = 'read: loop {
            if stop.load(Ordering::Relaxed) {
                break false;
            }
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(e) => {
                    got = true;
                    if !resume.keep(&e) {
                        continue;
                    }
                    let out = m.entry(e, &mut pidof);
                    // A line the filter drops still ends a held message: say so, as idle does.
                    if out.is_empty() && !sink(None) {
                        break false;
                    }
                    for e in out {
                        if !sink(Some(e)) {
                            break 'read false;
                        }
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if !sink(None) {
                        break false;
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break true,
            }
        };
        if !ended {
            // stop() reaps the child: never wait on or kill it afterwards.
            ctx.sup.stop(pid, TERM_LADDER);
            return Ok(());
        }
        let _ = child.wait();
        ctx.sup.forget(pid);
        failures = if got { 0 } else { failures + 1 };
        loop {
            if failures >= MAX_FAILED_CONNECTS {
                bail!("logcat on {serial} ended (device gone?)");
            }
            for _ in 0..10 {
                if stop.load(Ordering::Relaxed) {
                    return Ok(());
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            if online(ctx, serial) {
                break;
            }
            failures += 1;
        }
    }
}

/// Stream `adb -s <serial> logcat -v epoch,uid` (history included, so a line logged before
/// the stream attached still shows) through the supervisor, filtered, one entry per text line.
/// Calls `on_entry` until it returns false or `stop` is set, then stops the logcat child.
/// Reconnects after adb EOF; errors once the device stays gone.
pub fn stream(
    ctx: &Ctx,
    serial: &str,
    filter: &Filter,
    stop: &AtomicBool,
    on_entry: &mut dyn FnMut(Entry) -> bool,
) -> anyhow::Result<()> {
    pump(ctx, serial, false, filter, stop, &mut |e| {
        e.is_none_or(&mut *on_entry)
    })
}

/// Like [`stream`], filtered by a Studio-style [`Query`]. `binary` reads `logcat -B`, whose
/// records are whole messages; text lines of one message are joined (see [`Joiner`]).
pub fn stream_query(
    ctx: &Ctx,
    serial: &str,
    query: &Query,
    binary: bool,
    stop: &AtomicBool,
    on_entry: &mut dyn FnMut(Entry) -> bool,
) -> anyhow::Result<()> {
    let mut j = Joiner::default();
    pump(ctx, serial, binary, &query.filter(), stop, &mut |e| {
        let done = match e {
            Some(e) if binary => Some(e),
            Some(e) => j.push(e),
            None => j.flush(),
        };
        done.filter(|e| query.matches(e)).is_none_or(&mut *on_entry)
    })
}

/// Joins the lines of one multi-line message. Text logcat prints each line of a message (a
/// stack trace) with the same header; consecutive entries with the same epoch, pid, tid, level
/// and tag become one entry whose message holds the lines joined by `\n`. ponytail: two log
/// calls in the same ms from one thread with one tag join too; text mode can't tell them apart
/// (binary mode can, and needs no joining).
#[derive(Default)]
pub struct Joiner {
    held: Option<Entry>,
}

impl Joiner {
    /// Hold `e`; returns the entry it completes, if any.
    pub fn push(&mut self, e: Entry) -> Option<Entry> {
        match &mut self.held {
            Some(h)
                if (h.epoch, h.pid, h.tid, h.level, &h.tag)
                    == (e.epoch, e.pid, e.tid, e.level, &e.tag) =>
            {
                h.msg.push('\n');
                h.msg.push_str(&e.msg);
                None
            }
            _ => self.held.replace(e),
        }
    }

    /// The held entry, once the stream has gone quiet.
    pub fn flush(&mut self) -> Option<Entry> {
        self.held.take()
    }
}

/// The row a console shows above its oldest entry once its ring dropped `dropped` entries.
pub fn dropped_marker(dropped: u64) -> Option<String> {
    match dropped {
        0 => None,
        1 => Some("1 line dropped".into()),
        n => Some(format!("{n} lines dropped")),
    }
}

/// A Studio-style logcat query: `package:mine tag:Foo -tag:Bar level:W some text "two words"`.
/// Terms of different keys must all hold; several `tag:` terms match any of them; free text
/// matches the tag or the message; `-` negates a tag or a text term. Matching ignores case and
/// is by substring, as in Studio with "match case" off.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Query {
    pub package: Option<String>,
    pub level: Option<char>,
    pub tags: Vec<String>,
    pub not_tags: Vec<String>,
    pub text: Vec<String>,
    pub not_text: Vec<String>,
}

impl Query {
    /// `mine` is the project's applicationId, for `package:mine`.
    pub fn parse(q: &str, mine: Option<&str>) -> Result<Query, String> {
        let mut out = Query::default();
        for tok in tokens(q) {
            let (neg, t) = match tok.strip_prefix('-') {
                Some(t) if !t.is_empty() => (true, t),
                _ => (false, tok.as_str()),
            };
            let keyed = t
                .split_once(':')
                .filter(|(k, _)| matches!(*k, "tag" | "level" | "package"));
            let Some((key, value)) = keyed else {
                let list = if neg {
                    &mut out.not_text
                } else {
                    &mut out.text
                };
                list.push(t.to_lowercase());
                continue;
            };
            if value.is_empty() {
                return Err(format!("`{tok}` needs a value"));
            }
            match (key, neg) {
                ("tag", false) => out.tags.push(value.to_lowercase()),
                ("tag", true) => out.not_tags.push(value.to_lowercase()),
                ("level", false) => {
                    let l = value.chars().next().unwrap().to_ascii_uppercase();
                    if !"VDIWEFA".contains(l) {
                        return Err(format!("unknown level `{value}`: use V D I W E F"));
                    }
                    out.level = Some(l);
                }
                ("package", false) if value == "mine" => {
                    let app = mine.ok_or("package:mine needs a project with an applicationId")?;
                    out.package = Some(app.to_string());
                }
                ("package", false) => out.package = Some(value.to_string()),
                _ => return Err(format!("`-{key}:` is not supported")),
            }
        }
        Ok(out)
    }

    /// The part of the query the stream itself applies: the package (following its pid across
    /// restarts) and the minimum level.
    pub fn filter(&self) -> Filter {
        Filter {
            package: self.package.clone(),
            tag: None,
            min_level: self.level,
        }
    }

    /// The tag and text terms (the package and level are the stream's, see [`Query::filter`]).
    pub fn matches(&self, e: &Entry) -> bool {
        if self.tags.is_empty()
            && self.not_tags.is_empty()
            && self.text.is_empty()
            && self.not_text.is_empty()
        {
            return true;
        }
        let (tag, msg) = (e.tag.to_lowercase(), e.msg.to_lowercase());
        let in_either = |t: &String| tag.contains(t.as_str()) || msg.contains(t.as_str());
        (self.tags.is_empty() || self.tags.iter().any(|t| tag.contains(t.as_str())))
            && !self.not_tags.iter().any(|t| tag.contains(t.as_str()))
            && self.text.iter().all(in_either)
            && !self.not_text.iter().any(in_either)
    }
}

/// Split on whitespace; double quotes group words (`tag:"My Tag"`, `"Hello, tap"`).
fn tokens(q: &str) -> Vec<String> {
    let (mut out, mut cur, mut quoted, mut any) = (Vec::new(), String::new(), false, false);
    for c in q.chars() {
        match c {
            '"' => (quoted, any) = (!quoted, true),
            c if c.is_whitespace() && !quoted => {
                if any || !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
                any = false;
            }
            c => cur.push(c),
        }
    }
    if any || !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// A named query the Logcat console offers again.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SavedFilter {
    pub name: String,
    pub query: String,
}

fn filters_path(root: &Path) -> PathBuf {
    root.join(".kiln/logcat-filters.json")
}

/// `<root>/.kiln/logcat-filters.json`; none when missing or unreadable.
pub fn saved_filters(root: &Path) -> Vec<SavedFilter> {
    fs::read(filters_path(root))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

/// Replace the saved filters (atomically: temp file, then rename).
pub fn save_filters(root: &Path, filters: &[SavedFilter]) -> io::Result<()> {
    let path = filters_path(root);
    let kiln = path.parent().unwrap();
    fs::create_dir_all(kiln)?;
    let ignore = kiln.join(".gitignore");
    if !ignore.exists() {
        fs::write(&ignore, "*\n")?;
    }
    let tmp = path.with_extension(format!("json.{}", std::process::id()));
    fs::write(&tmp, serde_json::to_vec_pretty(filters)?)?;
    fs::rename(&tmp, &path)
}

/// One `at a.b.C.m(File.kt:12)` line of a stack trace.
#[derive(Clone, Debug, PartialEq)]
pub struct StackFrame {
    /// `a.b.C`, or `a.b.C$Inner`.
    pub class: String,
    pub method: String,
    pub file: String,
    pub line: u32,
}

/// A stack frame with a file and line; None for `(Native Method)`, `(Unknown Source)` and
/// anything else. A module prefix (`java.base/`, `app//`) is dropped.
pub fn parse_stack_frame(line: &str) -> Option<StackFrame> {
    let s = line.trim_start().strip_prefix("at ")?;
    let (qual, rest) = s.split_once('(')?;
    let qual = qual.rsplit('/').next()?.trim();
    let (class, method) = qual.rsplit_once('.')?;
    let (file, n) = rest.split_once(')')?.0.rsplit_once(':')?;
    Some(StackFrame {
        class: class.to_string(),
        method: method.to_string(),
        file: file.to_string(),
        line: n.parse().ok()?,
    })
}

impl StackFrame {
    /// The source file under one of `source_dirs` (say `app/src/main/java`), by the class's
    /// package. ponytail: Kotlin files outside their package's directory are not found.
    pub fn resolve(&self, source_dirs: &[PathBuf]) -> Option<PathBuf> {
        let package = self.class.rsplit_once('.').map_or("", |(p, _)| p);
        let rel: PathBuf = package.split('.').filter(|s| !s.is_empty()).collect();
        source_dirs
            .iter()
            .map(|d| d.join(&rel).join(&self.file))
            .find(|p| p.is_file())
    }
}

/// One-shot `logcat -d`, filtered, newest `max` entries (MCP).
pub fn dump(
    env: &env::Env,
    serial: &str,
    filter: &Filter,
    max: usize,
) -> anyhow::Result<Vec<Entry>> {
    let mut cmd = env.command(env.adb());
    cmd.args(dump_args(serial));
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

    fn record(lid: u32, prio: u8, tag: &str, msg: &[u8], sec: u32) -> Vec<u8> {
        let mut payload = vec![prio];
        payload.extend(tag.as_bytes());
        payload.push(0);
        payload.extend(msg);
        payload.push(0);
        let mut b = Vec::new();
        b.extend((payload.len() as u16).to_le_bytes());
        b.extend(28u16.to_le_bytes());
        for v in [2020u32, 2021, sec, 157_000_000, lid, 10149] {
            b.extend(v.to_le_bytes());
        }
        b.extend(payload);
        b
    }

    #[test]
    fn reads_binary_records() {
        let mut bytes = record(0, 4, "KilnMulti", b"Hello, tap", 1797267612);
        bytes.extend(record(2, 4, "", &[1, 2, 3, 4], 1797267612)); // events: skipped
        bytes.extend(record(
            3,
            6,
            "AndroidRuntime",
            b"FATAL\n\tat a.B.c(B.kt:3)\n",
            1797267613,
        ));
        let mut r = io::Cursor::new(bytes);
        let e = read_binary(&mut r).unwrap().unwrap();
        assert_eq!(
            (
                e.uid.as_str(),
                e.pid,
                e.tid,
                e.level,
                e.tag.as_str(),
                e.msg.as_str()
            ),
            ("10149", 2020, 2021, 'I', "KilnMulti", "Hello, tap")
        );
        assert_eq!(epoch_ms(&e), 1797267612157);
        let e = read_binary(&mut r).unwrap().unwrap();
        assert_eq!(
            (e.level, e.msg.as_str()),
            ('E', "FATAL\n\tat a.B.c(B.kt:3)")
        );
        assert!(read_binary(&mut r).unwrap().is_none());

        let mut cut = record(0, 4, "T", b"m", 1);
        cut.truncate(cut.len() - 2);
        assert!(read_binary(&mut io::Cursor::new(cut)).is_err());
        assert!(read_binary(&mut io::Cursor::new(b"error: device offline\n".to_vec())).is_err());
    }

    #[test]
    fn resume_skips_what_was_seen() {
        let e = |ms: u64, msg: &str| Entry {
            epoch: ms as f64 / 1000.0,
            uid: "1".into(),
            pid: 1,
            tid: 1,
            level: 'I',
            tag: "T".into(),
            msg: msg.into(),
        };
        let mut r = Resume::default();
        assert_eq!(r.reconnect(), None); // nothing seen: full history again
        r.skip = None;
        for (ms, m) in [(1000, "a"), (1001, "b"), (1001, "dup"), (999, "late")] {
            assert!(r.keep(&e(ms, m)));
        }
        assert_eq!(r.reconnect().as_deref(), Some("1.001"));
        // The replay: older lines and the last ms's lines already seen go; the rest stays.
        let replay = [
            (1000, "a"),
            (1001, "b"),
            (1001, "dup"),
            (1001, "dup"),
            (1001, "new"),
            (1002, "c"),
            (1001, "b"),
        ];
        let kept: Vec<&str> = replay
            .iter()
            .filter(|(ms, m)| r.keep(&e(*ms, m)))
            .map(|(_, m)| *m)
            .collect();
        assert_eq!(kept, ["dup", "new", "c", "b"]);
    }

    #[test]
    fn joins_stack_traces() {
        let mut lines = Lines::default();
        let mut j = Joiner::default();
        let mut out = Vec::new();
        for l in [
            "1.0 10149 2020 2020 E AndroidRuntime: FATAL EXCEPTION: main",
            "1.0 10149 2020 2020 E AndroidRuntime: java.lang.IllegalStateException: boom",
            "1.0 10149 2020 2020 E AndroidRuntime: \tat dev.kiln.multi.MainActivity.onCreate(MainActivity.kt:12)",
            "1.0 10149 2020 2021 E AndroidRuntime: other thread",
            "1.1 10149 2020 2020 I KilnMulti: next",
        ] {
            out.extend(lines.entry(l).and_then(|e| j.push(e)));
        }
        out.extend(j.flush());
        let msgs: Vec<&str> = out.iter().map(|e| e.msg.as_str()).collect();
        assert_eq!(
            msgs,
            [
                "FATAL EXCEPTION: main\njava.lang.IllegalStateException: boom\n\tat dev.kiln.multi.MainActivity.onCreate(MainActivity.kt:12)",
                "other thread",
                "next"
            ]
        );
        assert_eq!(j.flush(), None);
    }

    #[test]
    fn queries() {
        let q = Query::parse(
            r#"package:mine tag:Kiln -tag:KilnNoise level:warn crash -"not me" tag:"My Tag""#,
            Some("dev.kiln.multi"),
        )
        .unwrap();
        assert_eq!(q.package.as_deref(), Some("dev.kiln.multi"));
        assert_eq!(q.level, Some('W'));
        assert_eq!(
            (q.tags.clone(), q.not_tags.clone()),
            (
                vec!["kiln".to_string(), "my tag".into()],
                vec!["kilnnoise".to_string()]
            )
        );
        assert_eq!(
            (q.text.clone(), q.not_text.clone()),
            (vec!["crash".to_string()], vec!["not me".to_string()])
        );
        assert_eq!(q.filter().min_level, Some('W'));
        let e = |tag: &str, msg: &str| Entry {
            epoch: 1.0,
            uid: "1".into(),
            pid: 1,
            tid: 1,
            level: 'E',
            tag: tag.into(),
            msg: msg.into(),
        };
        assert!(q.matches(&e("KilnMulti", "a CRASH here")));
        assert!(q.matches(&e("My Tag", "crash")));
        assert!(!q.matches(&e("KilnNoise", "crash")));
        assert!(!q.matches(&e("Other", "crash")));
        assert!(!q.matches(&e("KilnMulti", "crash, but not me")));
        assert!(!q.matches(&e("KilnMulti", "fine")));
        assert!(Query::parse("", None).unwrap().matches(&e("x", "y")));
        // A colon that isn't a key is text.
        assert_eq!(Query::parse("http://x", None).unwrap().text, ["http://x"]);
        for bad in [
            "package:mine",
            "level:loud",
            "tag:",
            "-level:W",
            "-package:x",
        ] {
            assert!(Query::parse(bad, None).is_err(), "{bad}");
        }
    }

    #[test]
    fn saved_filters_round_trip() {
        let root = std::env::temp_dir().join(format!("kiln-filters-{}", std::process::id()));
        assert!(saved_filters(&root).is_empty());
        let f = vec![SavedFilter {
            name: "Mine".into(),
            query: "package:mine level:W".into(),
        }];
        save_filters(&root, &f).unwrap();
        assert_eq!(saved_filters(&root), f);
        assert_eq!(
            fs::read_to_string(root.join(".kiln/.gitignore")).unwrap(),
            "*\n"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn stack_frames() {
        let f = parse_stack_frame(
            "\tat dev.kiln.multi.MainActivity$onCreate$1.onClick(MainActivity.kt:14)",
        )
        .unwrap();
        assert_eq!(
            (f.class.as_str(), f.method.as_str(), f.file.as_str(), f.line),
            (
                "dev.kiln.multi.MainActivity$onCreate$1",
                "onClick",
                "MainActivity.kt",
                14
            )
        );
        assert_eq!(
            parse_stack_frame("at java.base/java.lang.Thread.run(Thread.java:840)")
                .unwrap()
                .class,
            "java.lang.Thread"
        );
        assert_eq!(
            parse_stack_frame("\tat android.os.HwBinder.getService(Native Method)"),
            None
        );
        assert_eq!(parse_stack_frame("FATAL EXCEPTION: main"), None);

        let root = std::env::temp_dir().join(format!("kiln-frames-{}", std::process::id()));
        let src = root.join("app/src/main/java");
        fs::create_dir_all(src.join("dev/kiln/multi")).unwrap();
        fs::write(src.join("dev/kiln/multi/MainActivity.kt"), "").unwrap();
        let dirs = [root.join("core/src/main/java"), src.clone()];
        assert_eq!(
            f.resolve(&dirs),
            Some(src.join("dev/kiln/multi/MainActivity.kt"))
        );
        assert_eq!(
            parse_stack_frame("at a.Other.m(Other.kt:1)")
                .unwrap()
                .resolve(&dirs),
            None
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn dropped_markers() {
        assert_eq!(dropped_marker(0), None);
        assert_eq!(dropped_marker(1).unwrap(), "1 line dropped");
        assert_eq!(dropped_marker(4096).unwrap(), "4096 lines dropped");
    }

    /// Binary and text dumps of the same device agree: every text line in the window both
    /// cover is one line of a binary message, with the same ms, pid, tid, level and tag.
    #[test]
    fn live_binary_matches_text() {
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
        let run = |args: &[&str]| {
            let mut c = env.command(env.adb());
            c.args(["-s", &d.serial]).args(args);
            output_timeout(&mut c, Duration::from_secs(30))
                .unwrap()
                .stdout
        };
        let bin = run(&["exec-out", "logcat", "-d", "-B"]);
        let text = run(&["logcat", "-d", "-v", "epoch,uid"]);
        let key = |e: &Entry, line: &str| {
            format!(
                "{} {} {} {} {}: {line}",
                epoch_ms(e),
                e.pid,
                e.tid,
                e.level,
                e.tag
            )
        };
        let mut r = io::Cursor::new(bin);
        let mut b: Vec<(u64, String)> = Vec::new();
        while let Some(e) = read_binary(&mut r).unwrap() {
            // A message ending in "\n" prints an empty last line in text mode; the binary
            // reader drops it, so empty lines are left out on both sides.
            b.extend(e.msg.split('\n').filter(|l| !l.is_empty()).map(|l| (epoch_ms(&e), key(&e, l))));
        }
        let mut lines = Lines::default();
        let t: Vec<(u64, String)> = String::from_utf8_lossy(&text)
            .lines()
            .filter_map(|l| lines.entry(l))
            .filter(|e| !e.msg.is_empty())
            .map(|e| (epoch_ms(&e), key(&e, &e.msg)))
            .collect();
        if b.len() < 100 || t.len() < 100 {
            eprintln!("skipped: too few lines to compare (buffer cleared?)");
            return;
        }
        // The window both dumps cover: the buffer moved between the two runs.
        let lo = b
            .iter()
            .map(|x| x.0)
            .min()
            .unwrap()
            .max(t.iter().map(|x| x.0).min().unwrap())
            + 1;
        let hi = b
            .iter()
            .map(|x| x.0)
            .max()
            .unwrap()
            .min(t.iter().map(|x| x.0).max().unwrap())
            - 1;
        let window = |v: &[(u64, String)]| {
            let mut w: Vec<String> = v
                .iter()
                .filter(|x| (lo..=hi).contains(&x.0))
                .map(|x| x.1.clone())
                .collect();
            w.sort();
            w
        };
        let (bw, tw) = (window(&b), window(&t));
        let missing: Vec<&String> = tw.iter().filter(|l| bw.binary_search(l).is_err()).collect();
        eprintln!(
            "binary {} lines, text {} lines in the shared window; {} text lines not in binary",
            bw.len(),
            tw.len(),
            missing.len()
        );
        if tw.len() < 100 {
            eprintln!("skipped: too few lines to compare (buffer cleared?)");
            return;
        }
        assert!(missing.is_empty(), "{:?}", &missing[..missing.len().min(5)]);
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
