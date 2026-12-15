//! Windows and projects: one window per project. Opening a project focuses its window or opens
//! a new one (the start screen's own window is reused); closing a window stops only its
//! project; the last project window goes back to the start screen (as Xcode) and the start
//! screen's close quits. The Save / Don't Save / Cancel dialog guards each.

use std::path::{Path, PathBuf};

use gpui::{App, Context, PromptButton, PromptLevel, Window, WindowHandle, actions};

use super::{Auto, Workspace, plural};

actions!(kiln, [NewProject]);

/// File › Open Recent › <project>.
#[derive(Clone, PartialEq, gpui::Action)]
#[action(namespace = kiln, no_json)]
pub struct OpenRecent(pub PathBuf);

impl Workspace {
    /// True when no file is unsaved, or Don't Save was already chosen for this project: go
    /// ahead. Otherwise asks to save them and returns false; Save or Don't Save then runs `then`
    /// (which checks again, and passes), Cancel does nothing.
    pub(super) fn confirm_unsaved(&mut self, window: &mut Window, cx: &mut Context<Self>, then: impl FnOnce(&mut Self, &mut Window, &mut Context<Self>) + 'static) -> bool {
        let n = self.editor.as_ref().map_or(0, |e| e.read(cx).dirty().len());
        if n == 0 || self.quit_armed {
            return true;
        }
        if self.asking {
            return false;
        }
        self.asking = true;
        let msg = format!("Do you want to save the changes to {}?", plural(n, "file"));
        // Save is the default (Return). "Cancel" as a plain button gets the keyboard focus, and
        // NSAlert gives a button of that title Escape.
        let buttons = [PromptButton::ok("Save"), PromptButton::new("Don't Save"), PromptButton::new("Cancel")];
        let rx = window.prompt(PromptLevel::Warning, &msg, Some("Your changes will be lost if you don't save them."), &buttons, cx);
        cx.spawn_in(window, async move |this, cx| {
            let answer = rx.await.unwrap_or(2);
            let _ = this.update_in(cx, |w, window, cx| {
                w.asking = false;
                match answer {
                    0 => {
                        if let Some(ed) = &w.editor {
                            ed.update(cx, |ed, cx| ed.save_all(cx));
                            // A save failed (shown in the editor): keep everything open.
                            if !ed.read(cx).dirty().is_empty() {
                                return;
                            }
                        }
                    }
                    1 => w.quit_armed = true,
                    _ => return,
                }
                then(w, window, cx);
            });
        })
        .detach();
        false
    }

    /// ⌘W and the close button. True when the window should close: the start screen's, or a
    /// project's while another window stays open. The last project window goes back to the
    /// start screen instead.
    pub(super) fn close_window(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.root.is_none() {
            return true;
        }
        if self.confirm_unsaved(window, cx, |w, window, cx| {
            if w.close_project(window, cx) {
                window.remove_window();
            }
        }) {
            return self.close_project(window, cx);
        }
        false
    }

    /// Stop what the project runs, by pid: its language servers, index, logcat, terminal, MCP
    /// server and the Gradle daemon its builds ran on (unless another window's did too). Then
    /// true (close the window) if other windows remain, else start over as the start screen.
    fn close_project(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        eprintln!("kiln-app: closed {}", self.root.as_deref().map(Path::display).map(|d| d.to_string()).unwrap_or_default());
        self.persist_close(cx);
        self.preview_stop(Some(window));
        self.stop_project();
        if let Some(e) = self.editor.take() {
            // Dropped now, not when gpui frees the window: Lsp and Index stop their children on Drop.
            e.update(cx, |ed, _| (ed.lsp.take(), ed.index.take()));
        }
        let others = other_windows(window, cx);
        let busy: Vec<u32> = others.iter().filter_map(|h| h.read(cx).ok()).map(|w| w.services.daemon_pid()).collect();
        self.services.stop_daemon(&busy);
        if !others.is_empty() {
            return true;
        }
        let auto = Auto { support: self.auto.support.clone(), ..Default::default() };
        // The sheet on the start screen uses the project's SDK without looking again.
        let sdk = self.found_sdk.take().or_else(|| self.services.ctx.as_ref().map(|c| c.env.sdk.clone()));
        let mock = self.services.mock;
        *self = Workspace::new(None, auto, mock, None, window, cx);
        self.found_sdk = sdk;
        window.set_window_title("Rusty Studio");
        cx.notify();
        false
    }

    /// File › Open…, Open Recent, the start screen's rows, `rusty <path>`: bring the project's
    /// window forward if it has one; else open it here if this is the start screen, else in a
    /// new window (starting `auto`'s job there).
    pub(super) fn open_or_focus(&mut self, path: &Path, auto: Auto, window: &mut Window, cx: &mut Context<Self>) {
        let path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        cx.activate(true);
        if self.root.as_deref() == Some(path.as_path()) {
            return window.activate_window();
        }
        let others = other_windows(window, cx);
        if let Some(h) = others.iter().find(|h| h.read(cx).is_ok_and(|w| w.root.as_deref() == Some(path.as_path()))) {
            let _ = h.update(cx, |_, window, _| window.activate_window());
            return;
        }
        if self.root.is_none() {
            window.activate_window();
            self.auto.job = self.auto.job.or(auto.job);
            return self.open_project(&path, window, cx);
        }
        // Said here, before a window opens for something that isn't a project.
        if let Err(e) = kiln_android::project::open(&path) {
            self.note = Some(format!("{}: {e}", path.display()));
            return cx.notify();
        }
        let auto = Auto { support: self.auto.support.clone(), ..auto };
        crate::open_window(Some(path), None, auto, self.services.mock, None, cx);
    }

    /// The window gained or lost focus. Focused: its servers are foreground again (the visible
    /// tab restarts a server the cap stopped) and other windows' servers past D12's live cap
    /// stop. In the background they stop after `lsp::BACKGROUND_IDLE` unused.
    ///
    /// Losing focus changes nothing by itself: when the whole app goes to the background (the
    /// user switched to another app), the last focused window keeps its servers. A window
    /// becomes background only when another of ours is focused.
    pub(super) fn lsp_focus(&mut self, active: bool, window: &Window, cx: &mut Context<Self>) {
        if !active {
            return;
        }
        if let Some(ed) = &self.editor {
            ed.update(cx, |ed, _| {
                let tab = ed.active_path().map(Path::to_path_buf);
                if let Some(l) = &mut ed.lsp {
                    l.background = false;
                    if let Some(p) = tab.filter(|_| !l.live()) {
                        l.want(&p);
                    }
                }
            });
        }
        for h in other_windows(window, cx) {
            let _ = h.update(cx, |w, _, cx| {
                if let Some(ed) = &w.editor {
                    ed.update(cx, |ed, _| ed.lsp.as_mut().map(|l| l.background = true));
                }
            });
        }
        self.focused_at = std::time::Instant::now();
        let live: Vec<_> = other_windows(window, cx)
            .into_iter()
            .filter_map(|h| {
                let w = h.read(cx).ok()?;
                let live = w.editor.as_ref()?.read(cx).lsp.as_ref()?.live();
                live.then_some((h, w.focused_at))
            })
            .collect();
        let cap = cx.try_global::<crate::settings::Settings>().map_or(2, |s| s.lsp_live_windows);
        for h in crate::lsp::evict(live, cap) {
            let _ = h.update(cx, |w, _, cx| {
                if let Some(ed) = &w.editor {
                    ed.update(cx, |ed, _| ed.lsp.as_mut().map(crate::lsp::Lsp::stop_all));
                }
            });
        }
    }

    /// The project's root, None on the start screen.
    pub fn root(&self) -> Option<&Path> {
        self.root.as_deref()
    }

    /// recent.json changed (or may have): the start screen's list and File › Open Recent.
    pub(super) fn refresh_recent(&mut self, cx: &mut Context<Self>) {
        self.recent = crate::recent::load(&crate::recent::path());
        cx.set_menus(crate::menus(&self.recent));
    }
}

/// The other Kiln windows (each a Workspace).
fn other_windows(window: &Window, cx: &App) -> Vec<WindowHandle<Workspace>> {
    let me = window.window_handle().window_id();
    cx.windows().into_iter().filter(|h| h.window_id() != me).filter_map(|h| h.downcast::<Workspace>()).collect()
}

/// ⌘Q: each window with unsaved files asks in turn (brought forward); Cancel stops the quit.
pub fn quit_all(cx: &mut App) {
    for h in cx.windows().into_iter().filter_map(|h| h.downcast::<Workspace>()) {
        let asking = h.update(cx, |w, window, cx| {
            let go = w.confirm_unsaved(window, cx, |_, _, cx| cx.defer(quit_all));
            if !go {
                window.activate_window();
            }
            !go
        });
        if asking.unwrap_or(false) {
            return;
        }
    }
    cx.quit();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::Mock;
    use crate::theme::{Palette, Theme};
    use crate::workspace::CloseWindow;

    /// ⌘W with a project open asks about unsaved files, then goes back to the start screen
    /// with the window still open.
    #[gpui::test]
    fn close_window_returns_to_start(cx: &mut gpui::TestAppContext) {
        let root = std::env::temp_dir().join(format!("kiln-app-close-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("settings.gradle.kts"), "rootProject.name = \"r\"\n").unwrap();
        std::fs::write(root.join("A.kt"), "// A\n").unwrap();
        cx.update(|cx| cx.set_global(Theme(Palette::light())));
        let (w, vcx) = cx.add_window_view(|window, cx| Workspace::new(Some(root.clone()), Auto::default(), Some(Mock::Ok), None, window, cx));
        vcx.run_until_parked();
        let ed = w.read_with(vcx, |w, _| w.editor.clone().unwrap());
        ed.update_in(vcx, |ed, window, cx| ed.open(&root.join("A.kt"), Some((0, 0)), window, cx));
        vcx.simulate_input("x");

        // Unsaved: a dialog; Cancel keeps the project.
        vcx.dispatch_action(CloseWindow);
        assert_eq!(vcx.pending_prompt().map(|p| p.0), Some("Do you want to save the changes to 1 file?".into()));
        vcx.simulate_prompt_answer("Cancel");
        vcx.run_until_parked();
        assert!(w.read_with(vcx, |w, _| w.root.is_some()));

        // Save writes the file, then closes.
        vcx.dispatch_action(CloseWindow);
        vcx.simulate_prompt_answer("Save");
        vcx.run_until_parked();
        assert_eq!(std::fs::read_to_string(root.join("A.kt")).unwrap(), "x// A\n");
        assert!(w.read_with(vcx, |w, _| w.root.is_none() && w.editor.is_none()));
        assert!(!vcx.has_pending_prompt());
        // The start screen's ⌘W closes the window (and with it the app).
        assert!(w.update_in(vcx, |w, window, cx| w.close_window(window, cx)));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The red button takes the same path: a project goes back to the start screen and the
    /// window stays; on the start screen it closes.
    #[gpui::test]
    fn close_button(cx: &mut gpui::TestAppContext) {
        let root = std::env::temp_dir().join(format!("kiln-app-closebtn-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("settings.gradle.kts"), "rootProject.name = \"r\"\n").unwrap();
        cx.update(|cx| cx.set_global(Theme(Palette::light())));
        let (w, vcx) = cx.add_window_view(|window, cx| Workspace::new(Some(root.clone()), Auto::default(), Some(Mock::Ok), None, window, cx));
        vcx.run_until_parked();
        assert!(!vcx.simulate_close(), "a project's window stays open");
        assert!(w.read_with(vcx, |w, _| w.root.is_none()));
        // Twice: the re-registered handler still answers.
        assert!(vcx.simulate_close(), "the start screen's window closes");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A save that fails keeps the project open (the journal and the text with it).
    #[gpui::test]
    fn failed_save_keeps_the_project(cx: &mut gpui::TestAppContext) {
        let root = std::env::temp_dir().join(format!("kiln-app-rosave-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("ro")).unwrap();
        std::fs::write(root.join("settings.gradle.kts"), "rootProject.name = \"r\"\n").unwrap();
        let file = root.join("ro/A.kt");
        std::fs::write(&file, "// A\n").unwrap();
        cx.update(|cx| cx.set_global(Theme(Palette::light())));
        let (w, vcx) = cx.add_window_view(|window, cx| Workspace::new(Some(root.clone()), Auto::default(), Some(Mock::Ok), None, window, cx));
        vcx.run_until_parked();
        let ed = w.read_with(vcx, |w, _| w.editor.clone().unwrap());
        ed.update_in(vcx, |ed, window, cx| ed.open(&file, Some((0, 0)), window, cx));
        vcx.simulate_input("x");
        // Saves write a temp file beside it and rename: a read-only folder refuses both.
        let ro = |mode| {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(root.join("ro"), std::fs::Permissions::from_mode(mode)).unwrap();
        };
        ro(0o555);
        vcx.dispatch_action(CloseWindow);
        vcx.simulate_prompt_answer("Save");
        vcx.run_until_parked();
        ro(0o755);
        assert!(w.read_with(vcx, |w, _| w.root.is_some()), "still open");
        assert!(!ed.read_with(vcx, |ed, _| ed.dirty().is_empty()), "still unsaved");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The Workspace windows, in opening order, with their projects.
    fn windows(cx: &mut gpui::TestAppContext) -> Vec<(WindowHandle<Workspace>, Option<PathBuf>)> {
        let hs: Vec<_> = cx.update(|cx| cx.windows().into_iter().filter_map(|h| h.downcast::<Workspace>()).collect());
        hs.into_iter().map(|h| (h, h.read_with(cx, |w, _| w.root.clone()).unwrap())).collect()
    }

    /// Open Recent with a project open opens a second window (asking nothing), and again only
    /// brings it forward. Closing one window leaves the other's project open; the last project
    /// window goes back to the start screen. New Project's sheet still shows over a project.
    #[gpui::test]
    fn open_recent_opens_a_window_per_project(cx: &mut gpui::TestAppContext) {
        let base = std::env::temp_dir().join(format!("kiln-app-switch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        for p in ["one", "two"] {
            std::fs::create_dir_all(base.join(p)).unwrap();
            std::fs::write(base.join(p).join("settings.gradle.kts"), "rootProject.name = \"r\"\n").unwrap();
        }
        let base = base.canonicalize().unwrap();
        cx.update(|cx| cx.set_global(Theme(Palette::light())));
        let (w, vcx) = cx.add_window_view(|window, cx| Workspace::new(Some(base.join("one")), Auto::default(), Some(Mock::Ok), None, window, cx));
        vcx.run_until_parked();
        vcx.dispatch_action(NewProject);
        vcx.run_until_parked();
        assert!(vcx.debug_bounds("new-project-sheet").is_some(), "the sheet shows over the project");
        w.update_in(vcx, |w, window, cx| w.close_sheet(window, cx));
        vcx.dispatch_action(OpenRecent(base.join("two")));
        vcx.run_until_parked();
        let roots = |cx: &mut gpui::TestAppContext| windows(cx).into_iter().map(|(_, r)| r).collect::<Vec<_>>();
        assert_eq!(roots(cx), [Some(base.join("one")), Some(base.join("two"))]);
        assert!(!cx.has_pending_prompt());
        // Again: the window is brought forward, nothing new opens.
        let (one, two) = (windows(cx)[0].0, windows(cx)[1].0);
        one.update(cx, |w, window, cx| w.open_or_focus(&base.join("two"), Auto::default(), window, cx)).unwrap();
        cx.run_until_parked();
        assert_eq!(roots(cx).len(), 2);

        // ⌘W on "one": its window closes, "two" stays as it was.
        let closed = one.update(cx, |w, window, cx| w.close_window(window, cx)).unwrap();
        assert!(closed, "another window stays, so this one closes");
        one.update(cx, |_, window, _| window.remove_window()).unwrap();
        cx.run_until_parked();
        assert_eq!(roots(cx), [Some(base.join("two"))]);
        // The last project window goes back to the start screen and stays.
        assert!(!two.update(cx, |w, window, cx| w.close_window(window, cx)).unwrap());
        assert_eq!(roots(cx), [None]);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// `rusty <path>` (kiln.sock's open) with unsaved files and an MCP call waiting: the same
    /// project only comes forward; another opens its own window. Neither asks, and the waiting
    /// call stays with its project.
    #[gpui::test]
    fn open_request_opens_beside_unsaved_work(cx: &mut gpui::TestAppContext) {
        let base = std::env::temp_dir().join(format!("kiln-app-openreq-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        for p in ["one", "two"] {
            std::fs::create_dir_all(base.join(p)).unwrap();
            std::fs::write(base.join(p).join("settings.gradle.kts"), "rootProject.name = \"r\"\n").unwrap();
        }
        let base = base.canonicalize().unwrap();
        std::fs::write(base.join("one/A.kt"), "// A\n").unwrap();
        cx.update(|cx| cx.set_global(Theme(Palette::light())));
        let (w, vcx) = cx.add_window_view(|window, cx| Workspace::new(Some(base.join("one")), Auto::default(), Some(Mock::Ok), None, window, cx));
        vcx.run_until_parked();
        let ed = w.read_with(vcx, |w, _| w.editor.clone().unwrap());
        ed.update_in(vcx, |ed, window, cx| ed.open(&base.join("one/A.kt"), Some((0, 0)), window, cx));
        vcx.simulate_input("x");
        let (tx, waiting) = std::sync::mpsc::channel();
        let ask = kiln_mcp::Ask {
            tool: "tap".into(),
            what: "tap at 1, 2".into(),
            device: None,
            first_build: false,
            client: None,
            session_ok: true,
            deadline: std::time::Instant::now() + std::time::Duration::from_secs(60),
        };
        w.update_in(vcx, |w, window, cx| w.on_approve(ask, tx, window, cx));
        crate::instance::OPEN.lock().unwrap().extend([base.join("one"), base.join("two")]);
        vcx.run_until_parked();
        // The pump runs every 50 ms.
        vcx.executor().advance_clock(std::time::Duration::from_millis(100));
        vcx.run_until_parked();
        assert!(!vcx.has_pending_prompt());
        assert_eq!(windows(cx).into_iter().map(|(_, r)| r).collect::<Vec<_>>(), [Some(base.join("one")), Some(base.join("two"))]);
        assert!(matches!(waiting.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty)), "still waiting");
        assert!(!ed.read_with(cx, |ed, _| ed.dirty().is_empty()));
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Three windows, each with its own (fake) language server in one ledger. Focusing the third
    /// stops the least recently focused window's server (D12's cap: focused plus one more);
    /// closing the second stops only its server, and the third's runs on.
    #[gpui::test]
    fn windows_own_their_servers(cx: &mut gpui::TestAppContext) {
        use std::sync::Arc;
        let base = std::env::temp_dir().join(format!("kiln-app-own-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let names = ["one", "two", "three"];
        for p in names {
            std::fs::create_dir_all(base.join(p)).unwrap();
            std::fs::write(base.join(p).join("settings.gradle.kts"), "rootProject.name = \"r\"\n").unwrap();
            std::fs::write(base.join(p).join("A.kt"), "val a = 1\n").unwrap();
        }
        let base = base.canonicalize().unwrap();
        let script = base.join("script.json");
        let s = serde_json::json!({"steps": [
            {"on": "initialize", "reply": {"capabilities": {"textDocumentSync": 2}}},
            {"on": "shutdown", "reply": null}]});
        std::fs::write(&script, s.to_string()).unwrap();
        let app = std::env::current_exe().unwrap().ancestors().map(|d| d.join("kiln-app")).find(|p| p.is_file()).unwrap();
        let sup = Arc::new(kiln_proc::Supervisor::open(base.join("ledger.json")).unwrap());
        cx.update(|cx| cx.set_global(Theme(Palette::light())));
        let (w, vcx) = cx.add_window_view(|window, cx| Workspace::new(Some(base.join("one")), Auto::default(), Some(Mock::Ok), None, window, cx));
        vcx.run_until_parked();
        for p in &names[1..] {
            w.update_in(vcx, |w, window, cx| w.open_or_focus(&base.join(p), Auto::default(), window, cx));
        }
        cx.run_until_parked();
        let ws: Vec<_> = windows(cx).into_iter().map(|(h, _)| h).collect();
        assert_eq!(ws.len(), 3);
        for (h, p) in ws.iter().zip(names) {
            let (root, sup, app, script) = (base.join(p), sup.clone(), app.clone(), script.clone());
            h.update(cx, |w, window, cx| {
                let mut lsp = crate::lsp::Lsp::new(w.services.tx.clone());
                lsp.use_supervisor(sup);
                lsp.configure(&root, crate::lsp::fake_spec(app, script));
                lsp.want(&root.join("A.kt"));
                let ed = w.editor.clone().unwrap();
                ed.update(cx, |ed, cx| {
                    ed.lsp = Some(lsp);
                    ed.open(&root.join("A.kt"), Some((0, 0)), window, cx);
                });
            })
            .unwrap();
        }
        let pid = |cx: &mut gpui::TestAppContext, h: &WindowHandle<Workspace>| {
            h.read_with(cx, |w, cx| w.editor.as_ref().and_then(|e| e.read(cx).lsp.as_ref()?.pid(kiln_lsp::servers::Server::KotlinLsp))).unwrap()
        };
        // The pump (50 ms) feeds each window's server events in.
        let wait = |cx: &mut gpui::TestAppContext, f: &dyn Fn(&mut gpui::TestAppContext) -> bool| {
            for _ in 0..400 {
                if f(cx) {
                    return;
                }
                cx.executor().advance_clock(std::time::Duration::from_millis(50));
                cx.run_until_parked();
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            panic!("timed out");
        };
        wait(cx, &|cx| ws.iter().all(|h| pid(cx, h).is_some()));
        let pids: Vec<u32> = ws.iter().map(|h| pid(cx, h).unwrap()).collect();
        let in_ledger = |p: u32| sup.entries().iter().any(|e| e.pid == p);
        assert!(pids.iter().all(|p| in_ledger(*p)), "each window's server is in the ledger");

        // Focusing three (opened last): one, focused least recently, loses its server.
        ws[2].update(cx, |w, window, cx| w.lsp_focus(true, window, cx)).unwrap();
        let gone = |p: u32| kiln_proc::start_time(p).is_none();
        wait(cx, &|_| gone(pids[0]));
        assert!(!gone(pids[1]) && !gone(pids[2]), "focused plus one more keep theirs");

        // The whole app loses focus (the user switched to another app): three stays foreground,
        // so its server is not idle-stopped; two, behind it, is background.
        ws[2].update(cx, |w, window, cx| w.lsp_focus(false, window, cx)).unwrap();
        let background = |cx: &mut gpui::TestAppContext, h: &WindowHandle<Workspace>| {
            h.read_with(cx, |w, cx| w.editor.as_ref().and_then(|e| Some(e.read(cx).lsp.as_ref()?.background))).unwrap()
        };
        assert_eq!(background(cx, &ws[2]), Some(false), "the last focused window keeps its servers");
        assert_eq!(background(cx, &ws[1]), Some(true));

        // ⌘W on two: its server stops, three's runs on.
        assert!(ws[1].update(cx, |w, window, cx| w.close_window(window, cx)).unwrap());
        ws[1].update(cx, |_, window, _| window.remove_window()).unwrap();
        wait(cx, &|_| gone(pids[1]) && !in_ledger(pids[1]));
        assert!(!gone(pids[2]) && in_ledger(pids[2]));
        ws[2].update(cx, |w, _, cx| w.editor.as_ref().map(|e| e.update(cx, |ed, _| ed.lsp.as_mut().map(crate::lsp::Lsp::shutdown)))).unwrap();
        assert!(gone(pids[2]));
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Don't Save discards: the next check passes without asking again.
    #[gpui::test]
    fn dont_save_discards(cx: &mut gpui::TestAppContext) {
        let root = std::env::temp_dir().join(format!("kiln-app-dontsave-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("settings.gradle.kts"), "rootProject.name = \"r\"\n").unwrap();
        std::fs::write(root.join("A.kt"), "// A\n").unwrap();
        cx.update(|cx| cx.set_global(Theme(Palette::light())));
        let (w, vcx) = cx.add_window_view(|window, cx| Workspace::new(Some(root.clone()), Auto::default(), Some(Mock::Ok), None, window, cx));
        vcx.run_until_parked();
        let ed = w.read_with(vcx, |w, _| w.editor.clone().unwrap());
        ed.update_in(vcx, |ed, window, cx| ed.open(&root.join("A.kt"), Some((0, 0)), window, cx));
        vcx.simulate_input("x");
        vcx.dispatch_action(CloseWindow);
        vcx.simulate_prompt_answer("Don't Save");
        vcx.run_until_parked();
        assert!(w.read_with(vcx, |w, _| w.root.is_none()));
        assert_eq!(std::fs::read_to_string(root.join("A.kt")).unwrap(), "// A\n");
        let _ = std::fs::remove_dir_all(&root);
    }
}
