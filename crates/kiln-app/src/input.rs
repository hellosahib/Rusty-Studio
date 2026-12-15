//! A one-line text field (the Logcat filter box). Typing goes through the platform input
//! handler, so IME and dead keys work.
// ponytail: the caret stays at the end and the only selection is all of it (⌘A); add arrows
// and ranges if fields grow.

use std::ops::Range;

use gpui::{
    App, Bounds, Context, ElementInputHandler, EntityInputHandler, EventEmitter, FocusHandle, Focusable, Pixels, SharedString,
    UTF16Selection, Window, actions, canvas, div, prelude::*, px,
};

use crate::editor::{Paste, SelectAll};
use crate::theme::Theme;

actions!(input, [Erase, Submit, Clear]);

pub fn bindings() -> Vec<gpui::KeyBinding> {
    let c = Some("LineInput");
    vec![
        gpui::KeyBinding::new("backspace", Erase, c),
        gpui::KeyBinding::new("enter", Submit, c),
        gpui::KeyBinding::new("escape", Clear, c),
        gpui::KeyBinding::new("cmd-v", Paste, c),
        gpui::KeyBinding::new("cmd-a", SelectAll, c),
    ]
}

/// Emitted on Enter.
pub struct Submitted(pub String);

/// Emitted on Escape, after the field clears (and emits an empty [`Submitted`]).
pub struct Cancelled;

pub struct LineInput {
    pub text: String,
    /// All of `text` is selected: typing, Erase and Paste replace it.
    all: bool,
    placeholder: SharedString,
    focus: FocusHandle,
}

impl EventEmitter<Submitted> for LineInput {}
impl EventEmitter<Cancelled> for LineInput {}

impl Focusable for LineInput {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl LineInput {
    pub fn new(text: &str, placeholder: &str, cx: &mut Context<Self>) -> Self {
        Self { text: text.into(), all: false, placeholder: SharedString::from(placeholder.to_string()), focus: cx.focus_handle() }
    }

    pub fn set(&mut self, text: &str, cx: &mut Context<Self>) {
        (self.text, self.all) = (text.into(), false);
        cx.notify();
    }

    pub fn select_all(&mut self, cx: &mut Context<Self>) {
        self.all = !self.text.is_empty();
        cx.notify();
    }

    /// Drop the selected text, if all of it is selected.
    fn take_selection(&mut self) -> bool {
        if std::mem::take(&mut self.all) {
            self.text.clear();
            return true;
        }
        false
    }

    fn utf16_len(&self) -> usize {
        self.text.encode_utf16().count()
    }

    /// Byte offset of a UTF-16 offset.
    fn byte(&self, utf16: usize) -> usize {
        let mut n = 0;
        for (i, c) in self.text.char_indices() {
            if n >= utf16 {
                return i;
            }
            n += c.len_utf16();
        }
        self.text.len()
    }
}

impl Render for LineInput {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = cx.global::<Theme>().0;
        let focused = self.focus.is_focused(window);
        let sel = p.selection(window.is_window_active());
        let entity = cx.entity();
        let focus = self.focus.clone();
        let empty = self.text.is_empty();
        div()
            .id("line-input")
            .relative()
            .flex_1()
            .min_w(px(0.))
            .h_full()
            .flex()
            .items_center()
            .overflow_hidden()
            .whitespace_nowrap()
            .track_focus(&self.focus)
            .key_context("LineInput")
            // A click puts the caret back at the end, so a selected term can be extended.
            .on_click(cx.listener(|this, _, window, cx| {
                this.all = false;
                window.focus(&this.focus, cx);
            }))
            .on_action(cx.listener(|this, _: &Erase, _, cx| {
                if !this.take_selection() {
                    this.text.pop();
                }
                cx.notify();
            }))
            // Handled even when empty, so Edit › Select All never reaches the editor around the
            // find bar.
            .on_action(cx.listener(|this, _: &SelectAll, _, cx| this.select_all(cx)))
            .on_action(cx.listener(|this, _: &Clear, _, cx| {
                this.all = false;
                this.text.clear();
                cx.emit(Submitted(String::new()));
                cx.emit(Cancelled);
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &Submit, _, cx| cx.emit(Submitted(this.text.clone()))))
            // Edit › Paste and ⌘V: appended at the caret (the end), on one line.
            .on_action(cx.listener(|this, _: &Paste, _, cx| {
                if let Some(t) = cx.read_from_clipboard().and_then(|i| i.text()) {
                    this.take_selection();
                    this.text.push_str(&t.replace(['\r', '\n'], " "));
                    cx.notify();
                }
            }))
            .child(if empty { div().text_color(p.muted).child(self.placeholder.clone()) } else { div().text_color(p.text).when(self.all && focused, |d| d.bg(sel)).child(self.text.clone()) })
            .when(focused, |d| d.child(div().w(px(1.5)).h(px(14.)).bg(p.accent)))
            .child(
                canvas(|_, _, _| {}, move |bounds: Bounds<Pixels>, _, window, cx| window.handle_input(&focus, ElementInputHandler::new(bounds, entity), cx))
                    .absolute()
                    .size_full(),
            )
    }
}

impl EntityInputHandler for LineInput {
    fn text_for_range(&mut self, r: Range<usize>, actual: &mut Option<Range<usize>>, _: &mut Window, _: &mut Context<Self>) -> Option<String> {
        let (s, e) = (self.byte(r.start), self.byte(r.end));
        *actual = Some(r);
        Some(self.text[s..e].to_string())
    }

    fn selected_text_range(&mut self, _: bool, _: &mut Window, _: &mut Context<Self>) -> Option<UTF16Selection> {
        let end = self.utf16_len();
        Some(UTF16Selection { range: if self.all { 0..end } else { end..end }, reversed: false })
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        None
    }

    fn unmark_text(&mut self, _: &mut Window, _: &mut Context<Self>) {}

    fn replace_text_in_range(&mut self, r: Option<Range<usize>>, text: &str, _: &mut Window, cx: &mut Context<Self>) {
        // One line: Tab and line breaks typed here are dropped.
        let text = &text.replace(['\t', '\r', '\n'], "");
        let end = self.utf16_len();
        let r = r.unwrap_or(if self.all { 0..end } else { end..end });
        self.all = false;
        let (s, e) = (self.byte(r.start), self.byte(r.end));
        self.text.replace_range(s..e, text);
        cx.notify();
    }

    fn replace_and_mark_text_in_range(&mut self, r: Option<Range<usize>>, text: &str, _: Option<Range<usize>>, w: &mut Window, cx: &mut Context<Self>) {
        self.replace_text_in_range(r, text, w, cx);
    }

    fn bounds_for_range(&mut self, _: Range<usize>, _: Bounds<Pixels>, _: &mut Window, _: &mut Context<Self>) -> Option<Bounds<Pixels>> {
        None
    }

    fn character_index_for_point(&mut self, _: gpui::Point<Pixels>, _: &mut Window, _: &mut Context<Self>) -> Option<usize> {
        None
    }
}
