//! The editor card: tabs, breadcrumb, the find bar and the code view over [`Buffer`].

pub mod bench;
pub mod diff;
pub mod find;
pub mod git;
mod intel;
pub mod session;
mod symbols;

pub use intel::kind_mark;

use std::cell::Cell;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

use gpui::{
    App, Bounds, ClipboardItem, Context, ElementInputHandler, EntityInputHandler, EventEmitter, FocusHandle, Focusable, FontWeight,
    HighlightStyle, MouseButton, MouseDownEvent, MouseMoveEvent, Pixels, ScrollStrategy, SharedString, StyledText,
    UTF16Selection, UniformListScrollHandle, Window, actions, canvas, div, font, prelude::*, px,
    uniform_list,
};
use tree_sitter::Tree;

use crate::buffer::Buffer;
use crate::debugger::Mark;
use crate::highlight::{Highlighter, Kind, Lang};
use crate::icons::icon;
use crate::theme::{MONO_FONT, Palette, Theme};
use crate::xmlcomplete::{self, Completion, Intel};

actions!(
    editor,
    [
        Backspace, Delete, Newline, Indent, Left, Right, Up, Down, SelectLeft, SelectRight, SelectUp, SelectDown, Home,
        End, SelectHome, SelectEnd, SelectAll, Save, Copy, Cut, Paste, Cancel, Undo, Redo, SelectNext, AddCursorAbove,
        AddCursorBelow, Find, FindNext, FindPrevious, Complete, GoToDefinition, GoToSymbol, GoToSymbolInFile
    ]
);

pub fn bindings() -> Vec<gpui::KeyBinding> {
    use gpui::KeyBinding as K;
    // Editing keys stay out of the find bar's fields, which sit inside the editor.
    let c = Some("Editor && !LineInput");
    let any = Some("Editor");
    vec![
        K::new("cmd-f", Find, any),
        K::new("cmd-g", FindNext, any),
        K::new("cmd-shift-g", FindPrevious, any),
        K::new("cmd-d", SelectNext, c),
        K::new("alt-shift-up", AddCursorAbove, c),
        K::new("alt-shift-down", AddCursorBelow, c),
        K::new("alt-shift-left", SelectLeft, c),
        K::new("alt-shift-right", SelectRight, c),
        K::new("backspace", Backspace, c),
        K::new("delete", Delete, c),
        K::new("enter", Newline, c),
        K::new("tab", Indent, c),
        K::new("left", Left, c),
        K::new("right", Right, c),
        K::new("up", Up, c),
        K::new("down", Down, c),
        K::new("shift-left", SelectLeft, c),
        K::new("shift-right", SelectRight, c),
        K::new("shift-up", SelectUp, c),
        K::new("shift-down", SelectDown, c),
        K::new("home", Home, c),
        K::new("end", End, c),
        K::new("cmd-left", Home, c),
        K::new("cmd-right", End, c),
        K::new("shift-home", SelectHome, c),
        K::new("shift-end", SelectEnd, c),
        K::new("cmd-shift-left", SelectHome, c),
        K::new("cmd-shift-right", SelectEnd, c),
        K::new("cmd-a", SelectAll, c),
        K::new("cmd-s", Save, c),
        K::new("cmd-c", Copy, c),
        K::new("cmd-x", Cut, c),
        K::new("cmd-v", Paste, c),
        K::new("cmd-z", Undo, c),
        K::new("cmd-shift-z", Redo, c),
        K::new("escape", Cancel, c),
        K::new("ctrl-space", Complete, c),
        K::new("f12", GoToDefinition, c),
        // The symbol picker's field: Up and Down move its selection.
        K::new("up", Up, Some("SymbolPicker")),
        K::new("down", Down, Some("SymbolPicker")),
    ]
}

const LINE_H: f32 = 23.;
const GUTTER: f32 = 40. + 18.;
/// Files larger than this open without highlighting.
const HIGHLIGHT_MAX: usize = 1 << 20;

/// Spec "Limits": a file with a longer line opens in large-file mode, without highlighting.
const LONG_LINE: usize = 64 << 10;

struct Tab {
    buf: Buffer,
    lang: Option<Lang>,
    tree: Option<Tree>,
    /// First visible line, kept while another tab is showing.
    top: usize,
}

impl Tab {
    // ponytail: checked at open only, and it turns off highlighting alone (the language server
    // still attaches); recheck on paste and gate `Lsp::want` if long lines arrive by editing.
    fn new(buf: Buffer) -> Self {
        let long = buf.rope.lines().any(|l| l.len_bytes() > LONG_LINE);
        let lang = Lang::for_path(&buf.path).filter(|_| !long);
        Self { buf, lang, tree: None, top: 0 }
    }
}

pub struct Editor {
    tabs: Vec<Tab>,
    active: usize,
    hl: Highlighter,
    focus: FocusHandle,
    scroll: UniformListScrollHandle,
    /// Top-left of the code list, from the last paint.
    origin: Rc<Cell<gpui::Point<Pixels>>>,
    char_w: Option<Pixels>,
    marked: Option<Range<usize>>,
    dragging: bool,
    /// Where an ⌥-drag (column selection) started: line, column.
    column: Option<(usize, usize)>,
    find: Option<find::FindBar>,
    root: PathBuf,
    /// A build error to show inline: (file, 0-based line, message).
    pub error: Option<(PathBuf, usize, String)>,
    pub note: Option<String>,
    /// Information beside the breadcrumb, in grey (a library symbol, no definition found).
    pub hint: Option<String>,
    /// Schema and resources for XML completion, once loaded.
    pub xml: Option<Arc<Intel>>,
    /// The open completion popup and its selected row.
    completion: Option<(Completion, usize)>,
    /// Breakpoint dots: file, 0-based line, mark.
    pub breakpoints: Vec<(PathBuf, usize, Mark)>,
    /// Where the debugger is paused: file, 0-based line.
    pub exec: Option<(PathBuf, usize)>,
    /// Language servers for .kt and .java tabs, once the project's services are up.
    pub lsp: Option<crate::lsp::Lsp>,
    /// The symbol index child (settings.json `index_enabled`), once the project's services are up.
    pub index: Option<crate::index::Index>,
    /// Index requests in flight.
    index_reqs: Vec<intel::IndexReq>,
    /// The last LSP completion reply, which the popup narrows as the prefix grows.
    lsp_items: Vec<xmlcomplete::Item>,
    /// `lsp_items` came from the index: badged, and asked again on every keystroke (it matches
    /// camel humps, which the prefix filter would drop).
    from_index: bool,
    /// ⇧⌘O / ⌘T.
    picker: Option<symbols::Picker>,
    /// Typing asks for completion once this passes.
    complete_due: Option<Instant>,
    /// Where the mouse rests (line, col) and since when, for hover.
    rest: Option<(usize, usize, Instant)>,
    /// The hover popup: file, line, col, text.
    hover: Option<(PathBuf, usize, usize, String)>,
    /// A proposed change (MCP show_diff) or a Source Control diff, shown read-only in place of
    /// the code until Esc.
    diff: Option<diff::DiffView>,
    /// Git change markers for one file (the active one, from the last status poll).
    pub git_hunks: Option<(PathBuf, Vec<kiln_git::Hunk>)>,
    /// Drops the hover when the editor loses the keyboard (the find bar included).
    blur: Option<gpui::Subscription>,
    /// The `java.*` and `javax.*` classes in the project's android.jar, read once on a thread:
    /// kotlin-lsp's own JDK has more (javax.print, javax.security.auth.callback…).
    android_java: Arc<std::sync::OnceLock<std::collections::HashSet<String>>>,
    /// From settings.json.
    font_size: f32,
    tab_width: usize,
}

/// Emitted after a file is written.
pub struct Saved(pub PathBuf);

/// A click in the gutter (line numbers and the marker column): file, 0-based line.
pub struct GutterClick(pub PathBuf, pub usize);

impl EventEmitter<Saved> for Editor {}
impl EventEmitter<GutterClick> for Editor {}

impl Editor {
    pub fn new(root: PathBuf, cx: &mut Context<Self>) -> Self {
        let android_java = Arc::new(std::sync::OnceLock::new());
        let (set, at) = (android_java.clone(), root.clone());
        std::thread::spawn(move || set.set(kiln_index::project::android_java_classes(&at)));
        Self {
            android_java,
            tabs: Vec::new(),
            active: 0,
            hl: Highlighter::new(),
            focus: cx.focus_handle(),
            scroll: UniformListScrollHandle::new(),
            origin: Rc::default(),
            char_w: None,
            marked: None,
            dragging: false,
            column: None,
            find: None,
            root,
            error: None,
            note: None,
            hint: None,
            xml: None,
            completion: None,
            breakpoints: Vec::new(),
            exec: None,
            lsp: None,
            index: None,
            index_reqs: Vec::new(),
            lsp_items: Vec::new(),
            from_index: false,
            picker: None,
            complete_due: None,
            rest: None,
            hover: None,
            diff: None,
            git_hunks: None,
            blur: None,
            font_size: 13.,
            tab_width: 4,
        }
    }

    pub fn active_path(&self) -> Option<&Path> {
        self.tabs.get(self.active).map(|t| t.buf.path.as_path())
    }

    pub fn active_is_xml(&self) -> bool {
        self.tabs.get(self.active).is_some_and(|t| t.lang == Some(Lang::Xml))
    }

    /// Cursor position, 0-based line and column.
    pub fn line_col(&self) -> Option<(usize, usize)> {
        self.buf().map(Buffer::line_col)
    }

    /// The open completion popup (`--complete` and tests).
    pub fn shown_completion(&self) -> Option<&Completion> {
        self.completion.as_ref().map(|(c, _)| c)
    }

    /// The popup's choices for the cursor (`--complete` and tests).
    pub fn completions(&self) -> Option<Completion> {
        let b = self.buf()?;
        xmlcomplete::at(&b.rope.slice(..b.cursor).to_string(), self.xml.as_deref()?)
    }

    /// The primary selection's text, if any.
    pub fn selected_text(&self) -> Option<String> {
        let b = self.buf()?;
        b.selection().map(|r| b.rope.slice(r).to_string())
    }

    /// Any tab with unsaved edits (Git refuses a branch switch then).
    pub fn has_unsaved(&self) -> bool {
        self.tabs.iter().any(|t| t.buf.dirty)
    }

    /// Open (or switch to) `path`, with the cursor at `(line, col)` (0-based) if given.
    pub fn open(&mut self, path: &Path, pos: Option<(usize, usize)>, window: &mut Window, cx: &mut Context<Self>) {
        let ix = match self.tabs.iter().position(|t| t.buf.path == path) {
            Some(ix) => ix,
            None => match Buffer::open(path) {
                Ok(buf) => {
                    let mut tab = Tab::new(buf);
                    reparse(&mut self.hl, &mut tab);
                    self.tabs.push(tab);
                    self.tabs.len() - 1
                }
                Err(e) => {
                    self.note = Some(format!("Can't open {}: {e}", path.display()));
                    cx.notify();
                    return;
                }
            },
        };
        self.activate(ix);
        self.marked = None;
        self.completion = None;
        self.hover = None;
        self.diff = None;
        // An open by the user attaches the file's language server (starting it if need be).
        if let Some(l) = &mut self.lsp {
            l.want(path);
        }
        if let Some((line, col)) = pos {
            self.tabs[ix].buf.collapse();
            self.tabs[ix].buf.set_cursor(line, col, false);
            self.scroll.scroll_to_item(line, ScrollStrategy::Center);
        }
        window.focus(&self.focus, cx);
        cx.notify();
    }

    /// Lines in the active tab.
    pub fn line_count(&self) -> usize {
        self.buf().map_or(0, |b| b.rope.len_lines())
    }

    /// Show `line` at the top (the windowed editor bench); the cursor stays.
    pub fn scroll_to(&mut self, line: usize, cx: &mut Context<Self>) {
        self.scroll.scroll_to_item(line, ScrollStrategy::Top);
        cx.notify();
    }

    fn close(&mut self, ix: usize, cx: &mut Context<Self>) {
        if self.tabs[ix].buf.dirty {
            self.note = Some(format!("{} has unsaved changes: save it first (⌘S)", self.tabs[ix].buf.name()));
        } else {
            self.tabs.remove(ix);
            self.active = self.active.min(self.tabs.len().saturating_sub(1));
        }
        cx.notify();
    }

    /// Run `f` at every cursor of the active buffer as one undo step, then reparse if the text
    /// changed and keep the cursor visible.
    fn edit(&mut self, cx: &mut Context<Self>, f: impl FnMut(&mut Buffer)) {
        self.edit_as(false, cx, f)
    }

    /// As `edit`, for text the user typed (the input handler, Backspace): only typing opens or
    /// narrows completion. Commands (Replace All, paste, accept, restore) close it.
    fn typed(&mut self, cx: &mut Context<Self>, f: impl FnMut(&mut Buffer)) {
        self.edit_as(true, cx, f)
    }

    fn edit_as(&mut self, typed: bool, cx: &mut Context<Self>, f: impl FnMut(&mut Buffer)) {
        let Some(tab) = self.tabs.get_mut(self.active) else { return };
        let changed = tab.buf.command(Instant::now(), f);
        if changed {
            reparse(&mut self.hl, tab);
        }
        self.scroll.scroll_to_item(tab.buf.line_col().0, ScrollStrategy::Nearest);
        self.note = None;
        self.hint = None;
        // Typing in XML opens or narrows the popup; moving the cursor closes it.
        self.completion = if typed && changed && self.active_is_xml() { self.completions().map(|c| (c, 0)) } else { None };
        if typed && changed {
            self.lsp_typed();
        } else if changed {
            self.complete_due = None;
            self.lsp_items.clear();
        }
        cx.notify();
    }

    /// Tab or Enter with the popup open: replace the typed prefix with the selected item. An
    /// attribute name lands with the cursor between its quotes.
    fn accept(&mut self, cx: &mut Context<Self>) {
        let Some((c, sel)) = self.completion.take() else { return };
        let Some(item) = c.items.get(sel).cloned() else { return };
        // In XML an accepted attribute name chains into its values' popup, as typing would.
        let chain = self.active_is_xml();
        self.edit_as(chain, cx, |b| {
            b.replace(b.cursor - c.replace.min(b.cursor)..b.cursor, &item.insert);
            if item.insert.ends_with("\"\"") {
                b.left(false);
            }
        });
    }

    /// Edit › Undo and Redo (⌘Z, ⇧⌘Z).
    fn history(&mut self, redo: bool, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get_mut(self.active) else { return };
        if tab.buf.undo(redo) {
            reparse(&mut self.hl, tab);
            self.scroll.scroll_to_item(tab.buf.line_col().0, ScrollStrategy::Nearest);
            self.marked = None;
            self.completion = None;
            cx.notify();
        }
    }

    /// Change the cursors without editing (⌘D, ⌥⇧↑/↓, ⌥-drag), keeping the primary visible.
    fn cursors(&mut self, cx: &mut Context<Self>, f: impl FnOnce(&mut Buffer)) {
        let Some(tab) = self.tabs.get_mut(self.active) else { return };
        f(&mut tab.buf);
        self.scroll.scroll_to_item(tab.buf.line_col().0, ScrollStrategy::Nearest);
        self.completion = None;
        cx.notify();
    }

    /// Esc: close the completion popup, else the find bar, else drop the extra cursors.
    fn cancel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.complete_due = None;
        if self.completion.take().is_none() && self.hover.take().is_none() && self.diff.take().is_none() {
            if self.find.as_ref().is_some_and(|f| f.open) {
                self.close_find(window, cx);
            } else if let Some(t) = self.tabs.get_mut(self.active) {
                t.buf.collapse();
            }
        }
        cx.notify();
    }

    fn move_selection(&mut self, down: bool, cx: &mut Context<Self>) -> bool {
        let Some((c, sel)) = &mut self.completion else { return false };
        let n = c.items.len();
        *sel = if down { (*sel + 1) % n } else { (*sel + n - 1) % n };
        cx.notify();
        true
    }

    /// Save every changed tab (before a build).
    pub fn save_all(&mut self, cx: &mut Context<Self>) {
        let mut saved = Vec::new();
        for t in self.tabs.iter_mut().filter(|t| t.buf.dirty) {
            match t.buf.save() {
                Ok(()) => saved.push(t.buf.path.clone()),
                Err(e) => self.note = Some(format!("Save failed: {e}")),
            }
        }
        for p in saved {
            self.lsp_saved(&p);
            cx.emit(Saved(p));
        }
    }

    fn collapse(&mut self) {
        if let Some(t) = self.tabs.get_mut(self.active) {
            t.buf.collapse();
        }
    }

    fn buf(&self) -> Option<&Buffer> {
        self.tabs.get(self.active).map(|t| &t.buf)
    }

    fn save(&mut self, _: &Save, _: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get_mut(self.active) else { return };
        self.note = match tab.buf.save() {
            Ok(()) => {
                let path = tab.buf.path.clone();
                eprintln!("kiln-app: saved {}", path.display());
                self.lsp_saved(&path);
                cx.emit(Saved(path));
                None
            }
            Err(e) => Some(format!("Save failed: {e}")),
        };
        cx.notify();
    }

    /// Every selection's text, in document order, one per line.
    fn copy(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<Self>) {
        let Some(b) = self.buf() else { return };
        let mut sels: Vec<_> = b.sels().into_iter().filter(|(a, c)| a != c).map(|(a, c)| a.min(c)..a.max(c)).collect();
        sels.sort_by_key(|r| r.start);
        if !sels.is_empty() {
            let parts: Vec<String> = sels.into_iter().map(|r| b.rope.slice(r).to_string()).collect();
            cx.write_to_clipboard(ClipboardItem::new_string(parts.join("\n")));
        }
    }

    fn cut(&mut self, _: &Cut, window: &mut Window, cx: &mut Context<Self>) {
        self.copy(&Copy, window, cx);
        self.edit(cx, |b| {
            if b.selection().is_some() {
                b.insert("")
            }
        });
    }

    fn paste(&mut self, _: &Paste, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = cx.read_from_clipboard().and_then(|i| i.text()) {
            self.edit(cx, |b| b.insert(&text));
        }
    }

    fn row_col(&self, ix: usize, x: Pixels) -> (usize, usize) {
        let cw = self.char_w.unwrap_or(px(7.8));
        let col = ((x - self.origin.get().x - px(self.gutter_w())) / cw).round().max(0.) as usize;
        (ix, col)
    }

    fn mouse_down(&mut self, ix: usize, e: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus, cx);
        let (line, col) = self.row_col(ix, e.position.x);
        // A double-click selects the word; dragging after it would shrink that back.
        let word = e.click_count == 2;
        self.dragging = !word;
        self.marked = None;
        // ⌥-click starts a column selection.
        self.column = e.modifiers.alt.then_some((line, col));
        self.collapse();
        self.edit(cx, |b| {
            b.set_cursor(line, col, e.modifiers.shift);
            if word {
                b.select_word();
            }
        });
        if e.modifiers.platform {
            self.definition(cx);
        }
    }

    fn mouse_move(&mut self, ix: usize, e: &MouseMoveEvent, cx: &mut Context<Self>) {
        let (line, col) = self.row_col(ix, e.position.x);
        let had = self.hover.is_some();
        self.mouse_rest(line, col.saturating_sub(1), e.modifiers.platform);
        if had && self.hover.is_none() {
            cx.notify();
        }
        if !self.dragging || e.pressed_button != Some(MouseButton::Left) {
            self.dragging = false;
            return;
        }
        let (line, col) = self.row_col(ix, e.position.x);
        match self.column {
            Some(from) => self.cursors(cx, |b| b.column_select(from, (line, col))),
            None => self.edit(cx, |b| b.set_cursor(line, col, true)),
        }
    }

    fn rows(&mut self, range: Range<usize>, window: &mut Window, cx: &mut Context<Self>) -> Vec<gpui::AnyElement> {
        let p = cx.global::<Theme>().0;
        let focused = self.focus.is_focused(window);
        let (fs, lh, num_w) = (self.font_size, self.line_h(), self.line_number_w());
        let sel_color = p.selection(window.is_window_active());
        let cw = *self.char_w.get_or_insert_with(|| {
            let ts = window.text_system();
            ts.advance(ts.resolve_font(&font(MONO_FONT)), px(fs), 'm').map(|s| s.width).unwrap_or(px(7.8))
        });
        let Some(tab) = self.tabs.get(self.active) else { return vec![] };
        let b = &tab.buf;
        let (cur_line, cur_col) = b.line_col();
        let matches = self.find.as_ref().filter(|f| f.open).map(|f| f.matches.as_slice()).unwrap_or_default();
        let lines = b.rope.len_lines();
        let range = range.start.min(lines)..range.end.min(lines);
        let bytes = b.rope.line_to_byte(range.start)..b.rope.line_to_byte(range.end);
        let spans = match (tab.lang, &tab.tree) {
            (Some(lang), Some(t)) => self.hl.spans(lang, t, &b.rope, bytes),
            _ => Vec::new(),
        };
        let err = self.error.as_ref().filter(|(f, _, _)| *f == b.path);
        let exec = self.exec.as_ref().filter(|(f, _)| *f == b.path).map(|(_, l)| *l);
        // ponytail: markers compare the saved file with HEAD, so they're hidden while the buffer is
        // dirty rather than drawn on stale lines; diff the buffer against the HEAD blob to keep them live.
        let hunks = self.git_hunks.as_ref().filter(|(f, _)| *f == b.path && !b.dirty).map(|(_, h)| h.as_slice()).unwrap_or_default();
        let mut si = 0;
        let entity = cx.entity();
        range
            .map(|ix| {
                let start_byte = b.rope.line_to_byte(ix);
                let text = b.line_text(ix);
                let end_byte = start_byte + text.len();
                let mut hl = Vec::new();
                while si < spans.len() && spans[si].0.start < end_byte {
                    let (r, k) = &spans[si];
                    let (s, e) = (r.start.max(start_byte) - start_byte, r.end.min(end_byte).saturating_sub(start_byte));
                    if s < e {
                        hl.push((s..e, HighlightStyle { color: Some(kind_color(&p, *k)), ..Default::default() }));
                    }
                    if r.end > end_byte {
                        break; // continues on the next line
                    }
                    si += 1;
                }
                let current = ix == cur_line;
                let err_here = err.filter(|(_, l, _)| *l == ix);
                let line_start = b.rope.line_to_char(ix);
                let found = find::spans_on_line(matches, line_start, line_start + text.chars().count());
                let (sel_cols, carets) = b.marks_on_line(ix);
                let squiggles = self.squiggles(&p, ix, &text);
                let hover = self.hover_on(ix, cw);
                let band = |(s, e): (usize, usize), color| {
                    div().absolute().top(px(2.)).left(cw * s as f32).w(cw * (e - s) as f32).h(px(lh - 4.)).bg(color)
                };
                let exec_here = exec == Some(ix);
                let marker_color = if err_here.is_some() { p.err } else if exec_here { p.accent } else { p.ok };
                let bp = self.breakpoints.iter().find(|(f, l, _)| *f == b.path && *l == ix).map(|(_, _, m)| *m);
                let change = git::mark_at(hunks, ix, lines);
                let ent = entity.clone();
                let ent2 = entity.clone();
                let ent3 = entity.clone();
                let path = b.path.clone();
                div()
                    .id(ix)
                    .when(current, |d| d.debug_selector(|| "cursor-line".into()))
                    .h(px(lh))
                    .w_full()
                    .flex()
                    .items_center()
                    .when(err_here.is_some(), |d| d.bg(p.err_tint))
                    .when(exec_here && err_here.is_none(), |d| d.bg(p.accent_tint))
                    .when(current && err_here.is_none() && !exec_here, |d| d.bg(p.cur))
                    .on_mouse_down(MouseButton::Left, move |e, w, cx| ent.update(cx, |ed, cx| ed.mouse_down(ix, e, w, cx)))
                    .on_mouse_move(move |e, _, cx| ent2.update(cx, |ed, cx| ed.mouse_move(ix, e, cx)))
                    .child(
                        // The gutter toggles a breakpoint instead of moving the cursor.
                        div()
                            .relative()
                            .flex()
                            .flex_none()
                            .h_full()
                            .items_center()
                            .cursor_pointer()
                            .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                cx.stop_propagation();
                                ent3.update(cx, |_, cx| cx.emit(GutterClick(path.clone(), ix)));
                            })
                            .child(
                                div()
                                    .w(px(num_w))
                                    .flex_none()
                                    .text_right()
                                    .text_color(if current { p.text } else { p.gutter })
                                    .child(SharedString::from((ix + 1).to_string())),
                            )
                            .child(div().w(px(18.)).flex_none().flex().justify_center().map(|d| match bp {
                                Some(m) => d.child(crate::workspace::breakpoint_dot(m, &p)),
                                None if err_here.is_some() || exec_here => {
                                    d.child(div().w(px(3.)).h(px(lh - 4.)).rounded(px(2.)).bg(marker_color))
                                }
                                None => d,
                            }))
                            .when_some(change, |d, c| d.child(git::marker(c, &p, lh))),
                    )
                    .child(
                        div()
                            .relative()
                            .flex_1()
                            .h_full()
                            .flex()
                            .items_center()
                            .whitespace_nowrap()
                            .text_color(p.text)
                            .children(found.into_iter().map(|s| band(s, p.warn_tint)))
                            .children(sel_cols.into_iter().map(|s| band(s, sel_color)))
                            .children(squiggles.into_iter().map(|((s, e), color)| {
                                div().absolute().top(px(lh - 5.)).left(cw * s as f32).w(cw * (e - s) as f32).h(px(2.)).bg(color)
                            }))
                            .child(StyledText::new(text).with_highlights(hl))
                            .when_some(err_here, |d, (_, _, msg)| {
                                d.child(
                                    div()
                                        .ml(px(24.))
                                        .flex()
                                        .items_center()
                                        .gap(px(6.))
                                        .font_family(crate::theme::UI_FONT)
                                        .text_size(px(12.))
                                        .text_color(p.err)
                                        .child(icon("xcircle", 13., p.err))
                                        .child(msg.clone()),
                                )
                            })
                            .when(focused, |d| {
                                d.children(carets.into_iter().map(|c| {
                                    div().absolute().top(px(2.)).left(cw * c as f32).w(px(2.)).h(px(lh - 4.)).bg(p.accent)
                                }))
                            })
                            .when_some(self.completion.as_ref().filter(|_| current), |d, (c, sel)| {
                                d.child(popup(&p, c, *sel, cw * cur_col.saturating_sub(c.replace) as f32, lh, self.from_index && !self.active_is_xml()))
                            })
                            .when_some(hover.filter(|_| self.completion.is_none()), |d, (t, x)| d.child(intel::hover_popup(&p, &t, x, lh))),
                    )
                    .into_any_element()
            })
            .collect()
    }

    fn breadcrumb(&self) -> String {
        let Some(tab) = self.tabs.get(self.active) else { return String::new() };
        let project = self.root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let mut parts = vec![project];
        if let Ok(rel) = tab.buf.path.strip_prefix(&self.root)
            && rel.components().count() > 1
            && let Some(first) = rel.components().next()
        {
            parts.push(first.as_os_str().to_string_lossy().into_owned());
        }
        parts.push(tab.buf.name());
        if let Some(tree) = &tab.tree {
            let byte = tab.buf.rope.char_to_byte(tab.buf.cursor);
            parts.extend(Highlighter::scope_at(tree, &tab.buf.rope, byte));
        }
        parts.join(" › ")
    }
}

/// Ten rows of the completion list around the selection, under the cursor's line (above it
/// when there's no room): a kind marker, the label, then its signature or type, muted.
/// `badge`: the items came from the symbol index.
fn popup(p: &Palette, c: &Completion, sel: usize, x: Pixels, line_h: f32, badge: bool) -> impl IntoElement {
    const ROWS: usize = 10;
    let first = sel.saturating_sub(ROWS - 1);
    let list = div()
        .min_w(px(220.))
        .max_w(px(640.))
        .py(px(4.))
        .flex()
        .flex_col()
        .bg(p.glass)
        .border_1()
        .border_color(p.hair)
        .rounded(px(8.))
        .shadow(p.shadow())
        .children(c.items.iter().enumerate().skip(first).take(ROWS).map(|(ix, it)| {
            let on = ix == sel;
            div()
                .h(px(line_h + 4.))
                .px(px(8.))
                .flex()
                .items_center()
                .gap(px(6.))
                .whitespace_nowrap()
                .text_color(if on { p.on_accent } else { p.text })
                .when(on, |d| d.bg(p.accent))
                .when(!it.kind.is_empty(), |d| {
                    d.child(
                        div()
                            .size(px(line_h - 2.))
                            .flex_none()
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(3.))
                            .text_size(px((line_h - 6.).max(8.)))
                            .bg(if on { p.on_accent.opacity(0.25) } else { p.ctl })
                            .child(it.kind),
                    )
                })
                .child(it.label.clone())
                .when(!it.detail.is_empty(), |d| d.child(div().text_color(if on { p.on_accent } else { p.muted }).child(intel::clip(&it.detail, 70))))
        }))
        .when(badge, |d| d.child(div().px(px(8.)).text_size(px(10.)).text_color(p.muted).child("index")));
    intel::line_popup("completion-popup", x, line_h, list)
}

/// Bring the tab's tree up to date with its text, reusing the old tree (incremental reparse).
fn reparse(hl: &mut Highlighter, tab: &mut Tab) {
    let edits = tab.buf.take_syntax_edits();
    let old = tab.tree.take().map(|mut t| {
        edits.iter().for_each(|e| t.edit(e));
        t
    });
    tab.tree = tab
        .lang
        .filter(|_| tab.buf.rope.len_bytes() <= HIGHLIGHT_MAX)
        .and_then(|lang| hl.parse(lang, &tab.buf.rope, old.as_ref()));
}

fn kind_color(p: &Palette, k: Kind) -> gpui::Hsla {
    match k {
        Kind::Kw => p.kw,
        Kind::Str => p.str_,
        Kind::Ty => p.ty,
        Kind::Fn => p.fn_,
        Kind::Comment => p.comment,
        Kind::Num => p.num,
        Kind::Const => p.cnst,
        Kind::Var => p.var_,
    }
}

impl Focusable for Editor {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for Editor {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.blur.is_none() {
            self.blur = Some(cx.on_blur(&self.focus, window, |ed, _, cx| ed.drop_hover(cx)));
        }
        let p = cx.global::<Theme>().0;
        self.refresh_find(cx);
        let tabs = self.tabs.iter().enumerate().map(|(ix, t)| {
            let on = ix == self.active;
            div()
                .id(("tab", ix))
                .h(px(28.))
                .px(px(10.))
                .flex()
                .items_center()
                .gap(px(8.))
                .rounded(px(8.))
                .text_size(px(13.))
                .when(on, |d| d.bg(p.ctl).font_weight(FontWeight::SEMIBOLD))
                .when(!on, |d| d.text_color(p.muted).hover(|s| s.bg(p.hov)))
                .on_click(cx.listener(move |ed, _, w, cx| {
                    ed.activate(ix);
                    ed.marked = None;
                    w.focus(&ed.focus, cx);
                    cx.notify();
                }))
                .child(icon("files", 14., if on { p.accent } else { p.muted }))
                .child(t.buf.name())
                .when(t.buf.dirty, |d| d.child(div().size(px(7.)).rounded_full().bg(p.muted)))
                .when(on && !t.buf.dirty, |d| {
                    d.child(
                        div()
                            .id(("close", ix))
                            .flex()
                            .on_click(cx.listener(move |ed, _, _, cx| {
                                cx.stop_propagation();
                                ed.close(ix, cx);
                            }))
                            .child(icon("x", 12., p.muted)),
                    )
                })
        });
        let lines = self.buf().map(|b| b.rope.len_lines()).unwrap_or(0);
        let crumb = self.diff_title().unwrap_or_else(|| self.breadcrumb());
        let note = self.note.clone();
        let hint = self.hint.clone();
        let origin = self.origin.clone();
        let entity = cx.entity();
        let focus = self.focus.clone();
        div()
            .flex_1()
            .min_h(px(0.))
            .flex()
            .flex_col()
            .overflow_hidden()
            .bg(p.editor)
            .border_1()
            .border_color(p.hair)
            .rounded(px(14.))
            .track_focus(&self.focus)
            .key_context("Editor")
            .on_action(cx.listener(|ed, _: &Backspace, _, cx| ed.typed(cx, Buffer::backspace)))
            .on_action(cx.listener(|ed, _: &Delete, _, cx| ed.edit(cx, Buffer::delete)))
            .on_action(cx.listener(|ed, _: &Newline, _, cx| {
                if ed.completion.is_some() {
                    ed.accept(cx)
                } else {
                    ed.edit(cx, Buffer::newline)
                }
            }))
            .on_action(cx.listener(|ed, _: &Indent, _, cx| {
                if ed.completion.is_some() {
                    ed.accept(cx)
                } else {
                    let indent = " ".repeat(ed.tab_width);
                    ed.edit(cx, |b| b.insert(&indent))
                }
            }))
            .on_action(cx.listener(|ed, _: &Cancel, w, cx| ed.cancel(w, cx)))
            .on_action(cx.listener(|ed, _: &Complete, _, cx| ed.complete_now(cx)))
            .on_action(cx.listener(|ed, _: &GoToDefinition, _, cx| ed.definition(cx)))
            .on_action(cx.listener(|ed, _: &SelectNext, _, cx| ed.cursors(cx, Buffer::select_next)))
            .on_action(cx.listener(|ed, _: &AddCursorAbove, _, cx| ed.cursors(cx, |b| b.add_vertical(false))))
            .on_action(cx.listener(|ed, _: &AddCursorBelow, _, cx| ed.cursors(cx, |b| b.add_vertical(true))))
            .on_action(cx.listener(|ed, _: &Find, w, cx| ed.open_find(w, cx)))
            .on_action(cx.listener(|ed, _: &FindNext, _, cx| ed.find_step(false, cx)))
            .on_action(cx.listener(|ed, _: &FindPrevious, _, cx| ed.find_step(true, cx)))
            .on_action(cx.listener(|ed, _: &Left, _, cx| ed.edit(cx, |b| b.left(false))))
            .on_action(cx.listener(|ed, _: &Right, _, cx| ed.edit(cx, |b| b.right(false))))
            .on_action(cx.listener(|ed, _: &Up, _, cx| {
                if !ed.picker_move(false, cx) && !ed.move_selection(false, cx) {
                    ed.edit(cx, |b| b.vertical(false, false))
                }
            }))
            .on_action(cx.listener(|ed, _: &Down, _, cx| {
                if !ed.picker_move(true, cx) && !ed.move_selection(true, cx) {
                    ed.edit(cx, |b| b.vertical(true, false))
                }
            }))
            .on_action(cx.listener(|ed, _: &SelectLeft, _, cx| ed.edit(cx, |b| b.left(true))))
            .on_action(cx.listener(|ed, _: &SelectRight, _, cx| ed.edit(cx, |b| b.right(true))))
            .on_action(cx.listener(|ed, _: &SelectUp, _, cx| ed.edit(cx, |b| b.vertical(false, true))))
            .on_action(cx.listener(|ed, _: &SelectDown, _, cx| ed.edit(cx, |b| b.vertical(true, true))))
            .on_action(cx.listener(|ed, _: &Home, _, cx| ed.edit(cx, |b| b.home(false))))
            .on_action(cx.listener(|ed, _: &End, _, cx| ed.edit(cx, |b| b.end(false))))
            .on_action(cx.listener(|ed, _: &SelectHome, _, cx| ed.edit(cx, |b| b.home(true))))
            .on_action(cx.listener(|ed, _: &SelectEnd, _, cx| ed.edit(cx, |b| b.end(true))))
            .on_action(cx.listener(|ed, _: &SelectAll, _, cx| ed.edit(cx, Buffer::select_all)))
            .on_action(cx.listener(Self::save))
            .on_action(cx.listener(Self::copy))
            .on_action(cx.listener(Self::cut))
            .on_action(cx.listener(Self::paste))
            .on_action(cx.listener(|ed, _: &Undo, _, cx| ed.history(false, cx)))
            .on_action(cx.listener(|ed, _: &Redo, _, cx| ed.history(true, cx)))
            .on_mouse_up(MouseButton::Left, cx.listener(|ed, _, _, _| ed.dragging = false))
            .child(
                div()
                    .h(px(40.))
                    .flex_none()
                    .px(px(8.))
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .border_b_1()
                    .border_color(p.hair)
                    .children(tabs),
            )
            .child(
                div()
                    .h(px(30.))
                    .flex_none()
                    .px(px(16.))
                    .flex()
                    .items_center()
                    .gap(px(12.))
                    .text_size(px(12.))
                    .text_color(p.muted)
                    .child(crumb)
                    .when_some(hint, |d, n| d.child(n))
                    .when_some(note, |d, n| d.child(div().text_color(p.err).child(n))),
            )
            .children(self.find_bar(&p, cx))
            .children(self.symbol_picker(&p, cx))
            .child(
                div()
                    .id("code")
                    .relative()
                    .flex_1()
                    .min_h(px(0.))
                    // The hover goes when the pointer leaves the code or it scrolls.
                    .on_hover(cx.listener(|ed, inside: &bool, _, cx| {
                        if !inside {
                            ed.drop_hover(cx);
                        }
                    }))
                    .on_scroll(cx.listener(|ed, _, _, cx| ed.drop_hover(cx)))
                    .font_family(MONO_FONT)
                    .text_size(px(self.font_size))
                    .line_height(px(self.line_h()))
                    .cursor_text()
                    .map(|d| match &self.diff {
                        Some(v) => d.child(
                            uniform_list("diff", v.rows.len(), cx.processor(|ed, range, _, cx| ed.diff_rows(range, &cx.global::<Theme>().0)))
                                .py(px(10.))
                                .size_full(),
                        ),
                        None => d.child(
                            uniform_list("code", lines, cx.processor(|ed, range, window, cx| ed.rows(range, window, cx)))
                                .track_scroll(&self.scroll)
                                .py(px(10.))
                                .size_full(),
                        ),
                    })
                    .child(
                        canvas(
                            move |bounds, _, _| origin.set(bounds.origin),
                            move |bounds: Bounds<Pixels>, _, window, cx| {
                                window.handle_input(&focus, ElementInputHandler::new(bounds, entity), cx)
                            },
                        )
                        // Pinned to the top: an absolute child of a block sits after the list.
                        .absolute()
                        .top_0()
                        .left_0()
                        .size_full(),
                    ),
            )
    }
}

impl EntityInputHandler for Editor {
    fn text_for_range(&mut self, r: Range<usize>, actual: &mut Option<Range<usize>>, _: &mut Window, _: &mut Context<Self>) -> Option<String> {
        let b = self.buf()?;
        let r = utf16_to_chars(b, r);
        *actual = Some(chars_to_utf16(b, r.clone()));
        Some(b.rope.slice(r).to_string())
    }

    fn selected_text_range(&mut self, _: bool, _: &mut Window, _: &mut Context<Self>) -> Option<UTF16Selection> {
        let b = self.buf()?;
        let r = b.selection().unwrap_or(b.cursor..b.cursor);
        Some(UTF16Selection { range: chars_to_utf16(b, r), reversed: b.anchor.is_some_and(|a| a > b.cursor) })
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        let b = self.buf()?;
        self.marked.clone().map(|r| chars_to_utf16(b, r))
    }

    fn unmark_text(&mut self, _: &mut Window, _: &mut Context<Self>) {
        self.marked = None;
    }

    fn replace_text_in_range(&mut self, r: Option<Range<usize>>, text: &str, _: &mut Window, cx: &mut Context<Self>) {
        let marked = self.marked.take();
        // Plain typing goes to every cursor.
        if r.is_none() && marked.is_none() {
            return self.typed(cx, |b| b.insert(text));
        }
        // ponytail: IME composition and ranged replacements act on the primary cursor only.
        self.collapse();
        let Some(b) = self.buf() else { return };
        let range = r.map(|r| utf16_to_chars(b, r)).or(marked).or_else(|| b.selection()).unwrap_or(b.cursor..b.cursor);
        self.typed(cx, |b| b.replace(range.clone(), text));
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        r: Option<Range<usize>>,
        text: &str,
        _sel: Option<Range<usize>>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let marked = self.marked.take();
        self.collapse();
        let Some(b) = self.buf() else { return };
        let range = r.map(|r| utf16_to_chars(b, r)).or(marked).or_else(|| b.selection()).unwrap_or(b.cursor..b.cursor);
        let n = text.chars().count();
        self.marked = (n > 0).then(|| range.start..range.start + n);
        self.typed(cx, |b| b.replace(range.clone(), text));
    }

    // ponytail: no IME candidate-window placement; return the cursor's bounds if that matters.
    fn bounds_for_range(&mut self, _: Range<usize>, _: Bounds<Pixels>, _: &mut Window, _: &mut Context<Self>) -> Option<Bounds<Pixels>> {
        None
    }

    fn character_index_for_point(&mut self, _: gpui::Point<Pixels>, _: &mut Window, _: &mut Context<Self>) -> Option<usize> {
        None
    }
}

fn utf16_to_chars(b: &Buffer, r: Range<usize>) -> Range<usize> {
    let max = b.rope.len_utf16_cu();
    b.rope.utf16_cu_to_char(r.start.min(max))..b.rope.utf16_cu_to_char(r.end.min(max))
}

fn chars_to_utf16(b: &Buffer, r: Range<usize>) -> Range<usize> {
    b.rope.char_to_utf16_cu(r.start)..b.rope.char_to_utf16_cu(r.end)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::Palette;
    use gpui::{Entity, Modifiers, point};
    use std::cell::RefCell;

    /// A line over 64 KB opens without highlighting; typing then reparses nothing.
    #[test]
    fn long_line_is_large_file_mode() {
        let path = Path::new("/tmp/L.kt");
        let mut hl = Highlighter::new();
        let mut ok = Tab::new(Buffer::from_str(path, &format!("val s = \"{}\"\n", "a".repeat(LONG_LINE - 20))));
        reparse(&mut hl, &mut ok);
        assert!(ok.lang.is_some() && ok.tree.is_some());
        let mut long = Tab::new(Buffer::from_str(path, &format!("val s = \"{}\"\n", "a".repeat(LONG_LINE))));
        reparse(&mut hl, &mut long);
        assert!(long.lang.is_none() && long.tree.is_none());
    }

    /// Lays the editor out as the workspace does: in a flex column that fills the window.
    struct Host(Entity<Editor>);

    impl Render for Host {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().size_full().flex().flex_col().child(self.0.clone())
        }
    }

    /// A click in the gutter toggles (emits GutterClick) and leaves the cursor; a click in the
    /// code moves it.
    #[gpui::test]
    fn gutter_click_emits_and_keeps_cursor(cx: &mut gpui::TestAppContext) {
        let dir = std::env::temp_dir().join(format!("kiln-app-gutter-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("A.kt");
        std::fs::write(&file, "a\nb\nc\nd\n").unwrap();
        cx.update(|cx| cx.set_global(crate::theme::Theme(Palette::light())));
        let ed = cx.new(|cx| Editor::new(dir.clone(), cx));
        let (_host, cx) = cx.add_window_view(|_, _| Host(ed.clone()));
        ed.update_in(cx, |ed, w, cx| ed.open(&file, None, w, cx));
        let got = Rc::new(RefCell::new(Vec::new()));
        let g = got.clone();
        cx.update(|_, app| app.subscribe(&ed, move |_, e: &GutterClick, _| g.borrow_mut().push((e.0.clone(), e.1))).detach());
        cx.run_until_parked();
        let origin = ed.read_with(cx, |ed, _| ed.origin.get());
        // The list has 10 px of top padding; row 2 (line 3) is centred LINE_H further down each row.
        let row_y = |row: f32| origin.y + px(10. + LINE_H * row + LINE_H / 2.);
        cx.simulate_click(point(origin.x + px(20.), row_y(2.)), Modifiers::default());
        cx.run_until_parked();
        assert_eq!(*got.borrow(), [(file.clone(), 2)]);
        assert_eq!(ed.read_with(cx, |ed, _| ed.line_col()), Some((0, 0)));
        cx.simulate_click(point(origin.x + px(GUTTER + 2.), row_y(1.)), Modifiers::default());
        cx.run_until_parked();
        assert_eq!(got.borrow().len(), 1);
        assert_eq!(ed.read_with(cx, |ed, _| ed.line_col().map(|l| l.0)), Some(1));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Double-click selects the word; ⌘D twice then takes both matches on the next line.
    #[gpui::test]
    fn double_click_then_select_next(cx: &mut gpui::TestAppContext) {
        let dir = std::env::temp_dir().join(format!("kiln-app-dblclick-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("A.kt");
        std::fs::write(&file, "Kiln\nKiln(Kiln)\n").unwrap();
        cx.update(|cx| {
            cx.set_global(crate::theme::Theme(Palette::light()));
            cx.bind_keys(bindings());
        });
        let ed = cx.new(|cx| Editor::new(dir.clone(), cx));
        let (_host, cx) = cx.add_window_view(|_, _| Host(ed.clone()));
        ed.update_in(cx, |ed, w, cx| ed.open(&file, None, w, cx));
        cx.run_until_parked();
        let (origin, cw) = ed.read_with(cx, |ed, _| (ed.origin.get(), ed.char_w.unwrap()));
        let at = point(origin.x + px(GUTTER) + cw * 2., origin.y + px(10. + LINE_H / 2.));
        for click_count in [1, 2] {
            cx.simulate_event(MouseDownEvent { position: at, button: MouseButton::Left, click_count, ..Default::default() });
            cx.simulate_event(gpui::MouseUpEvent { position: at, button: MouseButton::Left, click_count, ..Default::default() });
        }
        assert_eq!(ed.read_with(cx, |ed, _| ed.buf().unwrap().sels()), [(0, 4)]);
        cx.simulate_keystrokes("cmd-d cmd-d");
        assert_eq!(ed.read_with(cx, |ed, _| ed.buf().unwrap().sels()), [(10, 14), (0, 4), (5, 9)]);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
