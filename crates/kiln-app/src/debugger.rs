//! The debugger: one thread owns the `kiln_debug::Session` on a debug launch's JDWP forward.
//! The UI sends it [`Cmd`]s and gets [`DbgEv`]s back over the app's event channel.

use std::sync::mpsc::{Receiver, Sender, TryRecvError, channel};
use std::thread;
use std::time::Duration;

use anyhow::Result;
use kiln_debug::{BpState, Breakpoint, Event, Frame, Local, Session, StepKind, Thread, Where};

use crate::services::Ev;

pub enum Cmd {
    Break(Where, i32),
    Unbreak(Where, i32),
    Resume,
    Step(StepKind),
    /// Show the locals of this frame of the stopped thread.
    Select(usize),
    Detach,
}

pub enum DbgEv {
    /// Attached to the VM (its name).
    Attached(String),
    Breakpoints(Vec<Breakpoint>),
    Stopped(Stop),
    Locals(usize, Vec<Local>),
    Running,
    /// The session is over: detached, the VM died, or an error.
    Ended(Option<String>),
}

pub struct Stop {
    /// "Breakpoint" or "Step".
    pub reason: &'static str,
    pub thread: u64,
    pub threads: Vec<Thread>,
    pub frames: Vec<Frame>,
    /// Locals of the innermost frame.
    pub locals: Vec<Local>,
}

/// The UI's handle on the debugger thread.
pub struct Debugger {
    tx: Sender<Cmd>,
    done: Receiver<()>,
}

impl Debugger {
    pub fn send(&self, c: Cmd) {
        let _ = self.tx.send(c);
    }

    /// Detach (the VM clears our requests and resumes) and wait up to `wait` for the thread to
    /// finish, so the forward is removed only after.
    pub fn detach(self, wait: Duration) {
        let _ = self.tx.send(Cmd::Detach);
        let _ = self.done.recv_timeout(wait);
    }
}

/// Attach on `port`, set `breakpoints`, resume the VM (it waits after `am start -D`).
pub fn start(port: u16, breakpoints: Vec<(Where, i32)>, tx: Sender<Ev>) -> Debugger {
    let (cmd_tx, cmds) = channel();
    let (done_tx, done) = channel::<()>();
    thread::spawn(move || {
        let _done = done_tx; // dropped, so `done` wakes, when the thread ends
        let send = |e| tx.send(Ev::Dbg(e)).is_ok();
        let err = run(port, breakpoints, &cmds, &send).err().map(|e| format!("{e:#}"));
        send(DbgEv::Ended(err));
    });
    Debugger { tx: cmd_tx, done }
}

fn run(port: u16, breakpoints: Vec<(Where, i32)>, cmds: &Receiver<Cmd>, send: &dyn Fn(DbgEv) -> bool) -> Result<()> {
    let mut s = Session::attach(port)?;
    let (_, vm) = s.version()?;
    send(DbgEv::Attached(vm));
    // `set` is every breakpoint the session has (it can't clear one); `active` the ones the user
    // still wants. A hit on a line that is no longer active is resumed without stopping.
    let (mut set, mut active) = (Vec::new(), Vec::new());
    for (at, line) in breakpoints {
        s.set_breakpoint(&at, line)?;
        set.push((at.clone(), line));
        active.push((at, line));
    }
    let mut shown = s.breakpoints().to_vec();
    send(DbgEv::Breakpoints(shown.clone()));
    s.resume()?;
    let mut stopped: Option<(u64, Vec<Frame>)> = None;
    loop {
        loop {
            let c = match cmds.try_recv() {
                Ok(c) => c,
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => Cmd::Detach,
            };
            match c {
                Cmd::Break(at, line) => {
                    if !set.contains(&(at.clone(), line)) {
                        s.set_breakpoint(&at, line)?;
                        set.push((at.clone(), line));
                    }
                    active.push((at, line));
                }
                Cmd::Unbreak(at, line) => active.retain(|b| *b != (at.clone(), line)),
                Cmd::Resume => {
                    if stopped.take().is_some() {
                        s.resume()?;
                        send(DbgEv::Running);
                    }
                }
                Cmd::Step(kind) => {
                    if let Some((thread, _)) = stopped.take() {
                        s.step(thread, kind)?;
                        send(DbgEv::Running);
                    }
                }
                Cmd::Select(ix) => {
                    if let Some(f) = stopped.as_ref().and_then(|(_, frames)| frames.get(ix)) {
                        let locals = s.locals(f)?;
                        send(DbgEv::Locals(ix, locals));
                    }
                }
                Cmd::Detach => {
                    // After the VM died there is nothing to detach from.
                    let _ = s.detach();
                    return Ok(());
                }
            }
        }
        if s.breakpoints() != shown.as_slice() {
            shown = s.breakpoints().to_vec();
            send(DbgEv::Breakpoints(shown.clone()));
        }
        let (reason, thread) = match s.next_event(Some(Duration::from_millis(50)))? {
            None => continue,
            Some(Event::VmDeath) => return Ok(()),
            Some(Event::BreakpointHit { thread, file, line, .. }) => {
                if !active.iter().any(|(at, l)| *l == line && matches!(at, Where::File { name, .. } if *name == file)) {
                    s.resume()?;
                    continue;
                }
                ("Breakpoint", thread)
            }
            Some(Event::StepDone { thread, .. }) => ("Step", thread),
        };
        let frames = s.frames(thread)?;
        let locals = match frames.first() {
            Some(f) => s.locals(f)?,
            None => Vec::new(),
        };
        let threads = s.threads()?;
        stopped = Some((thread, frames.clone()));
        if !send(DbgEv::Stopped(Stop { reason, thread, threads, frames, locals })) {
            let _ = s.detach();
            return Ok(());
        }
    }
}

/// The session's state for the breakpoint at `file:line` (a file name, `MainActivity.kt`).
pub fn state_of(bps: &[Breakpoint], file: &str, line: i32) -> Option<BpState> {
    bps.iter().find(|b| b.line == line && matches!(&b.at, Where::File { name, .. } if name == file)).map(|b| b.state)
}

/// How a breakpoint shows in the gutter.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Mark {
    /// Set in at least one loaded class.
    Set,
    /// Not attached yet, or its class has not loaded.
    Pending,
    /// The file's classes have no code on the line.
    NoCode,
}

/// The gutter mark and the words for a breakpoint whose session state is `state` (None: no
/// session yet).
pub fn describe(state: Option<BpState>) -> (Mark, String) {
    match state {
        None => (Mark::Pending, "set when the debugger attaches".into()),
        Some(BpState::Pending) => (Mark::Pending, "pending: its class has not loaded yet".into()),
        Some(BpState::NoCode { nearest: Some(n) }) => (Mark::NoCode, format!("no code on this line (nearest: {n})")),
        Some(BpState::NoCode { nearest: None }) => (Mark::NoCode, "no code on this line".into()),
        Some(BpState::Set { locations: 1 }) => (Mark::Set, "set".into()),
        Some(BpState::Set { locations }) => (Mark::Set, format!("set at {locations} locations")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gutter_marks() {
        let file = |n: &str| Where::File { name: n.into(), package: Some("dev.kiln.multi".into()) };
        let bps = vec![
            Breakpoint { at: file("MainActivity.kt"), line: 20, state: BpState::Set { locations: 1 } },
            Breakpoint { at: file("MainActivity.kt"), line: 17, state: BpState::NoCode { nearest: Some(19) } },
            Breakpoint { at: file("Other.kt"), line: 20, state: BpState::Pending },
            Breakpoint { at: Where::Class("dev.kiln.multi.Counter".into()), line: 21, state: BpState::Set { locations: 1 } },
        ];
        let d = |f: &str, l: i32| describe(state_of(&bps, f, l));
        assert_eq!(d("MainActivity.kt", 20), (Mark::Set, "set".into()));
        assert_eq!(d("MainActivity.kt", 17), (Mark::NoCode, "no code on this line (nearest: 19)".into()));
        assert_eq!(d("Other.kt", 20).0, Mark::Pending);
        // Not in the session (not attached, or a Class breakpoint): pending until attach.
        assert_eq!(d("MainActivity.kt", 21), (Mark::Pending, "set when the debugger attaches".into()));
        assert_eq!(describe(Some(BpState::Set { locations: 2 })).1, "set at 2 locations");
        assert_eq!(describe(Some(BpState::NoCode { nearest: None })).0, Mark::NoCode);
    }
}
