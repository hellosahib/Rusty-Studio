//! A minimal JVM debugger for Android apps: JDWP over an adb forward (`adb forward tcp:<n>
//! jdwp:<pid>`). No JVM runs on the Mac. std threads and channels only (decisions D2).
//!
//! ```no_run
//! # fn main() -> anyhow::Result<()> {
//! use kiln_debug::{Event, Session, Where};
//! let mut s = Session::attach(8700)?; // the VM is now suspended
//! s.set_breakpoint(&Where::File("MainActivity.kt".into()), 10)?;
//! s.resume()?;
//! if let Some(Event::BreakpointHit { thread, .. }) = s.next_event(None)? {
//!     let frames = s.frames(thread)?;
//!     println!("{:?}", s.locals(&frames[0])?);
//! }
//! s.detach()
//! # }
//! ```

use std::collections::{HashMap, VecDeque};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::Duration;

use anyhow::Result;

pub mod jdwp;

use jdwp::{ABSENT_INFORMATION, Conn, IdSizes, RawEvent, is_error};
pub use jdwp::{Location, Value};

const SUSPEND_THREAD: u8 = 1;
const SUSPEND_ALL: u8 = 2;
const EV_SINGLE_STEP: u8 = 1;
const EV_BREAKPOINT: u8 = 2;
const EV_CLASS_PREPARE: u8 = 8;
const MOD_COUNT: u8 = 1;
const MOD_CLASS_MATCH: u8 = 5;
const MOD_CLASS_EXCLUDE: u8 = 6;
const MOD_LOCATION_ONLY: u8 = 7;
const MOD_STEP: u8 = 10;
const MOD_SOURCE_NAME_MATCH: u8 = 12;

/// Step into skips these, as IDEs do by default.
const STEP_EXCLUDES: &[&str] = &["java.*", "javax.*", "sun.*", "jdk.*", "android.*", "androidx.*", "kotlin.*", "dalvik.*", "libcore.*", "com.android.*"];


/// Where a line breakpoint goes: a source file name (`MainActivity.kt`) or a class
/// (`dev.kiln.multi.MainActivity`, which also covers its nested classes).
#[derive(Debug, Clone, PartialEq)]
pub enum Where {
    File(String),
    Class(String),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum StepKind {
    Over,
    Into,
    Out,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    BreakpointHit { thread: u64, location: Location, file: String, line: i32 },
    StepDone { thread: u64, location: Location, file: String, line: i32 },
    VmDeath,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Thread {
    pub id: u64,
    pub name: String,
    /// JDWP ThreadStatus: 0 zombie, 1 running, 2 sleeping, 3 monitor, 4 wait.
    pub status: i32,
    pub suspended: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Frame {
    pub id: u64,
    pub thread: u64,
    pub location: Location,
    /// Java name, `dev.kiln.multi.MainActivity`.
    pub class: String,
    pub method: String,
    /// Empty when the class has no SourceFile; `line` is -1 when unknown (native frames too).
    pub file: String,
    pub line: i32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Local {
    pub name: String,
    /// JVM signature, `Landroid/os/Bundle;`.
    pub signature: String,
    pub value: Value,
    /// Primitives as written, strings quoted, objects as `Type@id`, `null`.
    pub text: String,
}

struct Method {
    id: u64,
    name: String,
    lines: Option<Vec<(u64, i32)>>,
}

#[derive(Default)]
struct Class {
    signature: Option<String>,
    file: Option<Option<String>>,
    methods: Option<Vec<Method>>,
}

pub struct Session {
    conn: Conn,
    events: Receiver<Vec<u8>>,
    queue: VecDeque<Event>,
    /// ClassPrepare request id → the breakpoint it defers.
    deferred: HashMap<i32, (Where, i32)>,
    steps: HashMap<u64, i32>,
    classes: HashMap<u64, Class>,
    dead: bool,
}

impl Session {
    /// Connects to a forwarded JDWP port and suspends the VM, so breakpoints can be set before
    /// any code runs. Call [`Session::resume`] once they are.
    pub fn attach(port: u16) -> Result<Session> {
        let (mut conn, events) = Conn::connect(port)?;
        let d = conn.cmd(1, 7, conn.w())?;
        let mut r = conn.r(&d);
        let mut id = || -> Result<usize> { Ok(r.i32()? as usize) };
        conn.sz = IdSizes { field: id()?, method: id()?, object: id()?, reftype: id()?, frame: id()? };
        conn.cmd(1, 8, conn.w())?;
        Ok(Session {
            conn,
            events,
            queue: VecDeque::new(),
            deferred: HashMap::new(),
            steps: HashMap::new(),
            classes: HashMap::new(),
            dead: false,
        })
    }

    /// VirtualMachine.Version: (description, vm name).
    pub fn version(&self) -> Result<(String, String)> {
        let d = self.conn.cmd(1, 1, self.conn.w())?;
        let mut r = self.conn.r(&d);
        let desc = r.str()?;
        let (_major, _minor, _ver) = (r.i32()?, r.i32()?, r.str()?);
        Ok((desc, r.str()?))
    }

    /// Sets a line breakpoint in every loaded class that matches, and defers it for classes not
    /// loaded yet. Returns how many locations were set now.
    pub fn set_breakpoint(&mut self, at: &Where, line: i32) -> Result<usize> {
        let w = self.conn.w().u8(EV_CLASS_PREPARE).u8(SUSPEND_THREAD);
        let req = match at {
            // SourceNameMatch also catches classes whose names don't follow the file's
            // (`MainActivityKt`, synthetic lambda classes).
            Where::File(f) => self.set_request(w.i32(1).u8(MOD_SOURCE_NAME_MATCH).str(f)),
            Where::Class(c) => self.set_request(w.i32(1).u8(MOD_CLASS_MATCH).str(c)),
        }?;
        self.deferred.insert(req, (at.clone(), line));
        if let Where::Class(c) = at {
            let w = self.conn.w().u8(EV_CLASS_PREPARE).u8(SUSPEND_THREAD).i32(1).u8(MOD_CLASS_MATCH);
            let req = self.set_request(w.str(&format!("{c}$*")))?;
            self.deferred.insert(req, (at.clone(), line));
        }

        let d = self.conn.cmd(1, 3, self.conn.w())?; // AllClasses
        let mut r = self.conn.r(&d);
        let mut candidates = Vec::new();
        for _ in 0..r.i32()? {
            let (_tag, id, sig, _status) = (r.u8()?, r.reftype()?, r.str()?, r.i32()?);
            if name_may_match(at, &sig) {
                self.classes.entry(id).or_default().signature = Some(sig);
                candidates.push(id);
            }
        }
        let mut n = 0;
        for class in candidates {
            n += self.set_lines_in(class, at, line)?;
        }
        Ok(n)
    }

    pub fn resume(&mut self) -> Result<()> {
        self.conn.cmd(1, 9, self.conn.w())?;
        Ok(())
    }

    /// Steps `thread` by one line and resumes the VM; a [`Event::StepDone`] follows.
    pub fn step(&mut self, thread: u64, kind: StepKind) -> Result<()> {
        self.clear_step(thread)?;
        let depth = match kind {
            StepKind::Into => 0,
            StepKind::Over => 1,
            StepKind::Out => 2,
        };
        let excludes: &[&str] = if kind == StepKind::Into { STEP_EXCLUDES } else { &[] };
        let mut w = self.conn.w().u8(EV_SINGLE_STEP).u8(SUSPEND_ALL).i32(2 + excludes.len() as i32);
        w = w.u8(MOD_STEP).object(thread).i32(1).i32(depth); // size LINE
        for e in excludes {
            w = w.u8(MOD_CLASS_EXCLUDE).str(e);
        }
        // Modifiers apply in order: Count goes last, or an excluded location would use it up.
        let req = self.set_request(w.u8(MOD_COUNT).i32(1))?;
        self.steps.insert(thread, req);
        self.resume()
    }

    pub fn threads(&self) -> Result<Vec<Thread>> {
        let d = self.conn.cmd(1, 4, self.conn.w())?;
        let mut r = self.conn.r(&d);
        let ids: Vec<u64> = (0..r.i32()?).map(|_| r.object()).collect::<Result<_>>()?;
        let mut out = Vec::new();
        for id in ids {
            let name = self.conn.r(&self.conn.cmd(11, 1, self.conn.w().object(id))?).str()?;
            let d = self.conn.cmd(11, 4, self.conn.w().object(id))?;
            let mut r = self.conn.r(&d);
            out.push(Thread { id, name, status: r.i32()?, suspended: r.i32()? == 1 });
        }
        Ok(out)
    }

    /// The thread's frames, innermost first. The thread must be suspended.
    pub fn frames(&mut self, thread: u64) -> Result<Vec<Frame>> {
        let d = self.conn.cmd(11, 6, self.conn.w().object(thread).i32(0).i32(-1))?;
        let mut r = self.conn.r(&d);
        let raw: Vec<(u64, Location)> = (0..r.i32()?).map(|_| Ok((r.frame()?, r.location()?))).collect::<Result<_>>()?;
        let mut out = Vec::new();
        for (id, location) in raw {
            let (file, line) = self.file_line(&location)?;
            let class = java_name(&self.signature(location.class)?);
            let method = self.methods(location.class)?.iter().find(|m| m.id == location.method).map_or("?".into(), |m| m.name.clone());
            out.push(Frame { id, thread, location, class, method, file, line });
        }
        Ok(out)
    }

    /// Locals in scope at the frame's position, plus `this`. Empty for code without a
    /// LocalVariableTable (framework, native).
    pub fn locals(&mut self, frame: &Frame) -> Result<Vec<Local>> {
        let loc = frame.location;
        let vars = match self.conn.cmd(6, 2, self.conn.w().reftype(loc.class).method(loc.method)) {
            Ok(d) => {
                let mut r = self.conn.r(&d);
                let _args = r.i32()?;
                let mut v = Vec::new();
                for _ in 0..r.i32()? {
                    let (start, name, sig, len, slot) = (r.u64()?, r.str()?, r.str()?, r.i32()?, r.i32()?);
                    if start <= loc.index && loc.index < start + len as u64 && name != "this" {
                        v.push((name, sig, slot));
                    }
                }
                v
            }
            Err(e) if is_error(&e, ABSENT_INFORMATION) || is_error(&e, 511) => Vec::new(),
            Err(e) => return Err(e),
        };
        let mut out = Vec::new();
        let this = self.conn.r(&self.conn.cmd(16, 3, self.conn.w().object(frame.thread).frame(frame.id))?).tagged_value()?;
        if this != (Value::Object { tag: b'L', id: 0 }) {
            out.push(("this".to_string(), String::new(), this));
        }
        if !vars.is_empty() {
            let mut w = self.conn.w().object(frame.thread).frame(frame.id).i32(vars.len() as i32);
            for (_, sig, slot) in &vars {
                w = w.i32(*slot).u8(sig.as_bytes()[0]);
            }
            let d = self.conn.cmd(16, 1, w)?;
            let mut r = self.conn.r(&d);
            let _n = r.i32()?;
            for (name, sig, _) in vars {
                out.push((name, sig, r.tagged_value()?));
            }
        }
        out.into_iter()
            .map(|(name, sig, value)| {
                let text = self.text(value)?;
                let signature = if sig.is_empty() { self.object_signature(value)? } else { sig };
                Ok(Local { name, signature, value, text })
            })
            .collect()
    }

    /// The next event, waiting up to `timeout` (forever when `None`). ClassPrepare events for
    /// deferred breakpoints are handled here and never returned. After the VM dies or the
    /// connection drops this keeps returning [`Event::VmDeath`].
    pub fn next_event(&mut self, timeout: Option<Duration>) -> Result<Option<Event>> {
        loop {
            if let Some(e) = self.queue.pop_front() {
                return Ok(Some(e));
            }
            if self.dead {
                return Ok(Some(Event::VmDeath));
            }
            let data = match timeout {
                None => self.events.recv().map_err(|_| RecvTimeoutError::Disconnected),
                Some(t) => self.events.recv_timeout(t),
            };
            let data = match data {
                Ok(d) => d,
                Err(RecvTimeoutError::Timeout) => return Ok(None),
                Err(RecvTimeoutError::Disconnected) => {
                    self.dead = true;
                    continue;
                }
            };
            let (policy, events) = jdwp::parse_composite(&data, self.conn.sz)?;
            let mut resume_thread = None;
            for e in events {
                match e {
                    RawEvent::Breakpoint { thread, loc, .. } => {
                        let (file, line) = self.file_line(&loc)?;
                        self.queue.push_back(Event::BreakpointHit { thread, location: loc, file, line });
                    }
                    RawEvent::Step { thread, loc, .. } => {
                        self.clear_step(thread)?;
                        let (file, line) = self.file_line(&loc)?;
                        self.queue.push_back(Event::StepDone { thread, location: loc, file, line });
                    }
                    RawEvent::ClassPrepare { req, thread, class, signature } => {
                        if let Some((at, line)) = self.deferred.get(&req).cloned() {
                            self.classes.entry(class).or_default().signature = Some(signature);
                            self.set_lines_in(class, &at, line)?;
                        }
                        resume_thread = Some(thread);
                    }
                    RawEvent::VmDeath => self.dead = true,
                    RawEvent::ThreadStart { .. } | RawEvent::ThreadDeath { .. } | RawEvent::VmStart { .. } => {}
                }
            }
            if let (Some(t), SUSPEND_THREAD, true) = (resume_thread, policy, self.queue.is_empty()) {
                self.conn.cmd(11, 3, self.conn.w().object(t))?;
            }
        }
    }

    /// Blocks on [`Session::next_event`] until the VM dies.
    pub fn events(&mut self) -> impl Iterator<Item = Result<Event>> + '_ {
        let mut done = false;
        std::iter::from_fn(move || {
            if done {
                return None;
            }
            let e = self.next_event(None).transpose()?;
            done = matches!(e, Ok(Event::VmDeath) | Err(_));
            Some(e)
        })
    }

    /// VirtualMachine.Dispose: clears every request and resumes the VM.
    pub fn detach(self) -> Result<()> {
        self.conn.cmd(1, 6, self.conn.w())?;
        Ok(())
    }

    fn set_request(&self, w: jdwp::W) -> Result<i32> {
        self.conn.r(&self.conn.cmd(15, 1, w)?).i32()
    }

    fn clear_step(&mut self, thread: u64) -> Result<()> {
        if let Some(req) = self.steps.remove(&thread) {
            self.conn.cmd(15, 2, self.conn.w().u8(EV_SINGLE_STEP).i32(req))?;
        }
        Ok(())
    }

    /// Sets the breakpoint at the first code index of `line` in each method of `class` that has
    /// it (a line can sit in several: a method and a lambda body inlined from it).
    fn set_lines_in(&mut self, class: u64, at: &Where, line: i32) -> Result<usize> {
        if let Where::File(f) = at
            && self.source_file(class)?.as_deref() != Some(f.as_str())
        {
            return Ok(0);
        }
        let ids: Vec<u64> = self.methods(class)?.iter().map(|m| m.id).collect();
        let mut n = 0;
        for m in ids {
            let first = self.lines(class, m)?.iter().filter(|(_, l)| *l == line).map(|(i, _)| *i).min();
            if let Some(index) = first {
                let loc = Location { tag: 1, class, method: m, index };
                let w = self.conn.w().u8(EV_BREAKPOINT).u8(SUSPEND_ALL).i32(1).u8(MOD_LOCATION_ONLY).location(&loc);
                self.set_request(w)?;
                n += 1;
            }
        }
        Ok(n)
    }

    fn signature(&mut self, class: u64) -> Result<String> {
        if let Some(s) = self.classes.get(&class).and_then(|c| c.signature.clone()) {
            return Ok(s);
        }
        let s = self.conn.r(&self.conn.cmd(2, 1, self.conn.w().reftype(class))?).str()?;
        self.classes.entry(class).or_default().signature = Some(s.clone());
        Ok(s)
    }

    fn source_file(&mut self, class: u64) -> Result<Option<String>> {
        if let Some(f) = self.classes.get(&class).and_then(|c| c.file.clone()) {
            return Ok(f);
        }
        let f = match self.conn.cmd(2, 7, self.conn.w().reftype(class)) {
            Ok(d) => Some(self.conn.r(&d).str()?),
            Err(e) if is_error(&e, ABSENT_INFORMATION) => None,
            Err(e) => return Err(e),
        };
        self.classes.entry(class).or_default().file = Some(f.clone());
        Ok(f)
    }

    fn methods(&mut self, class: u64) -> Result<&mut Vec<Method>> {
        if self.classes.get(&class).is_none_or(|c| c.methods.is_none()) {
            let d = self.conn.cmd(2, 5, self.conn.w().reftype(class))?;
            let mut r = self.conn.r(&d);
            let mut v = Vec::new();
            for _ in 0..r.i32()? {
                let (id, name, _sig, _mods) = (r.method()?, r.str()?, r.str()?, r.i32()?);
                v.push(Method { id, name, lines: None });
            }
            self.classes.entry(class).or_default().methods = Some(v);
        }
        Ok(self.classes.get_mut(&class).unwrap().methods.as_mut().unwrap())
    }

    /// The method's line table as (code index, line); empty for native or abstract methods and
    /// code without debug info.
    fn lines(&mut self, class: u64, method: u64) -> Result<Vec<(u64, i32)>> {
        if let Some(l) = self.methods(class)?.iter().find(|m| m.id == method).and_then(|m| m.lines.clone()) {
            return Ok(l);
        }
        let lines = match self.conn.cmd(6, 1, self.conn.w().reftype(class).method(method)) {
            Ok(d) => {
                let mut r = self.conn.r(&d);
                let (_start, _end) = (r.u64()?, r.u64()?);
                (0..r.i32()?).map(|_| Ok((r.u64()?, r.i32()?))).collect::<Result<Vec<_>>>()?
            }
            Err(e) if is_error(&e, ABSENT_INFORMATION) || is_error(&e, 511) => Vec::new(),
            Err(e) => return Err(e),
        };
        if let Some(m) = self.methods(class)?.iter_mut().find(|m| m.id == method) {
            m.lines = Some(lines.clone());
        }
        Ok(lines)
    }

    fn file_line(&mut self, loc: &Location) -> Result<(String, i32)> {
        let file = self.source_file(loc.class)?.unwrap_or_default();
        let lines = self.lines(loc.class, loc.method)?;
        Ok((file, line_at(&lines, loc.index)))
    }

    fn object_signature(&mut self, v: Value) -> Result<String> {
        let Value::Object { id, .. } = v else { return Ok(String::new()) };
        if id == 0 {
            return Ok(String::new());
        }
        let d = self.conn.cmd(9, 1, self.conn.w().object(id))?;
        let mut r = self.conn.r(&d);
        let _tag = r.u8()?;
        let class = r.reftype()?;
        self.signature(class)
    }

    fn text(&mut self, v: Value) -> Result<String> {
        Ok(match v {
            Value::Object { id: 0, .. } => "null".into(),
            Value::Object { tag: b's', id } => {
                let s = self.conn.r(&self.conn.cmd(10, 1, self.conn.w().object(id))?).str()?;
                format!("{s:?}")
            }
            Value::Object { id, .. } => format!("{}@{id:x}", java_name(&self.object_signature(v)?)),
            other => primitive_text(other),
        })
    }
}

fn primitive_text(v: Value) -> String {
    match v {
        Value::Void => "void".into(),
        Value::Boolean(b) => b.to_string(),
        Value::Byte(b) => b.to_string(),
        Value::Char(c) => format!("{:?}", char::from_u32(c as u32).unwrap_or('\u{fffd}')),
        Value::Short(s) => s.to_string(),
        Value::Int(i) => i.to_string(),
        Value::Long(l) => l.to_string(),
        Value::Float(f) => f.to_string(),
        Value::Double(d) => d.to_string(),
        Value::Object { id, .. } => format!("@{id:x}"),
    }
}

/// The line of the nearest line-table entry at or before `index`, -1 if none.
fn line_at(lines: &[(u64, i32)], index: u64) -> i32 {
    lines.iter().filter(|(i, _)| *i <= index).max_by_key(|(i, _)| *i).map_or(-1, |(_, l)| *l)
}

/// `Ldev/kiln/Foo$Bar;` → `dev.kiln.Foo$Bar`; other signatures unchanged.
fn java_name(sig: &str) -> String {
    sig.strip_prefix('L').and_then(|s| s.strip_suffix(';')).map_or(sig.to_string(), |s| s.replace('/', "."))
}

/// Whether a loaded class could hold the breakpoint, by name alone; SourceFile confirms it.
// ponytail: a file's classes are found by name (Foo, Foo$*, FooKt). A loaded class whose name
// doesn't start with the file's stem is missed; ClassPrepare still catches ones loaded later.
fn name_may_match(at: &Where, sig: &str) -> bool {
    let name = java_name(sig);
    match at {
        Where::Class(c) => name == *c || name.strip_prefix(c.as_str()).is_some_and(|r| r.starts_with('$')),
        Where::File(f) => {
            let stem = f.rsplit_once('.').map_or(f.as_str(), |(s, _)| s);
            name.rsplit_once('.').map_or(name.as_str(), |(_, s)| s).starts_with(stem)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_lookup() {
        let lines = [(0, 9), (4, 10), (12, 11), (8, 10)];
        assert_eq!(line_at(&lines, 0), 9);
        assert_eq!(line_at(&lines, 5), 10);
        assert_eq!(line_at(&lines, 12), 11);
        assert_eq!(line_at(&[(3, 7)], 1), -1);
    }

    #[test]
    fn names() {
        assert_eq!(java_name("Ldev/kiln/multi/MainActivity$1;"), "dev.kiln.multi.MainActivity$1");
        assert_eq!(java_name("[I"), "[I");
        let file = Where::File("MainActivity.kt".into());
        assert!(name_may_match(&file, "Ldev/kiln/multi/MainActivity;"));
        assert!(name_may_match(&file, "Ldev/kiln/multi/MainActivity$$ExternalSyntheticLambda0;"));
        assert!(name_may_match(&file, "LMainActivityKt;"));
        assert!(!name_may_match(&file, "Ldev/kiln/multi/OtherActivity;"));
        let class = Where::Class("dev.kiln.Foo".into());
        assert!(name_may_match(&class, "Ldev/kiln/Foo;"));
        assert!(name_may_match(&class, "Ldev/kiln/Foo$Bar;"));
        assert!(!name_may_match(&class, "Ldev/kiln/FooBar;"));
    }

    #[test]
    fn primitives_render() {
        assert_eq!(primitive_text(Value::Char(65)), "'A'");
        assert_eq!(primitive_text(Value::Boolean(false)), "false");
        assert_eq!(primitive_text(Value::Double(0.5)), "0.5");
    }
}
