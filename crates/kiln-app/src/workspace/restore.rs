//! Crash journal and session restore for the open project (src/journal.rs, src/session.rs):
//! the recovery banner, and the journal and session kept current from the pump.

use std::path::Path;
use std::time::Instant;

use gpui::{Context, FontWeight, Window, div, prelude::*, px};

use super::{Nav, Pane, Workspace};
use crate::icons::icon;
use crate::journal::{self, Journal};
use crate::session::{self, Session};
use crate::theme::Palette;

/// Pump ticks (50 ms) between session writes.
const SESSION_EVERY: u32 = 20;

impl Workspace {
    /// After a project opens: its tabs and panels as they were, and anything a crash left in
    /// the journal (minus what matches the disk).
    pub(super) fn restore(&mut self, root: &Path, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(support) = self.auto.support.clone() else { return false };
        let mut j = Journal::new(journal::dir(&support, root));
        self.recovered = j
            .pending()
            .into_iter()
            .filter(|e| {
                let same = std::fs::read_to_string(&e.path).is_ok_and(|disk| disk == e.text);
                if same {
                    let _ = j.discard(&e.path);
                }
                !same
            })
            .collect();
        if !self.recovered.is_empty() {
            eprintln!("kiln-app: journal holds unsaved changes to {} file(s) from an unclean exit", self.recovered.len());
        }
        self.journal = Some(j);
        let Some(s) = session::load(root) else { return false };
        self.nav = match s.nav.as_str() {
            "search" => Nav::Search,
            "devices" => Nav::Devices,
            "git" => Nav::Git,
            _ => Nav::Files,
        };
        self.pane = match s.pane.as_str() {
            "build" => Pane::Build,
            "problems" => Pane::Problems,
            "tests" => Pane::Tests,
            "debug" => Pane::Debug,
            "terminal" => Pane::Terminal,
            _ => Pane::Logcat,
        };
        (self.nav_open, self.right_open, self.layout) = (s.nav_open, s.right_open, s.layout);
        let restored = !s.tabs.is_empty();
        if let Some(ed) = &self.editor {
            ed.update(cx, |ed, cx| ed.restore_tabs(&s.tabs, s.active, window, cx));
        }
        eprintln!("kiln-app: session restored ({} tabs)", s.tabs.len());
        self.session_saved = Some(s);
        restored && self.editor.as_ref().is_some_and(|e| e.read(cx).has_tabs())
    }

    fn session(&self, cx: &Context<Self>) -> Option<Session> {
        let ed = self.editor.as_ref()?.read(cx);
        let (tabs, active) = ed.tab_states();
        Some(Session {
            tabs,
            active,
            nav: match self.nav {
                Nav::Files => "files",
                Nav::Search => "search",
                Nav::Devices => "devices",
                Nav::Git => "git",
            }
            .into(),
            nav_open: self.nav_open,
            right_open: self.right_open,
            pane: match self.pane {
                Pane::Logcat => "logcat",
                Pane::Build => "build",
                Pane::Problems => "problems",
                Pane::Tests => "tests",
                Pane::Debug => "debug",
                Pane::Terminal => "terminal",
            }
            .into(),
            layout: self.layout,
        })
    }

    /// Write the session if it changed since the last write.
    pub(super) fn save_session(&mut self, cx: &Context<Self>) {
        let (Some(_), Some(root)) = (&self.auto.support, self.root.clone()) else { return };
        let Some(s) = self.session(cx) else { return };
        if self.session_saved.as_ref() != Some(&s) {
            if let Err(e) = session::save(&root, &s) {
                eprintln!("kiln-app: {}: {e}", session::path(&root).display());
            }
            self.session_saved = Some(s);
        }
    }

    /// From the pump: journal the unsaved buffers, and now and then the session.
    pub(super) fn persist_tick(&mut self, cx: &mut Context<Self>) {
        if let (Some(j), Some(ed)) = (&mut self.journal, &self.editor) {
            let ed = ed.read(cx);
            if let Err(e) = j.tick(Instant::now(), &ed.dirty(), |p| ed.text_of(p)) {
                eprintln!("kiln-app: crash journal: {e}");
            }
        }
        self.persist_ticks += 1;
        if self.persist_ticks.is_multiple_of(SESSION_EVERY) {
            self.save_session(cx);
        }
    }

    /// SIGTERM or SIGINT: not the user's quit, so unsaved buffers are journalled at once and kept.
    pub(super) fn persist_term(&mut self, cx: &Context<Self>) {
        if let (Some(mut j), Some(ed)) = (self.journal.take(), &self.editor) {
            let ed = ed.read(cx);
            if let Err(e) = j.flush(Instant::now(), &ed.dirty(), |p| ed.text_of(p)) {
                eprintln!("kiln-app: crash journal: {e}");
            }
        }
        self.save_session(cx);
    }

    /// Clean quit, or another project opens: this run's journal entries go, the session stays.
    pub(super) fn persist_close(&mut self, cx: &Context<Self>) {
        self.save_session(cx);
        if let Some(mut j) = self.journal.take() {
            j.clear();
        }
    }

    fn recover(&mut self, ix: usize, restore: bool, window: &mut Window, cx: &mut Context<Self>) {
        if ix >= self.recovered.len() {
            return;
        }
        let e = self.recovered.remove(ix);
        if restore {
            // The entry stays on disk until the buffer is saved (or a clean quit).
            if let Some(j) = &mut self.journal {
                j.adopt(&e.path);
            }
            if let Some(ed) = &self.editor {
                ed.update(cx, |ed, cx| ed.restore_text(&e.path, &e.text, window, cx));
            }
        } else if let Some(j) = &mut self.journal
            && let Err(err) = j.discard(&e.path)
        {
            self.note = Some(format!("Crash journal: {err}"));
        }
        cx.notify();
    }

    /// One row per journalled file: Restore opens it with the unsaved text, Discard forgets it.
    pub(super) fn recovery_banner(&self, p: &Palette, cx: &mut Context<Self>) -> Option<impl IntoElement + use<>> {
        if self.recovered.is_empty() {
            return None;
        }
        let root = self.root.clone().unwrap_or_default();
        let button = |id: (&'static str, usize), label: &'static str, primary: bool| {
            div()
                .id(id)
                .h(px(24.))
                .px(px(10.))
                .flex()
                .flex_none()
                .items_center()
                .rounded(px(7.))
                .text_size(px(12.))
                .font_weight(FontWeight::SEMIBOLD)
                .bg(if primary { p.accent } else { p.ctl })
                .text_color(if primary { p.on_accent } else { p.text })
                .child(label)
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
                .bg(p.warn_tint)
                .text_size(px(13.))
                .child(icon("warn", 15., p.git))
                .child(
                    div()
                        .flex_1()
                        .flex()
                        .flex_col()
                        .gap(px(4.))
                        .child(div().font_weight(FontWeight::SEMIBOLD).child("Rusty Studio didn't quit cleanly. Unsaved changes were kept for:"))
                        .children(self.recovered.iter().enumerate().map(|(ix, e)| {
                            let name = e.path.strip_prefix(&root).unwrap_or(&e.path).display().to_string();
                            div()
                                .flex()
                                .items_center()
                                .gap(px(8.))
                                .child(div().flex_1().font_family(crate::theme::MONO_FONT).text_size(px(12.)).child(name))
                                .child(button(("journal-restore", ix), "Restore", true).on_click(cx.listener(move |w, _, window, cx| w.recover(ix, true, window, cx))))
                                .child(button(("journal-discard", ix), "Discard", false).on_click(cx.listener(move |w, _, window, cx| w.recover(ix, false, window, cx))))
                        })),
                ),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::Mock;
    use crate::theme::{Palette, Theme};
    use crate::workspace::Auto;
    use std::time::Duration;

    /// A kill -9: edits journalled by the pump, the workspace dropped without a clean quit, and
    /// a fresh one on the same folders offers them back; Restore and Discard each take one.
    /// The session (tabs, panels, sizes) comes back too.
    #[gpui::test]
    fn crash_recovery_and_session(cx: &mut gpui::TestAppContext) {
        let base = std::env::temp_dir().join(format!("kiln-app-recover-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (root, support) = (base.join("proj"), base.join("support"));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("settings.gradle.kts"), "rootProject.name = \"r\"\n").unwrap();
        for f in ["A.kt", "B.kt", "C.kt"] {
            std::fs::write(root.join(f), format!("// {f}\n")).unwrap();
        }
        let root = root.canonicalize().unwrap();
        cx.update(|cx| cx.set_global(Theme(Palette::light())));
        let auto = || Auto { support: Some(support.clone()), ..Default::default() };
        let (w, vcx) = cx.add_window_view(|window, cx| Workspace::new(Some(root.clone()), auto(), Some(Mock::Ok), None, window, cx));
        vcx.run_until_parked();
        let ed = w.read_with(vcx, |w, _| w.editor.clone().unwrap());
        let open = |f: &str, vcx: &mut gpui::VisualTestContext| {
            ed.update_in(vcx, |ed, window, cx| ed.open(&root.join(f), Some((0, 0)), window, cx));
            vcx.run_until_parked();
        };
        for f in ["A.kt", "B.kt", "C.kt"] {
            open(f, vcx);
            vcx.simulate_input("x");
        }
        // B is saved, so it isn't journalled; C stays active.
        open("B.kt", vcx);
        vcx.dispatch_action(crate::editor::Save);
        open("C.kt", vcx);
        w.update(vcx, |w, cx| {
            w.nav_open = false;
            w.pane = Pane::Build;
            w.layout.console_h = 300.;
            w.persist_tick(cx);
        });
        // The journal waits for edits to pause (real time: the pump uses Instant).
        std::thread::sleep(journal::DELAY + Duration::from_millis(100));
        w.update(vcx, |w, cx| {
            w.persist_tick(cx);
            w.save_session(cx);
        });
        let j = Journal::new(journal::dir(&support, &root));
        assert_eq!(j.pending().iter().map(|e| e.path.file_name().unwrap().to_owned()).collect::<Vec<_>>(), ["A.kt", "C.kt"]);
        // Crash: no shutdown, no persist_close.
        drop(w);
        vcx.update(|window, _| window.remove_window());

        let (w, vcx) = cx.add_window_view(|window, cx| Workspace::new(Some(root.clone()), auto(), Some(Mock::Ok), None, window, cx));
        vcx.run_until_parked();
        let (names, nav_open, pane, console_h) = w.read_with(vcx, |w, _| {
            (w.recovered.iter().map(|e| e.path.file_name().unwrap().to_owned()).collect::<Vec<_>>(), w.nav_open, w.pane == Pane::Build, w.layout.console_h)
        });
        assert_eq!(names, ["A.kt", "C.kt"]);
        assert_eq!((nav_open, pane, console_h), (false, true, 300.));
        let ed = w.read_with(vcx, |w, _| w.editor.clone().unwrap());
        let (tabs, active) = ed.read_with(vcx, |ed, _| ed.tab_states());
        assert_eq!(tabs.iter().map(|t| t.path.file_name().unwrap().to_owned()).collect::<Vec<_>>(), ["A.kt", "B.kt", "C.kt"]);
        assert_eq!((active, tabs[2].line, tabs[2].col), (2, 0, 0));
        // Restore A: it reopens unsaved with the journalled text, and undo goes back to disk.
        w.update_in(vcx, |w, window, cx| w.recover(0, true, window, cx));
        ed.read_with(vcx, |ed, _| {
            assert_eq!(ed.text_of(&root.join("A.kt")).as_deref(), Some("x// A.kt\n"));
            assert_eq!(ed.dirty().len(), 1);
        });
        // Discard C: its entry goes; A's stays until it's saved.
        w.update_in(vcx, |w, window, cx| w.recover(0, false, window, cx));
        assert!(w.read_with(vcx, |w, _| w.recovered.is_empty()));
        let j = Journal::new(journal::dir(&support, &root));
        assert_eq!(j.pending().len(), 1);
        ed.update_in(vcx, |ed, window, cx| ed.open(&root.join("A.kt"), None, window, cx));
        vcx.dispatch_action(crate::editor::Save);
        w.update(vcx, |w, cx| w.persist_tick(cx));
        // Saved before this run journalled it: the next open sees it matches the disk and drops it.
        let (w2, vcx2) = cx.add_window_view(|window, cx| Workspace::new(Some(root.clone()), auto(), Some(Mock::Ok), None, window, cx));
        vcx2.run_until_parked();
        assert!(w2.read_with(vcx2, |w, _| w.recovered.is_empty()));
        assert!(Journal::new(journal::dir(&support, &root)).pending().is_empty());
        let _ = std::fs::remove_dir_all(&base);
    }
}
