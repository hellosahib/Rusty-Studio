//! A minimal JVM debugger for Android apps: JDWP over an adb forward (`adb forward tcp:<n>
//! jdwp:<pid>`). No JVM runs on the Mac. std threads and channels only (decisions D2).
//!
//! ```no_run
//! # fn main() -> anyhow::Result<()> {
//! use kiln_debug::{BpState, Event, Session, Where};
//! let mut s = Session::attach(8700)?; // the VM is now suspended
//! let at = Where::File { name: "MainActivity.kt".into(), package: Some("dev.kiln.multi".into()) };
//! match s.set_breakpoint(&at, 10)?.state {
//!     BpState::Pending => println!("pending: no loaded class compiled from MainActivity.kt yet"),
//!     BpState::NoCode { nearest } => println!("no code on line 10 (nearest: {nearest:?})"),
//!     BpState::Set { locations } => println!("{locations} location(s)"),
//! }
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

/// Where a line breakpoint goes: a source file or a class (`dev.kiln.multi.MainActivity`, which
/// also covers its nested classes).
#[derive(Debug, Clone, PartialEq)]
pub enum Where {
    /// `name` is the file name (`MainActivity.kt`). `package` comes from the file's `package`
    /// line ([`package_of`]); every loaded class in exactly that package is a candidate, which
    /// covers other classes declared in the file, `ComposableSingletons$…` and `@file:JvmName`.
    /// Without it, loaded classes are found by the file's stem only.
    File { name: String, package: Option<String> },
    Class(String),
}

/// A line breakpoint. Its state moves on as classes load: a class from the file that has the
/// line sets it.
#[derive(Debug, Clone, PartialEq)]
pub struct Breakpoint {
    pub at: Where,
    pub line: i32,
    pub state: BpState,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum BpState {
    /// No class compiled from the file (or the named class) has loaded yet.
    Pending,
    /// Classes from the file have loaded, but none has code on the line. `nearest` is the
    /// closest line that has code in them (the later one on a tie).
    NoCode { nearest: Option<i32> },
    Set { locations: usize },
}

impl Breakpoint {
    pub fn pending(&self) -> bool {
        self.state == BpState::Pending
    }
}

impl BpState {
    /// The state after one more matching class: `n` locations set in it, `near` its nearest line.
    fn add(self, n: usize, near: Option<i32>, line: i32) -> BpState {
        match self {
            BpState::Set { locations } => BpState::Set { locations: locations + n },
            _ if n > 0 => BpState::Set { locations: n },
            BpState::NoCode { nearest } => BpState::NoCode { nearest: nearest_line(nearest.into_iter().chain(near), line) },
            BpState::Pending => BpState::NoCode { nearest: near },
        }
    }
}

/// The line closest to `target`; on a tie the later one, where execution goes next.
fn nearest_line(lines: impl IntoIterator<Item = i32>, target: i32) -> Option<i32> {
    lines.into_iter().filter(|l| *l > 0).min_by_key(|l| ((l - target).abs(), *l < target))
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
    breakpoints: Vec<Breakpoint>,
    /// ClassPrepare request id → index in `breakpoints`.
    deferred: HashMap<i32, usize>,
    /// Breakpoint request ids set for each entry of `breakpoints` (same index).
    bp_requests: Vec<Vec<i32>>,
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
            breakpoints: Vec::new(),
            deferred: HashMap::new(),
            bp_requests: Vec::new(),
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
    /// loaded yet. Returns its state now; [`Session::breakpoints`] has it as later loads set it.
    pub fn set_breakpoint(&mut self, at: &Where, line: i32) -> Result<Breakpoint> {
        let idx = self.breakpoints.len();
        self.breakpoints.push(Breakpoint { at: at.clone(), line, state: BpState::Pending });
        self.bp_requests.push(Vec::new());
        let w = self.conn.w().u8(EV_CLASS_PREPARE).u8(SUSPEND_THREAD);
        let req = match at {
            // SourceNameMatch also catches classes whose names don't follow the file's
            // (`MainActivityKt`, synthetic lambda classes).
            Where::File { name, .. } => self.set_request(w.i32(1).u8(MOD_SOURCE_NAME_MATCH).str(name)),
            Where::Class(c) => self.set_request(w.i32(1).u8(MOD_CLASS_MATCH).str(c)),
        }?;
        self.deferred.insert(req, idx);
        if let Where::Class(c) = at {
            let w = self.conn.w().u8(EV_CLASS_PREPARE).u8(SUSPEND_THREAD).i32(1).u8(MOD_CLASS_MATCH);
            let req = self.set_request(w.str(&format!("{c}$*")))?;
            self.deferred.insert(req, idx);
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
        for class in candidates {
            self.add_class(idx, class)?;
        }
        Ok(self.breakpoints[idx].clone())
    }

    pub fn breakpoints(&self) -> &[Breakpoint] {
        &self.breakpoints
    }

    /// Removes the breakpoint set at `at`:`line`: its breakpoint requests in the VM and the
    /// class-load requests that would set it later. False when there was none.
    pub fn clear_breakpoint(&mut self, at: &Where, line: i32) -> Result<bool> {
        let Some(idx) = self.breakpoints.iter().position(|b| b.at == *at && b.line == line) else {
            return Ok(false);
        };
        for req in self.bp_requests.remove(idx) {
            self.conn.cmd(15, 2, self.conn.w().u8(EV_BREAKPOINT).i32(req))?;
        }
        let prepares: Vec<i32> = self.deferred.iter().filter(|(_, i)| **i == idx).map(|(r, _)| *r).collect();
        for req in prepares {
            self.deferred.remove(&req);
            self.conn.cmd(15, 2, self.conn.w().u8(EV_CLASS_PREPARE).i32(req))?;
        }
        self.breakpoints.remove(idx);
        // Entries after `idx` moved down one.
        self.deferred.values_mut().filter(|i| **i > idx).for_each(|i| *i -= 1);
        Ok(true)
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
                        if let Some(&idx) = self.deferred.get(&req) {
                            self.classes.entry(class).or_default().signature = Some(signature);
                            self.add_class(idx, class)?;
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

    fn add_class(&mut self, idx: usize, class: u64) -> Result<()> {
        let Breakpoint { at, line, state } = self.breakpoints[idx].clone();
        if let Some((reqs, near)) = self.set_lines_in(class, &at, line)? {
            self.breakpoints[idx].state = state.add(reqs.len(), near, line);
            self.bp_requests[idx].extend(reqs);
        }
        Ok(())
    }

    /// Sets the breakpoint at the first code index of `line` in each method of `class` that has
    /// it (a line can sit in several: a method and a lambda body inlined from it).
    fn set_lines_in(&mut self, class: u64, at: &Where, line: i32) -> Result<Option<(Vec<i32>, Option<i32>)>> {
        if let Where::File { name, .. } = at
            && self.source_file(class)?.as_deref() != Some(name.as_str())
        {
            return Ok(None);
        }
        let ids: Vec<u64> = self.methods(class)?.iter().map(|m| m.id).collect();
        let (mut reqs, mut near) = (Vec::new(), None);
        for m in ids {
            let lines = self.lines(class, m)?;
            near = nearest_line(near.into_iter().chain(lines.iter().map(|(_, l)| *l)), line);
            let first = lines.iter().filter(|(_, l)| *l == line).map(|(i, _)| *i).min();
            if let Some(index) = first {
                let loc = Location { tag: 1, class, method: m, index };
                let w = self.conn.w().u8(EV_BREAKPOINT).u8(SUSPEND_ALL).i32(1).u8(MOD_LOCATION_ONLY).location(&loc);
                reqs.push(self.set_request(w)?);
            }
        }
        Ok(Some((reqs, near)))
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

/// The package a Kotlin or Java source declares, `""` for the default package. Comments and
/// file annotations (`@file:JvmName`) may precede the `package` line.
pub fn package_of(source: &str) -> String {
    let mut in_block = false;
    for line in source.lines() {
        let mut l = line.trim();
        if in_block {
            let Some((_, rest)) = l.split_once("*/") else { continue };
            in_block = false;
            l = rest.trim();
        }
        if let Some(rest) = l.strip_prefix("/*") {
            match rest.split_once("*/") {
                Some((_, after)) => l = after.trim(),
                None => {
                    in_block = true;
                    continue;
                }
            }
        }
        if let Some(rest) = l.strip_prefix("package ") {
            let p = rest.split("//").next().unwrap_or_default();
            return p.trim().trim_end_matches(';').trim().replace('`', "");
        }
        if l.starts_with("import ") || l.contains("class ") || l.starts_with("fun ") {
            break;
        }
    }
    String::new()
}

/// Whether a loaded class could hold the breakpoint, by name alone; SourceFile confirms it.
fn name_may_match(at: &Where, sig: &str) -> bool {
    if !sig.starts_with('L') {
        return false;
    }
    let name = java_name(sig);
    let (pkg, simple) = name.rsplit_once('.').unwrap_or(("", &name));
    match at {
        Where::Class(c) => name == *c || name.strip_prefix(c.as_str()).is_some_and(|r| r.starts_with('$')),
        Where::File { package: Some(p), .. } => pkg == p,
        // ponytail: without the package only Foo, Foo$*, FooKt match; a class `Bar` in Foo.kt
        // that is already loaded is missed (one loaded later is still caught on ClassPrepare).
        Where::File { name: f, package: None } => simple.starts_with(f.rsplit_once('.').map_or(f.as_str(), |(s, _)| s)),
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
        let file = Where::File { name: "MainActivity.kt".into(), package: None };
        assert!(name_may_match(&file, "Ldev/kiln/multi/MainActivity;"));
        assert!(name_may_match(&file, "Ldev/kiln/multi/MainActivity$$ExternalSyntheticLambda0;"));
        assert!(name_may_match(&file, "LMainActivityKt;"));
        assert!(!name_may_match(&file, "Ldev/kiln/multi/OtherActivity;"));
        let file = Where::File { name: "MainActivity.kt".into(), package: Some("dev.kiln.multi".into()) };
        assert!(name_may_match(&file, "Ldev/kiln/multi/Counter;"));
        assert!(name_may_match(&file, "Ldev/kiln/multi/ComposableSingletons$MainActivityKt;"));
        assert!(!name_may_match(&file, "Ldev/kiln/multi/ui/Theme;"));
        assert!(!name_may_match(&file, "Ldev/kiln/Other;"));
        assert!(!name_may_match(&file, "[Ldev/kiln/multi/Counter;"));
        let default = Where::File { name: "Main.kt".into(), package: Some(String::new()) };
        assert!(name_may_match(&default, "LMainKt;"));
        assert!(!name_may_match(&default, "Ldev/MainKt;"));
        let class = Where::Class("dev.kiln.Foo".into());
        assert!(name_may_match(&class, "Ldev/kiln/Foo;"));
        assert!(name_may_match(&class, "Ldev/kiln/Foo$Bar;"));
        assert!(!name_may_match(&class, "Ldev/kiln/FooBar;"));
    }

    #[test]
    fn nearest_line_and_state() {
        assert_eq!(nearest_line([9, 10, 11, 13, 14, 15, 20], 12), Some(13));
        assert_eq!(nearest_line([10, 20], 17), Some(20));
        assert_eq!(nearest_line([10, 20], 13), Some(10));
        assert_eq!(nearest_line([0, -1, 30], 2), Some(30));
        assert_eq!(nearest_line([], 5), None);
        let s = BpState::Pending.add(0, Some(15), 17);
        assert_eq!(s, BpState::NoCode { nearest: Some(15) });
        let s = s.add(0, Some(18), 17);
        assert_eq!(s, BpState::NoCode { nearest: Some(18) });
        let s = s.add(2, Some(17), 17);
        assert_eq!(s, BpState::Set { locations: 2 });
        assert_eq!(s.add(0, Some(3), 17), BpState::Set { locations: 2 });
        assert_eq!(s.add(1, Some(17), 17), BpState::Set { locations: 3 });
    }

    #[test]
    fn package_parse() {
        let kt = "/* Licence\n * package not.this\n */\n@file:JvmName(\"Utils\")\n\npackage dev.kiln.multi // app\n\nimport x.Y\n";
        assert_eq!(package_of(kt), "dev.kiln.multi");
        assert_eq!(package_of("// c\npackage dev.kiln.core;\npublic final class Greeter {}"), "dev.kiln.core");
        assert_eq!(package_of("package `dev`.`in`.x\n"), "dev.in.x");
        assert_eq!(package_of("/* a */ package a.b\n"), "a.b");
        assert_eq!(package_of("import a.B\nclass C\n// package late.one\n"), "");
        assert_eq!(package_of("fun main() {}\n"), "");
    }

    #[test]
    fn primitives_render() {
        assert_eq!(primitive_text(Value::Char(65)), "'A'");
        assert_eq!(primitive_text(Value::Boolean(false)), "false");
        assert_eq!(primitive_text(Value::Double(0.5)), "0.5");
    }
}
