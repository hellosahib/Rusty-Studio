//! The Terminal tab's view: paints the grid in the editor's monospace font, turns keys into
//! bytes for the shell, and handles selection, copy, paste, ⌘K and the scrollback wheel.
//! It repaints only when output arrives, at most about 60 times a second.

use std::cell::Cell as StdCell;
use std::process::Command;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gpui::{
    App, Bounds, ClipboardItem, Context, FocusHandle, Focusable, Font, FontWeight, KeyBinding, KeyDownEvent, MouseButton, MouseDownEvent,
    MouseMoveEvent, Pixels, Point, ScrollEvent, SharedString, Task, TextAlign, TextRun, UnderlineStyle, Window, actions, canvas, div, ElementInputHandler, EntityInputHandler, FontStyle, UTF16Selection,
    fill, font, outline, point, prelude::*, px, size,
};
use kiln_proc::Supervisor;

use super::grid::{BOLD, Color, INVERSE, ITALIC, SPACER, Term, UNDERLINE, WIDE, line_text};
use super::pty::Session;
use crate::editor::{Copy, Paste};
use crate::theme::{MONO_FONT, Palette, Theme};

actions!(terminal, [Clear]);

pub fn bindings() -> Vec<KeyBinding> {
    let c = Some("Terminal");
    vec![KeyBinding::new("cmd-c", Copy, c), KeyBinding::new("cmd-v", Paste, c), KeyBinding::new("cmd-k", Clear, c)]
}

/// A selection end: absolute line (scrollback numbering that survives trimming) and the column
/// boundary before which it falls.
type Pos = (u64, usize);

/// What starts the shell again on Return after it exited.
pub type Starter = Box<dyn Fn() -> Command>;

pub struct TerminalView {
    focus: FocusHandle,
    term: Arc<Mutex<Term>>,
    session: Option<Session>,
    start: Option<(Starter, Arc<Supervisor>)>,
    /// Columns and rows as last laid out (0 before the first layout).
    size: (u16, u16),
    font_size: f32,
    option_meta: bool,
    /// Lines scrolled back from the bottom.
    scroll: usize,
    /// dropped + total lines when last drawn, to keep a scrolled-back view still as output arrives.
    seen: u64,
    sel: Option<(Pos, Pos)>,
    selecting: bool,
    wheel: f32,
    bounds: Rc<StdCell<Bounds<Pixels>>>,
    wake: async_channel::Sender<()>,
    error: Option<String>,
    /// Bytes sent to the shell (tests only).
    #[cfg(test)]
    pub sent: Vec<u8>,
    _pump: Task<()>,
}

impl TerminalView {
    /// `start` makes the shell's command and records it in the ledger; None (tests) runs no
    /// shell. The shell starts at the first layout, once the size is known.
    pub fn new(start: Option<(Starter, Arc<Supervisor>)>, scrollback: usize, font_size: f32, option_meta: bool, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let (wake, rx) = async_channel::bounded::<()>(1);
        // Through the window with an explicit refresh: a plain `cx.notify()` from a task with no
        // window redraws only if the window tracked this view in its last frame, so output
        // arriving while nothing else happens stayed undrawn until the next input event.
        let _pump = cx.spawn_in(window, async move |this, cx| {
            while rx.recv().await.is_ok() {
                if this.update_in(cx, |v, window, cx| {
                    v.on_output(cx);
                    window.refresh();
                })
                .is_err()
                {
                    break;
                }
                // Coalesce: output arriving in the next 16 ms makes one more repaint.
                cx.background_executor().timer(Duration::from_millis(16)).await;
            }
        });
        TerminalView {
            focus: cx.focus_handle(),
            term: Arc::new(Mutex::new(Term::new(80, 24, scrollback))),
            session: None,
            start,
            size: (0, 0),
            font_size,
            option_meta,
            scroll: 0,
            seen: 0,
            sel: None,
            selecting: false,
            wheel: 0.,
            bounds: Rc::default(),
            wake,
            error: None,
            #[cfg(test)]
            sent: Vec::new(),
            _pump,
        }
    }

    pub fn set_prefs(&mut self, font_size: f32, scrollback: usize, option_meta: bool, cx: &mut Context<Self>) {
        (self.font_size, self.option_meta) = (font_size, option_meta);
        self.lock().grid.set_cap(scrollback);
        cx.notify();
    }

    /// Quit: stop the shell before the app exits (see `Session::hang_up`).
    pub fn hang_up(&mut self) {
        if let Some(s) = &mut self.session {
            s.hang_up();
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Term> {
        self.term.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn metrics(&self, window: &Window) -> (Pixels, Pixels) {
        let ts = window.text_system();
        let cw = ts.advance(ts.resolve_font(&font(MONO_FONT)), px(self.font_size), 'm').map(|s| s.width).unwrap_or(px(7.8));
        // The editor's line height (23 at 13 pt).
        (cw, px((23. * self.font_size / 13.).round()))
    }

    fn spawn(&mut self) {
        let Some((make, sup)) = &self.start else { return };
        let (cols, rows) = self.size;
        let wake = self.wake.clone();
        match Session::start(make(), cols, rows, self.term.clone(), sup.clone(), move || {
            let _ = wake.try_send(());
        }) {
            Ok(s) => self.session = Some(s),
            Err(e) => self.error = Some(format!("Couldn't start the shell: {e}")),
        }
    }

    fn on_output(&mut self, cx: &mut Context<Self>) {
        let (now, sb) = {
            let t = self.lock();
            (t.grid.dropped + t.grid.total_lines() as u64, t.grid.scrollback.len())
        };
        if self.scroll > 0 {
            self.scroll = (self.scroll + now.saturating_sub(self.seen) as usize).min(sb);
        }
        self.seen = now;
        cx.notify();
    }

    /// Fit the grid and the PTY to `bounds`; start the shell the first time.
    fn layout(&mut self, bounds: Bounds<Pixels>, window: &Window) {
        self.bounds.set(bounds);
        let (cw, lh) = self.metrics(window);
        let cols = ((bounds.size.width / cw).floor() as u16).max(2);
        let rows = ((bounds.size.height / lh).floor() as u16).max(1);
        if (cols, rows) == self.size {
            return;
        }
        self.size = (cols, rows);
        self.lock().grid.resize(cols as usize, rows as usize);
        match &self.session {
            Some(s) => s.resize(cols, rows),
            None if self.error.is_none() => self.spawn(),
            None => {}
        }
    }

    fn send(&mut self, bytes: &[u8]) {
        if let Some(s) = &self.session {
            s.write(bytes);
        }
        #[cfg(test)]
        self.sent.extend_from_slice(bytes);
    }

    fn key_down(&mut self, e: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let k = &e.keystroke;
        let (exited, app_cursor, sb) = {
            let t = self.lock();
            (t.exited.is_some(), t.grid.app_cursor, t.grid.scrollback.len())
        };
        if exited {
            if k.key == "enter" && !k.modifiers.platform {
                self.lock().exited = None;
                self.session = None;
                self.spawn();
                cx.stop_propagation();
                cx.notify();
            }
            return;
        }
        // Shift-PgUp/PgDn page through the scrollback; plain PgUp/PgDn go to the program.
        if k.modifiers.shift && matches!(k.key.as_str(), "pageup" | "pagedown") {
            let page = self.size.1.max(1) as usize;
            self.scroll = if k.key == "pageup" { (self.scroll + page).min(sb) } else { self.scroll.saturating_sub(page) };
            cx.stop_propagation();
            cx.notify();
            return;
        }
        // Text keys are left to the input handler: macOS then delivers the characters the key
        // produces (other layouts, Option characters, dead keys, accessibility tools), not the
        // key's name.
        let m = &k.modifiers;
        if !m.platform && !m.control && !(m.alt && self.option_meta) && (k.key == "space" || k.key.chars().count() == 1) {
            return;
        }
        if let Some(bytes) = super::key_bytes(k, app_cursor, self.option_meta) {
            self.send(&bytes);
            if self.scroll != 0 {
                self.scroll = 0;
                cx.notify();
            }
            cx.stop_propagation();
        }
    }

    /// The cell boundary under `pos`, as an absolute line and column.
    fn pos_at(&self, pos: Point<Pixels>, window: &Window) -> Pos {
        let b = self.bounds.get();
        let (cw, lh) = self.metrics(window);
        let t = self.lock();
        let g = &t.grid;
        let row = (((pos.y - b.origin.y) / lh).floor().max(0.) as usize).min(g.rows - 1);
        let col = (((pos.x - b.origin.x) / cw).round().max(0.) as usize).min(g.cols);
        let first = g.total_lines() - g.rows - self.scroll.min(g.scrollback.len());
        (g.dropped + (first + row) as u64, col)
    }

    fn mouse_down(&mut self, e: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus, cx);
        let p = self.pos_at(e.position, window);
        (self.sel, self.selecting) = (Some((p, p)), true);
        cx.notify();
    }

    fn mouse_move(&mut self, e: &MouseMoveEvent, window: &mut Window, cx: &mut Context<Self>) {
        if !self.selecting || e.pressed_button != Some(MouseButton::Left) {
            self.selecting = false;
            return;
        }
        let p = self.pos_at(e.position, window);
        if let Some((_, end)) = &mut self.sel
            && *end != p
        {
            *end = p;
            cx.notify();
        }
    }

    fn mouse_up(&mut self, cx: &mut Context<Self>) {
        self.selecting = false;
        if self.sel.is_some_and(|(a, b)| a == b) {
            self.sel = None;
            cx.notify();
        }
    }

    fn wheel(&mut self, e: &ScrollEvent, window: &mut Window, cx: &mut Context<Self>) {
        let (_, lh) = self.metrics(window);
        self.wheel += e.delta.pixel_delta(lh).y / lh;
        let lines = self.wheel.trunc();
        self.wheel -= lines;
        if lines == 0. {
            return;
        }
        let (alt, app_cursor, sb) = {
            let t = self.lock();
            (t.grid.alt_screen(), t.grid.app_cursor, t.grid.scrollback.len())
        };
        if alt {
            // less, vim and htop have no scrollback here: the wheel sends arrow keys.
            let arrow: &[u8] = match (lines > 0., app_cursor) {
                (true, true) => b"\x1bOA",
                (true, false) => b"\x1b[A",
                (false, true) => b"\x1bOB",
                (false, false) => b"\x1b[B",
            };
            self.send(&arrow.repeat(lines.abs() as usize));
        } else {
            self.scroll = (self.scroll as i64 + lines as i64).clamp(0, sb as i64) as usize;
            cx.notify();
        }
        cx.stop_propagation();
    }

    fn selected_text(&self) -> Option<String> {
        let (a, b) = self.sel?;
        let (s, e) = if a <= b { (a, b) } else { (b, a) };
        let t = self.lock();
        let g = &t.grid;
        let lines: Vec<String> = (s.0..=e.0)
            .filter_map(|abs| {
                let i = abs.checked_sub(g.dropped)? as usize;
                (i < g.total_lines()).then(|| {
                    let from = if abs == s.0 { s.1 } else { 0 };
                    let to = if abs == e.0 { e.1 } else { usize::MAX };
                    line_text(g.line(i), from, to)
                })
            })
            .collect();
        Some(lines.join("\n")).filter(|s| !s.is_empty())
    }

    fn copy(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = self.selected_text() {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        }
    }

    fn paste(&mut self, _: &Paste, _: &mut Window, cx: &mut Context<Self>) {
        let Some(text) = cx.read_from_clipboard().and_then(|c| c.text()) else { return };
        let bracketed = self.lock().grid.bracketed_paste;
        self.send(&super::paste_bytes(&text, bracketed));
        self.scroll = 0;
        cx.notify();
    }

    fn clear(&mut self, _: &Clear, _: &mut Window, cx: &mut Context<Self>) {
        self.lock().grid.clear();
        (self.scroll, self.sel) = (0, None);
        cx.notify();
    }
}

impl Focusable for TerminalView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

/// Typed text arrives here (`insertText`). The terminal has no editable text of its own, so the
/// ranges are empty and marked (composing) text is not shown: a dead key's accent appears
/// with the character it combines into.
impl EntityInputHandler for TerminalView {
    fn text_for_range(&mut self, _: std::ops::Range<usize>, actual: &mut Option<std::ops::Range<usize>>, _: &mut Window, _: &mut Context<Self>) -> Option<String> {
        *actual = Some(0..0);
        Some(String::new())
    }

    fn selected_text_range(&mut self, _: bool, _: &mut Window, _: &mut Context<Self>) -> Option<UTF16Selection> {
        Some(UTF16Selection { range: 0..0, reversed: false })
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<std::ops::Range<usize>> {
        None
    }

    fn unmark_text(&mut self, _: &mut Window, _: &mut Context<Self>) {}

    fn replace_text_in_range(&mut self, _: Option<std::ops::Range<usize>>, text: &str, _: &mut Window, cx: &mut Context<Self>) {
        if text.is_empty() || self.lock().exited.is_some() {
            return;
        }
        self.send(text.as_bytes());
        if self.scroll != 0 {
            self.scroll = 0;
            cx.notify();
        }
    }

    fn replace_and_mark_text_in_range(&mut self, _: Option<std::ops::Range<usize>>, _: &str, _: Option<std::ops::Range<usize>>, _: &mut Window, _: &mut Context<Self>) {}

    fn bounds_for_range(&mut self, _: std::ops::Range<usize>, _: Bounds<Pixels>, _: &mut Window, _: &mut Context<Self>) -> Option<Bounds<Pixels>> {
        None
    }

    fn character_index_for_point(&mut self, _: Point<Pixels>, _: &mut Window, _: &mut Context<Self>) -> Option<usize> {
        None
    }
}

impl Render for TerminalView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = cx.global::<Theme>().0;
        let focused = self.focus.is_focused(window);
        let sel_color = p.selection(window.is_window_active());
        let (cw, lh) = self.metrics(window);
        let (term, fs, scroll, sel) = (self.term.clone(), px(self.font_size), self.scroll, self.sel);
        let this = cx.entity().downgrade();
        let (input, input_focus) = (cx.entity(), self.focus.clone());
        div()
            .id("terminal")
            .key_context("Terminal")
            .track_focus(&self.focus)
            .size_full()
            .relative()
            .on_action(cx.listener(Self::copy))
            .on_action(cx.listener(Self::paste))
            .on_action(cx.listener(Self::clear))
            .on_key_down(cx.listener(Self::key_down))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::mouse_down))
            .on_mouse_move(cx.listener(Self::mouse_move))
            .on_mouse_up(MouseButton::Left, cx.listener(|v, _, _, cx| v.mouse_up(cx)))
            .on_scroll(cx.listener(Self::wheel))
            .child(
                canvas(
                    move |bounds, window, cx| {
                        let _ = this.update(cx, |v, _| v.layout(bounds, window));
                    },
                    move |bounds, _, window, cx| {
                        window.handle_input(&input_focus, ElementInputHandler::new(bounds, input), cx);
                        let t = term.lock().unwrap_or_else(|e| e.into_inner());
                        paint(&t, &p, Metrics { cw, lh, fs }, scroll, sel, sel_color, focused, bounds, window, cx);
                    },
                )
                .size_full(),
            )
            .when_some(self.error.clone(), |d, e| d.child(div().absolute().top_0().left_0().text_color(p.err).child(e)))
    }
}

struct Metrics {
    cw: Pixels,
    lh: Pixels,
    fs: Pixels,
}

#[allow(clippy::too_many_arguments)]
fn paint(t: &Term, p: &Palette, m: Metrics, scroll: usize, sel: Option<(Pos, Pos)>, sel_color: gpui::Hsla, focused: bool, b: Bounds<Pixels>, window: &mut Window, cx: &mut App) {
    let g = &t.grid;
    let Metrics { cw, lh, fs } = m;
    let scroll = scroll.min(g.scrollback.len());
    let first = g.total_lines() - g.rows - scroll;
    let sel = sel.map(|(a, b)| if a <= b { (a, b) } else { (b, a) });
    let cursor = (scroll == 0 && g.cursor_visible && t.exited.is_none()).then_some((g.row, g.col));
    let plain = font(MONO_FONT);
    let bold = Font { weight: FontWeight::BOLD, ..plain.clone() };
    let italic = Font { style: FontStyle::Italic, ..plain.clone() };
    let bold_italic = Font { style: FontStyle::Italic, ..bold.clone() };
    for r in 0..g.rows.min(g.total_lines()) {
        let i = first + r;
        let abs = g.dropped + i as u64;
        let cells = g.line(i);
        let y = b.origin.y + lh * r as f32;
        let x = |col: usize| b.origin.x + cw * col as f32;
        let cursor_col = cursor.filter(|(cr, _)| *cr == r).map(|(_, c)| c);
        // Selection behind everything.
        if let Some((s, e)) = sel.filter(|(s, e)| s.0 <= abs && abs <= e.0) {
            let from = if abs == s.0 { s.1 } else { 0 };
            let to = if abs == e.0 { e.1 } else { g.cols };
            if to > from {
                window.paint_quad(fill(Bounds::new(point(x(from), y), size(cw * (to - from) as f32, lh)), sel_color));
            }
        }
        let mut text = String::new();
        let mut runs: Vec<TextRun> = Vec::new();
        let mut wide = Vec::new();
        let mut bg_run: Option<(usize, usize, gpui::Hsla)> = None;
        let flush_bg = |run: Option<(usize, usize, gpui::Hsla)>, window: &mut Window| {
            if let Some((from, to, c)) = run {
                window.paint_quad(fill(Bounds::new(point(x(from), y), size(cw * (to - from) as f32, lh)), c));
            }
        };
        let end = cells.iter().rposition(|c| *c != Default::default()).map_or(0, |i| i + 1);
        for (col, c) in cells[..end].iter().enumerate() {
            let (mut fgh, mut bgh) = (super::color(p, c.fg, true), super::color(p, c.bg, false));
            let inverse = c.flags & INVERSE != 0;
            if inverse {
                std::mem::swap(&mut fgh, &mut bgh);
            }
            let painted_bg = (inverse || c.bg != Color::Default).then_some(bgh);
            if cursor_col == Some(col) && focused {
                fgh = p.editor;
            }
            let span = if c.flags & WIDE != 0 { 2 } else { 1 };
            bg_run = match (bg_run, painted_bg) {
                (Some((f, t, color)), Some(nc)) if t == col && color == nc => Some((f, col + span, color)),
                (prev, nc) => {
                    flush_bg(prev, window);
                    nc.map(|nc| (col, col + span, nc))
                }
            };
            let ch = if c.flags & (WIDE | SPACER) != 0 { ' ' } else { c.c };
            let f = match (c.flags & BOLD != 0, c.flags & ITALIC != 0) {
                (true, true) => &bold_italic,
                (true, false) => &bold,
                (false, true) => &italic,
                (false, false) => &plain,
            };
            let underline = (c.flags & UNDERLINE != 0).then_some(UnderlineStyle { thickness: px(1.), color: Some(fgh), wavy: false });
            if c.flags & WIDE != 0 {
                wide.push((col, c.c, f.clone(), fgh));
            }
            match runs.last_mut() {
                Some(r) if r.color == fgh && r.font == *f && r.underline == underline => r.len += ch.len_utf8(),
                _ => runs.push(TextRun { len: ch.len_utf8(), font: f.clone(), color: fgh, background_color: None, underline, strikethrough: None }),
            }
            text.push(ch);
        }
        flush_bg(bg_run, window);
        if let Some(col) = cursor_col {
            let w = if cells.get(col).is_some_and(|c| c.flags & WIDE != 0) { cw * 2. } else { cw };
            let block = Bounds::new(point(x(col), y), size(w, lh));
            if focused {
                window.paint_quad(fill(block, p.text));
            } else {
                window.paint_quad(outline(block, p.muted, gpui::BorderStyle::Solid));
            }
        }
        if !text.is_empty() {
            let line = window.text_system().shape_line(SharedString::from(text), fs, &runs, Some(cw));
            let _ = line.paint(point(b.origin.x, y), lh, TextAlign::Left, None, window, cx);
        }
        for (col, ch, f, color) in wide {
            let run = TextRun { len: ch.len_utf8(), font: f, color, background_color: None, underline: None, strikethrough: None };
            let line = window.text_system().shape_line(SharedString::from(ch.to_string()), fs, &[run], None);
            let _ = line.paint(point(x(col), y), lh, TextAlign::Left, None, window, cx);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::Palette;

    /// Keys reach the terminal only while it has focus; ⌘ shortcuts never become bytes.
    #[gpui::test]
    fn keys_become_bytes_when_focused(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            cx.set_global(Theme(Palette::light()));
            cx.bind_keys(bindings());
        });
        let (view, vcx) = cx.add_window_view(|window, cx| TerminalView::new(None, 100, 13., false, window, cx));
        vcx.simulate_keystrokes("a");
        assert!(view.read_with(vcx, |v, _| v.sent.is_empty()), "typed while unfocused");
        vcx.update(|window, cx| window.focus(&view.focus_handle(cx), cx));
        // alt-e->é: macOS composes é for ⌥E; with Option as Meta off, that's what is sent.
        vcx.simulate_keystrokes("l s enter ctrl-c up cmd-b alt-e->é");
        assert_eq!(view.read_with(vcx, |v, _| v.sent.clone()), "ls\r\x03\x1b[Aé".as_bytes().to_vec());
        // Application cursor mode, as vim and less ask for it.
        view.update(vcx, |v, _| {
            v.lock().feed(b"\x1b[?1h");
            v.sent.clear();
        });
        vcx.simulate_keystrokes("down");
        assert_eq!(view.read_with(vcx, |v, _| v.sent.clone()), b"\x1bOB".to_vec());
        // The produced character wins over the key's name (other layouts, synthetic input).
        view.update(vcx, |v, _| v.sent.clear());
        vcx.simulate_keystrokes("a->ü space");
        assert_eq!(view.read_with(vcx, |v, _| v.sent.clone()), "ü ".as_bytes().to_vec());
    }
}
