//! The editor's side of session restore, the crash journal, settings and ⌘F from outside the
//! editor: tab state in and out, dirty buffers' text, and a journalled text put back.

use std::path::{Path, PathBuf};

use gpui::{Context, ScrollStrategy, Window, px};

use super::{Editor, GUTTER, LINE_H};
use crate::buffer::Buffer;
use crate::session::TabState;

impl Editor {
    /// Line height for the font size (23 at 13 pt).
    pub(super) fn line_h(&self) -> f32 {
        (LINE_H * self.font_size / 13.).round()
    }

    /// Line numbers plus the marker column, widened with the font.
    pub(super) fn gutter_w(&self) -> f32 {
        GUTTER - 40. + self.line_number_w()
    }

    pub(super) fn line_number_w(&self) -> f32 {
        (40. * self.font_size / 13.).round()
    }

    /// Font size and tab width from settings.json.
    pub fn apply_settings(&mut self, font_size: f32, tab_width: usize, cx: &mut Context<Self>) {
        if font_size != self.font_size {
            self.font_size = font_size;
            self.char_w = None;
        }
        self.tab_width = tab_width;
        cx.notify();
    }

    /// First visible line of the code list.
    fn scroll_top(&self) -> usize {
        let y = self.scroll.0.borrow().base_handle.offset().y;
        ((-y) / px(self.line_h())).max(0.) as usize
    }

    /// Switch tabs, keeping each tab's scroll position (the list's scroll is shared).
    pub(super) fn activate(&mut self, ix: usize) {
        if ix == self.active || ix >= self.tabs.len() {
            return;
        }
        let top = self.scroll_top();
        if let Some(t) = self.tabs.get_mut(self.active) {
            t.top = top;
        }
        self.active = ix;
        self.scroll.scroll_to_item(self.tabs[ix].top, ScrollStrategy::Top);
    }

    /// The open tabs and the active one, for the session file.
    pub fn tab_states(&self) -> (Vec<TabState>, usize) {
        let tabs = self
            .tabs
            .iter()
            .enumerate()
            .map(|(ix, t)| {
                let (line, col) = t.buf.line_col();
                let top = if ix == self.active { self.scroll_top() } else { t.top };
                TabState { path: t.buf.path.clone(), line, col, top }
            })
            .collect();
        (tabs, self.active)
    }

    /// Reopen a session's tabs; files that are gone are skipped.
    pub fn restore_tabs(&mut self, tabs: &[TabState], active: usize, window: &mut Window, cx: &mut Context<Self>) {
        for t in tabs.iter().filter(|t| t.path.is_file()) {
            self.open(&t.path, Some((t.line, t.col)), window, cx);
        }
        // Opening switches tabs, which records each one's scroll before anything is laid out:
        // set the saved tops afterwards, and show the active one's.
        for t in tabs {
            if let Some(tab) = self.tabs.iter_mut().find(|tab| tab.buf.path == t.path) {
                tab.top = t.top;
            }
        }
        let want = tabs.get(active).and_then(|w| self.tabs.iter().position(|t| t.buf.path == w.path));
        self.active = want.unwrap_or(self.tabs.len().saturating_sub(1));
        if let Some(t) = self.tabs.get(self.active) {
            self.scroll.scroll_to_item(t.top, ScrollStrategy::Top);
        }
        cx.notify();
    }

    pub fn has_tabs(&self) -> bool {
        !self.tabs.is_empty()
    }

    /// Edit › Find… from outside the editor: open the active tab's find bar and focus it.
    pub fn find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.has_tabs() {
            self.open_find(window, cx);
        }
    }

    /// Unsaved buffers as (path, version), for the crash journal.
    pub fn dirty(&self) -> Vec<(PathBuf, u64)> {
        self.tabs.iter().filter(|t| t.buf.dirty).map(|t| (t.buf.path.clone(), t.buf.version)).collect()
    }

    pub fn text_of(&self, path: &Path) -> Option<String> {
        self.tabs.iter().find(|t| t.buf.path == path).map(|t| t.buf.rope.to_string())
    }

    /// Open `path` with journalled `text` in place of the disk's, as one undoable edit, so the
    /// tab is unsaved and ⌘Z goes back to the file on disk.
    pub fn restore_text(&mut self, path: &Path, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.open(path, None, window, cx);
        if self.active_path() != Some(path) {
            return; // couldn't open it; `note` says why
        }
        self.collapse();
        self.edit(cx, |b: &mut Buffer| {
            b.select_all();
            b.insert(text);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::{Palette, Theme};
    use gpui::{Entity, Focusable, IntoElement, Render, div, prelude::*};

    struct Host(Entity<Editor>);

    impl Render for Host {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().size_full().flex().flex_col().child(self.0.clone())
        }
    }

    fn files(name: &str) -> (PathBuf, Vec<PathBuf>) {
        let dir = std::env::temp_dir().join(format!("kiln-app-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let text: String = (0..300).map(|i| format!("val line{i} = {i}\n")).collect();
        let paths: Vec<PathBuf> = ["A.kt", "B.kt", "C.kt"].iter().map(|f| dir.join(f)).collect();
        for p in &paths {
            std::fs::write(p, &text).unwrap();
        }
        (dir, paths)
    }

    /// Each tab gets its own cursor and first visible line back, and the saved active tab (not
    /// the last opened) is the one showing.
    #[gpui::test]
    fn tabs_restore_cursor_and_scroll(cx: &mut gpui::TestAppContext) {
        let (dir, p) = files("tabs-restore");
        cx.update(|cx| cx.set_global(Theme(Palette::light())));
        let ed = cx.new(|cx| Editor::new(dir.clone(), cx));
        let (_host, cx) = cx.add_window_view(|_, _| Host(ed.clone()));
        let saved = vec![
            TabState { path: p[0].clone(), line: 120, col: 4, top: 100 },
            TabState { path: dir.join("gone.kt"), ..Default::default() },
            TabState { path: p[1].clone(), line: 210, col: 2, top: 200 },
            TabState { path: p[2].clone(), line: 5, col: 1, top: 0 },
        ];
        ed.update_in(cx, |ed, w, cx| ed.restore_tabs(&saved, 0, w, cx));
        cx.run_until_parked();
        let (tabs, active) = ed.read_with(cx, |ed, _| ed.tab_states());
        assert_eq!(active, 0);
        let want: Vec<TabState> = [0, 2, 3].iter().map(|&i| saved[i].clone()).collect();
        assert_eq!(tabs, want);
        // Switching tabs keeps each one's scroll.
        ed.update(cx, |ed, cx| {
            ed.activate(1);
            cx.notify();
        });
        cx.run_until_parked();
        assert_eq!(ed.read_with(cx, |ed, _| ed.tab_states().0[1].top), 200);
        ed.update(cx, |ed, cx| {
            ed.activate(0);
            cx.notify();
        });
        cx.run_until_parked();
        assert_eq!(ed.read_with(cx, |ed, _| ed.tab_states().0), want);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Losing the window keeps focus where it was (so selections stay painted, in the inactive
    /// grey) for both the editor and a one-line field.
    #[gpui::test]
    fn inactive_window_keeps_focus(cx: &mut gpui::TestAppContext) {
        let (dir, p) = files("inactive");
        cx.update(|cx| cx.set_global(Theme(Palette::light())));
        let ed = cx.new(|cx| Editor::new(dir.clone(), cx));
        let (_host, cx) = cx.add_window_view(|_, _| Host(ed.clone()));
        ed.update_in(cx, |ed, w, cx| ed.open(&p[0], None, w, cx));
        cx.run_until_parked();
        let state = |cx: &mut gpui::VisualTestContext| cx.update(|w, cx| (w.is_window_active(), ed.focus_handle(cx).is_focused(w)));
        cx.update(|w, _| w.activate_window());
        cx.run_until_parked();
        assert_eq!(state(cx), (true, true));
        cx.deactivate_window();
        assert_eq!(state(cx), (false, true));
        assert_eq!(Palette::light().selection(false), Palette::light().sel_inactive);
        // The find bar's query field.
        ed.update_in(cx, |ed, w, cx| ed.find(w, cx));
        cx.run_until_parked();
        let field = |cx: &mut gpui::VisualTestContext| cx.update(|w, cx| ed.focus_handle(cx).contains_focused(w, cx) && !ed.focus_handle(cx).is_focused(w));
        assert!(field(cx));
        cx.deactivate_window();
        assert!(field(cx));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
