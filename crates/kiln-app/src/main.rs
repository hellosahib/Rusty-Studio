//! Kiln desktop app (gpui). See `usage()` for the command line.

mod buffer;
mod debugger;
mod editor;
mod highlight;
mod icons;
mod index;
mod input;
mod instance;
mod journal;
mod jsonc;
mod logring;
mod lsp;
mod recent;
mod script;
mod search;
mod services;
mod session;
mod settings;
mod terminal;
mod theme;
mod tree;
mod vstheme;
mod workspace;
mod xmlcomplete;

use std::path::PathBuf;

use gpui::{App, Bounds, KeyBinding, Menu, MenuItem, OsAction, TitlebarOptions, WindowAppearance, WindowBounds, WindowOptions, point, prelude::*, px, size};

use crate::services::{Job, Mock};
use crate::theme::Theme;
use crate::workspace::{
    About, Auto, Build, BuildAab, BuildApk, CloseWindow, Debug, FindInProject, Help, Hide, ImportTheme, Lint, Minimize, Open, Quit, Resume, Run, SdkManager, Settings, StepInto, StepOut,
    StepOver, Stop, Sync, Test, ToggleBreakpoint, ToggleRightPanel, ToggleSidebar, Workspace, Zoom, palette_for,
};
use crate::workspace::{NewProject, OpenRecent};
use kiln_android::sdk::Op;
use kiln_debug::StepKind;

fn main() {
    let mut project: Option<PathBuf> = None;
    let mut auto = Auto::default();
    let mut mock = None;
    let mut expect = None;
    let mut sdk_list = false;
    let mut appearance = None;
    // Headless editor checks: `--find`, `--search`, `--edit-script`.
    let mut find = None;
    let mut query = editor::find::Query::default();
    let mut search = None;
    let mut edit_script = None;
    let (mut lsp_check, mut lsp_fake) = (None, None);
    let mut args = std::env::args().skip(1);
    // The scripted LSP server, for the hub's tests and `--lsp-fake`.
    if std::env::args().nth(1).as_deref() == Some("--fake-lsp") {
        std::process::exit(kiln_lsp::fake::main(args.skip(1)));
    }
    let job = |j: Job, quit: bool, auto: &mut Auto| {
        auto.job = Some(j);
        auto.quit_when_done = quit;
    };
    // Any flag but these makes a scripted run, which stays out of single instance.
    let mut scripted = false;
    while let Some(a) = args.next() {
        scripted |= !matches!(a.as_str(), "--project" | "--appearance" | "--nav");
        let mut value = || args.next().unwrap_or_else(|| usage());
        match a.as_str() {
            "--project" => project = Some(PathBuf::from(value())),
            "--run" => job(Job::Run, false, &mut auto),
            "--debug" => job(Job::Debug, false, &mut auto),
            "--build" => job(Job::Build, true, &mut auto),
            "--build-aab" => {
                auto.aab = true;
                job(Job::Build, true, &mut auto)
            }
            "--test" => {
                auto.module = Some(value());
                job(Job::Test, true, &mut auto)
            }
            "--lint" => job(Job::Lint, true, &mut auto),
            "--sync" => job(Job::Sync, true, &mut auto),
            "--module" => auto.module = Some(value()),
            "--variant" => auto.variant = Some(value()),
            "--avds" => auto.avds = true,
            "--frames" => {
                auto.frames = Some(value().parse().unwrap_or_else(|_| usage()));
                auto.quit_when_done = true;
            }
            "--logcat-filter" => auto.logcat_filter = Some(value()),
            "--nav" => auto.nav = Some(value()).filter(|n| matches!(n.as_str(), "files" | "devices" | "screen" | "sdk" | "git")).or_else(|| usage()),
            "--sdk-list" => sdk_list = true,
            "--appearance" => {
                appearance = Some(match value().as_str() {
                    "light" => WindowAppearance::Light,
                    "dark" => WindowAppearance::Dark,
                    _ => usage(),
                })
            }
            "--sdk-root" => auto.sdk_root = Some(std::path::absolute(value()).unwrap_or_else(|_| usage())),
            "--sdk-install" => auto.sdk_op = Some((Op::Install, value())),
            "--sdk-uninstall" => auto.sdk_op = Some((Op::Uninstall, value())),
            "--break" => auto.breaks.push(value()),
            "--expect-hit" => auto.expect_hit = true,
            "--step" => {
                auto.step = Some(match value().as_str() {
                    "over" => StepKind::Over,
                    "into" => StepKind::Into,
                    "out" => StepKind::Out,
                    _ => usage(),
                })
            }
            "--find" => find = Some((PathBuf::from(value()), value())),
            "--case" => query.case = true,
            "--regex" => query.regex = true,
            "--search" => search = Some(value()),
            "--edit-script" => edit_script = Some((PathBuf::from(value()), value())),
            "--bench-type" => auto.bench_type = Some(PathBuf::from(value())),
            "--bench-editor" => std::process::exit(editor::bench::run(std::path::Path::new(&value()))),
            "--complete" => auto.complete = Some(parse_pos(&value()).unwrap_or_else(|| usage())),
            "--expect-log" => expect = Some(value()),
            "--lsp-check" => lsp_check = Some(parse_pos(&value()).unwrap_or_else(|| usage())),
            "--lsp-fake" => lsp_fake = Some(PathBuf::from(value())),
            "--new-project-sheet" => auto.new_sheet = true,
            "--create-project" => {
                auto.create_project = Some(std::path::absolute(value()).unwrap_or_else(|_| usage()));
                auto.quit_when_done = true;
            }
            "--template" => auto.template = Some(kiln_android::newproject::Template::parse(&value()).unwrap_or_else(|| usage())),
            "--recent" => {
                recent::print(&recent::path());
                return;
            }
            "--settings-path" => {
                let s = settings::Store::open(settings::support_dir().join("settings.json"));
                println!("{}", s.path.display());
                return;
            }
            "--settings" => std::process::exit(if settings::print(std::path::Path::new(&value())) { 0 } else { 1 }),
            "--import-theme" => std::process::exit(import_theme(std::path::Path::new(&value()))),
            "--journal-check" => {
                journal::print(&settings::support_dir(), std::path::Path::new(&value()));
                return;
            }
            "--session" => std::process::exit(if session::print(std::path::Path::new(&value())) { 0 } else { 1 }),
            "--mock" => {
                mock = Mock::parse(&value());
                if mock.is_none() {
                    usage();
                }
            }
            _ => usage(),
        }
    }
    fn usage() -> ! {
        eprintln!(
            "usage: kiln-app [--project <path>] [--module <:m>] [--variant <v>]\n\
             \x20      [--run | --debug | --build | --build-aab | --test <:module> | --lint | --sync]\n\
             \x20      [--complete <file>:<line>:<col>] [--avds] [--frames <n>] [--logcat-filter <query>]\n\
             \x20      [--mock ok|fail|nodevice] [--expect-log <text>] [--nav files|devices|screen|sdk|git]\n\
             \x20      [--appearance light|dark]\n\
             \x20      [--debug --break <File.kt>:<line> [--step over|into|out] --expect-hit]\n\
             \x20      [--sdk-list | --sdk-install <package> | --sdk-uninstall <package>] [--sdk-root <dir>]\n\
             \x20      [--find <file> <text> [--case] [--regex] | --search <text> | --edit-script <file> <script>]\n\
             \x20      [--bench-editor <file> | --bench-type <file>]\n\
             \x20      [--lsp-check <file>:<line>:<col> [--lsp-fake <script.json>]]\n\
             \x20      [--new-project-sheet | --create-project <dir>] [--template compose|views|none] [--recent]\n\
             \x20      [--settings-path | --settings <file> | --import-theme <theme.json>]\n\
             \x20      [--journal-check <project> | --session <project>]\n\
             --build, --build-aab, --test, --lint, --sync, --avds and --frames quit when done, with 0 on success.\n\
             --expect-hit quits after the first hit (and the step), printing frames and locals; 1 if none.\n\
             --sdk-list prints the SDK Manager's rows. --sdk-install/--sdk-uninstall run the command the panel\n\
             shows, against --sdk-root only, and decline every licence (accepting is the dialog's, by hand).\n\
             --appearance forces the window's light or dark appearance and palette, whatever the system's.\n\
             --find prints each match's line:col; --search searches --project (or .) and prints the results\n\
             by file and the time; --edit-script runs editor commands on a copy in memory and prints the\n\
             text (ops in src/script.rs). None of the three opens a window.\n\
             --bench-editor times opening, typing, scrolling, find, Replace All, undo and save on <file>\n\
             (gate G0), without a window; the file itself is not changed. --bench-type opens <file> (under\n\
             --project) in the window, types 300 keys mid-file then jumps 300 pages, 50 ms apart, prints each\n\
             step's handler time and quits; with GPUI_MEASUREMENTS=1 gpui prints each frame's draw time,\n\
             and KILN_MOCK_LOGCAT_RATE=<lines/s> under --mock ok --run floods the logcat console.\n\
             --new-project-sheet opens the New Project sheet and prints its state; --create-project fills it\n\
             for <dir>, presses Create, then opens and syncs the project and quits (0 on success).\n\
             --recent prints the start screen's recent projects and exits.\n\
             --lsp-check starts the file's language server for --project (or .), prints the first diagnostics,\n\
             hover and completion there with timings, stops it and checks its pid is gone; no window.\n\
             --lsp-fake runs the check against kiln-lsp's scripted fake server instead.\n\
             --settings-path writes settings.json with the defaults if it's missing and prints its path;\n\
             --settings prints the values Rusty Studio would use from <file> (1 and the error if it doesn't parse).\n\
             --import-theme converts a VS Code colour theme, saves it under themes/ and selects it.\n\
             --journal-check lists the crash journal's unsaved files for a project; --session prints the\n\
             project's saved session (.kiln/session.json). None of these opens a window.\n\
             One Rusty Studio runs per user: a plain launch (only --project, --nav, --appearance) while one runs\n\
             hands it the project (or just pings it) and exits 0. Scripted runs (any other flag) run on\n\
             their own beside it."
        );
        std::process::exit(2);
    }
    if auto.sdk_op.is_some() && auto.sdk_root.is_none() {
        eprintln!("kiln-app: --sdk-install and --sdk-uninstall need --sdk-root");
        std::process::exit(2);
    }
    if let Some((file, text)) = find {
        query.text = text;
        std::process::exit(if editor::find::print(&file, &query) { 0 } else { 1 });
    }
    if let Some((file, line, col)) = lsp_check {
        let root = project.clone().unwrap_or_else(|| PathBuf::from("."));
        let root = root.canonicalize().unwrap_or(root);
        let file = if file.is_absolute() { file } else { root.join(file) };
        std::process::exit(lsp::check(&root, &file, (line, col), lsp_fake));
    }
    if let Some(text) = search {
        search::print(&project.clone().unwrap_or_else(|| PathBuf::from(".")), &text);
        return;
    }
    if let Some((file, ops)) = edit_script {
        let mut b = buffer::Buffer::open(&file).unwrap_or_else(|e| {
            eprintln!("kiln-app: {}: {e}", file.display());
            std::process::exit(1)
        });
        if let Err(e) = script::run(&mut b, &ops) {
            eprintln!("kiln-app: {e}");
            std::process::exit(1);
        }
        print!("{}", b.rope);
        eprintln!("kiln-app: cursors {}; {} undo steps", script::describe(&b), b.undo_len());
        return;
    }
    if sdk_list {
        let root = match auto.sdk_root.clone() {
            Some(r) => r,
            None => {
                let dir = project.clone().unwrap_or_else(|| PathBuf::from("."));
                kiln_android::env::detect(&dir).map(|e| e.sdk).unwrap_or_else(|e| {
                    eprintln!("kiln-app: {e:#}");
                    std::process::exit(1)
                })
            }
        };
        workspace::print_sdk(&workspace::sdk_view(&root));
        return;
    }

    if !scripted {
        let abs = project.as_deref().map(|p| std::path::absolute(p).map(|a| a.canonicalize().unwrap_or(a)).unwrap_or_else(|_| p.to_path_buf()));
        match instance::start(&settings::support_dir(), abs.as_deref()) {
            instance::Role::Run => {}
            instance::Role::HandedOff => return,
            instance::Role::Failed(e) => {
                eprintln!("kiln-app: {e}");
                std::process::exit(1);
            }
        }
    }

    extern "C" fn on_term(_: libc::c_int) {
        workspace::TERM.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    // SAFETY: the handler only stores to an atomic, which is async-signal-safe.
    unsafe {
        libc::signal(libc::SIGTERM, on_term as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, on_term as *const () as libc::sighandler_t);
    }

    gpui_platform::application().with_assets(icons::Icons).run(move |cx: &mut App| {
        cx.bind_keys(editor::bindings());
        cx.bind_keys(input::bindings());
        cx.bind_keys(workspace::sheet_bindings());
        cx.bind_keys(workspace::approval_bindings());
        cx.bind_keys(terminal::bindings());
        cx.bind_keys([
            KeyBinding::new("cmd-r", Run, None),
            KeyBinding::new("cmd-.", Stop, None),
            KeyBinding::new("cmd-q", Quit, None),
            KeyBinding::new("cmd-b", Build, None),
            KeyBinding::new("cmd-u", Test, None),
            KeyBinding::new("f9", Resume, None),
            KeyBinding::new("f8", StepOver, None),
            KeyBinding::new("f7", StepInto, None),
            KeyBinding::new("shift-f8", StepOut, None),
            KeyBinding::new("cmd-f8", ToggleBreakpoint, None),
            KeyBinding::new("cmd-h", Hide, None),
            KeyBinding::new("cmd-o", Open, None),
            KeyBinding::new("cmd-shift-n", NewProject, None),
            KeyBinding::new("cmd-w", CloseWindow, None),
            KeyBinding::new("cmd-m", Minimize, None),
            KeyBinding::new("cmd-0", ToggleSidebar, None),
            KeyBinding::new("cmd-alt-0", ToggleRightPanel, None),
            KeyBinding::new("cmd-shift-f", FindInProject, None),
            // ⌘F from outside the editor (the sidebar search); the editor binds its own.
            KeyBinding::new("cmd-f", editor::Find, Some("Workspace")),
            KeyBinding::new("cmd-shift-o", editor::GoToSymbolInFile, Some("Workspace")),
            KeyBinding::new("cmd-t", editor::GoToSymbol, Some("Workspace")),
        ]);
        cx.on_action(|_: &Hide, cx| cx.hide());
        cx.set_menus(menus(&recent::load(&recent::path())));
        // Closing a project's window keeps the others; the app goes with its last window.
        cx.on_window_closed(|cx, _| {
            if cx.windows().is_empty() {
                cx.quit()
            }
        })
        .detach();
        if appearance.is_some() {
            // NSApplication.appearance: the window chrome and `window.appearance()` follow it.
            cx.set_window_appearance(appearance);
        }
        auto.support = Some(settings::support_dir());
        // A plain launch with no project brings back the windows open at the last quit.
        let mut more = Vec::new();
        let mut first_frame = None;
        if !scripted {
            if project.is_none() {
                let mut open = load_windows().into_iter().filter(|w| w.path().is_dir());
                if let Some(w) = open.next() {
                    project = Some(w.path().to_path_buf());
                    first_frame = w.frame();
                }
                more = open.collect();
            }
            cx.on_app_quit(|cx| {
                let open: Vec<OpenWindow> = cx
                    .windows()
                    .iter()
                    .filter_map(|h| {
                        let path = h.downcast::<Workspace>()?.read(cx).ok()?.root()?.to_path_buf();
                        let b = h.update(cx, |_, window, _| window.window_bounds().get_bounds()).ok()?;
                        let frame = [b.origin.x, b.origin.y, b.size.width, b.size.height].map(f32::from);
                        Some(OpenWindow::Framed { path, frame })
                    })
                    .collect();
                if let Err(e) = save_windows(&open) {
                    eprintln!("kiln-app: windows.json: {e}");
                }
                async {}
            })
            .detach();
        }
        open_window(project, first_frame, auto, mock, expect, cx);
        for w in more {
            let mut auto = Auto::default();
            auto.support = Some(settings::support_dir());
            open_window(Some(w.path().to_path_buf()), w.frame(), auto, mock, None, cx);
        }
        cx.activate(true);
    });
}

/// The projects whose windows were open at the last quit, restored by a plain launch.
fn windows_file() -> PathBuf {
    settings::support_dir().join("windows.json")
}

/// A window open at the last quit: its project and frame (x, y, width, height). A windows.json
/// written before frames were saved holds bare paths; those windows open cascaded.
#[derive(Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
enum OpenWindow {
    Framed { path: PathBuf, frame: [f32; 4] },
    Path(PathBuf),
}

impl OpenWindow {
    fn path(&self) -> &std::path::Path {
        match self {
            OpenWindow::Framed { path, .. } | OpenWindow::Path(path) => path,
        }
    }

    fn frame(&self) -> Option<Bounds<gpui::Pixels>> {
        let OpenWindow::Framed { frame: [x, y, w, h], .. } = self else { return None };
        Some(Bounds::new(point(px(*x), px(*y)), size(px(*w), px(*h))))
    }
}

/// A missing or unreadable file is no windows.
fn load_windows() -> Vec<OpenWindow> {
    std::fs::read(windows_file()).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

fn save_windows(list: &[OpenWindow]) -> std::io::Result<()> {
    let file = windows_file();
    std::fs::create_dir_all(settings::support_dir())?;
    let tmp = file.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(list)?)?;
    std::fs::rename(tmp, file)
}

/// A window for `project` (None: the start screen), at `frame` when restored, else cascaded from
/// the ones already open.
pub fn open_window(project: Option<PathBuf>, frame: Option<Bounds<gpui::Pixels>>, auto: Auto, mock: Option<Mock>, expect: Option<String>, cx: &mut App) {
    let step = px(26. * cx.windows().len() as f32);
    let mut bounds = Bounds::centered(None, size(px(1440.), px(880.)), cx);
    bounds.origin = point(bounds.origin.x + step, bounds.origin.y + step);
    let bounds = frame.unwrap_or(bounds);
    let title = project.as_deref().and_then(|p| p.file_name()).map_or("Rusty Studio".to_string(), |n| n.to_string_lossy().into_owned());
    cx.open_window(
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: Some(TitlebarOptions {
                title: Some(title.into()),
                appears_transparent: true,
                traffic_light_position: Some(point(px(16.), px(20.))),
            }),
            window_min_size: Some(size(px(900.), px(560.))),
            app_id: Some("dev.kiln.Kiln".into()),
            ..Default::default()
        },
        move |window, cx| {
            let palette = palette_for(window);
            eprintln!("kiln-app: {} palette", if palette.dark { "dark" } else { "light" });
            cx.set_global(Theme(palette));
            cx.new(|cx| Workspace::new(project, auto, mock, expect, window, cx))
        },
    )
    .detach();
}

/// The menu bar; Open Recent lists recent.json (missing folders greyed).
fn menus(recent: &[PathBuf]) -> Vec<Menu> {
    let home = recent::home();
    let open_recent: Vec<MenuItem> = recent.iter().map(|p| MenuItem::action(recent::short(p, &home, 60), OpenRecent(p.clone())).disabled(!p.is_dir())).collect();
    vec![
        Menu::new("Rusty Studio").items([
            MenuItem::action("About Rusty Studio", About),
            MenuItem::separator(),
            MenuItem::action("Settings…", Settings),
            MenuItem::action("Import Theme…", ImportTheme),
            MenuItem::separator(),
            MenuItem::action("Hide Rusty Studio", Hide),
            MenuItem::separator(),
            MenuItem::action("Quit Rusty Studio", Quit),
        ]),
        Menu::new("File").items([
            MenuItem::action("New Project…", NewProject),
            MenuItem::action("Open…", Open),
            MenuItem::submenu(Menu::new("Open Recent").items(open_recent)).disabled(recent.is_empty()),
            MenuItem::separator(),
            MenuItem::action("Close Window", CloseWindow),
            MenuItem::action("Save", editor::Save),
        ]),
        Menu::new("Edit").items([
            MenuItem::action("Undo", editor::Undo),
            MenuItem::action("Redo", editor::Redo),
            MenuItem::separator(),
            MenuItem::os_action("Cut", editor::Cut, OsAction::Cut),
            MenuItem::os_action("Copy", editor::Copy, OsAction::Copy),
            MenuItem::os_action("Paste", editor::Paste, OsAction::Paste),
            MenuItem::os_action("Select All", editor::SelectAll, OsAction::SelectAll),
            MenuItem::separator(),
            MenuItem::action("Find…", editor::Find),
            MenuItem::action("Find Next", editor::FindNext),
            MenuItem::action("Find Previous", editor::FindPrevious),
            MenuItem::action("Find in Project…", FindInProject),
            MenuItem::separator(),
            MenuItem::action("Go to Symbol in File…", editor::GoToSymbolInFile),
            MenuItem::action("Go to Symbol in Project…", editor::GoToSymbol),
            MenuItem::action("Go to Definition", editor::GoToDefinition),
            MenuItem::separator(),
            MenuItem::action("Add Next Occurrence", editor::SelectNext),
            MenuItem::action("Add Cursor Above", editor::AddCursorAbove),
            MenuItem::action("Add Cursor Below", editor::AddCursorBelow),
        ]),
        Menu::new("View").items([MenuItem::action("Toggle Navigator", ToggleSidebar), MenuItem::action("Toggle Running Devices", ToggleRightPanel)]),
        Menu::new("Product").items([
            MenuItem::action("Run", Run),
            MenuItem::action("Run with Debugger Port", Debug),
            MenuItem::action("Build", Build),
            MenuItem::action("Build APK", BuildApk),
            MenuItem::action("Build App Bundle (AAB)", BuildAab),
            MenuItem::action("Run Unit Tests", Test),
            MenuItem::action("Run Lint", Lint),
            MenuItem::action("Stop", Stop),
            MenuItem::separator(),
            MenuItem::action("Sync Project", Sync),
        ]),
        Menu::new("Debug").items([
            MenuItem::action("Resume", Resume),
            MenuItem::action("Step Over", StepOver),
            MenuItem::action("Step Into", StepInto),
            MenuItem::action("Step Out", StepOut),
            MenuItem::separator(),
            MenuItem::action("Toggle Breakpoint", ToggleBreakpoint),
        ]),
        Menu::new("Tools").items([MenuItem::action("SDK Manager", SdkManager)]),
        // gpui hands the menu named "Window" to NSApp.windowsMenu, so macOS lists windows there.
        Menu::new("Window").items([MenuItem::action("Minimize", Minimize), MenuItem::action("Zoom", Zoom)]),
        Menu::new("Help").items([MenuItem::action("Rusty Studio Help", Help).disabled(true)]),
    ]
}

/// `--import-theme`: convert, save under themes/, select it in settings.json; print the result.
fn import_theme(file: &std::path::Path) -> i32 {
    let support = settings::support_dir();
    let result = vstheme::import(file, &support).and_then(|(name, path)| {
        let mut s = settings::Store::open(support.join("settings.json"));
        s.set("theme", name.clone().into())?;
        Ok((name, path))
    });
    match result {
        Ok((name, path)) => {
            println!("theme \"{name}\" saved to {} and selected", path.display());
            println!("{}", std::fs::read_to_string(&path).unwrap_or_default().trim_end());
            0
        }
        Err(e) => {
            eprintln!("kiln-app: --import-theme: {e}");
            1
        }
    }
}

/// `<file>:<line>:<col>`, 1-based.
fn parse_pos(s: &str) -> Option<(PathBuf, usize, usize)> {
    let (rest, col) = s.rsplit_once(':')?;
    let (file, line) = rest.rsplit_once(':')?;
    Some((PathBuf::from(file), line.parse().ok()?, col.parse().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// windows.json keeps each window's frame, and one written before frames (bare paths) still
    /// restores its projects, cascaded.
    #[test]
    fn windows_file_keeps_frames_and_reads_bare_paths() {
        let list = vec![OpenWindow::Framed { path: "/p/a".into(), frame: [36., 68., 1440., 880.] }];
        let back: Vec<OpenWindow> = serde_json::from_slice(&serde_json::to_vec(&list).unwrap()).unwrap();
        assert_eq!(back, list);
        assert_eq!(back[0].frame().map(|b| f32::from(b.origin.x)), Some(36.));
        let old: Vec<OpenWindow> = serde_json::from_str(r#"["/p/a", "/p/b"]"#).unwrap();
        assert_eq!(old.iter().map(|w| (w.path().to_str().unwrap(), w.frame().is_some())).collect::<Vec<_>>(), [("/p/a", false), ("/p/b", false)]);
    }

    /// File has New Project… and Open Recent; recent entries show `~`, missing ones greyed.
    #[test]
    fn file_menu() {
        let home = recent::home();
        let (here, gone) = (std::env::current_dir().unwrap(), home.join("kiln-no-such-project"));
        let bar = menus(&[here.clone(), gone]);
        let file = bar.iter().find(|m| m.name == "File").unwrap();
        let names: Vec<String> = file
            .items
            .iter()
            .map(|i| match i {
                MenuItem::Action { name, .. } => name.to_string(),
                MenuItem::Submenu(m) => format!("{} ›", m.name),
                _ => "-".into(),
            })
            .collect();
        assert_eq!(names[..3], ["New Project…", "Open…", "Open Recent ›"]);
        let Some(MenuItem::Submenu(recent_menu)) = file.items.get(2) else { panic!() };
        let rows: Vec<(String, bool)> = recent_menu
            .items
            .iter()
            .map(|i| match i {
                MenuItem::Action { name, disabled, .. } => (name.to_string(), *disabled),
                _ => panic!(),
            })
            .collect();
        assert_eq!(rows, [(recent::short(&here, &home, 60), false), ("~/kiln-no-such-project".into(), true)]);
        assert!(!recent_menu.disabled);
        let empty = menus(&[]);
        let Some(MenuItem::Submenu(m)) = empty.iter().find(|m| m.name == "File").unwrap().items.get(2) else { panic!() };
        assert!(m.disabled && m.items.is_empty());
    }
}
