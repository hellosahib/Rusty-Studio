//! Language-server features in the editor: diagnostics squiggles, hover, completion and go to
//! definition, over [`crate::lsp::Lsp`]. Replies arrive on the workspace's tick ([`Editor::lsp_tick`]);
//! nothing here waits on a server.

use std::path::Path;
use std::time::{Duration, Instant};

use gpui::{Context, Pixels, Window, anchored, deferred, div, point, prelude::*, px};
use kiln_lsp::Diagnostic;

use super::Editor;
use crate::highlight::Lang;
use crate::lsp::{Ask, char_col};
use crate::theme::Palette;
use crate::xmlcomplete::{Completion, Item};

/// Spec: completion after ~30 ms of no typing.
const COMPLETE_DEBOUNCE: Duration = Duration::from_millis(30);
/// The mouse rests this long before a hover is asked for (⌘ asks at once).
const HOVER_DELAY: Duration = Duration::from_millis(600);

/// The identifier prefix ending at `col` (chars) in `line`: its length in chars.
pub fn prefix_len(line: &str, col: usize) -> usize {
    let before: Vec<char> = line.chars().take(col).collect();
    before.iter().rev().take_while(|c| c.is_alphanumeric() || **c == '_').count()
}

/// LSP items for the typed `prefix`: those whose label starts with it (case-insensitive), in the
/// server's order.
pub fn filter(items: &[Item], prefix: &str) -> Vec<Item> {
    let p = prefix.to_lowercase();
    items.iter().filter(|i| i.label.to_lowercase().starts_with(&p)).cloned().collect()
}

/// A diagnostic's columns on `line` (chars): the whole rest of the line when it continues, at
/// least one column wide.
pub fn squiggle(d: &Diagnostic, ix: usize, text: &str) -> Option<(usize, usize)> {
    let (s, e) = (d.range.start, d.range.end);
    if (s.line as usize) > ix || (e.line as usize) < ix {
        return None;
    }
    let len = text.chars().count();
    let a = if s.line as usize == ix { char_col(text, s.character) } else { 0 };
    let b = if e.line as usize == ix { char_col(text, e.character) } else { len };
    Some((a, b.max(a + 1)))
}

impl Editor {
    fn lsp_lang(&self) -> bool {
        self.lsp.is_some() && self.tabs.get(self.active).is_some_and(|t| matches!(t.lang, Some(Lang::Kotlin | Lang::Java)))
    }

    /// Flush edits to the servers, then ask at `at` (char line, col) in the active buffer.
    /// `attach`: an explicit request (⌃Space, F12, ⌘-click) attaches the buffer's server,
    /// starting it if need be; a hover never does.
    fn lsp_ask(&mut self, ask: Ask, at: (usize, usize), attach: bool) -> bool {
        let Some(lsp) = self.lsp.as_mut() else { return false };
        if attach && let Some(t) = self.tabs.get(self.active) {
            lsp.want(&t.buf.path);
        }
        lsp.sync(self.tabs.iter_mut().map(|t| &mut t.buf));
        let Some(tab) = self.tabs.get(self.active) else { return false };
        lsp.ask(ask, &tab.buf, at)
    }

    /// After an edit: narrow the open LSP popup to the new prefix and ask again after the
    /// debounce; anything but an identifier character or `.` closes it.
    pub(super) fn lsp_typed(&mut self) {
        self.hover = None;
        if !self.lsp_lang() {
            return;
        }
        let Some(b) = self.buf() else { return };
        let (line, col) = b.line_col();
        let text = b.line_text(line);
        let last = text.chars().nth(col.wrapping_sub(1));
        if last.is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '.') {
            self.complete_due = Some(Instant::now() + COMPLETE_DEBOUNCE);
            self.refilter();
        } else {
            self.complete_due = None;
            self.lsp_items.clear();
        }
    }

    /// The popup from the last LSP items and the prefix at the cursor.
    fn refilter(&mut self) {
        let Some(b) = self.buf() else { return };
        let (line, col) = b.line_col();
        let text = b.line_text(line);
        let n = prefix_len(&text, col);
        let prefix: String = text.chars().skip(col - n).take(n).collect();
        let items = filter(&self.lsp_items, &prefix);
        self.completion = (!items.is_empty()).then_some((Completion { replace: n, items }, 0));
    }

    /// After a save: flush the edits, then didSave.
    pub(super) fn lsp_saved(&mut self, path: &Path) {
        if let Some(lsp) = self.lsp.as_mut() {
            lsp.sync(self.tabs.iter_mut().map(|t| &mut t.buf));
            lsp.did_save(path);
        }
    }

    /// ⌃Space: XML completion, or ask the language server now.
    pub(super) fn complete_now(&mut self, cx: &mut Context<Self>) {
        if self.active_is_xml() {
            self.completion = self.completions().map(|c| (c, 0));
        } else if let Some(at) = self.line_col() {
            self.lsp_items.clear();
            self.complete_due = None;
            if !self.lsp_ask(Ask::Completion, at, true) {
                self.note = Some("No language server for this file yet".into());
            }
        }
        cx.notify();
    }

    /// F12 or ⌘-click: ask for the definition at the cursor.
    pub(super) fn definition(&mut self, cx: &mut Context<Self>) {
        if let Some(at) = self.line_col()
            && !self.lsp_ask(Ask::Definition, at, true)
        {
            self.note = Some("No language server for this file yet".into());
            cx.notify();
        }
    }

    /// The mouse is over (line, col): hover there after a rest, or at once with ⌘.
    pub(super) fn mouse_rest(&mut self, line: usize, col: usize, cmd: bool) {
        if self.hover.as_ref().is_some_and(|(_, l, c, _)| (*l, *c) != (line, col)) {
            self.hover = None;
        }
        if !self.lsp_lang() {
            return;
        }
        let at = if cmd { Instant::now() - HOVER_DELAY } else { Instant::now() };
        if self.rest.is_none_or(|(l, c, _)| (l, c) != (line, col)) || cmd {
            self.rest = Some((line, col, at));
        }
    }

    /// Every workspace tick: send edits, ask what is due, apply replies, stop idle servers.
    pub fn lsp_tick(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(lsp) = self.lsp.as_mut() else { return };
        lsp.sync(self.tabs.iter_mut().map(|t| &mut t.buf));
        lsp.tick(Instant::now());
        let now = Instant::now();
        if self.complete_due.is_some_and(|t| t <= now) {
            self.complete_due = None;
            if let Some(at) = self.line_col() {
                self.lsp_ask(Ask::Completion, at, false);
            }
        }
        if let Some((line, col, since)) = self.rest
            && now.duration_since(since) >= HOVER_DELAY
        {
            self.rest = None;
            self.lsp_ask(Ask::Hover, (line, col), false);
        }
        let replies = self.lsp.as_mut().map(|l| l.replies()).unwrap_or_default();
        if replies.is_empty() {
            return;
        }
        for (req, reply) in replies {
            let current = self.buf().is_some_and(|b| b.path == req.path && b.version == req.version);
            let v = match reply {
                Ok(v) => v,
                Err(e) => {
                    eprintln!("kiln-app: {:?} at {}:{}:{}: {e:#}", req.ask, req.path.display(), req.at.0 + 1, req.at.1 + 1);
                    continue;
                }
            };
            match req.ask {
                Ask::Hover if current => {
                    let diags: Vec<String> = self.diags_at(&req.path, req.at).into_iter().map(|d| d.message.clone()).collect();
                    let text: Vec<String> = diags.into_iter().chain(kiln_lsp::hover_text(&v)).collect();
                    self.hover = (!text.is_empty()).then(|| (req.path.clone(), req.at.0, req.at.1, text.join("\n\n")));
                }
                Ask::Completion if current && self.line_col() == Some(req.at) => {
                    self.lsp_items = kiln_lsp::completion_items(&v).iter().map(|c| Item { label: c.label.clone(), insert: crate::lsp::insert_of(c) }).collect();
                    self.refilter();
                }
                Ask::Definition => match kiln_lsp::locations(&v).first() {
                    Some(loc) => match kiln_lsp::uri_path(&loc.uri) {
                        Some(path) => {
                            let line = loc.range.start.line as usize;
                            self.open(&path, Some((line, 0)), window, cx);
                            if let Some(t) = self.tabs.get_mut(self.active) {
                                let col = char_col(&t.buf.line_text(line), loc.range.start.character);
                                t.buf.set_cursor(line, col, false);
                            }
                        }
                        None => self.note = Some(format!("The definition is in a library: {}", loc.uri)),
                    },
                    None => self.note = Some("No definition found".into()),
                },
                _ => {}
            }
        }
        cx.notify();
    }

    fn diags_at(&self, path: &Path, (line, col): (usize, usize)) -> Vec<&Diagnostic> {
        let Some((_, ds)) = self.lsp.as_ref().and_then(|l| l.diags.get(path)) else { return Vec::new() };
        let Some(t) = self.tabs.iter().find(|t| t.buf.path == path) else { return Vec::new() };
        let text = t.buf.line_text(line);
        ds.iter().filter(|d| squiggle(d, line, &text).is_some_and(|(a, b)| (a..=b).contains(&col))).collect()
    }

    /// The squiggles on line `ix` of the active buffer: columns and colour.
    pub(super) fn squiggles(&self, p: &Palette, ix: usize, text: &str) -> Vec<((usize, usize), gpui::Hsla)> {
        let Some(b) = self.buf() else { return Vec::new() };
        let Some((_, ds)) = self.lsp.as_ref().and_then(|l| l.diags.get(&b.path)) else { return Vec::new() };
        ds.iter()
            .filter_map(|d| {
                let color = match d.severity.unwrap_or(1) {
                    1 => p.err,
                    2 => p.git,
                    _ => p.muted,
                };
                Some((squiggle(d, ix, text)?, color))
            })
            .collect()
    }

    /// The hover popup if it belongs on line `ix`: its text and x offset.
    pub(super) fn hover_on(&self, ix: usize, cw: Pixels) -> Option<(String, Pixels)> {
        let b = self.buf()?;
        let (path, line, col, text) = self.hover.as_ref()?;
        (*path == b.path && *line == ix).then(|| (text.clone(), cw * *col as f32))
    }
}

/// The hover text under the hovered column: monospace, at most 16 lines.
pub fn hover_popup(p: &Palette, text: &str, x: Pixels, line_h: f32) -> impl IntoElement {
    let lines: Vec<String> = text.lines().filter(|l| !l.starts_with("```")).take(16).map(str::to_string).collect();
    let card = div()
        .max_w(px(560.))
        .px(px(10.))
        .py(px(6.))
        .flex()
        .flex_col()
        .bg(p.glass)
        .border_1()
        .border_color(p.hair)
        .rounded(px(8.))
        .shadow(p.shadow())
        .text_size(px(12.))
        .text_color(p.text)
        .children(lines.into_iter().map(|l| div().whitespace_normal().child(l)));
    deferred(anchored().offset(point(x, px(line_h))).snap_to_window().child(card)).with_priority(1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use kiln_lsp::{Pos, Range};

    #[test]
    fn prefixes_filters_and_squiggles() {
        assert_eq!(prefix_len("    gre", 7), 3);
        assert_eq!(prefix_len("a.gr", 4), 2);
        assert_eq!(prefix_len("a.", 2), 0);
        let it = |l: &str| Item { label: l.into(), insert: l.into() };
        let got: Vec<String> = filter(&[it("greet"), it("Green"), it("toString")], "gre").into_iter().map(|i| i.label).collect();
        assert_eq!(got, ["greet", "Green"]);
        let d = |a: (u32, u32), b: (u32, u32)| Diagnostic {
            range: Range { start: Pos { line: a.0, character: a.1 }, end: Pos { line: b.0, character: b.1 } },
            severity: Some(1),
            message: String::new(),
            source: None,
            code: None,
        };
        // UTF-16 columns map to chars: the emoji is two units.
        assert_eq!(squiggle(&d((0, 3), (0, 5)), 0, "a😀bcd"), Some((2, 4)));
        assert_eq!(squiggle(&d((0, 1), (2, 1)), 1, "middle"), Some((0, 6)), "a middle line is underlined whole");
        assert_eq!(squiggle(&d((0, 4), (0, 4)), 0, "abcdef"), Some((4, 5)), "an empty range is one column");
        assert_eq!(squiggle(&d((3, 0), (3, 1)), 0, "x"), None);
    }
}
