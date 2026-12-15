//! The navigator's Search tab (⇧⌘F): a query field and results grouped by file, streamed from
//! [`crate::search`] by the pump; a new query cancels the old search. A click opens the file at
//! the match.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;

use gpui::{
    AnyElement, Context, Entity, Focusable, FontWeight, HighlightStyle, StyledText, UniformListScrollHandle, Window, div, prelude::*, px,
    uniform_list,
};

use super::{Nav, Workspace};
use crate::icons::icon;
use crate::input::LineInput;
use crate::search::{self, CAP, Hit, Msg};
use crate::theme::{MONO_FONT, Palette, Theme};

pub struct SearchUi {
    pub input: Entity<LineInput>,
    /// The query the results are for.
    query: String,
    groups: Vec<(PathBuf, Vec<Hit>)>,
    /// One row per file header (group, None) and per result line (group, Some(hit)).
    rows: Vec<(usize, Option<usize>)>,
    rx: Option<Receiver<Msg>>,
    cancel: Option<Arc<AtomicBool>>,
    status: String,
    scroll: UniformListScrollHandle,
}

impl SearchUi {
    pub fn new(input: Entity<LineInput>) -> Self {
        Self { input, query: String::new(), groups: Vec::new(), rows: Vec::new(), rx: None, cancel: None, status: String::new(), scroll: UniformListScrollHandle::new() }
    }
}

impl Workspace {
    /// ⇧⌘F: show the Search tab, seeded with the editor's one-line selection, its text selected
    /// so typing replaces it.
    pub(super) fn find_in_project(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.nav_open = true;
        self.set_nav(Nav::Search, cx);
        let seed = self.editor.as_ref().and_then(|e| e.read(cx).selected_text()).filter(|s| !s.contains('\n'));
        let input = self.search.input.clone();
        if let Some(s) = seed {
            input.update(cx, |i, cx| i.set(&s, cx));
        }
        input.update(cx, |i, cx| i.select_all(cx));
        window.focus(&input.focus_handle(cx), cx);
    }

    /// The query field changed: cancel the running search and start one for the new text.
    pub(super) fn search_changed(&mut self, cx: &mut Context<Self>) {
        let q = self.search.input.read(cx).text.clone();
        let s = &mut self.search;
        if q == s.query {
            return;
        }
        if let Some(c) = s.cancel.take() {
            c.store(true, Ordering::Relaxed);
        }
        (s.query, s.rx, s.status) = (q.clone(), None, String::new());
        s.groups.clear();
        s.rows.clear();
        if let Some(root) = self.root.as_deref().filter(|_| !q.trim().is_empty()) {
            let (rx, cancel) = search::start(root, &q);
            (s.rx, s.cancel, s.status) = (Some(rx), Some(cancel), "Searching…".into());
        }
        cx.notify();
    }

    /// Take what the search threads found since the last tick. True if anything arrived.
    pub(super) fn drain_search(&mut self) -> bool {
        let Some(rx) = &self.search.rx else { return false };
        let msgs: Vec<Msg> = rx.try_iter().collect();
        if msgs.is_empty() {
            return false;
        }
        let s = &mut self.search;
        for m in &msgs {
            if let Msg::Done { files, hits, capped, elapsed } = m {
                s.groups.sort_by(|a, b| a.0.cmp(&b.0));
                let more = if *capped { format!(" (first {CAP} shown)") } else { String::new() };
                s.status = format!("{hits} results in {files} files{more} · {} ms", elapsed.as_millis());
                eprintln!("kiln-app: search {:?}: {}", s.query, s.status);
                (s.rx, s.cancel) = (None, None);
            }
        }
        s.groups.extend(msgs.into_iter().filter_map(|m| if let Msg::File(p, h) = m { Some((p, h)) } else { None }));
        s.rows = s.groups.iter().enumerate().flat_map(|(g, (_, hits))| std::iter::once((g, None)).chain((0..hits.len()).map(move |h| (g, Some(h))))).collect();
        true
    }

    fn open_at(&mut self, path: &Path, line: usize, col: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ed) = self.editor.clone() else { return };
        self.sdk.open = false;
        if let Some(t) = &mut self.tree {
            t.reveal(path);
            self.rows = t.rows();
        }
        ed.update(cx, |ed, cx| ed.open(path, Some((line, col)), window, cx));
        cx.notify();
    }

    pub(super) fn search_panel(&self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        div()
            .flex_1()
            .min_h(px(0.))
            .flex()
            .flex_col()
            .gap(px(6.))
            .child(
                div()
                    .h(px(28.))
                    .px(px(8.))
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .rounded(px(8.))
                    .bg(p.ctl)
                    .text_size(px(13.))
                    .child(icon("search", 13., p.muted))
                    .child(self.search.input.clone()),
            )
            .child(div().px(px(6.)).text_size(px(11.)).text_color(p.muted).child(self.search.status.clone()))
            .child(
                uniform_list("search-results", self.search.rows.len(), cx.processor(|w, range, _, cx| w.search_rows(range, cx)))
                    .track_scroll(&self.search.scroll)
                    .flex_1(),
            )
    }

    fn search_rows(&mut self, range: std::ops::Range<usize>, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let p = cx.global::<Theme>().0;
        let root = self.root.clone().unwrap_or_default();
        range
            .filter_map(|ix| {
                let &(g, h) = self.search.rows.get(ix)?;
                let (path, hits) = &self.search.groups[g];
                let row = div().id(("search-row", ix)).w_full().flex().items_center().gap(px(6.)).text_size(px(12.)).whitespace_nowrap().overflow_hidden();
                Some(match h {
                    None => row
                        .h(px(26.))
                        .px(px(6.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(icon("files", 13., p.muted))
                        .child(path.strip_prefix(&root).unwrap_or(path).display().to_string())
                        .child(div().ml_auto().text_color(p.muted).child(hits.len().to_string()))
                        .into_any_element(),
                    Some(h) => {
                        let hit = &hits[h];
                        let (path, line, col) = (path.clone(), hit.line, hit.col);
                        let mark = HighlightStyle { background_color: Some(p.warn_tint), font_weight: Some(FontWeight::SEMIBOLD), ..Default::default() };
                        row.h(px(22.))
                            .pl(px(24.))
                            .pr(px(6.))
                            .rounded(px(6.))
                            .cursor_pointer()
                            .hover(|s| s.bg(p.hov))
                            .on_click(cx.listener(move |w, _, window, cx| w.open_at(&path, line, col, window, cx)))
                            .child(div().w(px(30.)).flex_none().text_color(p.muted).child((line + 1).to_string()))
                            .child(div().font_family(MONO_FONT).child(StyledText::new(hit.preview.clone()).with_highlights([(hit.mark.clone(), mark)])))
                            .into_any_element()
                    }
                })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::Mock;
    use crate::theme::Palette;
    use crate::workspace::{Auto, FindInProject};
    use std::time::Duration;

    /// ⇧⌘F, typing a query: results stream in through the pump, grouped by file; a result opens
    /// its file at the match.
    #[gpui::test]
    fn find_in_project(cx: &mut gpui::TestAppContext) {
        let dir = std::env::temp_dir().join(format!("kiln-app-psearch-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        // A Gradle project: the start screen refuses other folders.
        std::fs::write(dir.join("settings.gradle.kts"), "rootProject.name = \"s\"\n").unwrap();
        std::fs::write(dir.join("A.kt"), "fun foo() {}\n").unwrap();
        std::fs::write(dir.join("sub/B.kt"), "val x = 1\nval y = foo\n").unwrap();
        cx.update(|cx| {
            cx.set_global(Theme(Palette::light()));
            cx.bind_keys(crate::editor::bindings());
            cx.bind_keys(crate::input::bindings());
            cx.bind_keys([gpui::KeyBinding::new("cmd-shift-f", FindInProject, None)]);
        });
        let (w, cx) = cx.add_window_view(|window, cx| Workspace::new(Some(dir.clone()), Auto::default(), Some(Mock::Ok), None, window, cx));
        cx.run_until_parked();
        cx.simulate_keystrokes("cmd-shift-f");
        cx.simulate_input("foo");
        for _ in 0..200 {
            if w.read_with(cx, |w, _| w.search.rx.is_none()) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10)); // the walk runs on real threads
            cx.executor().advance_clock(Duration::from_millis(50));
            cx.run_until_parked();
        }
        let (nav, rows, status) = w.read_with(cx, |w, _| (w.nav == Nav::Search, w.search.rows.clone(), w.search.status.clone()));
        assert!(nav);
        assert_eq!(rows, [(0, None), (0, Some(0)), (1, None), (1, Some(0))]);
        assert!(status.starts_with("2 results in 2 files"), "{status}");
        w.update_in(cx, |w, window, cx| {
            let (path, hit) = (w.search.groups[1].0.clone(), &w.search.groups[1].1[0]);
            let (line, col) = (hit.line, hit.col);
            w.open_at(&path, line, col, window, cx);
        });
        let at = w.read_with(cx, |w, cx| w.editor.as_ref().map(|e| (e.read(cx).active_path().map(Path::to_path_buf), e.read(cx).line_col())));
        assert_eq!(at, Some((Some(dir.canonicalize().unwrap().join("sub/B.kt")), Some((1, 8)))));
        // Back to the field: the query is selected, so typing replaces it; ⌘A selects it again.
        let query = |w: &Entity<Workspace>, cx: &mut gpui::VisualTestContext| w.read_with(cx, |w, cx| w.search.input.read(cx).text.clone());
        cx.simulate_keystrokes("cmd-shift-f");
        cx.simulate_input("val");
        assert_eq!(query(&w, cx), "val");
        cx.simulate_keystrokes("cmd-a");
        cx.simulate_input("x");
        assert_eq!(query(&w, cx), "x");
        // Edit › Find… stays available in the sidebar field, and ⌘F moves to the editor's find
        // bar (focus inside the editor, not on its text).
        cx.update(|_, cx| cx.bind_keys([gpui::KeyBinding::new("cmd-f", crate::editor::Find, Some("Workspace"))]));
        let ed = w.read_with(cx, |w, _| w.editor.clone().unwrap());
        let where_ = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| {
                let h = ed.focus_handle(cx);
                (window.is_action_available(&crate::editor::Find, cx), h.contains_focused(window, cx), h.is_focused(window))
            })
        };
        assert_eq!(where_(cx), (true, false, false));
        cx.simulate_keystrokes("cmd-f");
        assert_eq!(where_(cx), (true, true, false));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
