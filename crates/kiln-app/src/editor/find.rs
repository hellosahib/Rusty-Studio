//! Find and replace in the open file: the ⌘F bar (match count, ⌘G / ⇧⌘G, case and regex
//! toggles, Replace and Replace All), and the matcher `--find` and `--edit-script` call.

use std::ops::Range;
use std::path::{Path, PathBuf};

use gpui::{App, Context, Entity, Focusable, ScrollStrategy, SharedString, Subscription, Window, div, prelude::*, px};
use regex::{Regex, RegexBuilder};
use ropey::Rope;

use super::Editor;
use crate::buffer::Buffer;
use crate::icons::icon;
use crate::input::{Cancelled, LineInput, Submitted};
use crate::theme::Palette;

/// Matches kept (and highlighted) per file. Replacing is never capped: Replace All replaces every
/// match.
const MAX: usize = 100_000;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Query {
    pub text: String,
    pub case: bool,
    pub regex: bool,
}

impl Query {
    /// Plain text is escaped, so both modes share one matcher. Err: the pattern's error.
    pub fn compile(&self) -> Result<Regex, String> {
        let pat = if self.regex { self.text.clone() } else { regex::escape(&self.text) };
        RegexBuilder::new(&pat)
            .case_insensitive(!self.case)
            .build()
            .map_err(|e| e.to_string().lines().last().unwrap_or("bad pattern").trim().to_string())
    }
}

/// The non-empty matches as char ranges, each with its replacement when `with` is given
/// (`$1` groups expand in regex mode only).
pub fn matches(rope: &Rope, q: &Query, re: &Regex, with: Option<&str>) -> Vec<(Range<usize>, String)> {
    let text = rope.to_string();
    let (mut b, mut c) = (0, 0);
    let mut out = Vec::new();
    for caps in re.captures_iter(&text) {
        let m = caps.get(0).expect("group 0 always matches");
        if m.is_empty() {
            continue;
        }
        c += text[b..m.start()].chars().count();
        let s = c;
        c += m.as_str().chars().count();
        b = m.end();
        let mut rep = String::new();
        match with {
            Some(w) if q.regex => caps.expand(w, &mut rep),
            Some(w) => rep.push_str(w),
            None => {}
        }
        out.push((s..c, rep));
        if with.is_none() && out.len() == MAX {
            break;
        }
    }
    out
}

/// Apply replacements (sorted, not overlapping) last to first; the caller makes it one step.
pub fn replace(b: &mut Buffer, reps: &[(Range<usize>, String)]) {
    for (r, s) in reps.iter().rev() {
        b.splice(r.clone(), s);
    }
    let n = b.rope.len_chars();
    b.set_sels(&[(b.cursor.min(n), b.cursor.min(n))]);
}

/// `--find <file> <text>`: print each match as `line:col` (1-based) and the text matched.
pub fn print(file: &Path, q: &Query) -> bool {
    let b = match Buffer::open(file) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("kiln-app: {}: {e}", file.display());
            return false;
        }
    };
    let re = match q.compile() {
        Ok(re) => re,
        Err(e) => {
            eprintln!("kiln-app: {e}");
            return false;
        }
    };
    let ms = matches(&b.rope, q, &re, None);
    for (r, _) in &ms {
        let line = b.rope.char_to_line(r.start);
        let col = r.start - b.rope.line_to_char(line);
        println!("{}:{}\t{}", line + 1, col + 1, b.rope.slice(r.clone()));
    }
    eprintln!("kiln-app: {} matches", ms.len());
    true
}

pub struct FindBar {
    pub open: bool,
    query: Entity<LineInput>,
    /// The query text last acted on.
    typed: String,
    with: Entity<LineInput>,
    case: bool,
    regex: bool,
    /// Matches in the active file, highlighted while the bar is open.
    pub matches: Vec<Range<usize>>,
    error: Option<String>,
    /// What `matches` was computed for: file, buffer version, query.
    key: Option<(PathBuf, u64, Query)>,
    _subs: Vec<Subscription>,
}

impl Editor {
    /// ⌘F: open the bar, seeded with a one-line selection, and focus the query field with its
    /// text selected.
    pub(super) fn open_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.find.is_none() {
            let query = cx.new(|cx| LineInput::new("", "Find", cx));
            let with = cx.new(|cx| LineInput::new("", "Replace", cx));
            let subs = vec![
                // On a text change only: selecting the field's text (⌘A, ⌘F) leaves the code alone.
                cx.observe(&query, |ed, q, cx| {
                    let text = &q.read(cx).text;
                    if let Some(bar) = &mut ed.find
                        && bar.typed != *text
                    {
                        bar.typed = text.clone();
                        ed.find_changed(cx);
                    }
                }),
                cx.subscribe(&query, |ed, _, Submitted(_), cx| ed.find_step(false, cx)),
                cx.subscribe_in(&query, window, |ed, _, Cancelled, w, cx| ed.close_find(w, cx)),
                cx.subscribe_in(&with, window, |ed, _, Cancelled, w, cx| ed.close_find(w, cx)),
            ];
            self.find = Some(FindBar { open: false, query, typed: String::new(), with, case: false, regex: false, matches: Vec::new(), error: None, key: None, _subs: subs });
        }
        let seed = self.buf().and_then(|b| b.selection().map(|r| b.rope.slice(r).to_string())).filter(|s| !s.contains('\n'));
        let bar = self.find.as_mut().expect("just made");
        bar.open = true;
        let query = bar.query.clone();
        if let Some(s) = seed {
            query.update(cx, |q, cx| q.set(&s, cx));
        }
        query.update(cx, |q, cx| q.select_all(cx));
        window.focus(&query.focus_handle(cx), cx);
        cx.notify();
    }

    pub(super) fn close_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(bar) = &mut self.find {
            bar.open = false;
        }
        window.focus(&self.focus, cx);
        cx.notify();
    }

    /// Recompute the matches if the file, its text or the query changed.
    pub(super) fn refresh_find(&mut self, cx: &App) {
        let Some(bar) = self.find.as_mut().filter(|b| b.open) else { return };
        let Some(b) = self.tabs.get(self.active).map(|t| &t.buf) else {
            bar.matches.clear();
            return;
        };
        let q = Query { text: bar.query.read(cx).text.clone(), case: bar.case, regex: bar.regex };
        let key = (b.path.clone(), b.version, q.clone());
        if bar.key.as_ref() == Some(&key) {
            return;
        }
        (bar.matches, bar.error) = match q.compile() {
            _ if q.text.is_empty() => (Vec::new(), None),
            Ok(re) => (matches(&b.rope, &q, &re, None).into_iter().map(|m| m.0).collect(), None),
            Err(e) => (Vec::new(), Some(e)),
        };
        bar.key = Some(key);
    }

    /// The query or a toggle changed: select the first match from the selection's start.
    fn find_changed(&mut self, cx: &mut Context<Self>) {
        let from = self.buf().map(|b| b.anchor.unwrap_or(b.cursor).min(b.cursor)).unwrap_or(0);
        self.select_match(from, false, cx);
    }

    /// ⌘G / ⇧⌘G and Enter in the query field.
    pub(super) fn find_step(&mut self, back: bool, cx: &mut Context<Self>) {
        let Some(b) = self.buf() else { return };
        let r = b.selection().unwrap_or(b.cursor..b.cursor);
        self.select_match(if back { r.start } else { r.end }, back, cx);
    }

    /// Select the first match starting at or after `from` (or the last ending at or before it),
    /// wrapping around.
    fn select_match(&mut self, from: usize, back: bool, cx: &mut Context<Self>) {
        self.refresh_find(cx);
        let Some(bar) = self.find.as_ref().filter(|b| b.open) else { return };
        let ms = &bar.matches;
        let m = if back {
            ms.iter().rev().find(|m| m.end <= from).or(ms.last())
        } else {
            ms.iter().find(|m| m.start >= from).or(ms.first())
        };
        if let Some(m) = m.cloned()
            && let Some(tab) = self.tabs.get_mut(self.active)
        {
            tab.buf.set_sels(&[(m.start, m.end)]);
            self.scroll.scroll_to_item(tab.buf.rope.char_to_line(m.start), ScrollStrategy::Center);
        }
        cx.notify();
    }

    /// The match the primary selection covers, if any.
    fn current_match(&self) -> Option<usize> {
        let r = self.buf()?.selection()?;
        let ms = &self.find.as_ref()?.matches;
        ms.binary_search_by_key(&r.start, |m| m.start).ok().filter(|&i| ms[i] == r)
    }

    /// Replace (one, or all as one undo step), then move to the next match.
    fn replace_matches(&mut self, all: bool, cx: &mut Context<Self>) {
        self.refresh_find(cx);
        let Some(bar) = self.find.as_ref() else { return };
        let q = Query { text: bar.query.read(cx).text.clone(), case: bar.case, regex: bar.regex };
        let with = bar.with.read(cx).text.clone();
        let (Ok(re), Some(b)) = (q.compile(), self.buf()) else { return };
        if q.text.is_empty() {
            return;
        }
        let sel = b.selection();
        let mut reps = matches(&b.rope, &q, &re, Some(&with));
        if !all {
            reps.retain(|(r, _)| Some(r) == sel.as_ref());
        }
        if reps.is_empty() {
            return self.find_step(false, cx);
        }
        let n = reps.len();
        // Offsets are for the whole file: run once, not at each cursor.
        self.collapse();
        self.edit(cx, |b| {
            replace(b, &reps);
            if n == 1 {
                let end = reps[0].0.start + reps[0].1.chars().count();
                b.set_sels(&[(end, end)]);
            }
        });
        if !all {
            self.find_step(false, cx);
        }
    }

    pub(super) fn find_bar(&self, p: &Palette, cx: &mut Context<Self>) -> Option<impl IntoElement + use<>> {
        let bar = self.find.as_ref().filter(|b| b.open)?;
        let empty = bar.query.read(cx).text.is_empty();
        let count = match (&bar.error, bar.matches.len(), self.current_match()) {
            (Some(e), _, _) => e.clone(),
            _ if empty => String::new(),
            (_, 0, _) => "No results".into(),
            (_, n, Some(i)) => format!("{} of {n}", i + 1),
            (_, n, None) => format!("{n} matches"),
        };
        let field = |input: &Entity<LineInput>| {
            div().w(px(220.)).h(px(24.)).px(px(8.)).flex().items_center().rounded(px(6.)).bg(p.ctl).child(input.clone())
        };
        let button = |id: &'static str, label: &'static str, on: bool| {
            div()
                .id(id)
                .h(px(24.))
                .px(px(8.))
                .flex()
                .items_center()
                .rounded(px(6.))
                .cursor_pointer()
                .when(on, |d| d.bg(p.accent_tint).text_color(p.accent))
                .when(!on, |d| d.hover(|s| s.bg(p.hov)))
                .child(SharedString::from(label))
        };
        let toggle = |f: fn(&mut FindBar)| {
            cx.listener(move |ed: &mut Editor, _: &gpui::ClickEvent, _: &mut Window, cx: &mut Context<Editor>| {
                if let Some(b) = &mut ed.find {
                    f(b);
                }
                ed.find_changed(cx);
            })
        };
        Some(
            div()
                .h(px(38.))
                .flex_none()
                .px(px(16.))
                .flex()
                .items_center()
                .gap(px(6.))
                .border_b_1()
                .border_color(p.hair)
                .text_size(px(12.))
                .child(field(&bar.query))
                .child(button("find-case", "Aa", bar.case).on_click(toggle(|b| b.case = !b.case)))
                .child(button("find-regex", ".*", bar.regex).on_click(toggle(|b| b.regex = !b.regex)))
                .child(div().min_w(px(84.)).text_color(if bar.error.is_some() { p.err } else { p.muted }).child(count))
                .child(button("find-prev", "↑", false).on_click(cx.listener(|ed, _, _, cx| ed.find_step(true, cx))))
                .child(button("find-next", "↓", false).on_click(cx.listener(|ed, _, _, cx| ed.find_step(false, cx))))
                .child(div().w(px(12.)))
                .child(field(&bar.with))
                .child(button("replace", "Replace", false).on_click(cx.listener(|ed, _, _, cx| ed.replace_matches(false, cx))))
                .child(button("replace-all", "All", false).on_click(cx.listener(|ed, _, _, cx| ed.replace_matches(true, cx))))
                .child(
                    div()
                        .id("find-close")
                        .ml_auto()
                        .flex()
                        .cursor_pointer()
                        .on_click(cx.listener(|ed, _, w, cx| ed.close_find(w, cx)))
                        .child(icon("x", 12., p.muted)),
                ),
        )
    }
}

/// Column spans of the matches on one line, for highlighting (`ms` sorted).
pub fn spans_on_line(ms: &[Range<usize>], start: usize, end: usize) -> Vec<(usize, usize)> {
    let first = ms.partition_point(|m| m.end <= start);
    ms[first..].iter().take_while(|m| m.start < end).map(|m| (m.start.max(start) - start, m.end.min(end) - start)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::buffer::undo::Source;
    use crate::theme::Palette;
    use std::time::Instant;

    fn q(text: &str, case: bool, regex: bool) -> Query {
        Query { text: text.into(), case, regex }
    }

    fn found(text: &str, q: &Query) -> Vec<Range<usize>> {
        matches(&Rope::from_str(text), q, &q.compile().unwrap(), None).into_iter().map(|m| m.0).collect()
    }

    #[test]
    #[allow(clippy::single_range_in_vec_init)]
    fn plain_case_and_regex() {
        let t = "Foo foo é foo.bar\nFOO";
        assert_eq!(found(t, &q("foo", false, false)), [0..3, 4..7, 10..13, 18..21]);
        assert_eq!(found(t, &q("foo", true, false)), [4..7, 10..13]);
        assert_eq!(found(t, &q("o.b", true, false)), vec![12..15], "a dot is literal in plain mode");
        assert_eq!(found(t, &q("é f", true, false)), vec![8..11], "char offsets, not bytes");
        assert_eq!(found(t, &q(r"f\w+$", false, true)), vec![18..21]);
        assert_eq!(found(t, &q("x*", true, true)), Vec::<Range<usize>>::new(), "empty matches are skipped");
        assert!(q("(", true, true).compile().is_err());
        assert_eq!(spans_on_line(&[0..3, 4..7, 10..13], 4, 12), [(0, 3), (6, 8)]);
    }

    /// An editor in a window, on a file holding `text`, with the app's key bindings.
    fn window<'a>(name: &str, text: &str, cx: &'a mut gpui::TestAppContext) -> (Entity<Editor>, &'a mut gpui::VisualTestContext, PathBuf) {
        let dir = std::env::temp_dir().join(format!("kiln-app-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("A.kt");
        std::fs::write(&file, text).unwrap();
        cx.update(|cx| {
            cx.set_global(crate::theme::Theme(Palette::light()));
            cx.bind_keys(super::super::bindings());
            cx.bind_keys(crate::input::bindings());
        });
        let (ed, cx) = cx.add_window_view(|_, cx| Editor::new(dir.clone(), cx));
        ed.update_in(cx, |ed, w, cx| ed.open(&file, None, w, cx));
        cx.run_until_parked();
        (ed, cx, dir)
    }

    fn state(ed: &Entity<Editor>, cx: &mut gpui::VisualTestContext) -> (String, Vec<(usize, usize)>) {
        ed.read_with(cx, |ed, _| ed.buf().map(|b| (b.rope.to_string(), b.sels())).unwrap())
    }

    /// Keys typed in the find field stay there (the buffer doesn't change); ⌘G and Enter step
    /// through the matches; Esc closes the bar and typing goes back to the code.
    #[gpui::test]
    fn find_bar_keys(cx: &mut gpui::TestAppContext) {
        let (ed, cx, dir) = window("findkeys", "foo bar foo\nfoo\n", cx);
        cx.simulate_keystrokes("cmd-f");
        cx.simulate_input("foo");
        cx.run_until_parked();
        assert_eq!(state(&ed, cx).1, [(0, 3)]);
        assert_eq!(ed.read_with(cx, |ed, _| ed.find.as_ref().unwrap().matches.len()), 3);
        cx.simulate_keystrokes("left delete tab cmd-z cmd-a alt-shift-down cmd-d");
        cx.run_until_parked();
        assert_eq!(state(&ed, cx), ("foo bar foo\nfoo\n".into(), vec![(0, 3)]));
        assert_eq!(ed.read_with(cx, |ed, cx| ed.find.as_ref().unwrap().query.read(cx).text.clone()), "foo");
        cx.simulate_keystrokes("cmd-g");
        assert_eq!(state(&ed, cx).1, [(8, 11)]);
        cx.simulate_keystrokes("enter");
        assert_eq!(state(&ed, cx).1, [(12, 15)]);
        cx.simulate_keystrokes("cmd-shift-g cmd-shift-g cmd-shift-g");
        assert_eq!(state(&ed, cx).1, [(12, 15)], "wraps backwards");
        cx.simulate_keystrokes("escape");
        cx.simulate_input("X");
        assert_eq!(state(&ed, cx).0, "foo bar foo\nX\n");
        assert!(!ed.read_with(cx, |ed, _| ed.find.as_ref().unwrap().open));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// ⌘A and Edit › Select All act on the find field, never the code behind it; typing then
    /// replaces the field's text. ⌘F selects its seed the same way.
    #[gpui::test]
    fn select_all_in_the_find_field(cx: &mut gpui::TestAppContext) {
        let (ed, cx, dir) = window("findselall", "foo bar\n", cx);
        let query = |ed: &Entity<Editor>, cx: &mut gpui::VisualTestContext| ed.read_with(cx, |ed, cx| ed.find.as_ref().unwrap().query.read(cx).text.clone());
        cx.simulate_keystrokes("cmd-f");
        cx.dispatch_action(crate::editor::SelectAll); // the menu item, with the field empty
        assert_eq!(state(&ed, cx).1, [(0, 0)]);
        cx.simulate_input("fo");
        cx.simulate_keystrokes("cmd-a");
        cx.simulate_input("bar");
        assert_eq!((query(&ed, cx), state(&ed, cx).1), ("bar".into(), vec![(4, 7)]));
        cx.dispatch_action(crate::editor::SelectAll);
        cx.simulate_input("foo");
        assert_eq!((query(&ed, cx), state(&ed, cx).1), ("foo".into(), vec![(0, 3)]));
        cx.simulate_keystrokes("escape cmd-f");
        cx.simulate_input("bar");
        assert_eq!(query(&ed, cx), "bar", "the seed was selected");
        // Reopened with its old query (closed by ×, not Esc) and nothing to seed: selecting the
        // field's text never moves the code's selection.
        ed.update_in(cx, |ed, w, cx| {
            ed.close_find(w, cx);
            ed.cursors(cx, |b| b.set_sels(&[(5, 8)]));
        });
        cx.simulate_keystrokes("cmd-f cmd-a");
        cx.dispatch_action(crate::editor::SelectAll);
        assert_eq!((query(&ed, cx), state(&ed, cx).1), ("bar".into(), vec![(5, 8)]));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Replace All is a command, not typing: it leaves completion closed. Typing still opens it.
    #[gpui::test]
    fn replace_all_does_not_open_completion(cx: &mut gpui::TestAppContext) {
        let dir = std::env::temp_dir().join(format!("kiln-app-replxml-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.xml");
        std::fs::write(&file, "<TextView Q />\n").unwrap();
        cx.update(|cx| {
            cx.set_global(crate::theme::Theme(Palette::light()));
            cx.bind_keys(super::super::bindings());
            cx.bind_keys(crate::input::bindings());
        });
        let mut intel = crate::xmlcomplete::Intel::default();
        intel.schema.styleables.insert("View".into(), vec!["visibility".into()]);
        let (ed, cx) = cx.add_window_view(|_, cx| Editor::new(dir.clone(), cx));
        ed.update_in(cx, |ed, w, cx| {
            ed.xml = Some(std::sync::Arc::new(intel));
            ed.open(&file, None, w, cx);
        });
        cx.run_until_parked();
        cx.simulate_keystrokes("cmd-f");
        cx.simulate_input("Q");
        cx.run_until_parked();
        ed.update(cx, |ed, cx| {
            ed.find.as_ref().unwrap().with.update(cx, |w, cx| w.set("vi", cx));
            ed.replace_matches(true, cx);
            assert_eq!(ed.buf().unwrap().rope.to_string(), "<TextView vi />\n");
            assert!(ed.completion.is_none(), "Replace All opened completion");
        });
        cx.simulate_keystrokes("escape");
        ed.update_in(cx, |ed, w, cx| ed.open(&file, Some((0, 12)), w, cx));
        cx.simulate_input("s");
        assert!(ed.read_with(cx, |ed, _| ed.completion.is_some()), "typing should open completion");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Replace All with extra cursors still replaces each match once, as one undo step.
    #[gpui::test]
    fn replace_all_with_cursors(cx: &mut gpui::TestAppContext) {
        let (ed, cx, dir) = window("replall", "ab ab\nab\n", cx);
        cx.simulate_keystrokes("cmd-f");
        cx.simulate_input("ab");
        cx.run_until_parked();
        ed.update(cx, |ed, cx| {
            ed.find.as_ref().unwrap().with.update(cx, |w, cx| w.set("xyz", cx));
            ed.cursors(cx, |b| {
                b.add_vertical(true);
                b.select_next();
            });
            assert_eq!(ed.buf().unwrap().sels().len(), 3);
            ed.replace_matches(true, cx);
        });
        assert_eq!(state(&ed, cx).0, "xyz xyz\nxyz\n");
        cx.simulate_keystrokes("escape cmd-z");
        assert_eq!(state(&ed, cx).0, "ab ab\nab\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// ⌘D twice, typing at three cursors, one ⌘Z for all of it, Esc back to one cursor.
    #[gpui::test]
    fn multi_cursor_keys(cx: &mut gpui::TestAppContext) {
        let (ed, cx, dir) = window("multikeys", "ab ab\nab\n", cx);
        cx.simulate_keystrokes("cmd-d cmd-d cmd-d");
        cx.simulate_input("xy");
        cx.simulate_keystrokes("backspace");
        assert_eq!(state(&ed, cx).0, "x x\nx\n");
        cx.simulate_keystrokes("cmd-z");
        assert_eq!(state(&ed, cx).0, "xy xy\nxy\n");
        cx.simulate_keystrokes("cmd-z");
        assert_eq!(state(&ed, cx), ("ab ab\nab\n".into(), vec![(6, 8), (0, 2), (3, 5)]));
        cx.simulate_keystrokes("escape");
        assert_eq!(state(&ed, cx).1, [(6, 8)]);
        cx.simulate_keystrokes("home alt-shift-up alt-shift-right");
        cx.simulate_input("-");
        assert_eq!(state(&ed, cx).0, "-b ab\n-b\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn replace_all_is_not_capped() {
        let text = "a".repeat(MAX + 1);
        let q = Query { text: "a".into(), ..Query::default() };
        let re = q.compile().unwrap();
        assert_eq!(matches(&Rope::from_str(&text), &q, &re, None).len(), MAX);
        assert_eq!(matches(&Rope::from_str(&text), &q, &re, Some("b")).len(), MAX + 1);
    }

    #[test]
    fn replace_all_is_one_step() {
        let mut b = Buffer::from_str(Path::new("/tmp/x.kt"), "val a = 1\nval bb = 22\n");
        let qr = q(r"val (\w+)", true, true);
        let reps = matches(&b.rope, &qr, &qr.compile().unwrap(), Some("var ${1}_x"));
        b.transact(Source::User, Instant::now(), |b| replace(b, &reps));
        assert_eq!(b.rope.to_string(), "var a_x = 1\nvar bb_x = 22\n");
        let qp = q("$", true, false);
        let reps = matches(&b.rope, &qp, &qp.compile().unwrap(), Some("$1"));
        assert!(reps.is_empty());
        let qp = q("_x", true, false);
        let reps = matches(&b.rope, &qp, &qp.compile().unwrap(), Some("$1"));
        b.transact(Source::User, Instant::now(), |b| replace(b, &reps));
        assert_eq!(b.rope.to_string(), "var a$1 = 1\nvar bb$1 = 22\n", "plain mode keeps a literal $");
        assert!(b.undo(false));
        assert_eq!(b.rope.to_string(), "var a_x = 1\nvar bb_x = 22\n");
        assert!(b.undo(false));
        assert_eq!(b.rope.to_string(), "val a = 1\nval bb = 22\n");
    }
}
