//! The main window: toolbar, navigator, editor, console and footer (reference/design/Main.dc.html),
//! plus the welcome screen when no project is open.

mod approve;
mod debug;
mod devices;
mod dock;
mod git;
mod lifecycle;
mod newproject;
mod prefs;
mod preview;
mod project_search;
mod restore;
mod sdk;

use devices::print_avds;
pub use debug::dot as breakpoint_dot;
pub use sdk::{print_sdk, sdk_view};
pub use lifecycle::{NewProject, OpenRecent};
pub use newproject::bindings as sheet_bindings;
pub use approve::bindings as approval_bindings;
pub use preview::{Key as PreviewKey, PREVIEW_WIDTH};
use preview::RightTab;

use std::cell::Cell;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::{
    AnyElement, Bounds, Context, Entity, Focusable, FontWeight, Pixels, Hsla, MouseButton, PathPromptOptions, ScrollStrategy, SharedString, Subscription,
    Task, UniformListScrollHandle, Window, actions, anchored, deferred, div, point, prelude::*, px, relative, uniform_list,
};
use kiln_android::adb::{Device, JdwpForward};
use kiln_android::build::{OutputKind, Problem, Severity};
use kiln_android::logcat::{self, Query, SavedFilter};
use kiln_android::sync::{Model, State};
use kiln_android::testrun::Status as TestStatus;
use kiln_mcp::HttpServer;
use kiln_proc::Kind;

use crate::editor::{Editor, GutterClick, Saved};
use crate::icons::icon;
use crate::input::{LineInput, Submitted};
use crate::logring::{LogRing, LogRow};
use crate::services::{AvdRow, Config, Done, Ev, Job, Mock, Services};
use crate::theme::{MONO_FONT, Palette, Theme, UI_FONT};
use crate::debugger;
use crate::tree;

actions!(kiln, [Run, Stop, Quit, Build, BuildApk, BuildAab, Debug, Test, Lint, Sync, Resume, StepOver, StepInto, StepOut, ToggleBreakpoint, SdkManager]);
// The standard menus (main.rs builds them).
actions!(kiln, [About, Settings, ImportTheme, Hide, Open, CloseWindow, Minimize, Zoom, ToggleSidebar, ToggleRightPanel, Help, FindInProject]);

/// What `main` asks for on the command line: a job to start once the project opens (Build,
/// Test, Lint and Sync then quit with 0 or 1), the run configuration, and `--complete`.
#[derive(Default)]
pub struct Auto {
    pub job: Option<Job>,
    pub module: Option<String>,
    pub variant: Option<String>,
    pub aab: bool,
    /// `--complete <file>:<line>:<col>` (1-based): print the completions there and quit: XML
    /// from the schema, .kt and .java from the symbol index once it is ready.
    pub complete: Option<(PathBuf, usize, usize)>,
    /// `--complete` in a source file: when the index was asked.
    complete_asked: Option<Instant>,
    pub quit_when_done: bool,
    /// `--avds`: print the Device Manager's AVD rows and quit.
    pub avds: bool,
    /// `--frames <n>`: show Running Devices, print n frames and the rate, quit.
    pub frames: Option<usize>,
    /// `--nav files|devices|screen|sdk`: what to show at start (stays open): a navigator tab,
    /// the right panel's Running Devices, or the SDK Manager in the editor's place.
    pub nav: Option<String>,
    /// `--logcat-filter <query>`: the Logcat console's starting query.
    pub logcat_filter: Option<String>,
    /// `--sdk-root <dir>`: the SDK Manager's root instead of the project's SDK.
    pub sdk_root: Option<PathBuf>,
    /// `--sdk-install` / `--sdk-uninstall <package>`: plan it, run it, decline every licence.
    pub sdk_op: Option<(kiln_android::sdk::Op, String)>,
    /// `--break <File.kt:line>`: breakpoints for `--debug`.
    pub breaks: Vec<String>,
    /// `--expect-hit`: quit after the first breakpoint hit (and `--step`), 1 if none in time.
    pub expect_hit: bool,
    pub step: Option<kiln_debug::StepKind>,
    /// `--new-project-sheet`: open the New Project sheet on the start screen.
    pub new_sheet: bool,
    /// `--create-project <dir>`: fill the sheet for `dir`, press Create, sync, quit.
    pub create_project: Option<PathBuf>,
    /// `--template compose|views|none`: the sheet's starting template.
    pub template: Option<kiln_android::newproject::Template>,
    /// `--bench-type <file>`: open it, type 300 keys and jump 300 pages, 50 ms apart, printing
    /// each step's handler time, then quit (gate G0; frame times come from `GPUI_MEASUREMENTS=1`).
    pub bench_type: Option<PathBuf>,
    /// `~/Library/Application Support/Kiln`: settings, themes and the crash journal live here,
    /// and the session in the project's .kiln/. None (tests) keeps all of that off disk.
    pub support: Option<PathBuf>,
}

#[derive(Clone, Copy, PartialEq)]
enum Nav {
    Files,
    Search,
    Devices,
    Git,
}

/// The Logcat console's query when none is saved: the app's own lines, as in Studio.
const DEFAULT_QUERY: &str = "package:mine";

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
    /// Tests, lint, sync and debug launch results.
    Done { ok: bool, title: String, detail: String },
}

#[derive(Clone, Copy, PartialEq)]
enum Menu {
    Scheme,
    Actions,
    Filters,
    Branch,
}

#[derive(Clone, Copy, PartialEq)]
enum Pane {
    Logcat,
    Build,
    Problems,
    Tests,
    Debug,
    Terminal,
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
    /// The run configuration: Gradle path, variant (None: the module's default) and Build's output.
    module: String,
    variant: Option<String>,
    kind: OutputKind,
    model: Option<Model>,
    sync: Option<State>,
    job: Job,
    /// A debug launch's JDWP forward, removed on Stop, the next run, and quit.
    debug: Option<JdwpForward>,
    tests: Vec<SharedString>,
    menu: Option<Menu>,
    xml_requested: bool,
    auto: Auto,
    nav: Nav,
    avds: Vec<AvdRow>,
    /// The latest Running Devices frame: image, device width and height.
    screen: Option<(Arc<gpui::RenderImage>, u32, u32)>,
    frame_stop: Option<Arc<AtomicBool>>,
    frame_serial: Option<String>,
    frames_seen: Option<(usize, Instant)>,
    screen_bounds: Rc<Cell<Bounds<Pixels>>>,
    log_input: Entity<LineInput>,
    dbg: debug::DebugUi,
    sdk: sdk::SdkUi,
    sdk_input: Entity<LineInput>,
    search: project_search::SearchUi,
    /// The query the stream runs with, and the device it streams from.
    log_query: String,
    log_serial: Option<String>,
    saved_filters: Vec<SavedFilter>,
    app_id: Option<String>,
    running_app: Option<(String, String)>,
    launch_ms: Option<u32>,
    mem: Vec<(Kind, u64)>,
    /// Kiln daemons not this project's, as (count, bytes): the Gradle chip's tooltip.
    mem_others: (usize, u64),
    ticks: u32,
    branch: Option<String>,
    git: git::GitUi,
    nav_open: bool,
    /// When this window was last focused: D12's live cap keeps the most recent windows' servers.
    focused_at: Instant,
    /// Holds focus when no editor or field does, so menu actions still reach the workspace.
    focus: gpui::FocusHandle,
    /// The right-hand panel (Running Devices, Preview); frames flow only while it is open.
    right_open: bool,
    /// The right panel's Preview tab (D13).
    preview: preview::PreviewUi,
    /// Don't Save was chosen: unsaved files no longer hold up quit, close or a switch.
    quit_armed: bool,
    /// The Save / Don't Save / Cancel dialog is up.
    asking: bool,
    note: Option<String>,
    /// `--expect-log`: quit once the Logcat console shows a line containing this.
    expect: Option<String>,
    log_scroll: UniformListScrollHandle,
    build_scroll: UniformListScrollHandle,
    test_scroll: UniformListScrollHandle,
    tree_scroll: UniformListScrollHandle,
    new_sheet: Option<newproject::Sheet>,
    /// The start screen's Recent list (recent.json), most recent first.
    recent: Vec<PathBuf>,
    /// Open Folder picked a folder that isn't a Gradle project.
    not_gradle: Option<PathBuf>,
    /// The SDK the New Project sheet found when no project was open, so it looks only once.
    found_sdk: Option<PathBuf>,
    /// The visible tab of a restored session, for the language servers once they are set up.
    restored_tab: Option<PathBuf>,
    prefs: Option<crate::settings::Store>,
    /// The selected theme couldn't be loaded.
    theme_error: Option<String>,
    dark_appearance: bool,
    journal: Option<crate::journal::Journal>,
    /// Journalled files from an unclean exit, waiting for Restore or Discard.
    recovered: Vec<crate::journal::Entry>,
    /// Dock sizes as stored, and as drawn in this window's size.
    layout: crate::session::Layout,
    shown: crate::session::Layout,
    /// A splitter being dragged: which, the pointer where it started, the size then.
    drag: Option<(crate::session::Split, f32, f32)>,
    session_saved: Option<crate::session::Session>,
    persist_ticks: u32,
    /// MCP calls waiting for the user's click.
    approvals: approve::Approvals,
    /// The console's Terminal tab, started the first time it shows (after the login environment
    /// is captured) and stopped with the project.
    terminal: Option<Entity<crate::terminal::TerminalView>>,
    _tasks: Vec<Task<()>>,
    _subs: Vec<Subscription>,
}

impl Workspace {
    pub fn new(
        project: Option<PathBuf>,
        mut auto: Auto,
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
            cx.observe_window_appearance(window, |w, window, cx| {
                w.dark_appearance = palette_for(window).dark;
                w.apply_prefs(cx);
            }),
            cx.on_app_quit(|w, cx| {
                // Every window runs this before any returned future is polled: each stops its own
                // children here, by pid, and the supervisor's sweep (shared by all windows) waits
                // for the future, so it can't SIGTERM an index that is still saving its cache.
                // SIGHUP the shell first: a login shell ignores the sweep's SIGTERM.
                if let Some(t) = &w.terminal {
                    t.update(cx, |t, _| t.hang_up());
                }
                if let Some(e) = &w.editor {
                    e.update(cx, |ed, _| ed.index.as_mut().map(|i| i.shutdown(Duration::from_secs(4))));
                    e.update(cx, |ed, _| ed.lsp.as_mut().map(crate::lsp::Lsp::shutdown));
                }
                if TERM.load(Ordering::Relaxed) {
                    w.persist_term(cx);
                } else {
                    w.persist_close(cx);
                }
                w.stop_project();
                let sup = w.services.ctx.as_ref().map(|c| c.sup.clone());
                async move {
                    if let Some(sup) = sup {
                        sup.shutdown(Duration::from_secs(3));
                    }
                    let code = EXIT_CODE.load(Ordering::Relaxed);
                    if code != 0 {
                        std::process::exit(code);
                    }
                }
            }),
            cx.observe_window_activation(window, |w, window, cx| {
                let active = window.is_window_active();
                w.lsp_focus(active, window, cx);
                if active {
                    // Build files or settings.json may have changed in another editor.
                    w.services.sync_state();
                    w.reload_prefs(cx);
                } else {
                    if w.prefs.as_ref().is_some_and(|p| p.values.autosave)
                        && let Some(ed) = &w.editor
                    {
                        ed.update(cx, |ed, cx| ed.save_all(cx));
                    }
                    w.save_session(cx);
                }
                // Selections change colour with the window's state.
                cx.notify();
            }),
        ];
        let log_query = auto.logcat_filter.clone().unwrap_or_else(|| DEFAULT_QUERY.into());
        let log_input = cx.new(|cx| LineInput::new(&log_query, "Filter: package:mine tag:Foo level:W text", cx));
        let sdk_input = cx.new(|cx| LineInput::new("", "Package, e.g. platforms;android-36", cx));
        let search_input = cx.new(|cx| LineInput::new("", "Search in project", cx));
        let subs = subs
            .into_iter()
            .chain([
                cx.subscribe(&log_input, |w, _, Submitted(q), cx| {
                    w.log_query = if q.trim().is_empty() { DEFAULT_QUERY.into() } else { q.clone() };
                    w.restart_logcat(cx);
                }),
                cx.observe(&search_input, |w, _, cx| w.search_changed(cx)),
                cx.subscribe(&sdk_input, |w, _, Submitted(q), cx| {
                    let pkgs: Vec<String> = q.split_whitespace().map(str::to_string).collect();
                    if !pkgs.is_empty() {
                        w.sdk_plan(kiln_android::sdk::Op::Install, pkgs, cx);
                    }
                }),
            ])
            .collect::<Vec<_>>();
        let mut sdk = sdk::SdkUi::default();
        (sdk.root, sdk.scripted) = (auto.sdk_root.clone(), auto.sdk_op.is_some());
        let weak = cx.weak_entity();
        window.on_window_should_close(cx, move |window, cx| {
            weak.update(cx, |w, cx| w.close_window(window, cx)).unwrap_or(true)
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
            // Empty until the model, the build files or the user name it; ops then picks the app module.
            module: auto.module.take().unwrap_or_default(),
            variant: auto.variant.take(),
            kind: if auto.aab { OutputKind::Aab } else { OutputKind::Apk },
            model: None,
            sync: None,
            job: Job::Run,
            debug: None,
            tests: Vec::new(),
            menu: None,
            xml_requested: false,
            auto,
            nav: Nav::Files,
            avds: Vec::new(),
            screen: None,
            frame_stop: None,
            frame_serial: None,
            frames_seen: None,
            screen_bounds: Rc::default(),
            log_input,
            dbg: debug::DebugUi::default(),
            sdk,
            sdk_input,
            search: project_search::SearchUi::new(search_input),
            log_query,
            log_serial: None,
            saved_filters: Vec::new(),
            app_id: None,
            running_app: None,
            launch_ms: None,
            mem: Vec::new(),
            mem_others: (0, 0),
            ticks: 0,
            branch: None,
            git: git::GitUi::new(cx),
            nav_open: true,
            focus: cx.focus_handle(),
            focused_at: Instant::now(),
            right_open: false,
            preview: preview::PreviewUi::default(),
            quit_armed: false,
            asking: false,
            note: None,
            log_scroll: UniformListScrollHandle::new(),
            build_scroll: UniformListScrollHandle::new(),
            test_scroll: UniformListScrollHandle::new(),
            tree_scroll: UniformListScrollHandle::new(),
            new_sheet: None,
            recent: crate::recent::load(&crate::recent::path()),
            not_gradle: None,
            found_sdk: None,
            restored_tab: None,
            prefs: None,
            theme_error: None,
            dark_appearance: palette_for(window).dark,
            journal: None,
            recovered: Vec::new(),
            layout: Default::default(),
            shown: Default::default(),
            drag: None,
            session_saved: None,
            persist_ticks: 0,
            approvals: approve::Approvals::new(cx.focus_handle()),
            terminal: None,
            expect,
            _tasks: tasks.into_iter().chain([pump]).collect(),
            _subs: subs,
        };
        w.load_prefs(cx);
        w.refresh_recent(cx);
        if let Some(p) = project {
            w.open_project(&p, window, cx);
        }
        // As the start screen's buttons do: after a folder that isn't a Gradle project, the
        // sheet starts in that folder.
        if w.root.is_none() && (w.auto.new_sheet || w.auto.create_project.is_some()) {
            w.open_new_sheet(w.not_gradle.clone(), window, cx);
        }
        w
    }

    fn open_project(&mut self, root: &Path, window: &mut Window, cx: &mut Context<Self>) {
        let t0 = Instant::now();
        let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        if !root.is_dir() {
            self.note = Some(format!("Not a folder: {}", root.display()));
            cx.notify();
            return;
        }
        // Reads text only, so the start screen can say so before anything else starts.
        if let Err(e) = kiln_android::project::open(&root) {
            eprintln!("kiln-app: open failed: {e}");
            if self.root.is_some() {
                // ⌘O with a project open: the start screen's row isn't showing.
                self.note = Some(format!("{} isn't a Gradle project", root.display()));
            }
            self.not_gradle = Some(root);
            cx.notify();
            return self.finish(false, cx);
        }
        self.not_gradle = None;
        if self.root.is_some() {
            let again = root.clone();
            if !self.confirm_unsaved(window, cx, move |w, window, cx| w.open_project(&again, window, cx)) {
                return;
            }
            self.quit_armed = false;
            self.persist_close(cx);
            // The old project's MCP side goes with it: waiting calls are refused, and its server
            // stops so no card of its can show over the new project.
            self.drop_approvals();
            if let Some(old) = &self.root {
                crate::instance::set_forward(old, None);
            }
            if let Some(m) = self.mcp.take() {
                m.stop();
            }
            self.terminal = None;
            self.preview_stop(Some(window));
            (self.recovered, self.session_saved) = (Vec::new(), None);
        }
        self.name = root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        // The Window menu lists windows by title.
        window.set_window_title(&self.name);
        self.saved_filters = logcat::saved_filters(&root);
        self.branch = git_branch(&root);
        self.git.reset();
        let node = tree::Node::root(&root);
        let editor = cx.new(|cx| Editor::new(root.clone(), cx));
        cx.observe(&editor, |w, _, cx| {
            w.maybe_load_xml(cx);
            w.preview_editor_changed(cx);
            cx.notify()
        })
        .detach();
        cx.subscribe(&editor, |w, _, GutterClick(path, line), cx| w.toggle_breakpoint(path.clone(), *line as i32 + 1, cx)).detach();
        cx.subscribe(&editor, |w, _, Saved(path), cx| {
            w.reload_prefs(cx);
            w.git_saved();
            // Spec: editing a build file makes the model stale; sync::state compares stamps.
            w.services.sync_state();
            if w.xml_requested && path.components().any(|c| c.as_os_str() == "res") {
                w.services.load_xml();
            }
            w.preview_saved(path, cx);
        })
        .detach();
        self.tree = Some(node);
        self.editor = Some(editor.clone());
        self.root = Some(root.clone());
        self.apply_prefs(cx);
        self.restored_tab = None;
        if self.restore(&root, window, cx) {
            self.restored_tab = editor.read(cx).active_path().map(Path::to_path_buf);
        } else if let Some(first) = tree::first_source(&root) {
            editor.update(cx, |ed, cx| ed.open(&first, None, window, cx));
        }
        if let (Some(node), Some(path)) = (self.tree.as_mut(), editor.read(cx).active_path()) {
            node.reveal(path);
        }
        self.rows = self.tree.as_ref().map(tree::Node::rows).unwrap_or_default();
        eprintln!("kiln-app: opened {} ({} tree rows, {} ms)", root.display(), self.rows.len(), t0.elapsed().as_millis());
        self.status = Status::Opening;
        self.services.open(&root);
        if self.services.mock.is_some() {
            self.status = Status::Ready;
            self.start_auto(window, cx);
        }
        cx.notify();
    }

    fn prompt_open(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions { files: false, directories: true, multiple: false, prompt: Some("Open".into()) });
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(Ok(Some(paths))) = rx.await
                && let Some(p) = paths.into_iter().next()
            {
                let _ = this.update_in(cx, |w, window, cx| w.open_or_focus(&p, Auto::default(), window, cx));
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

    /// The model's entry for the picked module.
    fn picked(&self) -> Option<&kiln_android::sync::Module> {
        self.model.as_ref()?.module(&self.module)
    }

    fn config(&self, job: Job) -> Config {
        let kind = if job == Job::Build { self.kind } else { OutputKind::Apk };
        Config { module: Some(self.module.clone()).filter(|m| !m.is_empty()), variant: self.variant.clone(), kind }
    }

    /// The app id to show and to follow in logcat: the picked variant's (flavours add suffixes),
    /// else the last build's, else the static one.
    fn refresh_app_id(&mut self) {
        let from_model = self.picked().and_then(|m| m.variant(self.variant.as_deref()?)).and_then(|v| v.application_id.clone());
        let last = || self.root.as_deref().and_then(kiln_android::build::last).and_then(|b| b.application_id);
        if let Some(id) = from_model.or_else(last) {
            self.app_id = Some(id);
        }
    }

    fn start_auto(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some((file, line, col)) = self.auto.complete.clone()
            && let Some(ed) = self.editor.clone()
        {
            let file = self.root.as_ref().map(|r| r.join(&file)).unwrap_or(file);
            ed.update(cx, |ed, cx| ed.open(&file, Some((line.saturating_sub(1), col.saturating_sub(1))), window, cx));
            self.maybe_load_xml(cx);
        }
        if self.auto.avds {
            self.services.avds();
        }
        if let Some(file) = self.auto.bench_type.take() {
            self.bench_type(file, window, cx);
        }
        for spec in std::mem::take(&mut self.auto.breaks) {
            if !self.add_scripted_breakpoint(&spec, cx) {
                EXIT_CODE.store(1, Ordering::Relaxed);
                return cx.quit();
            }
        }
        if self.auto.expect_hit {
            self._tasks.push(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(Duration::from_secs(240)).await;
                let _ = this.update(cx, |w, cx| {
                    if w.auto.expect_hit {
                        eprintln!("kiln-app: no breakpoint hit within 240 s");
                        EXIT_CODE.store(1, Ordering::Relaxed);
                        cx.quit();
                    }
                });
            }));
        }
        if let Some(nav) = self.auto.nav.take() {
            match nav.as_str() {
                "files" => self.set_nav(Nav::Files, cx),
                "devices" => self.set_nav(Nav::Devices, cx),
                "git" => self.set_nav(Nav::Git, cx),
                "screen" if !self.right_open => self.toggle_right(window, cx),
                "sdk" => self.open_sdk(cx),
                _ => {}
            }
        }
        if let Some((op, pkg)) = self.auto.sdk_op.take() {
            self.open_sdk(cx);
            self.auto.quit_when_done = true;
            self.sdk_plan(op, vec![pkg], cx);
            // Scripted: the command line itself is the user's Run; licences are still declined.
            if !self.sdk_has_plan() {
                return self.finish(false, cx);
            }
            self.sdk_run(cx);
        }
        if self.auto.frames.is_some() {
            self.right_open = true;
            self.start_frames();
            if self.frame_stop.is_none() {
                eprintln!("kiln-app: no device for Running Devices");
                self.finish(false, cx);
            }
        }
        if let Some(job) = self.auto.job.take() {
            self.start(job, cx);
        } else if self.auto.logcat_filter.take().is_some()
            && let Some(serial) = self.device().map(|d| d.serial.clone())
        {
            self.start_logcat(serial, cx);
        }
    }

    fn bench_type(&mut self, file: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        use gpui::EntityInputHandler;
        let Some(ed) = self.editor.clone() else { return };
        let file = self.root.as_ref().map(|r| r.join(&file)).unwrap_or(file);
        ed.update(cx, |ed, cx| ed.open(&file, None, window, cx));
        let lines = ed.read(cx).line_count();
        ed.update(cx, |ed, cx| ed.open(&file, Some((lines / 2, 8)), window, cx));
        self._tasks.push(cx.spawn_in(window, async move |_, cx| {
            // Let the project settle and the mock build reach logcat first.
            cx.background_executor().timer(Duration::from_secs(8)).await;
            for i in 0..600 {
                cx.background_executor().timer(Duration::from_millis(50)).await;
                let r = ed.update_in(cx, |ed, window, cx| {
                    let t = Instant::now();
                    if i < 300 {
                        ed.replace_text_in_range(None, if i % 25 == 24 { "\n" } else { "x" }, window, cx);
                    } else {
                        ed.scroll_to((i - 300) * lines / 300, cx);
                    }
                    eprintln!("kiln-app: bench {} {:.3} ms", if i < 300 { "key" } else { "page" }, t.elapsed().as_secs_f64() * 1e3);
                });
                if r.is_err() {
                    return;
                }
            }
            let _ = cx.update(|_, cx| cx.quit());
        }));
    }

    /// (Re)start the Logcat stream on `serial` with the current query; `package:mine` is the
    /// app id of the picked variant or the last build.
    fn start_logcat(&mut self, serial: String, cx: &mut Context<Self>) {
        // A bad query keeps the stream that is running.
        let query = match Query::parse(&self.log_query, self.app_id.as_deref()) {
            Ok(q) => q,
            Err(e) => {
                self.note = Some(format!("Logcat filter: {e}"));
                return cx.notify();
            }
        };
        if let Some(stop) = self.log_stop.take() {
            stop.store(true, Ordering::Relaxed);
        }
        eprintln!("kiln-app: logcat on {serial}: {} ({query:?})", self.log_query);
        let stop = Arc::new(AtomicBool::new(false));
        self.log_stop = Some(stop.clone());
        self.logs = LogRing::default();
        self.log_serial = Some(serial.clone());
        self.services.logcat(serial, query, stop);
        cx.notify();
    }

    fn restart_logcat(&mut self, cx: &mut Context<Self>) {
        self.menu = None;
        self.log_input.update(cx, |i, cx| i.set(&self.log_query, cx));
        if let Some(serial) = self.log_serial.clone().or_else(|| self.device().map(|d| d.serial.clone())) {
            self.start_logcat(serial, cx);
        }
    }

    /// The model's source sets, else each module's src/main/java and src/main/kotlin.
    fn source_dirs(&self) -> Vec<PathBuf> {
        let mut dirs: Vec<PathBuf> = self.model.iter().flat_map(|m| &m.modules).flat_map(|m| m.all_sources().map(Path::to_path_buf)).collect();
        if let Some(root) = &self.root {
            for d in std::fs::read_dir(root).into_iter().flatten().flatten() {
                dirs.extend(["src/main/java", "src/main/kotlin"].map(|s| d.path().join(s)));
            }
        }
        dirs
    }

    /// Open the source of a stack frame (`at a.b.C.m(C.kt:12)`), found through [`Self::source_dirs`].
    fn open_frame(&mut self, msg: &str, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(frame) = logcat::parse_stack_frame(msg) else { return false };
        let Some(file) = frame.resolve(&self.source_dirs()) else {
            self.note = Some(format!("{} is not in this project's sources", frame.file));
            cx.notify();
            return false;
        };
        let p = Problem { severity: Severity::Warning, file: Some(file), line: Some(frame.line), col: None, message: String::new(), source: "logcat".into() };
        self.open_problem(&p, window, cx);
        true
    }

    /// `--complete` in a .kt or .java file: ⌃Space once the index is ready, print the popup, quit.
    fn auto_complete_source(&mut self, cx: &mut Context<Self>) {
        let Some(ed) = self.editor.clone().filter(|e| self.auto.complete.is_some() && !e.read(cx).active_is_xml()) else { return };
        let state = ed.read(cx).index.as_ref().map(crate::index::Index::state);
        let Some(asked) = self.auto.complete_asked else {
            if state == Some(crate::index::State::Ready) {
                self.auto.complete_asked = Some(Instant::now());
                ed.update(cx, |ed, cx| ed.complete_now(cx));
            } else if matches!(state, Some(crate::index::State::Failed(_))) || (state.is_none() && self.services.ctx.is_some()) {
                eprintln!("kiln-app: --complete: no symbol index ({state:?})");
                EXIT_CODE.store(1, Ordering::Relaxed);
                cx.quit();
            }
            return;
        };
        // No popup: the index found nothing there.
        let items = match ed.read(cx).shown_completion() {
            Some(c) => c.items.clone(),
            None if asked.elapsed() > Duration::from_secs(10) => Vec::new(),
            None => return,
        };
        for it in &items {
            println!("{}\t{}\t{}", it.kind, it.label, it.detail.trim());
        }
        eprintln!("kiln-app: {} completions from the index", items.len());
        self.auto.complete = None;
        EXIT_CODE.store(if items.is_empty() { 1 } else { 0 }, Ordering::Relaxed);
        cx.quit();
    }

    /// Start or stop the project's index child as settings.json's `index_enabled` says, once the
    /// environment is in.
    pub(super) fn sync_index(&mut self, cx: &mut Context<Self>) {
        let on = cx.global::<crate::settings::Settings>().index_enabled;
        let (Some(ctx), Some(ed)) = (self.services.ctx.clone(), self.editor.clone()) else { return };
        // Between a project switch and its services: the old project's context.
        if self.root.as_ref() != Some(&ctx.project.root) || ed.read(cx).index.is_some() == on {
            return;
        }
        if !on {
            eprintln!("kiln-app: index_enabled is off: stopping the index child");
            return ed.update(cx, |ed, _| ed.index = None);
        }
        match crate::index::kiln_exe() {
            Some(exe) => ed.update(cx, |ed, _| ed.index = Some(crate::index::Index::start(ctx.sup.clone(), exe, &ctx.project.root, None))),
            None => eprintln!("kiln-app: no `rusty` beside the app or on PATH: no symbol index"),
        }
    }

    /// A branch switch or a sync's new jars: the index re-reads the project, reusing everything
    /// unchanged from its cache.
    pub(super) fn refresh_index(&self, cx: &mut Context<Self>) {
        if let Some(ix) = self.editor.as_ref().and_then(|e| e.read(cx).index.as_ref()) {
            ix.refresh();
        }
    }

    /// Load the XML schema the first time an XML file is active (it costs a ~600 KB parse).
    fn maybe_load_xml(&mut self, cx: &mut Context<Self>) {
        let xml = self.editor.as_ref().is_some_and(|e| e.read(cx).active_is_xml());
        if xml && !self.xml_requested && self.services.ctx.is_some() {
            self.xml_requested = true;
            self.services.load_xml();
        }
    }

    fn start(&mut self, job: Job, cx: &mut Context<Self>) {
        self.menu = None;
        if self.building() || self.root.is_none() {
            return;
        }
        let runs = matches!(job, Job::Run | Job::Debug);
        if runs && self.picked().is_some_and(|m| m.kind != "APPLICATION") {
            self.note = Some(format!("{} is not an app module: pick one to run", self.module));
            cx.notify();
            return;
        }
        if let Some(ed) = &self.editor {
            ed.update(cx, |ed, cx| {
                ed.save_all(cx);
                ed.error = None;
                cx.notify();
            });
        }
        if runs {
            if let Some(stop) = self.log_stop.take() {
                stop.store(true, Ordering::Relaxed);
            }
            self.end_debug(cx);
        }
        let cancel = Arc::new(AtomicBool::new(false));
        self.cancel = Some(cancel.clone());
        self.job = job;
        self.status = Status::Building;
        self.done = 0;
        self.last_task.clear();
        self.build_lines.clear();
        self.problems.clear();
        self.launch_ms = None;
        self.pane = Pane::Build;
        let cfg = self.config(job);
        eprintln!("kiln-app: {job:?} started ({} {} {:?})", self.module, self.variant.as_deref().unwrap_or("default"), cfg.kind);
        self.services.job(job, cfg, self.device().map(|d| d.serial.clone()), cancel);
        cx.notify();
    }

    fn stop(&mut self, cx: &mut Context<Self>) {
        if let Some(c) = &self.cancel {
            c.store(true, Ordering::Relaxed);
        }
        if let Some((serial, app)) = self.running_app.take() {
            self.services.force_stop(serial, app);
        }
        if self.debug.is_some() {
            self.end_debug(cx);
            if matches!(&self.status, Status::Done { title, .. } if title == DEBUG_TITLE || title.starts_with("Debugger") || title.starts_with("Paused")) {
                self.status = Status::Cancelled;
            }
        }
        cx.notify();
    }

    /// What a project runs that must stop with it (closed, or the app quitting).
    fn stop_project(&mut self) {
        for flag in [&self.cancel, &self.log_stop, &self.frame_stop].into_iter().flatten() {
            flag.store(true, Ordering::Relaxed);
        }
        // A licence dialog still open declines.
        self.sdk = sdk::SdkUi::default();
        self.end_debug_now();
        if let Some(fwd) = self.debug.take() {
            let port = fwd.port;
            match fwd.remove() {
                Ok(()) => eprintln!("kiln-app: removed debugger forward tcp:{port}"),
                Err(e) => eprintln!("kiln-app: removing forward tcp:{port}: {e:#}"),
            }
        }
        if let Some(m) = self.mcp.take() {
            m.stop();
        }
        // Forwarded calls for it now run in `rusty mcp` itself; waiting ones are refused.
        if let Some(root) = &self.root {
            crate::instance::set_forward(root, None);
        }
        self.drop_approvals();
        // Its Drop hangs up the shell (SIGHUP, then SIGKILL after 3 s).
        self.terminal = None;
        self.preview_stop(None);
    }

    /// Show the Terminal tab's shell, starting it the first time, and give it the keys.
    fn show_terminal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.terminal.is_none()
            && let (Some(ctx), Some(root)) = (self.services.ctx.clone(), self.root.clone())
        {
            let s = self.prefs.as_ref().map(|p| p.values.clone()).unwrap_or_default();
            let sup = ctx.sup.clone();
            // The login environment kiln-android captured (one owner), plus JAVA_HOME and
            // ANDROID_HOME, so gradlew and adb work as they do for Kiln.
            let make: crate::terminal::view::Starter = Box::new(move || crate::terminal::pty::login_shell(&ctx.env.vars, &root, |sh| ctx.env.command(sh)));
            self.terminal = Some(cx.new(|cx| crate::terminal::TerminalView::new(Some((make, sup)), s.terminal_scrollback, s.font_size, s.terminal_option_as_meta, window, cx)));
        }
        if let Some(t) = &self.terminal {
            window.focus(&t.focus_handle(cx), cx);
        }
    }

    /// Automation: quit after a Build, Test, Lint or Sync started from the command line.
    fn finish(&mut self, ok: bool, cx: &mut Context<Self>) {
        if self.auto.quit_when_done {
            EXIT_CODE.store(if ok { 0 } else { 1 }, Ordering::Relaxed);
            cx.quit();
        }
    }

    fn drain(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if TERM.load(Ordering::Relaxed) {
            self.persist_term(cx);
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
                    self.git.set_env(o.ctx.env.vars.clone());
                    if let Err(e) = crate::recent::push(&crate::recent::path(), &o.ctx.project.root) {
                        eprintln!("kiln-app: recent.json: {e}");
                    }
                    self.refresh_recent(cx);
                    if self.module.is_empty() {
                        self.module = o.ctx.project.app_module.clone().unwrap_or_default();
                    }
                    self.app_id = o.ctx.project.application_id.clone();
                    if let Some(e) = &self.editor {
                        let mut lsp = crate::lsp::Lsp::new(self.services.tx.clone());
                        // The shared ledger: a crashed Kiln's servers are reaped by the next Kiln.
                        lsp.use_supervisor(o.ctx.sup.clone());
                        let root = o.ctx.project.root.clone();
                        lsp.configure(&root, crate::lsp::real_spec(root.clone(), (o.ctx.env.java_home.clone(), o.ctx.env.java_version)));
                        lsp.model = self.model.clone();
                        lsp.apply_settings(cx.global::<crate::settings::Settings>());
                        // Restored and handed-off windows open behind the focused one: no servers yet.
                        lsp.background = !window.is_window_active();
                        if let Some(p) = self.restored_tab.take() {
                            lsp.restored(&p);
                        }
                        e.update(cx, |ed, _| ed.lsp = Some(lsp));
                    }
                    crate::instance::set_forward(&o.ctx.project.root, Some(o.forward));
                    self.services.ctx = Some(o.ctx);
                    self.sync_index(cx);
                    self.mcp = o.mcp;
                    self.status = Status::Ready;
                    // A restored session's Terminal tab starts now that the environment is in.
                    if self.pane == Pane::Terminal {
                        self.show_terminal(window, cx);
                    }
                    self.refresh_app_id();
                    self.maybe_load_xml(cx);
                    // A Preview tab that waited on the project renders now.
                    if self.preview_visible() {
                        self.preview_refresh(cx);
                    }
                    if !self.auto.avds {
                        self.services.avds(); // AVD display names for the device pill
                    }
                    self.start_auto(window, cx);
                }
                Ev::Opened(Err(e)) => {
                    eprintln!("kiln-app: open failed: {e}");
                    self.status = Status::Error(e);
                    self.finish(false, cx);
                }
                Ev::Project { app_id, module } => {
                    self.app_id = app_id;
                    self.module = module;
                }
                Ev::SyncState(state, model) => {
                    if self.sync.as_ref() != Some(&state) {
                        match &state {
                            State::Failed(e) => eprintln!("kiln-app: sync state failed; banner text:\n{e}"),
                            s => eprintln!("kiln-app: sync state {}", sync_label(s)),
                        }
                    }
                    // A Build or Run that synced first also recorded the classpath: the index
                    // reads its library jars (a Sync refreshes it in job_done).
                    if newly_synced(self.sync.as_ref(), &state, self.job) {
                        self.refresh_index(cx);
                    }
                    self.sync = Some(state);
                    self.model = model;
                    if let Some(e) = &self.editor {
                        let m = self.model.clone();
                        e.update(cx, |ed, _| ed.lsp.as_mut().map(|l| l.model = m));
                    }
                    (self.module, self.variant) = pick(self.model.as_ref(), &self.module, self.variant.as_deref());
                    if self.kind == OutputKind::Aab && !self.aab_available() {
                        self.kind = OutputKind::Apk;
                    }
                    self.refresh_app_id();
                }
                Ev::Avds(rows) => {
                    if self.auto.avds {
                        print_avds(&rows);
                        self.auto.quit_when_done = true;
                        self.finish(true, cx);
                    }
                    self.avds = rows;
                }
                Ev::Frame(image, w, h) => self.on_frame(image, w, h, window, cx),
                Ev::Preview(key, res, dark, done) => self.on_preview(key, res, dark, done, window, cx),
                Ev::Xml(intel) => {
                    if let Some(ed) = &self.editor {
                        ed.update(cx, |ed, _| ed.xml = Some(intel));
                    }
                    if self.auto.complete.take().is_some() {
                        let c = self.editor.as_ref().and_then(|e| e.read(cx).completions());
                        let items = c.map(|c| c.items).unwrap_or_default();
                        for it in &items {
                            println!("{}\t{}", it.label, it.insert);
                        }
                        eprintln!("kiln-app: {} completions", items.len());
                        EXIT_CODE.store(if items.is_empty() { 1 } else { 0 }, Ordering::Relaxed);
                        cx.quit();
                    }
                }
                Ev::Devices(d) => {
                    eprintln!("kiln-app: {} device(s) online", d.iter().filter(|d| d.state == "device").count());
                    // An emulator Kiln can't name yet: reload the AVD rows that map serials to names.
                    if d.iter().any(|x| x.serial.starts_with("emulator-") && !self.avds.iter().any(|r| r.serial.as_ref() == Some(&x.serial))) {
                        self.services.avds();
                    }
                    self.devices = d;
                    if self.right_open && self.preview.tab == RightTab::Devices && self.frame_stop.is_none() {
                        self.start_frames();
                    }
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
                        self.push_line(text);
                    }
                }
                Ev::BuildFinished(ok) => {
                    if ok && self.status == Status::Building && matches!(self.job, Job::Run | Job::Debug) {
                        self.status = Status::Launching;
                    }
                }
                Ev::RunDone(res) => self.run_done(res, window, cx),
                Ev::JobDone(res) => self.job_done(res, window, cx),
                Ev::Log(e) => {
                    if self.logs.len() == 0 {
                        eprintln!("kiln-app: logcat streaming ({} {}: {})", e.level, e.tag, e.msg);
                    }
                    let first = self.logs.len();
                    self.logs.push_entry(e);
                    new_logs = true;
                    let hit = self.expect.as_deref().and_then(|want| {
                        (first..self.logs.len()).filter_map(|i| self.logs.get(i)).find(|r| log_matches(r, want)).map(|r| (r.tag().to_string(), r.msg().to_string()))
                    });
                    if let Some((tag, msg)) = hit {
                        let tags: std::collections::BTreeSet<&str> = (0..self.logs.len()).filter_map(|i| self.logs.get(i)).map(|r| r.tag()).collect();
                        eprintln!("kiln-app: console shows \"{tag}: {msg}\" ({} rows; tags {tags:?})", self.logs.len());
                        // A stack frame: open it as a click on the row would.
                        if self.open_frame(&msg, window, cx) {
                            eprintln!("kiln-app: opened the frame's source");
                        }
                        self.expect = None;
                        cx.quit();
                    }
                }
                Ev::Mem(m, others) => {
                    self.mem_others = others;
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
                Ev::Dbg(e) => self.on_dbg(e, window, cx),
                Ev::SdkLine(l) => {
                    eprintln!("kiln-app: sdk: {l}");
                    self.push_line(l)
                }
                Ev::SdkLicence { id, text, reply } => self.on_sdk_licence(id, text, reply, window, cx),
                Ev::SdkDone(res) => self.on_sdk_done(res, cx),
                Ev::Approve(ask, reply) => self.on_approve(ask, reply, window, cx),
                Ev::Mcp(m) => {
                    if let Some(ed) = &self.editor {
                        ed.update(cx, |ed, cx| match m {
                            crate::editor::diff::McpUi::Open { path, line, column } => ed.mcp_open(&path, line, column, window, cx),
                            crate::editor::diff::McpUi::Diff { path, new_text } => ed.show_diff(&path, &new_text, cx),
                        });
                    }
                }
                Ev::Lsp(e) => {
                    if let Some(ed) = &self.editor {
                        ed.update(cx, |ed, cx| {
                            if let Some(l) = &mut ed.lsp {
                                l.on_event(e);
                                cx.notify();
                            }
                        });
                    }
                }
            }
        }
        // `rusty <path>` and second launches: whichever window pumps first opens or focuses one
        // window per project.
        let asked: Vec<PathBuf> = std::mem::take(&mut *crate::instance::OPEN.lock().unwrap_or_else(|e| e.into_inner()));
        for p in asked {
            eprintln!("kiln-app: asked to open {}", p.display());
            self.open_or_focus(&p, Auto::default(), window, cx);
        }
        if !self.approvals_empty() {
            self.expire_approvals(window, cx);
        }
        if let Some(ed) = &self.editor {
            ed.update(cx, |ed, cx| ed.lsp_tick(window, cx));
        }
        self.auto_complete_source(cx);
        if new_logs && self.pane == Pane::Logcat {
            self.log_scroll.scroll_to_item(self.logs.len() + 1, ScrollStrategy::Bottom);
        }
        if changed && self.pane == Pane::Build {
            self.build_scroll.scroll_to_item(self.build_lines.len(), ScrollStrategy::Bottom);
        }
        if self.drain_search() {
            cx.notify();
        }
        self.git_tick(window, cx);
        self.persist_tick(cx);
        if changed {
            cx.notify();
        }
    }

    fn push_line(&mut self, text: impl Into<SharedString>) {
        if self.build_lines.len() == BUILD_CAP {
            self.build_lines.pop_front();
        }
        self.build_lines.push_back(text.into());
    }

    fn aab_available(&self) -> bool {
        let variant = self.picked().and_then(|m| m.variant(self.variant.as_deref()?));
        // Before the first sync there is no model: AGP's naming convention applies.
        self.model.is_none() || variant.is_some_and(|v| v.bundle_task.is_some())
    }

    fn run_done(&mut self, res: Result<crate::services::RunSummary, String>, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel = None;
        let r = match res {
            Ok(r) => r,
            Err(e) => {
                eprintln!("kiln-app: run failed: {e}");
                self.push_line(format!("Run failed: {e}"));
                self.status = failure(self.job, e);
                return self.finish(false, cx);
            }
        };
        if !r.problems.is_empty() {
            self.problems = r.problems;
        }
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
            if r.app_id.is_some() {
                self.app_id = r.app_id;
            }
            if let Some(fwd) = r.debug {
                let line = format!(
                    "Debugger: JDWP for pid {} on localhost:{}. {} waits for a debugger: attach Android Studio (Run › Attach Debugger to Android Process) or `jdb -attach localhost:{}`.",
                    fwd.pid,
                    fwd.port,
                    self.app_id.as_deref().unwrap_or("the app"),
                    fwd.port
                );
                eprintln!("kiln-app: {line}");
                self.push_line(line);
                self.status = Status::Done { ok: true, title: DEBUG_TITLE.into(), detail: format!("localhost:{}", fwd.port) };
                self.attach_debugger(fwd.port);
                self.debug = Some(fwd);
                self.pane = Pane::Debug;
            }
            if let Some(app) = self.app_id.clone() {
                eprintln!("kiln-app: following {app} in logcat");
                self.running_app = Some((r.serial.clone(), app));
            }
            self.start_logcat(r.serial, cx);
            if self.debug.is_none() {
                self.pane = Pane::Logcat;
            }
        } else {
            self.failed(window, cx);
        }
        self.finish(r.success, cx);
    }

    /// A build that failed: the Problems panel, and the first error opened in the editor.
    fn failed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let errors = self.problems.iter().filter(|p| p.severity == Severity::Error).count();
        self.status = Status::Failed(errors.max(1));
        self.pane = Pane::Problems;
        for p in &self.problems {
            eprintln!("kiln-app: problem {}", problem_place(p, self.root.as_deref()));
        }
        if let Some(p) = self.problems.iter().find(|p| p.severity == Severity::Error && p.file.is_some()).cloned() {
            self.open_problem(&p, window, cx);
        }
    }

    fn job_done(&mut self, res: Result<Done, String>, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel = None;
        let done = match res {
            Ok(d) => d,
            Err(e) => {
                eprintln!("kiln-app: {:?} failed: {e}", self.job);
                self.push_line(format!("Run failed: {e}"));
                self.status = failure(self.job, e);
                return self.finish(false, cx);
            }
        };
        let build = match &done {
            Done::Build(b) => Some(b),
            Done::Test(r) => Some(&r.build),
            Done::Lint(r) => Some(&r.build),
            Done::Sync(_) => None,
        };
        if let Some(b) = build {
            if !b.problems.is_empty() {
                self.problems = b.problems.clone();
            }
            if b.cancelled {
                self.status = Status::Cancelled;
                return self.finish(false, cx);
            }
            if !b.success && !matches!(done, Done::Test(_)) {
                eprintln!("kiln-app: {:?} failed: the build failed", self.job);
                self.failed(window, cx);
                return self.finish(false, cx);
            }
        }
        let ok = match done {
            Done::Build(b) => {
                for apk in &b.apks {
                    self.push_line(format!("Output: {}", apk.display()));
                    eprintln!("kiln-app: output {}", apk.display());
                }
                if b.application_id.is_some() {
                    self.app_id = b.application_id;
                }
                self.status = Status::Succeeded(b.duration_ms);
                eprintln!("kiln-app: build succeeded in {} ms", b.duration_ms);
                true
            }
            Done::Test(r) => {
                let (passed, failed, skipped) =
                    (r.count(TestStatus::Passed), r.count(TestStatus::Failed) + r.count(TestStatus::Error), r.count(TestStatus::Skipped));
                self.tests = test_lines(&r);
                let ok = r.build.success && r.ran && failed == 0;
                let title = match (r.ran, failed) {
                    (false, _) if !r.build.success => "Tests Failed to Build",
                    (false, _) => "Tests Did Not Run",
                    (true, 0) => "Tests Passed",
                    _ => "Tests Failed",
                };
                let detail = format!("{passed} passed · {failed} failed{}", if skipped > 0 { format!(" · {skipped} skipped") } else { String::new() });
                eprintln!("kiln-app: tests {} {title}: {detail}", r.task);
                for l in self.tests.iter().filter(|l| !l.starts_with('✓')).take(12) {
                    eprintln!("kiln-app: {l}");
                }
                self.status = Status::Done { ok, title: title.into(), detail };
                self.pane = if r.build.success { Pane::Tests } else { Pane::Problems };
                ok
            }
            Done::Lint(r) => {
                self.problems = r.problems;
                let errors = self.problems.iter().filter(|p| p.severity == Severity::Error).count();
                let detail = format!("{} · {}", plural(errors, "error"), plural(self.problems.len() - errors, "warning"));
                eprintln!("kiln-app: lint {} {detail}{}", r.task, if r.ran { "" } else { " (did not run)" });
                for p in &self.problems {
                    eprintln!("kiln-app: problem {}", problem_place(p, self.root.as_deref()));
                }
                self.status = Status::Done { ok: r.ran, title: if r.ran { "Lint Finished".into() } else { "Lint Did Not Run".into() }, detail };
                self.pane = Pane::Problems;
                r.ran
            }
            Done::Sync(r) => {
                eprintln!("kiln-app: sync {} in {} ms", if r.success { "succeeded" } else { "failed" }, r.duration_ms);
                if let Some(e) = &r.classpath_error {
                    eprintln!("kiln-app: classpath not recorded: {e}");
                }
                let detail = match r.problems.first().filter(|_| !r.success) {
                    Some(p) => first_line(&p.message),
                    None => format!("{:.2} s", r.duration_ms as f64 / 1000.),
                };
                if !r.success {
                    self.problems = r.problems;
                    self.pane = Pane::Problems;
                }
                self.status = Status::Done { ok: r.success, title: if r.success { "Sync Succeeded".into() } else { "Sync Failed".into() }, detail };
                if r.success {
                    self.refresh_index(cx);
                }
                r.success
            }
        };
        self.finish(ok, cx);
    }

    fn open_problem(&mut self, p: &Problem, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(file), Some(ed)) = (p.file.clone(), self.editor.clone()) else { return };
        self.sdk.open = false;
        let line = p.line.map(|l| l.saturating_sub(1) as usize);
        let pos = line.map(|l| (l, p.col.map_or(0, |c| c.saturating_sub(1) as usize)));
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
            ed.open(&file, pos, window, cx);
        });
        if let Some((l, c)) = ed.read(cx).line_col() {
            eprintln!("kiln-app: editor at {}:{}:{}", file.file_name().unwrap_or_default().to_string_lossy(), l + 1, c + 1);
        }
    }

    fn click_row(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(row) = self.rows.get(ix).cloned() else { return };
        if row.is_dir {
            if let Some(t) = &mut self.tree {
                t.toggle(&row.path);
                self.rows = t.rows();
            }
        } else if let Some(ed) = &self.editor {
            self.sdk.open = false;
            ed.update(cx, |ed, cx| ed.open(&row.path, None, window, cx));
        }
        cx.notify();
    }

    // ---------------------------------------------------------------- toolbar

    fn toolbar(&self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let building = self.building();
        let device = self.device();
        let dest = device.map(|d| device_label(d, &self.avds)).unwrap_or_else(|| "No Device".into());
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
                    .on_click(cx.listener(|w, _, _, cx| w.toggle_sidebar(cx))),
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
                            .on_click(cx.listener(|w, _, _, cx| w.start(Job::Run, cx))),
                    )
                    .child(
                        icon_button("stop", "stop", 15., if building { p.accent } else { p.muted }, p)
                            .on_click(cx.listener(|w, _, _, cx| w.stop(cx))),
                    ),
            )
            .child(
                div()
                    .relative()
                    .child(
                        icon_button("actions", "down", 14., p.muted, p).on_click(cx.listener(|w, _, _, cx| w.toggle_menu(Menu::Actions, cx))),
                    )
                    .when(self.menu == Some(Menu::Actions), |d| {
                        let menu = self.actions_menu(p, cx).into_any_element();
                        d.child(self.popover(menu, p, cx))
                    }),
            )
            .child(
                div()
                    .relative()
                    .child(
                        pill("picker", p)
                            .on_click(cx.listener(|w, _, _, cx| {
                                w.services.devices();
                                w.toggle_menu(Menu::Scheme, cx);
                            }))
                            .child(icon("phone", 15., p.muted))
                            .child(div().font_weight(FontWeight::SEMIBOLD).child(match self.module.trim_start_matches(':') {
                                "" => "app".to_string(), // unknown until a sync, or the root project
                                m => m.to_string(),
                            }))
                            .when_some(self.variant.clone(), |d, v| d.child(div().text_color(p.muted).child("›")).child(v))
                            .child(div().text_color(p.muted).child("›"))
                            .child(dest),
                    )
                    .when(self.menu == Some(Menu::Scheme), |d| {
                        let menu = self.scheme_menu(p, cx).into_any_element();
                        d.child(self.popover(menu, p, cx))
                    }),
            )
            .child(div().flex_1().min_w(px(280.)).flex().justify_center().child(self.capsule(p)))
            .when_some(self.branch.clone(), |d, b| {
                d.child(
                    div()
                        .relative()
                        .child(pill("branch", p).on_click(cx.listener(|w, _, _, cx| w.branch_menu(cx))).child(icon("branch", 15., p.muted)).child(b))
                        .when(self.menu == Some(Menu::Branch), |d| {
                            let menu = self.branch_menu_view(p, cx).into_any_element();
                            d.child(self.popover(menu, p, cx))
                        }),
                )
            })
            .child(icon_button("inspector", "inspector", 18., if self.right_open { p.accent } else { p.muted }, p).on_click(cx.listener(|w, _, window, cx| w.toggle_right(window, cx))))
    }

    fn toggle_menu(&mut self, m: Menu, cx: &mut Context<Self>) {
        self.menu = if self.menu == Some(m) { None } else { Some(m) };
        cx.notify();
    }

    /// A menu under its button; a click anywhere else closes it.
    fn popover(&self, content: impl IntoElement, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        deferred(
            anchored().offset(point(px(0.), px(36.))).snap_to_window_with_margin(px(8.)).child(
                div()
                    .id("menu")
                    .min_w(px(240.))
                    .p(px(5.))
                    .flex()
                    .flex_col()
                    .bg(p.glass)
                    .border_1()
                    .border_color(p.hair)
                    .rounded(px(10.))
                    .shadow(p.shadow())
                    .text_size(px(13.))
                    .on_mouse_down_out(cx.listener(|w, _, _, cx| {
                        w.menu = None;
                        cx.notify();
                    }))
                    .child(content),
            ),
        )
        .with_priority(1)
    }

    fn scheme_menu(&self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let mut col = div().flex().flex_col();
        let modules: Vec<(String, String)> = match &self.model {
            Some(m) => m.modules.iter().map(|m| (m.path.clone(), m.kind.to_lowercase())).collect(),
            None if self.module.is_empty() => vec![],
            None => vec![(self.module.clone(), String::new())],
        };
        col = col.child(menu_header("Module", p));
        for (ix, (path, kind)) in modules.into_iter().enumerate() {
            let on = path == self.module;
            let target = path.clone();
            col = col.child(menu_row(("module", ix), path, kind, on, p).on_click(cx.listener(move |w, _, _, cx| {
                w.module = target.clone();
                w.variant = None;
                (w.module, w.variant) = pick(w.model.as_ref(), &w.module, None);
                w.refresh_app_id();
                cx.notify();
            })));
        }
        if let Some(m) = self.picked() {
            col = col.child(menu_header("Variant", p));
            for (ix, v) in m.variants.iter().enumerate() {
                let on = self.variant.as_deref() == Some(v.name.as_str());
                let name = v.name.clone();
                let detail = v.application_id.clone().unwrap_or_default();
                col = col.child(menu_row(("variant", ix), v.name.clone(), detail, on, p).on_click(cx.listener(move |w, _, _, cx| {
                    w.variant = Some(name.clone());
                    if w.kind == OutputKind::Aab && !w.aab_available() {
                        w.kind = OutputKind::Apk;
                    }
                    w.refresh_app_id();
                    cx.notify();
                })));
            }
        }
        col = col.child(menu_header("Device", p));
        let online: Vec<&Device> = self.devices.iter().filter(|d| d.state == "device").collect();
        if online.is_empty() {
            col = col.child(div().px(px(10.)).py(px(4.)).text_color(p.muted).child("No device online"));
        }
        let current = self.device().map(|d| d.serial.clone());
        for (ix, d) in online.iter().enumerate() {
            let on = current.as_deref() == Some(d.serial.as_str());
            col = col.child(menu_row(("device", ix), device_label(d, &self.avds), d.serial.clone(), on, p).on_click(cx.listener(move |w, _, _, cx| {
                w.device_ix = ix;
                w.menu = None;
                cx.notify();
            })));
        }
        col = col.child(menu_header("Build Output", p));
        for (ix, (kind, label)) in [(OutputKind::Apk, "APK"), (OutputKind::Aab, "App Bundle (AAB)")].into_iter().enumerate() {
            let enabled = kind == OutputKind::Apk || self.aab_available();
            col = col.child(
                menu_row(("kind", ix), label.into(), String::new(), self.kind == kind, p)
                    .when(!enabled, |d| d.opacity(0.4))
                    .when(enabled, |d| {
                        d.on_click(cx.listener(move |w, _, _, cx| {
                            w.kind = kind;
                            cx.notify();
                        }))
                    }),
            );
        }
        let state = self.sync.as_ref().map(sync_label).unwrap_or_else(|| "reading the model".into());
        let app = self.app_id.clone().map(|a| format!(" · {a}")).unwrap_or_default();
        col.child(div().mt(px(4.)).pt(px(6.)).px(px(10.)).border_t_1().border_color(p.hair).text_size(px(12.)).text_color(p.muted).child(format!("Model {state}{app}")))
    }

    fn actions_menu(&self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let build = if self.kind == OutputKind::Aab { "Build App Bundle (AAB)" } else { "Build APK" };
        let items: [(&'static str, String, &'static str, Job); 6] = [
            ("a-build", build.into(), "⌘B", Job::Build),
            ("a-run", "Run".into(), "⌘R", Job::Run),
            ("a-debug", "Run with Debugger Port".into(), "", Job::Debug),
            ("a-test", "Run Unit Tests".into(), "⌘U", Job::Test),
            ("a-lint", "Run Lint".into(), "", Job::Lint),
            ("a-sync", "Sync Project".into(), "", Job::Sync),
        ];
        div().flex().flex_col().children(items.map(|(id, label, keys, job)| {
            menu_row(id, label, keys.into(), false, p)
                .when(self.building(), |d| d.opacity(0.4))
                .on_click(cx.listener(move |w, _, _, cx| w.start(job, cx)))
        }))
    }

    /// Spec: a "Sync now" banner when build files changed since the last sync, or it failed.
    fn sync_banner(&self, p: &Palette, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        if self.building() && self.job == Job::Sync {
            return None;
        }
        let (tint, title, body): (Hsla, &str, Option<String>) = match self.sync.as_ref()? {
            State::Stale => (p.warn_tint, "Build files changed since the last sync.", None),
            // Verbatim: Gradle's own words are the useful part.
            State::Failed(e) => (p.err_tint, "Sync failed. The last good model is in use.", Some(e.clone())),
            _ => return None,
        };
        Some(
            div()
                .mx(px(10.))
                .mb(px(10.))
                .px(px(14.))
                .py(px(8.))
                .flex()
                .items_start()
                .gap(px(12.))
                .rounded(px(10.))
                .bg(tint)
                .text_size(px(13.))
                .child(icon("warn", 15., p.git))
                .child(
                    div()
                        .flex_1()
                        .flex()
                        .flex_col()
                        .gap(px(4.))
                        .child(div().font_weight(FontWeight::SEMIBOLD).child(title))
                        .when_some(body, |d, b| d.child(div().font_family(MONO_FONT).text_size(px(12.)).children(b.lines().map(|l| l.to_string())))),
                )
                .child(
                    div()
                        .id("sync-now")
                        .h(px(26.))
                        .px(px(12.))
                        .flex()
                        .flex_none()
                        .items_center()
                        .rounded(px(7.))
                        .bg(p.accent)
                        .text_color(p.on_accent)
                        .font_weight(FontWeight::SEMIBOLD)
                        .on_click(cx.listener(|w, _, _, cx| w.start(Job::Sync, cx)))
                        .child("Sync Now"),
                ),
        )
    }

    fn capsule(&self, p: &Palette) -> impl IntoElement {
        let device = self.device().map(|d| device_label(d, &self.avds));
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
                let label = match self.job {
                    Job::Test => format!("Testing {}", self.module),
                    Job::Lint => format!("Linting {}", self.module),
                    Job::Sync => format!("Syncing {}", self.name),
                    _ => format!("Building {}", self.name),
                };
                ("spin", p.accent, label, detail, p.muted)
            }
            Status::Launching => ("spin", p.accent, "Installing and launching".into(), device.unwrap_or_default(), p.muted),
            Status::Succeeded(ms) => ("check-bold", p.ok, "Build Succeeded".into(), format!("{:.2} s", *ms as f64 / 1000.), p.muted),
            Status::Failed(n) => ("xcircle", p.err, "Build Failed".into(), plural(*n, "error"), p.err),
            Status::Cancelled => ("xcircle", p.muted, "Build Stopped".into(), String::new(), p.muted),
            Status::Error(e) => ("warn", p.git, "Run Failed".into(), truncate(&first_line(e), 48), p.muted),
            // Paused is a state, not a success: green stays for done.
            Status::Done { ok: true, title, detail } if title.starts_with("Paused") => ("pause", p.accent, title.clone(), detail.clone(), p.muted),
            Status::Done { ok: true, title, detail } => ("check-bold", p.ok, title.clone(), detail.clone(), p.muted),
            Status::Done { ok: false, title, detail } => ("xcircle", p.err, title.clone(), truncate(&first_line(detail), 48), p.err),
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
        let tabs = [("files", Some(Nav::Files)), ("search", Some(Nav::Search)), ("branch", Some(Nav::Git)), ("phone", Some(Nav::Devices)), ("download", None)];
        div()
            .w(px(self.shown.nav_w))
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
            .child(div().flex().gap(px(2.)).children(tabs.map(|(name, nav)| {
                // The SDK Manager opens in the editor's place, so its icon toggles that.
                let sdk = name == "download";
                let on = if sdk { self.sdk.open } else { nav == Some(self.nav) };
                // Not the bare name: the toolbar's "branch" pill shares it, and gpui then mixes
                // up the two elements' click state.
                div()
                    .id(SharedString::from(format!("nav-{name}")))
                    .flex_1()
                    .h(px(30.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(8.))
                    .when(on, |d| d.bg(p.ctl))
                    .when_some(nav, |d, nav| d.on_click(cx.listener(move |w, _, _, cx| w.set_nav(nav, cx))))
                    .when(sdk, |d| {
                        d.on_click(cx.listener(|w, _, _, cx| {
                            if w.sdk.open {
                                w.sdk.open = false;
                                cx.notify();
                            } else {
                                w.open_sdk(cx);
                            }
                        }))
                    })
                    .child(icon(name, 17., if on { p.accent } else { p.muted }))
            })))
            .child(match self.nav {
                Nav::Files => uniform_list("tree", self.rows.len(), cx.processor(|w, range, _, cx| w.tree_rows(range, cx)))
                    .track_scroll(&self.tree_scroll)
                    .flex_1()
                    .into_any_element(),
                Nav::Search => self.search_panel(p, cx).into_any_element(),
                Nav::Devices => self.device_manager(p, cx).into_any_element(),
                Nav::Git => self.git_panel(p, cx).into_any_element(),
            })
    }

    fn tree_rows(&mut self, range: std::ops::Range<usize>, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let p = cx.global::<Theme>().0;
        let active = self.editor.as_ref().and_then(|e| e.read(cx).active_path().map(Path::to_path_buf));
        range
            .filter_map(|ix| {
                let r = self.rows.get(ix)?;
                let selected = active.as_deref() == Some(r.path.as_path());
                let changed = self.git.marks.get(&r.path).map(|m| m.color(&p));
                let mark = self.tree_mark(&r.path, r.is_dir, &p);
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
                        .child(div().truncate().when_some(changed, |d, c| d.text_color(c)).child(r.name.clone()))
                        .children(mark)
                        .into_any_element(),
                )
            })
            .collect()
    }

    // ---------------------------------------------------------------- console

    fn console(&self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let errors = self.all_problems(cx).iter().filter(|p| p.severity == Severity::Error).count();
        let seg = [("Logcat", Some(Pane::Logcat)), ("Build", Some(Pane::Build)), ("Problems", Some(Pane::Problems)), ("Tests", Some(Pane::Tests)), ("Debug", Some(Pane::Debug)), ("Terminal", Some(Pane::Terminal))];
        div()
            .h(px(self.shown.console_h))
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
                                d.on_click(cx.listener(move |w, _, window, cx| {
                                    w.pane = pane;
                                    if pane == Pane::Terminal {
                                        w.show_terminal(window, cx);
                                    }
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
                            // Only Logcat filters; elsewhere the box keeps its space, empty.
                            .when(self.pane != Pane::Logcat, |d| d.invisible())
                            .child(icon("search", 13., p.muted))
                            .when(self.pane == Pane::Logcat, |d| {
                                d.child(self.log_input.clone()).child(
                                    div()
                                        .relative()
                                        .child(
                                            icon_button("filters", "down", 12., p.muted, p)
                                                .size(px(20.))
                                                .on_click(cx.listener(|w, _, _, cx| w.toggle_menu(Menu::Filters, cx))),
                                        )
                                        .when(self.menu == Some(Menu::Filters), |d| {
                                            let menu = self.filters_menu(p, cx).into_any_element();
                                            d.child(self.popover(menu, p, cx))
                                        }),
                                )
                            }),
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
                Pane::Tests if self.tests.is_empty() => div().pt(px(4.)).text_size(px(13.)).text_color(p.muted).child("Run Unit Tests (⌘U) runs the picked module's tests.").into_any_element(),
                Pane::Tests => uniform_list("tests", self.tests.len(), cx.processor(|w, r, _, cx| w.test_rows(r, cx)))
                    .track_scroll(&self.test_scroll)
                    .size_full()
                    .into_any_element(),
                Pane::Debug => self.debug_pane(p, cx).into_any_element(),
                Pane::Terminal => match &self.terminal {
                    Some(t) => div().size_full().pt(px(2.)).child(t.clone()).into_any_element(),
                    None => div().pt(px(4.)).text_size(px(13.)).text_color(p.muted).child("The terminal starts once the project's environment is loaded.").into_any_element(),
                },
            }))
    }

    /// Saved Logcat filters: apply one, remove one, or save the current query.
    fn filters_menu(&self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let mut col = div().flex().flex_col().child(menu_header("Saved Filters", p));
        if self.saved_filters.is_empty() {
            col = col.child(div().px(px(10.)).py(px(4.)).text_color(p.muted).child("None yet"));
        }
        for (ix, f) in self.saved_filters.iter().enumerate() {
            let q = f.query.clone();
            let on = q == self.log_query;
            col = col.child(
                menu_row(("filter", ix), f.name.clone(), String::new(), on, p)
                    .on_click(cx.listener(move |w, _, _, cx| {
                        w.log_query = q.clone();
                        w.restart_logcat(cx);
                    }))
                    .child(
                        div()
                            .id(("forget", ix))
                            .on_click(cx.listener(move |w, _, _, cx| {
                                cx.stop_propagation();
                                w.saved_filters.remove(ix);
                                w.write_filters();
                                cx.notify();
                            }))
                            .child(icon("x", 11., p.muted)),
                    ),
            );
        }
        let can_save = !self.saved_filters.iter().any(|f| f.query == self.log_query);
        col.when(can_save, |c| {
            c.child(menu_row("save-filter", format!("Save \"{}\"", truncate(&self.log_query, 30)), String::new(), false, p).on_click(cx.listener(
                |w, _, _, cx| {
                    w.saved_filters.push(SavedFilter { name: w.log_query.clone(), query: w.log_query.clone() });
                    w.write_filters();
                    w.menu = None;
                    cx.notify();
                },
            )))
        })
    }

    fn write_filters(&mut self) {
        if let Some(root) = &self.root
            && let Err(e) = logcat::save_filters(root, &self.saved_filters)
        {
            self.note = Some(format!("Saving filters: {e}"));
        }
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
                    return row.text_color(p.muted).child(logcat::dropped_marker(self.logs.dropped).unwrap_or_default()).into_any_element();
                }
                let Some(e) = self.logs.get(ix - off) else { return row.into_any_element() };
                if e.cont {
                    // A later line of a stack trace; frames open their source.
                    let msg = e.msg().to_string();
                    let frame = logcat::parse_stack_frame(&msg).is_some();
                    return row
                        .id(("log", ix))
                        .pl(px(250.))
                        .text_color(if frame { p.accent } else { p.text })
                        .when(frame, |d| {
                            d.cursor_pointer().on_click(cx.listener(move |w, _, window, cx| {
                                w.open_frame(&msg, window, cx);
                            }))
                        })
                        .child(e.msg().replace('\t', "    "))
                        .into_any_element();
                }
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

    fn test_rows(&mut self, range: std::ops::Range<usize>, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let p = cx.global::<Theme>().0;
        range
            .filter_map(|ix| {
                let line = self.tests.get(ix)?;
                let color = if line.starts_with('✗') { p.err } else if line.starts_with(' ') { p.muted } else { p.text };
                Some(div().h(px(22.)).flex().items_center().font_family(MONO_FONT).text_size(px(12.)).whitespace_nowrap().text_color(color).child(line.clone()).into_any_element())
            })
            .collect()
    }

    /// Build problems, then the language servers' (labelled by server).
    fn all_problems(&self, cx: &gpui::App) -> Vec<Problem> {
        let lsp = self.editor.as_ref().and_then(|e| e.read(cx).lsp.as_ref().map(|l| l.problems())).unwrap_or_default();
        self.problems.iter().cloned().chain(lsp).collect()
    }

    fn problems_view(&self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let problems = self.all_problems(cx);
        let none = problems.is_empty();
        div()
            .id("problems")
            .size_full()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap(px(6.))
            .pt(px(4.))
            .text_size(px(13.))
            .children(problems.into_iter().enumerate().map(|(ix, prob)| {
                let err = prob.severity == Severity::Error;
                let mut place = prob.file.as_ref().map(|f| f.file_name().unwrap_or_default().to_string_lossy().into_owned()).unwrap_or_default();
                for n in [prob.line, prob.col].into_iter().flatten() {
                    place.push_str(&format!(":{n}"));
                }
                let source = prob.source.strip_prefix("lint:").unwrap_or(&prob.source).to_string();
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
                    .child(div().ml_auto().flex_none().text_color(p.muted).child(source))
                    .child(div().flex_none().text_color(p.muted).child(place))
            }))
            .child(div().px(px(10.)).text_color(p.muted).child(match (&self.status, none) {
                (Status::Failed(_), _) => "The build failed. Fix the errors and run again.",
                (_, true) => "No problems",
                _ => "",
            }))
    }

    // ---------------------------------------------------------------- footer

    fn footer(&self, p: &Palette, cx: &gpui::App) -> impl IntoElement {
        let errors = self.all_problems(cx).iter().filter(|p| p.severity == Severity::Error).count();
        let mut lsp = self.editor.as_ref().and_then(|e| e.read(cx).lsp.as_ref().map(|l| l.chips())).unwrap_or_default();
        lsp.extend(self.editor.as_ref().and_then(|e| e.read(cx).index.as_ref().map(|i| i.chip())));
        // This window's own children: its servers and index (above) and its Gradle daemon. Emulators
        // and logcat streams are the machine's, the same in every window, so marked shared.
        // ponytail: logcat is per window but the ledger can't tell whose; a project tag on ledger
        // entries (kiln-proc) would split it.
        let mut mem: Vec<(&str, &'static str, u64)> = Vec::new();
        for (kind, label, ic) in [(Kind::Emulator, "Emulator", "phone"), (Kind::Logcat, "logcat", "")] {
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
        // This project's Gradle daemon; other projects' and Kotlin daemons only in its tooltip.
        let (n, others) = self.mem_others;
        let ours = self.mem.iter().find(|(k, _)| *k == Kind::GradleDaemon).map(|(_, b)| human(*b));
        let tip = SharedString::from(if n > 0 { format!("{MEM_TIP}\nOther Rusty Studio daemons: {n}, {}", human(others)) } else { MEM_TIP.into() });
        let gradle = (ours.is_some() || n > 0).then(|| {
            chip("layers", format!("Gradle {}", ours.unwrap_or_else(|| "–".into())), p.muted).id("mem-gradle").tooltip(move |_, cx| cx.new(|_| Tip(tip.clone())).into())
        });
        let mem_tip = |_: &mut Window, cx: &mut gpui::App| cx.new(|_| Tip(MEM_TIP.into())).into();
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
            .when_some(self.sync.as_ref(), |d, s| {
                let color = if matches!(s, State::Failed(_)) { p.err } else { p.muted };
                d.child(chip("layers", format!("Model {}", truncate(&sync_label(s), 40)), color))
            })
            .children(self.prefs_chip(p))
            .when_some(self.note.clone(), |d, n| d.child(chip("", truncate(&n, 90), p.muted)))
            .child(div().flex_1())
            .children(lsp.into_iter().enumerate().map(|(i, (text, bad))| chip("", truncate(&text, 60), if bad { p.err } else { p.muted }).id(("lsp-chip", i)).tooltip(mem_tip)))
            .when_some(self.launch_ms, |d, ms| d.child(chip("", format!("Launched in {ms} ms"), p.muted)))
            .children(gradle)
            .children(mem.into_iter().enumerate().map(|(i, (label, ic, bytes))| chip(ic, format!("{label} {} · shared", human(bytes)), p.muted).id(("mem", i)).tooltip(mem_tip)))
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
                                .child(div().text_size(px(26.)).font_weight(FontWeight::SEMIBOLD).child("Rusty Studio"))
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
                                // Clone Repository… comes with the Git slice.
                                .child(button("new", "plus", "New Project…", false).on_click(cx.listener(|w, _, window, cx| w.open_new_sheet(None, window, cx)))),
                        )
                        .when_some(self.not_gradle.clone(), |d, dir| {
                            d.child(
                                div()
                                    .self_center()
                                    .flex()
                                    .items_center()
                                    .gap(px(10.))
                                    .text_size(px(12.))
                                    .child(icon("warn", 14., p.err))
                                    .child(div().text_color(p.err).child("This folder isn't a Gradle project"))
                                    .child(pill("not-gradle-new", p).h(px(24.)).text_size(px(12.)).child("New Project…").on_click(cx.listener(move |w, _, window, cx| {
                                        w.open_new_sheet(Some(dir.clone()), window, cx)
                                    }))),
                            )
                        })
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
                        .when(self.recent.is_empty(), |d| d.child(div().text_size(px(13.)).text_color(p.muted).px(px(12.)).child("No recent projects")))
                        .children(self.recent.iter().enumerate().map(|(i, path)| self.recent_row(i, path, p, cx))),
                ),
        )
    }
}

impl Workspace {
    fn recent_row(&self, i: usize, path: &Path, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let missing = !path.is_dir();
        let (open, remove) = (path.to_path_buf(), path.to_path_buf());
        div()
            .id(("recent", i))
            .px(px(12.))
            .py(px(6.))
            .flex()
            .items_center()
            .gap(px(8.))
            .rounded(px(8.))
            .when(missing, |d| d.opacity(0.45))
            .when(!missing, |d| {
                d.cursor_pointer().hover(|d| d.bg(p.hov)).on_click(cx.listener(move |w, _, window, cx| w.open_or_focus(&open, Auto::default(), window, cx)))
            })
            .child(icon("folder", 16., p.muted))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .child(div().text_size(px(13.)).child(newproject::folder_name(path)))
                    // gpui cuts the middle to the row's width; the folder name stays readable.
                    .child(div().text_size(px(11.)).text_color(p.muted).text_ellipsis_middle().child({
                        let shown = crate::recent::short(path, &crate::recent::home(), usize::MAX);
                        if missing { format!("Missing · {shown}") } else { shown }
                    })),
            )
            .when(missing, |d| {
                d.child(div().id(("recent-x", i)).size(px(22.)).flex().items_center().justify_center().rounded(px(6.)).hover(|d| d.bg(p.hov)).child(icon("x", 12., p.muted)).on_click(cx.listener(move |w, _, _, cx| {
                    if let Err(e) = crate::recent::remove(&crate::recent::path(), &remove) {
                        w.note = Some(format!("recent.json: {e}"));
                    }
                    w.refresh_recent(cx);
                    cx.notify();
                })))
            })
            .into_any_element()
    }
}

impl Render for Workspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = cx.global::<Theme>().0;
        // With nothing focused (welcome screen) or the editor hidden behind the SDK pane, gpui
        // dispatches menu actions to the window root only, above this view's listeners.
        let editor_hidden = self.sdk.open && self.editor.as_ref().is_some_and(|e| e.focus_handle(cx).contains_focused(window, cx));
        // The same for a terminal whose tab was switched away (a click, or ⌘B from it).
        let terminal_hidden = self.pane != Pane::Terminal && self.terminal.as_ref().is_some_and(|t| t.focus_handle(cx).contains_focused(window, cx));
        if window.focused(cx).is_none() || editor_hidden || terminal_hidden {
            window.focus(&self.focus, cx);
        }
        let root = div()
            .track_focus(&self.focus)
            .size_full()
            .flex()
            .flex_col()
            .bg(p.win)
            .text_color(p.text)
            .font_family(UI_FONT)
            .key_context("Workspace")
            .on_action(cx.listener(|w, _: &Run, _, cx| w.start(Job::Run, cx)))
            .on_action(cx.listener(|w, _: &Build, _, cx| w.start(Job::Build, cx)))
            .on_action(cx.listener(|w, _: &BuildApk, _, cx| {
                w.kind = OutputKind::Apk;
                w.start(Job::Build, cx)
            }))
            .on_action(cx.listener(|w, _: &BuildAab, _, cx| {
                // Only application modules bundle; the picker greys AAB out otherwise.
                if w.aab_available() {
                    w.kind = OutputKind::Aab;
                    w.start(Job::Build, cx)
                }
            }))
            .on_action(cx.listener(|w, _: &Debug, _, cx| w.start(Job::Debug, cx)))
            .on_action(cx.listener(|w, _: &Test, _, cx| w.start(Job::Test, cx)))
            .on_action(cx.listener(|w, _: &Lint, _, cx| w.start(Job::Lint, cx)))
            .on_action(cx.listener(|w, _: &Sync, _, cx| w.start(Job::Sync, cx)))
            .on_action(cx.listener(|w, _: &Stop, _, cx| w.stop(cx)))
            .on_action(cx.listener(|w, _: &Resume, _, cx| w.debug_cmd(debugger::Cmd::Resume, cx)))
            .on_action(cx.listener(|w, _: &StepOver, _, cx| w.debug_cmd(debugger::Cmd::Step(kiln_debug::StepKind::Over), cx)))
            .on_action(cx.listener(|w, _: &StepInto, _, cx| w.debug_cmd(debugger::Cmd::Step(kiln_debug::StepKind::Into), cx)))
            .on_action(cx.listener(|w, _: &StepOut, _, cx| w.debug_cmd(debugger::Cmd::Step(kiln_debug::StepKind::Out), cx)))
            .on_action(cx.listener(|w, _: &ToggleBreakpoint, _, cx| w.toggle_at_cursor(cx)))
            .on_action(cx.listener(|w, _: &SdkManager, _, cx| w.open_sdk(cx)))
            .on_action(cx.listener(|_, _: &About, window, cx| {
                let detail = format!("Version {}\nA low-memory Android IDE for macOS.", env!("CARGO_PKG_VERSION"));
                drop(window.prompt(gpui::PromptLevel::Info, "Rusty Studio", Some(&detail), &["OK"], cx));
            }))
            .on_action(cx.listener(|w, _: &Open, window, cx| w.prompt_open(window, cx)))
            .on_action(cx.listener(|w, _: &CloseWindow, window, cx| {
                if w.close_window(window, cx) {
                    window.remove_window();
                }
            }))
            .on_action(cx.listener(|w, _: &NewProject, window, cx| w.open_new_sheet(None, window, cx)))
            .on_action(cx.listener(|w, a: &OpenRecent, window, cx| w.open_or_focus(&a.0, Auto::default(), window, cx)))
            .on_action(cx.listener(|_, _: &Minimize, window, _| window.minimize_window()))
            .on_action(cx.listener(|_, _: &Zoom, window, _| window.zoom_window()))
            .on_action(cx.listener(|w, _: &ToggleSidebar, _, cx| w.toggle_sidebar(cx)))
            .on_action(cx.listener(|w, _: &FindInProject, window, cx| w.find_in_project(window, cx)))
            .on_action(cx.listener(|w, _: &Settings, window, cx| w.open_settings(window, cx)))
            .on_action(cx.listener(|w, _: &ImportTheme, window, cx| w.prompt_import_theme(window, cx)))
            // Edit › Find… with focus outside the editor (the sidebar search, the console): the
            // active tab's find bar.
            .when_some(self.editor.clone().filter(|e| e.read(cx).has_tabs()), |d, ed| {
                d.on_action(cx.listener(move |w, _: &crate::editor::Find, window, cx| {
                    w.sdk.open = false;
                    ed.update(cx, |ed, cx| ed.find(window, cx));
                }))
            })
            .when_some(self.editor.clone(), |d, ed| {
                let e2 = ed.clone();
                d.on_action(cx.listener(move |w, _: &crate::editor::GoToSymbol, window, cx| {
                    w.sdk.open = false;
                    ed.update(cx, |ed, cx| ed.open_symbols(false, window, cx))
                }))
                .on_action(cx.listener(move |w, _: &crate::editor::GoToSymbolInFile, window, cx| {
                    w.sdk.open = false;
                    e2.update(cx, |ed, cx| ed.open_symbols(true, window, cx))
                }))
            })
            .on_mouse_move(cx.listener(|w, e, _, cx| w.drag_move(e, cx)))
            .on_mouse_up(MouseButton::Left, cx.listener(|w, _, _, cx| w.drag_end(cx)))
            .on_action(cx.listener(|w, _: &ToggleRightPanel, window, cx| w.toggle_right(window, cx)))
            .on_action(cx.listener(|_, _: &Quit, _, cx| cx.defer(lifecycle::quit_all)));
        if self.root.is_none() {
            return root.relative().child(self.welcome(&p, cx)).children(self.new_project_sheet(&p, cx));
        }
        let editor = self.editor.clone();
        // The main row's room: less the side padding and splitters, and toolbar and footer.
        let vp = window.viewport_size();
        self.shown = self.layout.fit(vp.width / px(1.) - 40., vp.height / px(1.) - 120., self.nav_open, self.right_open);
        use crate::session::Split;
        root.relative()
            .child(self.toolbar(&p, cx))
            .children(self.sync_banner(&p, cx))
            .children(self.recovery_banner(&p, cx))
            .child(
                div()
                    .flex_1()
                    .min_h(px(0.))
                    .flex()
                    .px(px(10.))
                    .when(self.nav_open, |d| d.child(self.navigator(&p, cx)).child(self.splitter(Split::Nav, cx)))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .flex()
                            .flex_col()
                            .map(|d| if self.sdk.open { d.child(self.sdk_manager(&p, cx)) } else { d.children(editor) })
                            .child(self.splitter(Split::Console, cx))
                            .child(self.console(&p, cx)),
                    )
                    .when(self.right_open, |d| d.child(self.splitter(Split::Right, cx)).child(self.right_panel(&p, cx))),
            )
            .child(self.footer(&p, cx))
            .children(self.approval_card(&p, cx))
            .children(self.licence_dialog(&p, cx))
            .children(self.new_project_sheet(&p, cx))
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

const DEBUG_TITLE: &str = "Waiting for Debugger";

/// The footer's memory figures are `kiln_proc::footprint` (phys_footprint), not ps RSS.
const MEM_TIP: &str = "Memory footprint (as Activity Monitor's Memory column)";

fn menu_header(label: &'static str, p: &Palette) -> impl IntoElement {
    div().px(px(10.)).pt(px(8.)).pb(px(2.)).text_size(px(11.)).font_weight(FontWeight::SEMIBOLD).text_color(p.muted).child(label)
}

fn menu_row(id: impl Into<gpui::ElementId>, label: String, detail: String, checked: bool, p: &Palette) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .h(px(26.))
        .px(px(10.))
        .flex()
        .items_center()
        .gap(px(8.))
        .rounded(px(6.))
        .hover(|s| s.bg(p.hov))
        .child(div().w(px(14.)).flex_none().when(checked, |d| d.child(icon("check", 13., p.accent))))
        .child(label)
        .child(div().ml_auto().pl(px(16.)).text_size(px(12.)).text_color(p.muted).child(detail))
}

/// The project became synced by a job other than Sync (Build and Run sync first when needed).
fn newly_synced(before: Option<&State>, now: &State, job: Job) -> bool {
    before.is_some_and(|s| *s != State::Synced) && *now == State::Synced && job != Job::Sync
}

fn sync_label(s: &State) -> String {
    match s {
        State::NeverSynced => "not synced: Build, Run or Sync loads it".into(),
        State::Synced => "synced".into(),
        State::Stale => "stale: build files changed".into(),
        State::Failed(e) => format!("sync failed: {}", first_line(e)),
    }
}

/// The module and variant to use: the current pick while the model still has it, else the
/// model's application module and its first debuggable variant. Without a model, the pick stands
/// (ops defaults it).
fn pick(model: Option<&Model>, module: &str, variant: Option<&str>) -> (String, Option<String>) {
    let Some(model) = model else { return (module.to_string(), variant.map(str::to_string)) };
    let Some(m) = model.module(module).or_else(|| model.app_module()).or(model.modules.first()) else {
        return (module.to_string(), None);
    };
    let keep = variant.filter(|_| m.path == module).and_then(|v| m.variant(v));
    (m.path.clone(), keep.or(m.default_variant()).map(|v| v.name.clone()))
}

/// The Tests pane: one line per test, failures with their message and stack.
fn test_lines(r: &kiln_android::testrun::TestReport) -> Vec<SharedString> {
    let mut out = Vec::new();
    if !r.ran {
        out.push(format!("{} did not run (the build failed, or Gradle found it up to date)", r.task).into());
    }
    for c in r.suites.iter().flat_map(|s| &s.cases) {
        let mark = match c.status {
            TestStatus::Passed => "✓",
            TestStatus::Skipped => "–",
            _ => "✗",
        };
        out.push(format!("{mark} {}.{}  {:.3} s{}", c.class, c.name, c.time_s, c.message.as_deref().map(|m| format!("  {m}")).unwrap_or_default()).into());
        for l in c.stack.as_deref().unwrap_or("").lines() {
            out.push(format!("    {}", l.trim_end()).into());
        }
    }
    out
}

/// `file:line:col: message [source]` for logs.
fn problem_place(p: &Problem, root: Option<&Path>) -> String {
    let mut at = p.file.as_ref().map(|f| root.and_then(|r| f.strip_prefix(r).ok()).unwrap_or(f).display().to_string()).unwrap_or_default();
    for n in [p.line, p.col].into_iter().flatten() {
        at.push_str(&format!(":{n}"));
    }
    format!("{at}: {} [{}]", p.message, p.source)
}

/// An emulator by its AVD's display name (matched by serial, else by `adb emu avd name`), any
/// other device by its model; then the API level.
fn device_label(d: &Device, avds: &[AvdRow]) -> String {
    let avd = avds
        .iter()
        .find(|r| r.serial.as_ref() == Some(&d.serial) || (d.avd.is_some() && d.avd.as_ref() == Some(&r.avd.name)))
        .map(|r| r.avd.display_name.clone().unwrap_or_else(|| r.avd.name.replace('_', " ")));
    match (avd.or_else(|| d.model.as_ref().map(|m| m.replace('_', " "))), d.api) {
        (Some(n), Some(api)) => format!("{n}, API {api}"),
        (Some(n), None) => n,
        _ => d.serial.clone(),
    }
}

fn git_branch(root: &Path) -> Option<String> {
    let head = std::fs::read_to_string(root.join(".git/HEAD")).ok()?;
    let head = head.trim();
    Some(head.strip_prefix("ref: refs/heads/").map(str::to_string).unwrap_or_else(|| head.chars().take(7).collect()))
}

/// A one-line hover tooltip.
struct Tip(SharedString);

impl Render for Tip {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = cx.global::<Theme>().0;
        div().px(px(8.)).py(px(4.)).rounded(px(6.)).bg(p.editor).border_1().border_color(p.hair).text_size(px(12.)).text_color(p.text).child(self.0.clone())
    }
}

fn plural(n: usize, word: &str) -> String {
    format!("{n} {word}{}", if n == 1 { "" } else { "s" })
}

/// A failed job's status: a sync failure (on its own, or before a build) is "Sync Failed" with
/// its reason; the full text, log path included, is in the Build pane.
fn failure(job: Job, e: String) -> Status {
    match e.strip_prefix("sync failed: ").or((job == Job::Sync).then_some(e.as_str())) {
        Some(why) => Status::Done { ok: false, title: "Sync Failed".into(), detail: first_line(why) },
        None => Status::Error(e),
    }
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
pub(crate) fn clock(epoch_ms: u64) -> String {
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

    #[test]
    fn device_names() {
        let dev = |serial: &str, model: Option<&str>, avd: Option<&str>| Device {
            serial: serial.into(),
            state: "device".into(),
            model: model.map(Into::into),
            api: Some(35),
            abi: None,
            avd: avd.map(Into::into),
        };
        let row = |name: &str, display: Option<&str>, serial: Option<&str>| AvdRow {
            avd: kiln_android::emulator::Avd { name: name.into(), display_name: display.map(Into::into), ..Default::default() },
            serial: serial.map(Into::into),
            ours: false,
        };
        let avds = [row("Test_Phone", Some("Test Phone"), Some("emulator-5556")), row("Other_Tablet", None, None)];
        let model = Some("sdk_gphone64_arm64");
        assert_eq!(device_label(&dev("emulator-5556", model, None), &avds), "Test Phone, API 35");
        assert_eq!(device_label(&dev("emulator-5558", model, Some("Other_Tablet")), &avds), "Other Tablet, API 35");
        assert_eq!(device_label(&dev("emulator-5560", model, None), &avds), "sdk gphone64 arm64, API 35");
        assert_eq!(device_label(&dev("R5CT1", None, None), &[]), "R5CT1");
    }

    /// ⌘B from the terminal reaches Build, and the terminal, hidden by the Build tab, gives the
    /// keys back to the window.
    #[gpui::test]
    fn terminal_keys_and_hidden_focus(cx: &mut gpui::TestAppContext) {
        let root = std::env::temp_dir().join(format!("kiln-app-term-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("settings.gradle.kts"), "rootProject.name = \"r\"\n").unwrap();
        cx.update(|cx| {
            cx.set_global(Theme(Palette::light()));
            cx.bind_keys([gpui::KeyBinding::new("cmd-b", Build, None)]);
            cx.bind_keys(crate::terminal::bindings());
        });
        let (w, vcx) = cx.add_window_view(|window, cx| Workspace::new(Some(root.clone()), Auto::default(), Some(Mock::Ok), None, window, cx));
        vcx.run_until_parked();
        let t = w.update_in(vcx, |w, window, cx| {
            let t = cx.new(|cx| crate::terminal::TerminalView::new(None, 100, 13., false, window, cx));
            (w.terminal, w.pane) = (Some(t.clone()), Pane::Terminal);
            w.show_terminal(window, cx);
            t
        });
        vcx.run_until_parked();
        vcx.simulate_keystrokes("x cmd-b");
        assert_eq!(t.read_with(vcx, |t, _| t.sent.clone()), b"x");
        assert!(w.read_with(vcx, |w, _| w.job == Job::Build && w.pane == Pane::Build));
        vcx.run_until_parked();
        assert!(!vcx.update(|window, cx| t.focus_handle(cx).contains_focused(window, cx)), "focus stayed on the hidden terminal");
        vcx.simulate_keystrokes("y");
        assert_eq!(t.read_with(vcx, |t, _| t.sent.clone()), b"x");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A click on the middle of the Running Devices frame reaches the device as a press and a
    /// release at the middle of its screen, in device pixels.
    #[gpui::test]
    fn screen_click_reaches_the_device(cx: &mut gpui::TestAppContext) {
        let root = std::env::temp_dir().join(format!("kiln-app-screen-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("settings.gradle.kts"), "rootProject.name = \"r\"\n").unwrap();
        cx.update(|cx| cx.set_global(Theme(Palette::light())));
        let (w, vcx) = cx.add_window_view(|window, cx| Workspace::new(Some(root.clone()), Auto::default(), Some(Mock::Ok), None, window, cx));
        vcx.run_until_parked();
        w.update(vcx, |w, cx| {
            w.devices = vec![Device { serial: "emulator-5554".into(), state: "device".into(), model: None, api: None, abi: None, avd: None }];
            let img = image::RgbaImage::new(48, 104);
            w.screen = Some((Arc::new(gpui::RenderImage::new(vec![image::Frame::new(img)])), 1440, 3120));
            w.right_open = true;
            cx.notify();
        });
        vcx.run_until_parked();
        let b = w.read_with(vcx, |w, _| w.screen_bounds.get());
        assert!(f32::from(b.size.width) > 0., "the frame was not laid out");
        // The frame's own box: the bounds the click maps against are where the image is drawn.
        let shown = vcx.debug_bounds("screen-image").expect("the frame is drawn");
        assert_eq!(b, shown, "taps map against a box other than the image");
        vcx.simulate_click(b.center(), gpui::Modifiers::default());
        let got = w.read_with(vcx, |w, _| w.services.pointed.lock().unwrap().clone());
        assert_eq!(got, vec![(crate::services::Pointer::Down, 720, 1560), (crate::services::Pointer::Up, 720, 1560)]);
        let _ = std::fs::remove_dir_all(&root);
    }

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

    #[gpui::test]
    fn edit_menu_route(cx: &mut gpui::TestAppContext) {
        use crate::editor::{Paste, Redo, Undo};
        let dir = std::env::temp_dir().join(format!("kiln-app-undo-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("B.kt");
        std::fs::write(&file, "b\n").unwrap();
        cx.update(|cx| {
            cx.set_global(Theme(Palette::light()));
            cx.bind_keys(crate::editor::bindings());
        });
        let (ed, cx) = cx.add_window_view(|_, cx| Editor::new(dir.clone(), cx));
        ed.update_in(cx, |ed, w, cx| ed.open(&file, None, w, cx));
        cx.run_until_parked();
        let file = file.clone();
        let text = |cx: &mut gpui::VisualTestContext| {
            cx.dispatch_action(crate::editor::Save);
            std::fs::read_to_string(&file).unwrap()
        };
        cx.simulate_input("x");
        cx.dispatch_action(Undo);
        assert_eq!(text(cx), "b\n");
        cx.dispatch_action(Redo);
        assert_eq!(text(cx), "xb\n");
        cx.update(|_, cx| cx.write_to_clipboard(gpui::ClipboardItem::new_string("p".into())));
        cx.dispatch_action(Paste);
        assert_eq!(text(cx), "xpb\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Menu actions reach the workspace with nothing focused (the welcome screen).
    #[gpui::test]
    fn menu_actions_without_focus(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| cx.set_global(Theme(Palette::light())));
        let (w, cx) = cx.add_window_view(|window, cx| Workspace::new(None, Auto::default(), Some(Mock::Ok), None, window, cx));
        cx.run_until_parked();
        cx.dispatch_action(ToggleSidebar);
        assert!(!w.read_with(cx, |w, _| w.nav_open));
    }

    #[gpui::test]
    fn xml_completion_keys(cx: &mut gpui::TestAppContext) {
        use kiln_android::res::AttrDef;
        let dir = std::env::temp_dir().join(format!("kiln-app-xml-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.xml");
        std::fs::write(&file, "<TextView />\n").unwrap();
        let mut intel = crate::xmlcomplete::Intel::default();
        intel.schema.styleables.insert("View".into(), vec!["visibility".into(), "id".into()]);
        intel.schema.attrs.insert("visibility".into(), AttrDef { format: String::new(), values: vec!["visible".into(), "gone".into()] });
        cx.update(|cx| {
            cx.set_global(Theme(Palette::light()));
            cx.bind_keys(crate::editor::bindings());
        });
        let (ed, cx) = cx.add_window_view(|_, cx| Editor::new(dir.clone(), cx));
        ed.update_in(cx, |ed, w, cx| {
            ed.xml = Some(Arc::new(intel));
            ed.open(&file, Some((0, 10)), w, cx);
        });
        cx.run_until_parked();
        cx.simulate_input("vi");
        assert_eq!(ed.read_with(cx, |ed, _| ed.completions().map(|c| c.items.len())), Some(1));
        // Tab accepts the attribute and leaves the cursor in its quotes; Down then Enter picks "gone".
        cx.simulate_keystrokes("tab down enter");
        // Escape closes the popup, so Enter is a newline again.
        cx.simulate_input("x");
        cx.simulate_keystrokes("escape cmd-s");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "<TextView android:visibility=\"gonex\"/>\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn picker_defaults() {
        use kiln_android::sync::{Module, Variant};
        let v = |name: &str, debuggable: bool| Variant {
            name: name.into(),
            build_type: None,
            debuggable,
            signed: true,
            application_id: None,
            min_sdk: None,
            assemble_task: String::new(),
            apk_listing: None,
            bundle_task: None,
            bundle_listing: None,
            source_sets: vec![],
        };
        let m = |path: &str, vs: Vec<Variant>| Module { path: path.into(), kind: "APPLICATION".into(), namespace: None, variants: vs, sources: vec![], res: vec![], manifest: None, source_sets: vec![] };
        let model = Model {
            agp: None,
            modules: vec![m(":app", vec![v("freeRelease", false), v("freeDebug", true), v("paidDebug", true)]), m(":core", vec![v("debug", true), v("release", false)])],
            errors: vec![],
        };
        let s = |a: &str, b: Option<&str>| (a.to_string(), b.map(str::to_string));
        assert_eq!(pick(Some(&model), ":app", None), s(":app", Some("freeDebug")));
        assert_eq!(pick(Some(&model), ":app", Some("paidDebug")), s(":app", Some("paidDebug")));
        // A variant the model no longer has falls back; a module switch drops the old variant.
        assert_eq!(pick(Some(&model), ":app", Some("gone")), s(":app", Some("freeDebug")));
        assert_eq!(pick(Some(&model), ":core", Some("freeDebug")), s(":core", Some("debug")));
        assert_eq!(pick(Some(&model), ":nope", None), s(":app", Some("freeDebug")));
        // No model yet: the pick stands.
        assert_eq!(pick(None, ":core", Some("x")), s(":core", Some("x")));
        // Unknown before the sync (convention plugins): the model's application module, not a
        // library listed first.
        let lib_first = Model { modules: vec![Module { kind: "LIBRARY".into(), ..model.modules[1].clone() }, model.modules[0].clone()], ..model.clone() };
        assert_eq!(pick(Some(&lib_first), "", None), s(":app", Some("freeDebug")));
    }

    #[test]
    fn sync_failure_status() {
        let e = "sync failed: Plugin [id: 'x'] was not found\nlog: /very/long/path/build-logs/1.log".to_string();
        let done = |detail: &str| Status::Done { ok: false, title: "Sync Failed".into(), detail: detail.into() };
        assert_eq!(failure(Job::Run, e.clone()), done("Plugin [id: 'x'] was not found"));
        assert_eq!(failure(Job::Sync, "no gradlew in /p".into()), done("no gradlew in /p"));
        // A Build that synced first refreshes the index; a Sync does in job_done, startup never.
        assert!(newly_synced(Some(&State::NeverSynced), &State::Synced, Job::Build));
        assert!(newly_synced(Some(&State::Stale), &State::Synced, Job::Run));
        assert!(!newly_synced(Some(&State::Synced), &State::Synced, Job::Build));
        assert!(!newly_synced(Some(&State::NeverSynced), &State::Synced, Job::Sync));
        assert!(!newly_synced(None, &State::Synced, Job::Run));
        assert_eq!(failure(Job::Build, "no device".into()), Status::Error("no device".into()));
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
