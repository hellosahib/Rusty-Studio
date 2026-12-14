//! The main window: toolbar, navigator, editor, console and footer (reference/design/Main.dc.html),
//! plus the welcome screen when no project is open.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;

use gpui::{
    AnyElement, Context, Entity, FontWeight, Hsla, MouseButton, PathPromptOptions, ScrollStrategy, SharedString, Subscription,
    Task, UniformListScrollHandle, Window, actions, div, prelude::*, px, relative, uniform_list,
};
use kiln_android::adb::Device;
use kiln_android::build::{Problem, Severity};
use kiln_mcp::HttpServer;
use kiln_proc::Kind;

use crate::editor::Editor;
use crate::icons::icon;
use crate::logring::{LogRing, LogRow};
use crate::services::{Ev, Mock, Services};
use crate::theme::{MONO_FONT, Palette, Theme, UI_FONT};
use crate::tree;

actions!(kiln, [Run, Stop, Quit]);

/// Set by SIGTERM/SIGINT so a plain `kill` still runs the quit path (stops logcat, MCP).
pub static TERM: AtomicBool = AtomicBool::new(false);

/// Exit status for scripted runs (`--expect-log`); NSApplication exits 0 on its own.
static EXIT_CODE: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);

/// `--expect-log`: does this logcat entry, shown as "tag: msg", contain `want`?
pub fn log_matches(r: &LogRow, want: &str) -> bool {
    format!("{}: {}", r.tag(), r.msg()).contains(want)
}

// ponytail: build output is capped in memory too; the full log is on disk (BuildResult.log).
const BUILD_CAP: usize = 50_000;

#[derive(Clone, Debug, PartialEq)]
enum Status {
    Opening,
    Ready,
    Building,
    Launching,
    Succeeded(u64),
    Failed(usize),
    Cancelled,
    Error(String),
}

#[derive(Clone, Copy, PartialEq)]
enum Pane {
    Logcat,
    Build,
    Problems,
}

pub struct Workspace {
    root: Option<PathBuf>,
    name: String,
    tree: Option<tree::Node>,
    rows: Vec<tree::Row>,
    editor: Option<Entity<Editor>>,
    services: Services,
    rx: Receiver<Ev>,
    mcp: Option<HttpServer>,
    run_after_open: bool,
    status: Status,
    total: Option<usize>,
    done: usize,
    last_task: String,
    cancel: Option<Arc<AtomicBool>>,
    build_lines: VecDeque<SharedString>,
    problems: Vec<Problem>,
    logs: LogRing,
    log_stop: Option<Arc<AtomicBool>>,
    pane: Pane,
    devices: Vec<Device>,
    device_ix: usize,
    module: String,
    app_id: Option<String>,
    running_app: Option<(String, String)>,
    launch_ms: Option<u32>,
    mem: Vec<(Kind, u64)>,
    ticks: u32,
    branch: Option<String>,
    nav_open: bool,
    quit_armed: bool,
    note: Option<String>,
    /// `--expect-log`: quit once the Logcat console shows a line containing this.
    expect: Option<String>,
    log_scroll: UniformListScrollHandle,
    build_scroll: UniformListScrollHandle,
    tree_scroll: UniformListScrollHandle,
    _tasks: Vec<Task<()>>,
    _subs: Vec<Subscription>,
}

impl Workspace {
    pub fn new(
        project: Option<PathBuf>,
        run: bool,
        mock: Option<Mock>,
        expect: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let (tx, rx) = channel();
        let mut tasks = Vec::new();
        if expect.is_some() {
            tasks.push(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(Duration::from_secs(120)).await;
                let _ = this.update(cx, |_, cx| {
                    eprintln!("kiln-app: expected log line not seen");
                    EXIT_CODE.store(1, Ordering::Relaxed);
                    cx.quit();
                });
            }));
        }
        // ponytail: the UI polls the channel every 50 ms instead of being woken; fine at this volume.
        let pump = cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_millis(50)).await;
                if this.update_in(cx, |w, window, cx| w.drain(window, cx)).is_err() {
                    break;
                }
            }
        });
        let subs = vec![
            cx.observe_window_appearance(window, |_, window, cx| {
                cx.set_global(Theme(palette_for(window)));
                cx.notify();
            }),
            cx.on_app_quit(|w, _| {
                w.shutdown();
                async {}
            }),
        ];
        let weak = cx.weak_entity();
        window.on_window_should_close(cx, move |_, cx| {
            weak.update(cx, |w, cx| w.may_quit(cx)).unwrap_or(true)
        });
        let mut w = Self {
            root: None,
            name: String::new(),
            tree: None,
            rows: Vec::new(),
            editor: None,
            services: Services::new(mock, tx),
            rx,
            mcp: None,
            run_after_open: run,
            status: Status::Opening,
            total: None,
            done: 0,
            last_task: String::new(),
            cancel: None,
            build_lines: VecDeque::new(),
            problems: Vec::new(),
            logs: LogRing::default(),
            log_stop: None,
            pane: Pane::Logcat,
            devices: Vec::new(),
            device_ix: 0,
            module: "app".into(),
            app_id: None,
            running_app: None,
            launch_ms: None,
            mem: Vec::new(),
            ticks: 0,
            branch: None,
            nav_open: true,
            quit_armed: false,
            note: None,
            log_scroll: UniformListScrollHandle::new(),
            build_scroll: UniformListScrollHandle::new(),
            tree_scroll: UniformListScrollHandle::new(),
            expect,
            _tasks: tasks.into_iter().chain([pump]).collect(),
            _subs: subs,
        };
        if let Some(p) = project {
            w.open_project(&p, window, cx);
        }
        w
    }

    fn open_project(&mut self, root: &Path, window: &mut Window, cx: &mut Context<Self>) {
        let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        if !root.is_dir() {
            self.note = Some(format!("Not a folder: {}", root.display()));
            cx.notify();
            return;
        }
        self.name = root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        self.branch = git_branch(&root);
        let mut node = tree::Node::root(&root);
        let editor = cx.new(|cx| Editor::new(root.clone(), cx));
        if let Some(first) = tree::first_source(&root) {
            node.reveal(&first);
            editor.update(cx, |ed, cx| ed.open(&first, None, window, cx));
        }
        cx.observe(&editor, |_, _, cx| cx.notify()).detach();
        self.rows = node.rows();
        eprintln!("kiln-app: opened {} ({} tree rows)", root.display(), self.rows.len());
        self.tree = Some(node);
        self.editor = Some(editor);
        self.root = Some(root.clone());
        self.status = Status::Opening;
        self.services.open(&root);
        if self.services.mock.is_some() {
            self.status = Status::Ready;
            if self.run_after_open {
                self.run(cx);
            }
        }
        cx.notify();
    }

    fn prompt_open(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions { files: false, directories: true, multiple: false, prompt: Some("Open".into()) });
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(Ok(Some(paths))) = rx.await
                && let Some(p) = paths.into_iter().next()
            {
                let _ = this.update_in(cx, |w, window, cx| w.open_project(&p, window, cx));
            }
        })
        .detach();
    }

    fn device(&self) -> Option<&Device> {
        let online: Vec<_> = self.devices.iter().filter(|d| d.state == "device").collect();
        online.get(self.device_ix % online.len().max(1)).copied()
    }

    fn building(&self) -> bool {
        matches!(self.status, Status::Building | Status::Launching)
    }

    fn run(&mut self, cx: &mut Context<Self>) {
        if self.building() || self.root.is_none() {
            return;
        }
        if let Some(ed) = &self.editor {
            ed.update(cx, |ed, cx| {
                ed.save_all();
                ed.error = None;
                cx.notify();
            });
        }
        if let Some(stop) = self.log_stop.take() {
            stop.store(true, Ordering::Relaxed);
        }
        let cancel = Arc::new(AtomicBool::new(false));
        self.cancel = Some(cancel.clone());
        self.status = Status::Building;
        self.done = 0;
        self.last_task.clear();
        self.build_lines.clear();
        self.problems.clear();
        self.launch_ms = None;
        self.pane = Pane::Build;
        eprintln!("kiln-app: run started");
        self.services.run(self.device().map(|d| d.serial.clone()), cancel);
        cx.notify();
    }

    fn stop(&mut self, cx: &mut Context<Self>) {
        if let Some(c) = &self.cancel {
            c.store(true, Ordering::Relaxed);
        }
        if let Some((serial, app)) = self.running_app.take() {
            self.services.force_stop(serial, app);
        }
        cx.notify();
    }

    fn may_quit(&mut self, cx: &mut Context<Self>) -> bool {
        let unsaved = self.editor.as_ref().is_some_and(|e| e.read(cx).has_unsaved());
        if unsaved && !self.quit_armed {
            self.quit_armed = true;
            self.note = Some("Unsaved changes. Save with ⌘S, or quit again to discard them.".into());
            cx.notify();
            return false;
        }
        true
    }

    fn shutdown(&mut self) {
        for flag in [&self.cancel, &self.log_stop].into_iter().flatten() {
            flag.store(true, Ordering::Relaxed);
        }
        if let Some(m) = self.mcp.take() {
            m.stop();
        }
        if let Some(ctx) = &self.services.ctx {
            ctx.sup.shutdown(Duration::from_secs(3));
        }
        let code = EXIT_CODE.load(Ordering::Relaxed);
        if code != 0 {
            std::process::exit(code);
        }
    }

    fn drain(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if TERM.load(Ordering::Relaxed) {
            cx.quit();
            return;
        }
        let mut changed = false;
        let mut new_logs = false;
        let events: Vec<Ev> = self.rx.try_iter().take(20_000).collect();
        for ev in events {
            changed = true;
            match ev {
                Ev::Opened(Ok(o)) => {
                    eprintln!("kiln-app: services ready (sdk {}, jdk {})", o.ctx.env.sdk.display(), o.ctx.env.java_version);
                    self.module = o.ctx.project.app_module.trim_start_matches(':').to_string();
                    self.app_id = o.ctx.project.application_id.clone();
                    self.services.ctx = Some(o.ctx);
                    self.mcp = o.mcp;
                    self.status = Status::Ready;
                    if self.run_after_open {
                        self.run(cx);
                    }
                }
                Ev::Opened(Err(e)) => {
                    eprintln!("kiln-app: open failed: {e}");
                    self.status = Status::Error(e);
                }
                Ev::Project { app_id, module } => {
                    self.app_id = app_id;
                    self.module = module.trim_start_matches(':').to_string();
                }
                Ev::Devices(d) => {
                    eprintln!("kiln-app: {} device(s) online", d.iter().filter(|d| d.state == "device").count());
                    self.devices = d;
                }
                Ev::BuildTotal(n) => self.total = Some(n),
                Ev::BuildLine { text, task, problem } => {
                    if let Some(t) = task {
                        self.done += 1;
                        self.last_task = t;
                    }
                    if let Some(p) = problem
                        && !self.problems.iter().any(|q| q.message == p.message && q.line == p.line)
                    {
                        self.problems.push(p);
                    }
                    // KILN-TASK / KILN-DAEMON come from Kiln's init script; Gradle prints its own task lines.
                    if !text.starts_with("KILN-") {
                        if self.build_lines.len() == BUILD_CAP {
                            self.build_lines.pop_front();
                        }
                        self.build_lines.push_back(text.into());
                    }
                }
                Ev::BuildFinished(ok) => {
                    if ok && self.status == Status::Building {
                        self.status = Status::Launching;
                    }
                }
                Ev::RunDone(res) => self.run_done(res, window, cx),
                Ev::Log(e) => {
                    if self.logs.len() == 0 {
                        eprintln!("kiln-app: logcat streaming ({} {}: {})", e.level, e.tag, e.msg);
                    }
                    let row = LogRow::new(e);
                    let hit = self.expect.as_deref().is_some_and(|w| log_matches(&row, w)).then(|| format!("{}: {}", row.tag(), row.msg()));
                    self.logs.push(row);
                    new_logs = true;
                    if let Some(line) = hit {
                        eprintln!("kiln-app: console shows \"{line}\"");
                        self.expect = None;
                        cx.quit();
                    }
                }
                Ev::Mem(m) => {
                    let kinds = |v: &[(Kind, u64)]| v.iter().map(|(k, _)| *k).collect::<Vec<_>>();
                    if kinds(&m) != kinds(&self.mem) {
                        eprintln!("kiln-app: memory chips {:?}", m.iter().map(|(k, b)| format!("{k:?} {}", human(*b))).collect::<Vec<_>>());
                    }
                    self.mem = m;
                    self.ticks += 1;
                    // Pick up an emulator that comes up while we show "No device".
                    if self.device().is_none() && self.ticks.is_multiple_of(3) {
                        self.services.devices();
                    }
                }
                Ev::Note(n) => {
                    eprintln!("kiln-app: {n}");
                    self.note = Some(n);
                }
            }
        }
        if new_logs && self.pane == Pane::Logcat {
            self.log_scroll.scroll_to_item(self.logs.len() + 1, ScrollStrategy::Bottom);
        }
        if changed && self.pane == Pane::Build {
            self.build_scroll.scroll_to_item(self.build_lines.len(), ScrollStrategy::Bottom);
        }
        if changed {
            cx.notify();
        }
    }

    fn run_done(&mut self, res: Result<crate::services::RunSummary, String>, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel = None;
        let r = match res {
            Ok(r) => r,
            Err(e) => {
                eprintln!("kiln-app: run failed: {e}");
                self.build_lines.push_back(format!("Run failed: {e}").into());
                self.status = Status::Error(e);
                return;
            }
        };
        if !r.problems.is_empty() {
            self.problems = r.problems;
        }
        let errors = self.problems.iter().filter(|p| p.severity == Severity::Error).count();
        eprintln!(
            "kiln-app: build {} in {} ms ({} problems){}",
            if r.cancelled { "cancelled" } else if r.success { "succeeded" } else { "failed" },
            r.duration_ms,
            self.problems.len(),
            r.launch_ms.map(|m| format!(", launched in {m} ms")).unwrap_or_default()
        );
        if r.cancelled {
            self.status = Status::Cancelled;
        } else if r.success {
            self.total = Some(self.done).filter(|n| *n > 0).or(self.total);
            self.status = Status::Succeeded(r.duration_ms);
            self.launch_ms = r.launch_ms;
            if let Some(app) = r.app_id.or(self.app_id.clone()) {
                let stop = Arc::new(AtomicBool::new(false));
                self.log_stop = Some(stop.clone());
                self.logs = LogRing::default();
                self.services.logcat(r.serial.clone(), app.clone(), stop);
                self.running_app = Some((r.serial, app));
            }
            self.pane = Pane::Logcat;
        } else {
            self.status = Status::Failed(errors.max(1));
            self.pane = Pane::Problems;
            if let Some(p) = self.problems.iter().find(|p| p.severity == Severity::Error && p.file.is_some()).cloned() {
                self.open_problem(&p, window, cx);
            }
        }
    }

    fn open_problem(&mut self, p: &Problem, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(file), Some(ed)) = (p.file.clone(), self.editor.clone()) else { return };
        let line = p.line.map(|l| l.saturating_sub(1) as usize);
        if let Some(t) = &mut self.tree {
            t.reveal(&file);
            self.rows = t.rows();
        }
        ed.update(cx, |ed, cx| {
            if p.severity == Severity::Error
                && let Some(l) = line
            {
                ed.error = Some((file.clone(), l, p.message.clone()));
            }
            ed.open(&file, line, window, cx);
        });
    }

    fn click_row(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(row) = self.rows.get(ix).cloned() else { return };
        if row.is_dir {
            if let Some(t) = &mut self.tree {
                t.toggle(&row.path);
                self.rows = t.rows();
            }
        } else if let Some(ed) = &self.editor {
            ed.update(cx, |ed, cx| ed.open(&row.path, None, window, cx));
        }
        cx.notify();
    }

    // ---------------------------------------------------------------- toolbar

    fn toolbar(&self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let building = self.building();
        let device = self.device();
        let dest = device.map(device_label).unwrap_or_else(|| "No Device".into());
        div()
            .h(px(54.))
            .flex_none()
            .px(px(16.))
            .flex()
            .items_center()
            .gap(px(10.))
            .text_size(px(13.))
            // The real traffic lights sit here (TitlebarOptions::traffic_light_position).
            .child(div().w(px(62.)).flex_none())
            .child(
                icon_button("nav", "sidebar", 18., p.muted, p)
                    .on_click(cx.listener(|w, _, _, cx| {
                        w.nav_open = !w.nav_open;
                        cx.notify();
                    })),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .h(px(30.))
                    .px(px(4.))
                    .rounded_full()
                    .bg(p.ctl)
                    .child(
                        icon_button("run", "play", 16., if building { p.muted } else { p.accent }, p)
                            .on_click(cx.listener(|w, _, _, cx| w.run(cx))),
                    )
                    .child(
                        icon_button("stop", "stop", 15., if building { p.accent } else { p.muted }, p)
                            .on_click(cx.listener(|w, _, _, cx| w.stop(cx))),
                    ),
            )
            .child(
                pill("picker", p)
                    .on_click(cx.listener(|w, _, _, cx| {
                        w.device_ix += 1;
                        w.services.devices();
                        cx.notify();
                    }))
                    .child(icon("phone", 15., p.muted))
                    .child(div().font_weight(FontWeight::SEMIBOLD).child(self.module.clone()))
                    .child(div().text_color(p.muted).child("›"))
                    .child(dest),
            )
            .child(div().flex_1().min_w(px(280.)).flex().justify_center().child(self.capsule(p)))
            .when_some(self.branch.clone(), |d, b| d.child(pill("branch", p).child(icon("branch", 15., p.muted)).child(b)))
            .child(icon_button("inspector", "inspector", 18., p.muted, p))
    }

    fn capsule(&self, p: &Palette) -> impl IntoElement {
        let device = self.device().map(device_label);
        let (ic, ic_color, label, detail, detail_color): (&'static str, Hsla, String, String, Hsla) = match &self.status {
            Status::Opening => ("spin", p.muted, format!("Opening {}", self.name), String::new(), p.muted),
            Status::Ready if device.is_none() => ("phone", p.muted, "Ready".into(), "No device".into(), p.muted),
            Status::Ready => ("check-bold", p.ok, "Ready".into(), self.name.clone(), p.muted),
            Status::Building => {
                let task = self.last_task.rsplit(':').next().unwrap_or("").to_string();
                let detail = match self.total {
                    Some(t) if !task.is_empty() => format!("{task}, {} of {}", self.done, t.max(self.done)),
                    _ => task,
                };
                ("spin", p.accent, format!("Building {}", self.name), detail, p.muted)
            }
            Status::Launching => ("spin", p.accent, "Installing and launching".into(), device.unwrap_or_default(), p.muted),
            Status::Succeeded(ms) => ("check-bold", p.ok, "Build Succeeded".into(), format!("{:.2} s", *ms as f64 / 1000.), p.muted),
            Status::Failed(n) => ("xcircle", p.err, "Build Failed".into(), plural(*n, "error"), p.err),
            Status::Cancelled => ("xcircle", p.muted, "Build Stopped".into(), String::new(), p.muted),
            Status::Error(e) => ("warn", p.git, "Run Failed".into(), truncate(e, 48), p.muted),
        };
        let progress = match (&self.status, self.total) {
            (Status::Building, Some(t)) if t > 0 => Some((self.done as f32 / t as f32).min(1.)),
            (Status::Building, _) => Some(0.), // first build: no task count yet, so an empty track
            (Status::Launching, _) => Some(1.),
            _ => None,
        };
        div()
            .relative()
            .flex()
            .items_center()
            .gap(px(8.))
            .h(px(30.))
            .min_w(px(360.))
            .px(px(14.))
            .rounded_full()
            .bg(p.ctl)
            .child(icon(ic, 15., ic_color))
            .child(div().font_weight(FontWeight::SEMIBOLD).child(label))
            .child(div().ml_auto().pl(px(16.)).text_color(detail_color).child(detail))
            .when_some(progress, |d, f| {
                d.child(
                    div()
                        .absolute()
                        .left(px(14.))
                        .right(px(14.))
                        .bottom(px(3.))
                        .h(px(2.))
                        .rounded(px(1.))
                        .bg(p.hair)
                        .child(div().h(px(2.)).rounded(px(1.)).w(relative(f)).bg(p.accent)),
                )
            })
    }

    // ---------------------------------------------------------------- navigator

    fn navigator(&self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let tabs = [("files", true), ("search", false), ("branch", false), ("phone", false), ("sparkle", false)];
        div()
            .w(px(260.))
            .flex_none()
            .flex()
            .flex_col()
            .gap(px(10.))
            .p(px(10.))
            .bg(p.glass)
            .border_1()
            .border_color(p.hair)
            .rounded(px(16.))
            .shadow(p.shadow())
            .child(div().flex().gap(px(2.)).children(tabs.map(|(name, on)| {
                div()
                    .flex_1()
                    .h(px(30.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(8.))
                    .when(on, |d| d.bg(p.ctl))
                    .child(icon(name, 17., if on { p.accent } else { p.muted }))
            })))
            .child(
                uniform_list("tree", self.rows.len(), cx.processor(|w, range, _, cx| w.tree_rows(range, cx)))
                    .track_scroll(&self.tree_scroll)
                    .flex_1(),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .px(px(6.))
                    .child(div().text_size(px(12.)).font_weight(FontWeight::SEMIBOLD).text_color(p.muted).py(px(6.)).child("Open Projects"))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .h(px(28.))
                            .text_size(px(13.))
                            .child(self.name.clone())
                            .child(div().ml_auto().text_color(p.muted).child("Active")),
                    ),
            )
    }

    fn tree_rows(&mut self, range: std::ops::Range<usize>, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let p = cx.global::<Theme>().0;
        let active = self.editor.as_ref().and_then(|e| e.read(cx).active_path().map(Path::to_path_buf));
        range
            .filter_map(|ix| {
                let r = self.rows.get(ix)?;
                let selected = active.as_deref() == Some(r.path.as_path());
                Some(
                    div()
                        .id(("row", ix))
                        .w_full()
                        .h(px(28.))
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .pl(px(8. + 14. * r.depth as f32))
                        .pr(px(8.))
                        .rounded(px(7.))
                        .text_size(px(13.))
                        .when(selected, |d| d.bg(p.accent_tint).font_weight(FontWeight::SEMIBOLD))
                        .when(!selected, |d| d.hover(|s| s.bg(p.hov)))
                        .on_click(cx.listener(move |w, _, window, cx| w.click_row(ix, window, cx)))
                        .child(if r.is_dir {
                            icon(if r.expanded { "down" } else { "right" }, 12., p.muted).into_any_element()
                        } else {
                            div().w(px(12.)).flex_none().into_any_element()
                        })
                        .child(icon(if r.is_dir { "folder" } else { "files" }, 15., if selected { p.accent } else { p.muted }))
                        .child(div().truncate().child(r.name.clone()))
                        .into_any_element(),
                )
            })
            .collect()
    }

    // ---------------------------------------------------------------- console

    fn console(&self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let errors = self.problems.iter().filter(|p| p.severity == Severity::Error).count();
        let seg = [("Logcat", Some(Pane::Logcat)), ("Build", Some(Pane::Build)), ("Problems", Some(Pane::Problems)), ("Terminal", None), ("Trace", None)];
        div()
            .h(px(210.))
            .flex_none()
            .flex()
            .flex_col()
            .bg(p.editor)
            .border_1()
            .border_color(p.hair)
            .rounded(px(14.))
            .overflow_hidden()
            .child(
                div()
                    .h(px(44.))
                    .flex_none()
                    .px(px(12.))
                    .flex()
                    .items_center()
                    .gap(px(12.))
                    .child(div().flex().gap(px(2.)).p(px(2.)).rounded(px(9.)).bg(p.ctl).children(seg.map(|(label, pane)| {
                        let on = pane == Some(self.pane);
                        div()
                            .id(label)
                            .h(px(26.))
                            .px(px(12.))
                            .flex()
                            .items_center()
                            .rounded(px(7.))
                            .text_size(px(12.))
                            .when(on, |d| d.bg(p.editor).font_weight(FontWeight::SEMIBOLD).shadow(p.seg_shadow()))
                            .when(!on, |d| d.text_color(p.muted))
                            .when(pane.is_none(), |d| d.opacity(0.5))
                            .when_some(pane, |d, pane| {
                                d.on_click(cx.listener(move |w, _, _, cx| {
                                    w.pane = pane;
                                    cx.notify();
                                }))
                            })
                            .child(label)
                            .when(label == "Problems" && errors > 0, |d| {
                                d.child(
                                    div()
                                        .ml(px(6.))
                                        .min_w(px(16.))
                                        .h(px(16.))
                                        .px(px(4.))
                                        .rounded(px(8.))
                                        .bg(p.err)
                                        .text_color(p.on_accent)
                                        .text_size(px(10.))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .child(errors.to_string()),
                                )
                            })
                    })))
                    .child(
                        div()
                            .ml_auto()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .h(px(28.))
                            .w(px(240.))
                            .px(px(10.))
                            .rounded(px(8.))
                            .bg(p.ctl)
                            .text_size(px(12.))
                            .child(icon("search", 13., p.muted))
                            .when(self.pane == Pane::Logcat, |d| d.child(div().text_color(p.text).child("package:mine"))),
                    ),
            )
            .child(div().flex_1().min_h(px(0.)).px(px(16.)).pb(px(4.)).child(match self.pane {
                Pane::Logcat if self.device().is_none() && self.logs.len() == 0 && self.services.ctx.is_some() || self.no_device_mock() => {
                    self.no_device(p, cx).into_any_element()
                }
                Pane::Logcat => uniform_list("logcat", self.logs.len() + usize::from(self.logs.dropped > 0), cx.processor(|w, r, _, cx| w.log_rows(r, cx)))
                    .track_scroll(&self.log_scroll)
                    .size_full()
                    .into_any_element(),
                Pane::Build => uniform_list("build", self.build_lines.len(), cx.processor(|w, r, _, cx| w.build_rows(r, cx)))
                    .track_scroll(&self.build_scroll)
                    .size_full()
                    .into_any_element(),
                Pane::Problems => self.problems_view(p, cx).into_any_element(),
            }))
    }

    fn no_device_mock(&self) -> bool {
        self.services.mock == Some(Mock::NoDevice) && self.pane == Pane::Logcat && self.device().is_none()
    }

    fn no_device(&self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(8.))
            .child(icon("phone", 26., p.muted))
            .child(div().text_size(px(13.)).font_weight(FontWeight::SEMIBOLD).child("No device connected"))
            .child(div().text_size(px(12.)).text_color(p.muted).child("Start an emulator, or plug in a phone with USB debugging on."))
            .child(
                div()
                    .id("start-emulator")
                    .mt(px(4.))
                    .h(px(28.))
                    .px(px(14.))
                    .flex()
                    .items_center()
                    .rounded(px(8.))
                    .bg(p.accent)
                    .text_color(p.on_accent)
                    .text_size(px(13.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .on_click(cx.listener(|w, _, _, _| w.services.boot_emulator()))
                    .child("Start Emulator"),
            )
    }

    fn log_rows(&mut self, range: std::ops::Range<usize>, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let p = cx.global::<Theme>().0;
        let off = usize::from(self.logs.dropped > 0);
        range
            .map(|ix| {
                let row = div().h(px(24.)).flex().items_center().gap(px(14.)).font_family(MONO_FONT).text_size(px(12.)).whitespace_nowrap();
                if ix < off {
                    return row.text_color(p.muted).child(format!("{} lines dropped", self.logs.dropped)).into_any_element();
                }
                let Some(e) = self.logs.get(ix - off) else { return row.into_any_element() };
                let badge = match e.level {
                    b'E' | b'F' | b'A' => p.err_tint,
                    b'W' => p.warn_tint,
                    b'I' => p.logbg,
                    _ => p.ctl,
                };
                row.child(div().text_color(p.muted).child(clock(e.epoch_ms)))
                    .child(div().w(px(18.)).flex_none().flex().justify_center().rounded(px(4.)).bg(badge).text_color(p.text).child((e.level as char).to_string()))
                    .child(div().w(px(170.)).flex_none().truncate().text_color(p.ty).child(e.tag().to_string()))
                    .child(div().text_color(p.text).child(e.msg().to_string()))
                    .into_any_element()
            })
            .collect()
    }

    fn build_rows(&mut self, range: std::ops::Range<usize>, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let p = cx.global::<Theme>().0;
        range
            .filter_map(|ix| {
                let line = self.build_lines.get(ix)?;
                let row = div().h(px(24.)).flex().items_center().gap(px(14.)).font_family(MONO_FONT).text_size(px(12.)).whitespace_nowrap();
                let el = if let Some(rest) = line.strip_prefix("> Task ") {
                    let (task, outcome) = rest.split_once(' ').unwrap_or((rest, ""));
                    row.child(div().w(px(300.)).flex_none().text_color(p.text).child(task.to_string()))
                        .child(div().text_color(p.muted).child(outcome.to_string()))
                } else {
                    let bad = line.starts_with("e:") || line.contains("FAILED") || line.starts_with("Run failed");
                    row.text_color(if bad { p.err } else { p.text }).child(line.clone())
                };
                Some(el.into_any_element())
            })
            .collect()
    }

    fn problems_view(&self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let root = self.root.clone().unwrap_or_default();
        div()
            .id("problems")
            .size_full()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap(px(6.))
            .pt(px(4.))
            .text_size(px(13.))
            .children(self.problems.iter().enumerate().map(|(ix, prob)| {
                let err = prob.severity == Severity::Error;
                let place = match (&prob.file, prob.line) {
                    (Some(f), Some(l)) => format!("{}, line {l}", f.strip_prefix(&root).unwrap_or(f).file_name().unwrap_or_default().to_string_lossy()),
                    (Some(f), None) => f.file_name().unwrap_or_default().to_string_lossy().into_owned(),
                    _ => prob.source.clone(),
                };
                let target = prob.clone();
                div()
                    .id(("problem", ix))
                    .flex_none()
                    .h(px(30.))
                    .px(px(10.))
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .rounded(px(8.))
                    .bg(if err { p.err_tint } else { p.warn_tint })
                    .on_click(cx.listener(move |w, _, window, cx| w.open_problem(&target, window, cx)))
                    .child(icon(if err { "xcircle" } else { "warn" }, 15., if err { p.err } else { p.git }))
                    .child(div().truncate().child(truncate(&first_line(&prob.message), 120)))
                    .child(div().flex_none().text_color(p.muted).child(place))
            }))
            .child(div().px(px(10.)).text_color(p.muted).child(match (&self.status, self.problems.is_empty()) {
                (Status::Failed(_), _) => "The build failed. Fix the errors and run again.",
                (_, true) => "No problems",
                _ => "",
            }))
    }

    // ---------------------------------------------------------------- footer

    fn footer(&self, p: &Palette) -> impl IntoElement {
        let errors = self.problems.iter().filter(|p| p.severity == Severity::Error).count();
        let mut mem: Vec<(&str, &'static str, u64)> = Vec::new();
        for (kind, label, ic) in [
            (Kind::GradleDaemon, "Gradle", "layers"),
            (Kind::KotlinDaemon, "Kotlin", ""),
            (Kind::Emulator, "Emulator", "phone"),
            (Kind::Logcat, "logcat", ""),
        ] {
            let sum: u64 = self.mem.iter().filter(|(k, _)| *k == kind).map(|(_, b)| b).sum();
            if self.mem.iter().any(|(k, _)| *k == kind) {
                mem.push((label, ic, sum));
            }
        }
        let chip = |ic: &'static str, text: String, color: Hsla| {
            div()
                .h(px(22.))
                .px(px(8.))
                .flex()
                .items_center()
                .gap(px(6.))
                .rounded(px(6.))
                .text_color(color)
                .when(!ic.is_empty(), |d| d.child(icon(ic, 13., color)))
                .child(text)
        };
        div()
            .h(px(32.))
            .flex_none()
            .px(px(10.))
            .flex()
            .items_center()
            .gap(px(4.))
            .text_size(px(12.))
            .when_some(self.branch.clone(), |d, b| d.child(chip("branch", b, p.muted)))
            .child(if errors > 0 { chip("xcircle", plural(errors, "error"), p.err) } else { chip("check", "No problems".into(), p.muted) })
            .when_some(self.note.clone(), |d, n| d.child(chip("", truncate(&n, 90), p.muted)))
            .child(div().flex_1())
            .when_some(self.launch_ms, |d, ms| d.child(chip("", format!("Launched in {ms} ms"), p.muted)))
            .children(mem.into_iter().map(|(label, ic, bytes)| chip(ic, format!("{label} {}", human(bytes)), p.muted)))
    }

    // ---------------------------------------------------------------- welcome

    fn welcome(&self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let button = |id: &'static str, ic: &'static str, label: &'static str, primary: bool| {
            div()
                .id(id)
                .h(px(34.))
                .px(px(14.))
                .flex()
                .items_center()
                .gap(px(10.))
                .rounded(px(9.))
                .text_size(px(13.))
                .font_weight(FontWeight::SEMIBOLD)
                .bg(if primary { p.accent } else { p.ctl })
                .text_color(if primary { p.on_accent } else { p.text })
                .when(!primary, |d| d.opacity(0.6))
                .child(icon(ic, 16., if primary { p.on_accent } else { p.text }))
                .child(label)
        };
        div().size_full().flex().items_center().justify_center().p(px(40.)).child(
            div()
                .w(px(780.))
                .h(px(440.))
                .flex()
                .rounded(px(16.))
                .overflow_hidden()
                .bg(p.glass)
                .border_1()
                .border_color(p.hair)
                .shadow(p.shadow())
                .child(
                    div()
                        .flex_1()
                        .flex()
                        .flex_col()
                        .gap(px(22.))
                        .pt(px(54.))
                        .px(px(32.))
                        .pb(px(32.))
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .items_center()
                                .gap(px(10.))
                                .pt(px(20.))
                                .child(div().size(px(72.)).rounded(px(18.)).bg(p.accent).flex().items_center().justify_center().child(icon("layers-bold", 38., p.on_accent)))
                                .child(div().text_size(px(26.)).font_weight(FontWeight::SEMIBOLD).child("Kiln"))
                                .child(div().text_size(px(13.)).text_color(p.muted).child("Open an Android project to start.")),
                        )
                        .child(
                            div()
                                .w(px(240.))
                                .self_center()
                                .flex()
                                .flex_col()
                                .gap(px(8.))
                                .child(button("open", "folder", "Open Folder…", true).on_click(cx.listener(|w, _, window, cx| w.prompt_open(window, cx))))
                                .child(button("clone", "download", "Clone Repository…", false))
                                .child(button("new", "plus", "New Project…", false)),
                        )
                        .when_some(self.note.clone(), |d, n| d.child(div().text_size(px(12.)).text_color(p.err).self_center().child(n))),
                )
                .child(
                    div()
                        .w(px(300.))
                        .flex()
                        .flex_col()
                        .gap(px(4.))
                        .py(px(20.))
                        .px(px(12.))
                        .bg(p.editor)
                        .border_l_1()
                        .border_color(p.hair)
                        .child(div().text_size(px(12.)).font_weight(FontWeight::SEMIBOLD).text_color(p.muted).pt(px(4.)).px(px(12.)).pb(px(8.)).child("Recent"))
                        .child(div().text_size(px(13.)).text_color(p.muted).px(px(12.)).child("No recent projects")),
                ),
        )
    }
}

impl Render for Workspace {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = cx.global::<Theme>().0;
        let root = div()
            .size_full()
            .flex()
            .flex_col()
            .bg(p.win)
            .text_color(p.text)
            .font_family(UI_FONT)
            .key_context("Workspace")
            .on_action(cx.listener(|w, _: &Run, _, cx| w.run(cx)))
            .on_action(cx.listener(|w, _: &Stop, _, cx| w.stop(cx)))
            .on_action(cx.listener(|w, _: &Quit, _, cx| {
                if w.may_quit(cx) {
                    cx.quit();
                }
            }));
        if self.root.is_none() {
            return root.child(self.welcome(&p, cx));
        }
        let editor = self.editor.clone();
        root.child(self.toolbar(&p, cx))
            .child(
                div()
                    .flex_1()
                    .min_h(px(0.))
                    .flex()
                    .gap(px(10.))
                    .px(px(10.))
                    .when(self.nav_open, |d| d.child(self.navigator(&p, cx)))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .flex()
                            .flex_col()
                            .gap(px(10.))
                            .children(editor)
                            .child(self.console(&p, cx)),
                    ),
            )
            .child(self.footer(&p))
    }
}

pub fn palette_for(window: &Window) -> Palette {
    match window.appearance() {
        gpui::WindowAppearance::Dark | gpui::WindowAppearance::VibrantDark => Palette::dark(),
        _ => Palette::light(),
    }
}

fn icon_button(id: &'static str, name: &'static str, size: f32, color: Hsla, p: &Palette) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .size(px(30.))
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(8.))
        .hover(|s| s.bg(p.hov))
        .on_mouse_down(MouseButton::Left, |_, w, _| w.prevent_default())
        .child(icon(name, size, color))
}

fn pill(id: &'static str, p: &Palette) -> gpui::Stateful<gpui::Div> {
    div().id(id).h(px(30.)).px(px(12.)).flex().items_center().gap(px(8.)).rounded_full().bg(p.ctl).whitespace_nowrap()
}

fn device_label(d: &Device) -> String {
    match (&d.model, d.api) {
        (Some(m), Some(api)) => format!("{}, API {api}", m.replace('_', " ")),
        (Some(m), None) => m.replace('_', " "),
        _ => d.serial.clone(),
    }
}

fn git_branch(root: &Path) -> Option<String> {
    let head = std::fs::read_to_string(root.join(".git/HEAD")).ok()?;
    let head = head.trim();
    Some(head.strip_prefix("ref: refs/heads/").map(str::to_string).unwrap_or_else(|| head.chars().take(7).collect()))
}

fn plural(n: usize, word: &str) -> String {
    format!("{n} {word}{}", if n == 1 { "" } else { "s" })
}

fn first_line(s: &str) -> String {
    s.lines().next().unwrap_or("").to_string()
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    format!("{}…", s.chars().take(max - 1).collect::<String>())
}

pub fn human(bytes: u64) -> String {
    const MB: f64 = 1024. * 1024.;
    let mb = bytes as f64 / MB;
    if mb >= 1024. { format!("{:.1} GB", mb / 1024.) } else { format!("{:.0} MB", mb) }
}

/// Local wall-clock time `HH:MM:SS.mmm` for a logcat epoch.
fn clock(epoch_ms: u64) -> String {
    let secs = (epoch_ms / 1000) as libc::time_t;
    let ms = epoch_ms % 1000;
    // SAFETY: localtime_r only writes into the tm we pass.
    let tm = unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&secs, &mut tm);
        tm
    };
    format!("{:02}:{:02}:{:02}.{ms:03}", tm.tm_hour, tm.tm_min, tm.tm_sec)
}

#[cfg(test)]
mod tests {
    use super::*;
    use kiln_android::logcat::Entry;

    #[gpui::test]
    fn editor_typing_and_save(cx: &mut gpui::TestAppContext) {
        let dir = std::env::temp_dir().join(format!("kiln-app-ui-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("A.kt");
        std::fs::write(&file, "fun a() {}\n").unwrap();
        cx.update(|cx| {
            cx.set_global(Theme(Palette::light()));
            cx.bind_keys(crate::editor::bindings());
        });
        let (ed, cx) = cx.add_window_view(|_, cx| Editor::new(dir.clone(), cx));
        ed.update_in(cx, |ed, w, cx| ed.open(&file, None, w, cx));
        cx.run_until_parked();
        cx.simulate_input("val ");
        cx.simulate_keystrokes("end left left backspace enter cmd-s");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "val fun a()\n{}\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn expect_log_matching() {
        let e = LogRow::new(Entry { epoch: 0., uid: "u0_a1".into(), pid: 1, tid: 1, level: 'I', tag: "KilnHello".into(), msg: "onCreate".into() });
        assert!(log_matches(&e, "KilnHello: onCreate"));
        assert!(log_matches(&e, "onCreate"));
        assert!(!log_matches(&e, "KilnHello onCreate"));
    }

    #[test]
    fn formatting() {
        assert_eq!(human(746 << 20), "746 MB");
        assert_eq!(human(1700 << 20), "1.7 GB");
        assert_eq!(truncate("abcdef", 4), "abc…");
        assert_eq!(plural(1, "error"), "1 error");
        assert_eq!(clock(500).len(), "00:00:00.500".len());
    }
}
