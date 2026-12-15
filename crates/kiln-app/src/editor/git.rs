//! Git in the editor: change markers in the gutter (added green, modified blue, deleted grey,
//! as in IntelliJ), the Source Control diff view, and reloading clean tabs after a branch switch.

use std::path::Path;
use std::time::Instant;

use gpui::{Context, Window, div, prelude::*, px};
use kiln_git::{Change, Hunk};

use super::diff::DiffView;
use super::{Editor, reparse};
use crate::theme::Palette;

/// The marker for 0-based `line` of a buffer with `lines` lines, if a hunk covers it. A deletion
/// past the last line marks the last line.
pub fn mark_at(hunks: &[Hunk], line: usize, lines: usize) -> Option<Change> {
    hunks
        .iter()
        .find(|h| match h.change {
            Change::Deleted => line == h.start.min(lines.saturating_sub(1)),
            _ => (h.start..h.start + h.len).contains(&line),
        })
        .map(|h| h.change)
}

/// The marker at the gutter's right edge: a bar for added and modified lines, a short grey tick
/// on the top edge where lines were deleted.
pub fn marker(change: Change, p: &Palette, line_h: f32) -> gpui::Div {
    let d = div().absolute().right(px(2.));
    match change {
        Change::Added => d.top_0().w(px(3.)).h(px(line_h)).bg(p.ok),
        Change::Modified => d.top_0().w(px(3.)).h(px(line_h)).bg(p.accent),
        Change::Deleted => d.top(px(-2.)).w(px(8.)).h(px(4.)).rounded(px(2.)).bg(p.muted),
    }
}

impl Editor {
    /// Source Control: `old` → `new` for `path`, read-only, until Esc.
    pub fn show_git_diff(&mut self, path: &Path, old: &str, new: &str, title: String, window: &mut Window, cx: &mut Context<Self>) {
        let mut v = DiffView::new(path.to_path_buf(), old, new);
        v.title = Some(title);
        self.diff = Some(v);
        window.focus(&self.focus, cx);
        cx.notify();
    }

    /// After a branch switch: take the disk's text into every tab without unsaved edits (one
    /// undoable step each). Files that no longer exist keep their tab. Returns how many changed.
    pub fn reload_clean(&mut self, cx: &mut Context<Self>) -> usize {
        let mut n = 0;
        for t in self.tabs.iter_mut().filter(|t| !t.buf.dirty) {
            let Ok(text) = std::fs::read_to_string(&t.buf.path) else { continue };
            if t.buf.rope != text.as_str() {
                t.buf.reload(&text, Instant::now());
                reparse(&mut self.hl, t);
                n += 1;
            }
        }
        cx.notify();
        n
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gutter_ranges() {
        let h = |change, start, len| Hunk { change, start, len };
        let hunks = [h(Change::Modified, 1, 2), h(Change::Added, 5, 1), h(Change::Deleted, 7, 3), h(Change::Deleted, 20, 1)];
        let marks: Vec<_> = (0..10).map(|l| mark_at(&hunks, l, 10)).collect();
        use Change::*;
        assert_eq!(marks, [None, Some(Modified), Some(Modified), None, None, Some(Added), None, Some(Deleted), None, Some(Deleted)]);
        assert_eq!(mark_at(&[], 0, 1), None);
        assert_eq!(mark_at(&[h(Deleted, 0, 4)], 0, 0), Some(Deleted));
    }

    struct Host(gpui::Entity<Editor>);

    impl Render for Host {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().size_full().flex().flex_col().child(self.0.clone())
        }
    }

    /// After a branch switch: clean tabs take the disk's text, a tab with unsaved edits keeps
    /// them.
    #[gpui::test]
    fn reload_clean_skips_dirty_tabs(cx: &mut gpui::TestAppContext) {
        let dir = std::env::temp_dir().join(format!("kiln-app-reload-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (a, b) = (dir.join("A.kt"), dir.join("B.kt"));
        std::fs::write(&a, "a\n").unwrap();
        std::fs::write(&b, "b\n").unwrap();
        cx.update(|cx| cx.set_global(crate::theme::Theme(crate::theme::Palette::light())));
        let ed = cx.new(|cx| Editor::new(dir.clone(), cx));
        let (_host, cx) = cx.add_window_view(|_, _| Host(ed.clone()));
        ed.update_in(cx, |ed, w, cx| {
            ed.open(&a, None, w, cx);
            ed.open(&b, None, w, cx);
        });
        cx.simulate_input("x"); // B.kt, the active tab, now has an unsaved edit
        std::fs::write(&a, "a on the other branch\n").unwrap();
        std::fs::write(&b, "b on the other branch\n").unwrap();
        let text = |ed: &Editor, i: usize| ed.tabs[i].buf.rope.to_string();
        let n = ed.update(cx, |ed, cx| ed.reload_clean(cx));
        ed.read_with(cx, |ed, _| {
            assert_eq!(n, 1);
            assert_eq!(text(ed, 0), "a on the other branch\n");
            assert_eq!(text(ed, 1), "xb\n");
            assert!(!ed.tabs[0].buf.dirty && ed.tabs[1].buf.dirty);
        });
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
