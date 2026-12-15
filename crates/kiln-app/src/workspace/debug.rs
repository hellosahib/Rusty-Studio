//! Debugger UI: line breakpoints from the gutter, a session on each debug launch, and the
//! console's Debug pane (threads, frames, locals, breakpoints, Resume and Step).

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

use gpui::{Context, FontWeight, Hsla, Window, div, prelude::*, px};
use kiln_android::build::{Problem, Severity};
use kiln_android::logcat::StackFrame;
use kiln_debug::{Breakpoint, StepKind, Where};

use super::{EXIT_CODE, Pane, Status, Workspace, icon_button};
use crate::debugger::{self, Cmd, DbgEv, Debugger, Mark, Stop};
use crate::theme::{MONO_FONT, Palette};

#[derive(Default)]
pub struct DebugUi {
    /// The user's breakpoints, file and 1-based line. They are the truth: the session's
    /// states are matched to them by file name and line.
    pub breakpoints: Vec<(PathBuf, i32)>,
    session: Option<Debugger>,
    vm: Option<String>,
    states: Vec<Breakpoint>,
    stop: Option<Stop>,
    frame: usize,
}

/// A breakpoint for the session: the file's name and the package its source declares.
fn where_for(path: &Path) -> Where {
    let package = std::fs::read_to_string(path).ok().map(|s| kiln_debug::package_of(&s));
    Where::File { name: file_name(path), package }
}

fn file_name(path: &Path) -> String {
    path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

/// The first file called `name` under `dirs` (build output and hidden directories skipped).
pub fn find_source(dirs: &[PathBuf], name: &str) -> Option<PathBuf> {
    fn walk(dir: &Path, name: &str) -> Option<PathBuf> {
        for e in std::fs::read_dir(dir).ok()?.flatten() {
            let n = e.file_name();
            let n = n.to_string_lossy();
            let t = e.file_type().ok()?;
            if t.is_file() && n == name {
                return Some(e.path());
            }
            if t.is_dir() && !n.starts_with('.') && n != "build"
                && let Some(p) = walk(&e.path(), name)
            {
                return Some(p);
            }
        }
        None
    }
    dirs.iter().find_map(|d| walk(d, name))
}

impl Workspace {
    pub(super) fn toggle_breakpoint(&mut self, path: PathBuf, line: i32, cx: &mut Context<Self>) {
        let at = where_for(&path);
        let bps = &mut self.dbg.breakpoints;
        if let Some(ix) = bps.iter().position(|(p, l)| *p == path && *l == line) {
            bps.remove(ix);
            eprintln!("kiln-app: breakpoint {}:{line} removed", file_name(&path));
            if let Some(s) = &self.dbg.session {
                s.send(Cmd::Unbreak(at, line));
            }
        } else {
            bps.push((path.clone(), line));
            eprintln!("kiln-app: breakpoint {}:{line} added", file_name(&path));
            if let Some(s) = &self.dbg.session {
                s.send(Cmd::Break(at, line));
            }
        }
        self.sync_marks(cx);
    }

    /// The breakpoint at the editor's cursor (⌘F8).
    pub(super) fn toggle_at_cursor(&mut self, cx: &mut Context<Self>) {
        let Some(ed) = &self.editor else { return };
        let ed = ed.read(cx);
        if let (Some(path), Some((line, _))) = (ed.active_path().map(Path::to_path_buf), ed.line_col()) {
            self.toggle_breakpoint(path, line as i32 + 1, cx);
        }
    }

    /// `--break File.kt:LINE`: find the file in the project's sources.
    pub(super) fn add_scripted_breakpoint(&mut self, spec: &str, cx: &mut Context<Self>) -> bool {
        let Some((name, line)) = spec.rsplit_once(':').and_then(|(f, l)| Some((f, l.parse::<i32>().ok()?))) else {
            eprintln!("kiln-app: --break wants <File.kt>:<line>, got {spec}");
            return false;
        };
        let path = if name.contains('/') { Some(PathBuf::from(name)) } else { find_source(&self.source_dirs(), name) };
        match path.filter(|p| p.is_file()) {
            Some(p) => {
                eprintln!("kiln-app: --break {spec}: {}", p.display());
                self.toggle_breakpoint(p, line, cx);
                true
            }
            None => {
                eprintln!("kiln-app: --break {spec}: {name} is not in this project's sources");
                false
            }
        }
    }

    /// Gutter marks and the execution line, pushed to the editor.
    pub(super) fn sync_marks(&mut self, cx: &mut Context<Self>) {
        let attached = self.dbg.vm.is_some();
        let marks = self
            .dbg
            .breakpoints
            .iter()
            .map(|(p, l)| {
                let state = attached.then(|| debugger::state_of(&self.dbg.states, &file_name(p), *l)).flatten();
                (p.clone(), (*l - 1).max(0) as usize, debugger::describe(state).0)
            })
            .collect();
        let exec = self.dbg.stop.as_ref().and_then(|s| s.frames.get(self.dbg.frame)).and_then(|f| Some((self.frame_path(f)?, (f.line - 1).max(0) as usize)));
        if let Some(ed) = &self.editor {
            ed.update(cx, |ed, cx| {
                ed.breakpoints = marks;
                ed.exec = exec;
                cx.notify();
            });
        }
    }

    fn frame_path(&self, f: &kiln_debug::Frame) -> Option<PathBuf> {
        if f.line < 0 || f.file.is_empty() {
            return None;
        }
        // A breakpoint's own file first: Kotlin files need not sit in their package's directory.
        let set = self.dbg.breakpoints.iter().map(|(p, _)| p).find(|p| file_name(p) == f.file && where_for(p) == Where::File { name: f.file.clone(), package: Some(package_part(&f.class)) });
        set.cloned().or_else(|| StackFrame { class: f.class.clone(), method: f.method.clone(), file: f.file.clone(), line: f.line as u32 }.resolve(&self.source_dirs()))
    }

    /// A debug launch is up: attach with the breakpoints set so far.
    pub(super) fn attach_debugger(&mut self, port: u16) {
        let bps = self.dbg.breakpoints.iter().map(|(p, l)| (where_for(p), *l)).collect();
        self.dbg.session = self.services.debugger(port, bps);
    }

    /// Detach, then remove the forward (in that order, off the UI thread).
    pub(super) fn end_debug(&mut self, cx: &mut Context<Self>) {
        let session = self.dbg.session.take();
        if let Some(fwd) = self.debug.take() {
            self.services.end_debug(fwd, session);
        }
        self.dbg.vm = None;
        self.dbg.stop = None;
        self.sync_marks(cx);
    }

    /// Quit: the same, synchronously.
    pub(super) fn end_debug_now(&mut self) {
        if let Some(s) = self.dbg.session.take() {
            s.detach(std::time::Duration::from_secs(2));
            eprintln!("kiln-app: debugger detached");
        }
    }

    pub(super) fn debug_cmd(&mut self, c: Cmd, cx: &mut Context<Self>) {
        if self.dbg.stop.is_none() && !matches!(c, Cmd::Detach) {
            return;
        }
        if let (Cmd::Select(ix), Some(s)) = (&c, &self.dbg.stop) {
            if *ix >= s.frames.len() {
                return;
            }
            self.dbg.frame = *ix;
            self.sync_marks(cx);
        }
        if let Some(s) = &self.dbg.session {
            s.send(c);
        }
    }

    pub(super) fn on_dbg(&mut self, ev: DbgEv, window: &mut Window, cx: &mut Context<Self>) {
        match ev {
            DbgEv::Attached(vm) => {
                eprintln!("kiln-app: debugger attached to {vm}");
                self.status = Status::Done { ok: true, title: "Debugger Attached".into(), detail: vm.clone() };
                self.dbg.vm = Some(vm);
            }
            DbgEv::Breakpoints(b) => {
                for (p, l) in &self.dbg.breakpoints {
                    let name = file_name(p);
                    let (old, new) = (debugger::state_of(&self.dbg.states, &name, *l), debugger::state_of(&b, &name, *l));
                    if old != new {
                        eprintln!("kiln-app: breakpoint {name}:{l}: {}", debugger::describe(new).1);
                    }
                }
                self.dbg.states = b;
            }
            DbgEv::Stopped(s) => {
                let at = s.frames.first().map(|f| format!("{}:{}", f.file, f.line)).unwrap_or_default();
                let thread = s.threads.iter().find(|t| t.id == s.thread).map_or("?".to_string(), |t| t.name.clone());
                eprintln!("kiln-app: paused ({}) at {at} on thread {thread}", s.reason);
                for (i, f) in s.frames.iter().take(6).enumerate() {
                    eprintln!("kiln-app:   #{i} {}.{} ({}:{})", f.class, f.method, f.file, f.line);
                }
                for l in &s.locals {
                    eprintln!("kiln-app:   {} = {}", l.name, l.text);
                }
                let path = s.frames.first().and_then(|f| self.frame_path(f));
                self.status = Status::Done { ok: true, title: format!("Paused · {}", s.reason), detail: at };
                self.dbg.stop = Some(s);
                self.dbg.frame = 0;
                self.pane = Pane::Debug;
                if let (Some(path), Some(f)) = (path, self.dbg.stop.as_ref().and_then(|s| s.frames.first())) {
                    let p = Problem { severity: Severity::Warning, file: Some(path), line: Some(f.line.max(1) as u32), col: None, message: String::new(), source: "debugger".into() };
                    self.open_problem(&p, window, cx);
                }
                if self.auto.expect_hit {
                    let step = self.auto.step.take().filter(|_| self.dbg.stop.as_ref().is_some_and(|s| s.reason == "Breakpoint"));
                    match step {
                        Some(kind) => {
                            eprintln!("kiln-app: step {kind:?}");
                            self.debug_cmd(Cmd::Step(kind), cx);
                        }
                        None => {
                            self.auto.expect_hit = false;
                            cx.quit();
                        }
                    }
                }
            }
            DbgEv::Locals(ix, locals) => {
                if let Some(s) = &mut self.dbg.stop {
                    s.locals = locals;
                    self.dbg.frame = ix;
                }
            }
            DbgEv::Running => {
                self.dbg.stop = None;
                self.status = Status::Done { ok: true, title: "Debugger Attached".into(), detail: "running".into() };
            }
            DbgEv::Ended(err) => {
                let msg = match err {
                    Some(e) => format!("Debugger: {e}"),
                    None => "Debugger detached".into(),
                };
                eprintln!("kiln-app: {msg}");
                self.note = Some(msg);
                self.dbg.session = None;
                self.dbg.vm = None;
                self.dbg.stop = None;
                if self.auto.expect_hit {
                    EXIT_CODE.store(1, Ordering::Relaxed);
                    cx.quit();
                }
            }
        }
        self.sync_marks(cx);
    }

    pub(super) fn debug_pane(&self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let stopped = self.dbg.stop.is_some();
        let state = match (&self.dbg.vm, &self.dbg.stop) {
            (None, _) if self.debug.is_some() => "Attaching…".to_string(),
            (None, _) => "Not attached. Product › Run with Debugger starts a session; click the gutter to set breakpoints.".into(),
            (Some(vm), None) => format!("Running · {vm}"),
            (Some(_), Some(s)) => {
                let t = s.threads.iter().find(|t| t.id == s.thread).map_or("?", |t| t.name.as_str());
                format!("Paused ({}) on thread {t}", s.reason.to_lowercase())
            }
        };
        let btn = |id: &'static str, ic: &'static str, tip: &'static str, cmd: fn() -> Cmd| {
            icon_button(id, ic, 14., if stopped { p.accent } else { p.muted }, p)
                .size(px(26.))
                .when(!stopped, |d| d.opacity(0.5))
                .child(div().text_size(px(11.)).child(tip))
                .w_auto()
                .px(px(8.))
                .gap(px(4.))
                .on_click(cx.listener(move |w, _, _, cx| w.debug_cmd(cmd(), cx)))
        };
        let header = |t: &'static str| div().pb(px(4.)).text_size(px(11.)).font_weight(FontWeight::SEMIBOLD).text_color(p.muted).child(t);
        let column = |id: &'static str, w: Option<f32>| {
            let d = div().id(id).h_full().overflow_y_scroll().flex().flex_col().pr(px(12.)).border_r_1().border_color(p.hair).text_size(px(12.));
            match w {
                Some(w) => d.w(px(w)).flex_none(),
                None => d.flex_1().min_w(px(0.)),
            }
        };
        let row = |on: bool| div().h(px(20.)).px(px(6.)).flex().items_center().gap(px(6.)).rounded(px(5.)).whitespace_nowrap().when(on, |d| d.bg(p.accent_tint));
        let (threads, frames, locals) = match &self.dbg.stop {
            Some(s) => (s.threads.as_slice(), s.frames.as_slice(), s.locals.as_slice()),
            None => (&[][..], &[][..], &[][..]),
        };
        let stopped_thread = self.dbg.stop.as_ref().map(|s| s.thread);
        div()
            .size_full()
            .flex()
            .flex_col()
            .gap(px(6.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .child(btn("dbg-resume", "play", "Resume F9", || Cmd::Resume))
                    .child(btn("dbg-over", "right", "Step Over F8", || Cmd::Step(StepKind::Over)))
                    .child(btn("dbg-into", "down", "Step Into F7", || Cmd::Step(StepKind::Into)))
                    .child(btn("dbg-out", "right", "Step Out ⇧F8", || Cmd::Step(StepKind::Out)))
                    .child(div().ml(px(8.)).text_size(px(12.)).text_color(p.muted).truncate().child(state)),
            )
            .child(
                div()
                    .flex_1()
                    .min_h(px(0.))
                    .flex()
                    .gap(px(12.))
                    .font_family(MONO_FONT)
                    .child(column("dbg-threads", Some(170.)).child(header("Threads")).children(threads.iter().map(|t| {
                        row(Some(t.id) == stopped_thread).child(div().truncate().child(t.name.clone())).when(t.suspended, |d| d.child(div().text_color(p.muted).child("‖")))
                    })))
                    .child(column("dbg-frames", None).child(header("Frames")).children(frames.iter().enumerate().map(|(ix, f)| {
                        let class = f.class.rsplit('.').next().unwrap_or(&f.class).to_string();
                        let at = if f.line < 0 { f.file.clone() } else { format!("{}:{}", f.file, f.line) };
                        row(ix == self.dbg.frame)
                            .id(("dbg-frame", ix))
                            .when(is_synthetic(&f.class, &f.method), |d| d.text_color(p.muted))
                            .on_click(cx.listener(move |w, _, _, cx| w.debug_cmd(Cmd::Select(ix), cx)))
                            .child(format!("{class}.{}", f.method))
                            .child(div().text_color(p.muted).child(at))
                    })))
                    .child(column("dbg-locals", None).child(header("Variables")).children(locals.iter().map(|l| {
                        row(false).child(div().text_color(p.ty).child(l.name.clone())).child("=").child(div().truncate().child(l.text.clone()))
                    })))
                    .child(column("dbg-bps", Some(260.)).border_r_0().child(header("Breakpoints")).children(self.dbg.breakpoints.iter().enumerate().map(|(ix, (path, line))| {
                        let name = file_name(path);
                        let state = self.dbg.vm.is_some().then(|| debugger::state_of(&self.dbg.states, &name, *line)).flatten();
                        let (mark, label) = debugger::describe(state);
                        let (path, line) = (path.clone(), *line);
                        let target = path.clone();
                        row(false)
                            .id(("dbg-bp", ix))
                            .on_click(cx.listener(move |w, _, window, cx| {
                                let p = Problem { severity: Severity::Warning, file: Some(target.clone()), line: Some(line as u32), col: None, message: String::new(), source: "breakpoint".into() };
                                w.open_problem(&p, window, cx);
                            }))
                            .child(dot(mark, p))
                            .child(format!("{name}:{line}"))
                            .child(div().text_color(p.muted).truncate().font_family(crate::theme::UI_FONT).child(label))
                            .child(
                                div()
                                    .id(("dbg-bp-x", ix))
                                    .ml_auto()
                                    .on_click(cx.listener(move |w, _, _, cx| {
                                        cx.stop_propagation();
                                        w.toggle_breakpoint(path.clone(), line, cx);
                                    }))
                                    .child(crate::icons::icon("x", 10., p.muted)),
                            )
                    }))),
            )
    }
}

/// Compiler-made frames (D8/R8 lambda classes, javac lambda bodies, accessors), shown muted
/// like Studio so the user's own frames stand out.
pub fn is_synthetic(class: &str, method: &str) -> bool {
    method.starts_with("lambda$")
        || method.starts_with("access$")
        || [class, method].iter().any(|s| s.contains("$r8$lambda$"))
        || class.contains("$$ExternalSynthetic")
        || class.contains("$$Lambda")
}

/// `dev.kiln.multi.MainActivity$1` → `dev.kiln.multi`.
fn package_part(class: &str) -> String {
    class.rsplit_once('.').map_or(String::new(), |(p, _)| p.to_string())
}

/// The gutter's breakpoint dot: filled when set, hollow while pending, grey with no code.
pub fn dot(mark: Mark, p: &Palette) -> impl IntoElement {
    let red: Hsla = p.err;
    let d = div().size(px(10.)).flex_none().rounded_full();
    match mark {
        Mark::Set => d.bg(red),
        Mark::Pending => d.border_2().border_color(red),
        Mark::NoCode => d.bg(p.muted).opacity(0.6),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_sources() {
        let root = std::env::temp_dir().join(format!("kiln-app-find-{}", std::process::id()));
        let src = root.join("app/src/main/java/dev/kiln");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(root.join("app/build/gen")).unwrap();
        std::fs::write(root.join("app/build/gen/Main.kt"), "package gen\n").unwrap();
        std::fs::write(src.join("Main.kt"), "package dev.kiln\nclass Main\n").unwrap();
        assert_eq!(find_source(&[root.join("app")], "Main.kt"), Some(src.join("Main.kt")));
        assert_eq!(find_source(&[root.join("app")], "Gone.kt"), None);
        assert_eq!(where_for(&src.join("Main.kt")), Where::File { name: "Main.kt".into(), package: Some("dev.kiln".into()) });
        assert_eq!(package_part("dev.kiln.multi.MainActivity$1"), "dev.kiln.multi");
        for (class, method) in [
            ("dev.kiln.multi.MainActivity$$ExternalSyntheticLambda0", "onClick"),
            ("dev.kiln.multi.MainActivity", "$r8$lambda$Qx1"),
            ("dev.kiln.multi.MainActivity", "lambda$onCreate$0"),
            ("dev.kiln.multi.MainActivity", "access$000"),
            ("dev.kiln.multi.MainActivity$$Lambda$1", "run"),
        ] {
            assert!(is_synthetic(class, method), "{class}.{method}");
        }
        assert!(!is_synthetic("dev.kiln.multi.MainActivity", "onCreate"));
        assert!(!is_synthetic("dev.kiln.multi.MainActivity$1", "onClick"));
        std::fs::remove_dir_all(&root).unwrap();
    }
}
