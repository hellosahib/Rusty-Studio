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
        let want = tabs.get(active).map(|t| t.path.clone());
        for t in tabs.iter().filter(|t| t.path.is_file()) {
            self.open(&t.path, Some((t.line, t.col)), window, cx);
            if let Some(tab) = self.tabs.last_mut().filter(|tab| tab.buf.path == t.path) {
                tab.top = t.top;
            }
        }
        if let Some(ix) = want.and_then(|p| self.tabs.iter().position(|t| t.buf.path == p)) {
            self.activate(ix);
        }
        // After opening, the list would centre the last cursor; show the saved top instead.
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
