//! Language-server features in the editor: diagnostics squiggles, hover, completion and go to
//! definition, over [`crate::lsp::Lsp`], with the symbol index ([`crate::index`]) answering
//! completion and definition while the file's server isn't ready (and definition when the server
//! finds nothing). Replies arrive on the workspace's tick ([`Editor::lsp_tick`]); nothing here
//! waits on a server or the index.

use std::collections::HashSet;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::{Duration, Instant};

use gpui::{Context, Pixels, StyledText, TextRun, Window, anchored, deferred, div, font, point, prelude::*, px};
use kiln_lsp::{CompletionItem, Diagnostic};
use serde_json::{Value, json};

use super::Editor;
use crate::highlight::Lang;
use crate::lsp::{Ask, char_col};
use crate::theme::{MONO_FONT, Palette, UI_FONT};
use crate::xmlcomplete::{Completion, Item};

/// Spec: completion after ~30 ms of no typing.
const COMPLETE_DEBOUNCE: Duration = Duration::from_millis(30);
/// The mouse rests this long before a hover is asked for (⌘ asks at once).
const HOVER_DELAY: Duration = Duration::from_millis(600);

/// What a Kotlin or Java file imports, from its header in the unsaved text: `a.b.C`, `a.b.*`
/// (an alias, a Java `static` and `;` dropped).
pub fn imports(rope: &ropey::Rope) -> Vec<String> {
    rope.lines()
        .take(300)
        .filter_map(|l| l.to_string().trim().strip_prefix("import ").map(|i| {
            let i = i.trim_start_matches("static ").trim_end_matches(';');
            i.split(" as ").next().unwrap_or(i).trim().to_string()
        }))
        .collect()
}

/// The file's `package`, from its header ("" when it has none).
pub fn package(rope: &ropey::Rope) -> String {
    rope.lines().take(300).find_map(|l| l.to_string().trim().strip_prefix("package ").map(|p| p.trim_end_matches(';').trim().to_string())).unwrap_or_default()
}

/// The identifier prefix ending at `col` (chars) in `line`: its length in chars.
pub fn prefix_len(line: &str, col: usize) -> usize {
    let before: Vec<char> = line.chars().take(col).collect();
    before.iter().rev().take_while(|c| c.is_alphanumeric() || **c == '_').count()
}

/// LSP items for the typed `prefix`: those whose label starts with it (case-insensitive). Names
/// the file imports come first, then labels with the prefix's own case (`Tex`: `Text` before
/// kotlin-lsp's `TEXT_SERVICES_MANAGER_SERVICE`), else the server's order. JDK and `internal`
/// packages are left out, except under the file's own root (`own`'s first two segments). On
/// Android, what kotlin-lsp's own desktop JDK adds goes too: `java.*`/`javax.*` classes not in
/// android.jar (`have`, once read; till then `java.awt` and `javax.swing`) and `com.jetbrains.*`.
pub fn filter(items: &[Item], prefix: &str, imported: &[String], own: &str, android: bool, have: Option<&HashSet<String>>) -> Vec<Item> {
    let p = prefix.to_lowercase();
    let root: String = own.split('.').take(2).collect::<Vec<_>>().join(".");
    let ours = |t: &str| !root.is_empty() && (t == root || t.starts_with(&format!("{root}.")));
    // kotlin-lsp names a class's package in its detail ("(jdk.javadoc.internal…)", "in androidx…").
    let under = |t: &str, p: &str| t == p || t.starts_with(&format!("{p}."));
    let have = have.filter(|h| !h.is_empty());
    // kotlin-lsp sends a JDK class with no kind, its detail just ` (package)`.
    let bare = |i: &Item, t: &str| i.detail.trim() == format!("({t})");
    let desktop = |i: &Item, t: &str| {
        let class = || format!("{t}.{}", i.label.split('<').next().unwrap_or(&i.label));
        android
            && (["java.awt", "javax.swing", "com.jetbrains"].iter().any(|p| under(t, p))
                || ((i.kind == "C" || bare(i, t)) && (under(t, "java") || under(t, "javax")) && have.is_some_and(|h| !h.contains(&class()))))
    };
    let hidden = |i: &Item| i.detail.split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '.')).any(|t| t.contains('.') && ((kiln_index::hidden_package(t) && !ours(t)) || desktop(i, t)));
    let mut out: Vec<Item> = items.iter().filter(|i| i.label.to_lowercase().starts_with(&p) && !hidden(i)).cloned().collect();
    let simple = |i: &String| i.rsplit('.').next().unwrap_or(i).to_string();
    let imported: Vec<String> = imported.iter().map(simple).collect();
    out.sort_by_key(|i| (!imported.contains(&i.label), !i.label.starts_with(prefix)));
    out
}

/// An LSP item for the popup. Overloads differ only in their parameters, so the label gets
/// `labelDetails.detail` (kotlin-lsp: `(tag: String, msg: String)`) or a `detail` that starts
/// with one, then `: ` and `labelDetails.description` (the type); any other `detail` follows.
/// `raw` is the item as the server sent it (kiln-lsp's item has no labelDetails).
pub fn lsp_item(c: &CompletionItem, raw: &Value) -> Item {
    let ld = &raw["labelDetails"];
    let (sig, desc) = (ld["detail"].as_str(), ld["description"].as_str().filter(|d| !d.is_empty()));
    let detail = c.detail.as_deref().unwrap_or("");
    let mut shown = c.label.clone();
    match sig {
        Some(sig) => shown.push_str(sig),
        None if detail.starts_with('(') && !c.label.contains('(') => shown.push_str(detail),
        None => {}
    }
    if let Some(d) = desc {
        shown.push_str(": ");
        shown.push_str(d);
    } else if sig.is_none() && !detail.starts_with('(') && !detail.is_empty() && !c.label.contains(detail) {
        shown.push_str("  ");
        shown.push_str(detail);
    }
    // kotlin-lsp (ILS-271) sends no `kind`: a signature starting with "(" is a function, anything
    // else with a type is a value.
    // A kind with no marker of its own falls through to the signature guess.
    let kind = match c.kind {
        Some(k) if kind_mark(Some(k)) != "·" => kind_mark(Some(k)),
        _ if sig.or(c.detail.as_deref()).is_some_and(|s| s.starts_with('(')) => "f",
        _ if desc.is_some() || !detail.is_empty() => "v",
        _ => kind_mark(None),
    };
    Item { detail: shown.strip_prefix(&c.label).unwrap_or("").to_string(), label: c.label.clone(), insert: crate::lsp::insert_of(c), kind }
}

/// A one-letter marker for an LSP CompletionItemKind.
pub fn kind_mark(kind: Option<u8>) -> &'static str {
    match kind {
        Some(2..=4 | 24) => "f",
        Some(5 | 6 | 10) => "v",
        Some(7 | 8 | 13 | 22 | 25) => "C",
        Some(20 | 21) => "c",
        Some(9 | 19) => "m",
        Some(14) => "k",
        Some(15) => "s",
        _ => "·",
    }
}

/// `s` cut to `max` chars with an ellipsis.
pub(super) fn clip(s: &str, max: usize) -> String {
    if s.chars().count() <= max { s.to_string() } else { format!("{}…", s.chars().take(max - 1).collect::<String>()) }
}

/// Hover markdown as lines of plain text with their code spans (byte ranges): fences and
/// heading marks dropped (fenced lines are all code), emphasis markers dropped, `code` kept
/// as code, links as their text. Blank runs fold to one, none at the ends.
pub fn md_lines(text: &str) -> Vec<(String, Vec<Range<usize>>)> {
    let mut out: Vec<(String, Vec<Range<usize>>)> = Vec::new();
    let mut fence = false;
    for line in text.lines() {
        if line.trim_start().starts_with("```") {
            fence = !fence;
            continue;
        }
        let l = if fence { (line.to_string(), std::iter::once(0..line.len()).collect()) } else { md_inline(line.trim_start_matches('#').trim_start_matches(' ')) };
        let blank = l.0.trim().is_empty();
        if blank && out.last().is_none_or(|(t, _)| t.trim().is_empty()) {
            continue;
        }
        out.push(l);
    }
    while out.last().is_some_and(|(t, _)| t.trim().is_empty()) {
        out.pop();
    }
    out
}

fn md_inline(line: &str) -> (String, Vec<Range<usize>>) {
    let c: Vec<char> = line.chars().collect();
    let find = |from: usize, ch: char| (from..c.len()).find(|&j| c[j] == ch);
    // A link's end: `[text](url)` at i.
    let link = |i: usize| {
        let close = find(i + 1, ']')?;
        (c.get(close + 1) == Some(&'(')).then_some(())?;
        Some((close, find(close + 2, ')')?))
    };
    // Emphasis runs (`*`, `**`, `_`) that pair with a later run of the same kind; unpaired ones
    // (`Array<*>`, `_binding`) are text. Code spans and link targets are skipped.
    let mut strip = vec![false; c.len()];
    let mut open: Vec<(char, usize, usize)> = Vec::new();
    let mut i = 0;
    while i < c.len() {
        let ch = c[i];
        if ch == '`'
            && let Some(j) = find(i + 1, '`')
        {
            i = j + 1;
            continue;
        }
        // A link's target never holds emphasis.
        if ch == '(' && i > 0 && c[i - 1] == ']' {
            i = find(i, ')').map_or(c.len(), |j| j + 1);
            continue;
        }
        if ch == '\\' {
            i += 2;
            continue;
        }
        if ch == '*' || ch == '_' {
            let n = c[i..].iter().take_while(|&&x| x == ch).count();
            let word = |k: Option<&char>| k.is_some_and(|x| x.is_alphanumeric());
            let (before, after) = (i.checked_sub(1).and_then(|k| c.get(k)), c.get(i + n));
            let inside_word = ch == '_' && word(before) && word(after);
            let spaced = before.is_none_or(|x| x.is_whitespace()) && after.is_none_or(|x| x.is_whitespace());
            if !inside_word && !spaced {
                match open.iter().rposition(|&(oc, on, _)| oc == ch && on == n) {
                    Some(k) => {
                        let (_, _, at) = open.remove(k);
                        strip[at..at + n].fill(true);
                        strip[i..i + n].fill(true);
                    }
                    None => open.push((ch, n, i)),
                }
            }
            i += n;
            continue;
        }
        i += 1;
    }
    let (mut s, mut code) = (String::new(), Vec::new());
    let mut i = 0;
    while i < c.len() {
        let ch = c[i];
        if strip[i] {
            i += 1;
            continue;
        }
        if ch == '`'
            && let Some(j) = find(i + 1, '`')
        {
            let start = s.len();
            s.extend(&c[i + 1..j]);
            code.push(start..s.len());
            i = j + 1;
            continue;
        }
        if ch == '['
            && let Some((close, end)) = link(i)
        {
            let (text, inner) = md_inline(&c[i + 1..close].iter().collect::<String>());
            let start = s.len();
            s.push_str(&text);
            code.extend(inner.into_iter().map(|r| r.start + start..r.end + start));
            i = end + 1;
            continue;
        }
        if ch == '\\' && i + 1 < c.len() {
            s.push(c[i + 1]);
            i += 2;
            continue;
        }
        s.push(ch);
        i += 1;
    }
    (s, code)
}

/// Plain text for the markdown pass (diagnostic messages): its marks are escaped.
pub fn md_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if "\\`*_[#".contains(ch) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// A popup for the line it is drawn in, `x` from the text's left: below the line, or above it
/// (its bottom on the line's top) when the window has no room below. Anchored in place at the
/// line's top-left, so the line itself is never covered.
pub fn line_popup(id: &'static str, x: Pixels, line_h: f32, child: impl IntoElement) -> impl IntoElement {
    div().absolute().top_0().left(x).child(deferred(anchored().offset(point(px(0.), px(line_h))).child(div().debug_selector(|| id.to_string()).child(child))).with_priority(1))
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

/// An index request in flight, as [`crate::lsp::Req`].
pub struct IndexReq {
    ask: Ask,
    path: PathBuf,
    at: (usize, usize),
    version: u64,
    rx: Receiver<crate::index::Reply>,
    asked: Instant,
}

impl Editor {
    fn lsp_lang(&self) -> bool {
        (self.lsp.is_some() || self.index.is_some()) && self.tabs.get(self.active).is_some_and(|t| matches!(t.lang, Some(Lang::Kotlin | Lang::Java)))
    }

    /// The active file's language server can't answer yet (or there is none): the index does.
    fn index_first(&self) -> bool {
        let Some(t) = self.tabs.get(self.active) else { return true };
        let Some(lsp) = &self.lsp else { return true };
        let answers = crate::lsp::server_for(&t.buf.path, lsp.model.as_ref()).is_some_and(|s| lsp.answers(s));
        crate::index::use_index(answers, lsp.attached(&t.buf.path))
    }

    /// An explicit request (⌃Space, F12, ⌘-click): attach the buffer's server, starting it if
    /// need be, whoever answers this one.
    fn attach(&mut self) {
        let Some(lsp) = self.lsp.as_mut() else { return };
        if let Some(t) = self.tabs.get(self.active) {
            lsp.want(&t.buf.path);
        }
        lsp.sync(self.tabs.iter_mut().map(|t| &mut t.buf));
    }

    /// Ask the index at `at` in the active buffer: completion of the identifier before it (none
    /// after a `.`: the index has no members by receiver type), or the definition under it,
    /// with the unsaved text. False when it can't be asked.
    fn index_ask(&mut self, ask: Ask, at: (usize, usize)) -> bool {
        let (Some(ix), Some(t)) = (&self.index, self.tabs.get(self.active)) else { return false };
        if !matches!(t.lang, Some(Lang::Kotlin | Lang::Java)) {
            return false;
        }
        let line = t.buf.line_text(at.0);
        let rx = match ask {
            Ask::Completion => {
                let n = prefix_len(&line, at.1);
                if n == 0 {
                    return false;
                }
                let prefix: String = line.chars().skip(at.1 - n).take(n).collect();
                ix.call("complete", json!({ "prefix": prefix, "limit": 50, "imports": imports(&t.buf.rope) }))
            }
            Ask::Definition => {
                // The cursor just after a name (F12 at a word's end) means that name.
                let ident = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() || c == '_');
                let col = if !ident(line.chars().nth(at.1)) && at.1 > 0 && ident(line.chars().nth(at.1 - 1)) { at.1 - 1 } else { at.1 };
                let text = t.buf.rope.to_string();
                ix.call("definition", json!({ "file": t.buf.path, "line": at.0, "col": crate::index::byte_col(&line, col), "text": text }))
            }
            Ask::Hover => return false,
        };
        self.index_reqs.retain(|r| r.ask != ask);
        self.index_reqs.push(IndexReq { ask, path: t.buf.path.clone(), at, version: t.buf.version, rx, asked: Instant::now() });
        true
    }

    /// Completion at `at`: the server when it is ready, else the index (else a starting server).
    fn ask_completion(&mut self, at: (usize, usize)) -> bool {
        if self.index_first() { self.index_ask(Ask::Completion, at) || self.lsp_ask(Ask::Completion, at, false) } else { self.lsp_ask(Ask::Completion, at, false) }
    }

    /// Open `path` with the cursor on `line` at the index's byte column (or the server's UTF-16
    /// one).
    pub(super) fn goto(&mut self, path: &Path, line: usize, col: impl Fn(&str) -> usize, window: &mut Window, cx: &mut Context<Self>) {
        self.hint = None;
        self.open(path, Some((line, 0)), window, cx);
        if let Some(t) = self.tabs.get_mut(self.active).filter(|t| t.buf.path == path) {
            let c = col(&t.buf.line_text(line));
            t.buf.set_cursor(line, c, false);
        }
    }

    /// Index replies that have arrived.
    fn index_replies(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut done = Vec::new();
        self.index_reqs.retain_mut(|r| match r.rx.try_recv() {
            Ok(v) => {
                // Slow answers are logged: an index busy re-reading the project, not a lost paint.
                let ms = r.asked.elapsed().as_millis();
                if ms > 500 {
                    eprintln!("kiln-app: index {:?} answered in {ms} ms", r.ask);
                }
                done.push((r.ask, r.path.clone(), r.at, r.version, v));
                false
            }
            Err(TryRecvError::Disconnected) => false,
            Err(TryRecvError::Empty) => true,
        });
        if done.is_empty() {
            return;
        }
        for (ask, path, at, version, reply) in done {
            let v = match reply {
                Ok(v) => v,
                Err(e) => {
                    eprintln!("kiln-app: index {ask:?} at {}:{}:{}: {e}", path.display(), at.0 + 1, at.1 + 1);
                    continue;
                }
            };
            let syms = crate::index::syms(&v);
            let current = self.buf().is_some_and(|b| b.path == path && b.version == version);
            match ask {
                Ask::Completion if current && self.line_col() == Some(at) => {
                    self.lsp_items = syms.iter().map(crate::index::item).collect();
                    self.from_index = true;
                    self.refilter();
                }
                Ask::Definition => match syms.first() {
                    Some(s) => match (s.line, s.col) {
                        (Some(line), col) => {
                            eprintln!("kiln-app: definition from the index: {}:{}", s.path, line + 1);
                            let col = col.unwrap_or(0);
                            self.goto(Path::new(&s.path), line as usize, |l| crate::index::char_col(l, col), window, cx);
                        }
                        // A jar: Kiln never decompiles; say what it is.
                        _ => self.hint = Some(format!("{}  {} (library, no source) · index", s.fqn, s.sig)),
                    },
                    None => self.hint = Some("No definition found".into()),
                },
                _ => {}
            }
        }
        // Drawn now, not at the next repaint from elsewhere (a reply lands in the 50 ms pump).
        window.refresh();
        cx.notify();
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
        self.forget_hover();
        if !self.lsp_lang() {
            return;
        }
        let Some(t) = self.tabs.get(self.active) else { return };
        let b = &t.buf;
        let (line, col) = b.line_col();
        let text = b.line_text(line);
        let last = text.chars().nth(col.wrapping_sub(1));
        let at = b.rope.char_to_byte(b.rope.line_to_char(line) + col).saturating_sub(1);
        if last.is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '.') && !t.tree.as_ref().is_some_and(|tree| in_text(tree, at)) {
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
        // Index items stand until the re-ask on this keystroke answers (the index matches camel
        // humps); after a `.` the index has nothing.
        let items = match self.from_index {
            true if n == 0 => Vec::new(),
            true => self.lsp_items.clone(),
            // Android unless a synced model says it has no Android module.
            false => {
                let android = self.lsp.as_ref().and_then(|l| l.model.as_ref()).is_none_or(|m| !m.modules.is_empty());
                filter(&self.lsp_items, &prefix, &imports(&b.rope), &package(&b.rope), android, self.android_java.get())
            }
        };
        self.completion = (!items.is_empty()).then_some((Completion { replace: n, items }, 0));
    }

    /// Pointer left, scroll, focus elsewhere: no hover, and none asked for.
    pub(super) fn drop_hover(&mut self, cx: &mut Context<Self>) {
        if self.hover.is_some() {
            cx.notify();
        }
        self.forget_hover();
    }

    /// No hover shown, none waiting for the mouse to rest, and a reply in flight is dropped.
    fn forget_hover(&mut self) {
        (self.hover, self.rest) = (None, None);
        if let Some(l) = &mut self.lsp {
            l.cancel(Ask::Hover);
        }
    }

    /// After a save: flush the edits, then didSave; the index reads the file again.
    pub(super) fn lsp_saved(&mut self, path: &Path) {
        if let Some(lsp) = self.lsp.as_mut() {
            lsp.sync(self.tabs.iter_mut().map(|t| &mut t.buf));
            lsp.did_save(path);
        }
        if let Some(ix) = &self.index {
            ix.changed(&[path]);
        }
    }

    /// ⌃Space: XML completion, or ask the language server now (the index while it isn't ready).
    pub fn complete_now(&mut self, cx: &mut Context<Self>) {
        if self.active_is_xml() {
            self.completion = self.completions().map(|c| (c, 0));
        } else if let Some(at) = self.line_col() {
            self.lsp_items.clear();
            self.complete_due = None;
            self.attach();
            if !self.ask_completion(at) {
                self.note = Some("No language server for this file yet".into());
            }
        }
        cx.notify();
    }

    /// F12 or ⌘-click: ask for the definition at the cursor: the server when it is ready, else
    /// the index (which also answers when the server finds nothing).
    pub fn definition(&mut self, cx: &mut Context<Self>) {
        let Some(at) = self.definition_at() else { return };
        self.attach();
        let first = self.index_first();
        let asked = (first && self.index_ask(Ask::Definition, at)) || self.lsp_ask(Ask::Definition, at, false) || (!first && self.index_ask(Ask::Definition, at));
        self.hint = Some(if asked { "Finding definition…" } else { "No language server for this file yet" }.into());
        cx.notify();
    }

    /// The cursor, or a selection's start when the cursor sits off a name (a Find selection
    /// ending after `Greeter(` puts it on the `(`).
    fn definition_at(&self) -> Option<(usize, usize)> {
        let b = self.buf()?;
        let at = definition_char(&b.rope, b.cursor, b.selection());
        let line = b.rope.char_to_line(at);
        Some((line, at - b.rope.line_to_char(line)))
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
        if self.index.as_mut().is_some_and(|ix| ix.tick(Instant::now())) {
            cx.notify();
        }
        if self.picker_poll(cx) {
            window.refresh();
        }
        if let Some(lsp) = self.lsp.as_mut() {
            lsp.sync(self.tabs.iter_mut().map(|t| &mut t.buf));
            if lsp.tick(Instant::now()) {
                cx.notify();
            }
        }
        let now = Instant::now();
        if self.complete_due.is_some_and(|t| t <= now) {
            self.complete_due = None;
            if let Some(at) = self.line_col() {
                self.ask_completion(at);
            }
        }
        if let Some((line, col, since)) = self.rest
            && now.duration_since(since) >= HOVER_DELAY
        {
            self.rest = None;
            self.lsp_ask(Ask::Hover, (line, col), false);
        }
        if !self.index_reqs.is_empty() {
            self.index_replies(window, cx);
        }
        let replies = self.lsp.as_mut().map(|l| l.replies()).unwrap_or_default();
        if replies.is_empty() {
            return;
        }
        for (req, reply) in replies {
            let current = self.buf().is_some_and(|b| b.path == req.path && b.version == req.version);
            // A definition the server didn't find (or timed out on): the index tries.
            let on_this = self.buf().is_some_and(|b| b.path == req.path);
            let v = match reply {
                Ok(v) => v,
                Err(e) => {
                    eprintln!("kiln-app: {:?} at {}:{}:{}: {e:#}", req.ask, req.path.display(), req.at.0 + 1, req.at.1 + 1);
                    // A completion it timed out on or cancelled (busy importing): the index's list.
                    if (req.ask == Ask::Definition && on_this) || (req.ask == Ask::Completion && current && self.line_col() == Some(req.at)) {
                        self.index_ask(req.ask, req.at);
                    }
                    continue;
                }
            };
            match req.ask {
                Ask::Hover if current => {
                    let diags: Vec<String> = self.diags_at(&req.path, req.at).into_iter().map(|d| md_escape(&d.message)).collect();
                    let text: Vec<String> = diags.into_iter().chain(kiln_lsp::hover_text(&v)).collect();
                    self.hover = (!text.is_empty()).then(|| (req.path.clone(), req.at.0, req.at.1, text.join("\n\n")));
                }
                Ask::Completion if current && self.line_col() == Some(req.at) => {
                    let raw = v.as_array().or_else(|| v["items"].as_array()).cloned().unwrap_or_default();
                    self.lsp_items = kiln_lsp::completion_items(&v).iter().enumerate().map(|(i, c)| lsp_item(c, raw.get(i).unwrap_or(&Value::Null))).collect();
                    self.from_index = false;
                    self.refilter();
                }
                Ask::Definition => match kiln_lsp::locations(&v).first() {
                    Some(loc) => match kiln_lsp::uri_path(&loc.uri) {
                        Some(path) => {
                            let utf16 = loc.range.start.character;
                            self.goto(&path, loc.range.start.line as usize, |l| char_col(l, utf16), window, cx);
                        }
                        None => self.hint = Some(format!("The definition is in a library: {}", loc.uri)),
                    },
                    None if on_this && self.index_ask(Ask::Definition, req.at) => {}
                    None => self.hint = Some("No definition found".into()),
                },
                _ => {}
            }
        }
        window.refresh();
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

/// The hover text under the hovered column, at most 16 lines: markdown basics, code in mono.
pub fn hover_popup(p: &Palette, text: &str, x: Pixels, line_h: f32) -> impl IntoElement {
    let run = |len: usize, code: bool| TextRun {
        len,
        font: font(if code { MONO_FONT } else { UI_FONT }),
        color: p.text,
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    let lines = md_lines(text).into_iter().take(16).map(|(t, code)| {
        if t.is_empty() {
            // A paragraph break still takes a line's height.
            return StyledText::new(" ").with_runs(vec![run(1, false)]);
        }
        let mut runs = Vec::new();
        let mut at = 0;
        for r in code.into_iter().filter(|r| !r.is_empty()) {
            if r.start > at {
                runs.push(run(r.start - at, false));
            }
            runs.push(run(r.end - r.start, true));
            at = r.end;
        }
        if t.len() > at {
            runs.push(run(t.len() - at, false));
        }
        StyledText::new(t).with_runs(runs)
    });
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
        .children(lines.map(|l| div().whitespace_normal().child(l)));
    line_popup("hover-popup", x, line_h, card)
}

/// The char to ask a definition for: the cursor, unless it sits off a name (not on one, not
/// just after one) with a selection, then the selection's start.
fn definition_char(rope: &ropey::Rope, cursor: usize, sel: Option<std::ops::Range<usize>>) -> usize {
    let ident = |i: usize| i < rope.len_chars() && { let c = rope.char(i); c.is_alphanumeric() || c == '_' };
    match sel {
        Some(r) if !ident(cursor) && !(cursor > 0 && ident(cursor - 1)) => r.start,
        _ => cursor,
    }
}

/// Whether byte `at` is in a string or a comment (Kotlin or Java), but not in a `$x` or `${…}`
/// inside a string: typing there opens no completion.
fn in_text(tree: &tree_sitter::Tree, at: usize) -> bool {
    let mut node = tree.root_node().descendant_for_byte_range(at, at);
    while let Some(n) = node {
        match n.kind() {
            "interpolation" | "string_interpolation" => return false,
            "string_literal" | "multiline_string_literal" | "character_literal" | "line_comment" | "block_comment" => return true,
            _ => node = n.parent(),
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn definition_uses_a_selection_start_off_a_name() {
        let r = ropey::Rope::from_str("val g = Greeter(1)");
        // Find selected `Greeter(` (8..16): the cursor ends after the `(`.
        let (start, end) = (8, 16);
        assert_eq!(definition_char(&r, end, Some(start..end)), 16, "on `1`: a name, keep the cursor");
        let r = ropey::Rope::from_str("val g = Greeter( 1)");
        assert_eq!(definition_char(&r, end, Some(start..end)), start, "off a name: the selection start");
        assert_eq!(definition_char(&r, 15, Some(8..15)), 15, "just after a name: keep it");
        assert_eq!(definition_char(&r, 16, None), 16, "no selection: the cursor");
    }
    use crate::theme::Theme;
    use crate::xmlcomplete::Completion;
    use gpui::size;
    use kiln_lsp::{Pos, Range};
    use serde_json::json;

    /// The completion popup sits below the cursor's line, and above it (not over it) when the
    /// window has no room below.
    #[gpui::test]
    fn completion_popup_beside_the_line(cx: &mut gpui::TestAppContext) {
        let dir = std::env::temp_dir().join(format!("kiln-app-popup-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("A.kt");
        std::fs::write(&file, (0..40).map(|i| format!("val v{i} = {i}\n")).collect::<String>()).unwrap();
        cx.update(|cx| cx.set_global(Theme(Palette::light())));
        let (ed, cx) = cx.add_window_view(|_, cx| Editor::new(dir.clone(), cx));
        cx.simulate_resize(size(px(900.), px(420.)));
        let items: Vec<Item> = (0..10).map(|i| Item { label: format!("item{i}"), insert: "x".into(), ..Default::default() }).collect();
        let at = |line: usize, cx: &mut gpui::VisualTestContext| {
            ed.update_in(cx, |ed, w, cx| {
                ed.open(&file, Some((line, 0)), w, cx);
                ed.completion = Some((Completion { replace: 0, items: items.clone() }, 0));
            });
            cx.run_until_parked();
            (cx.debug_bounds("cursor-line").unwrap(), cx.debug_bounds("completion-popup").unwrap())
        };
        let (line, popup) = at(1, cx);
        assert!(popup.top() >= line.bottom() && popup.top() < line.bottom() + px(2.), "below: {popup:?} {line:?}");
        // Line 13 is near the window's bottom: the list goes above, its bottom at the line's top.
        let (line, popup) = at(13, cx);
        assert!(line.bottom() + popup.size.height > px(420.), "the test needs a line without room below");
        assert!(popup.bottom() <= line.top() && popup.bottom() > line.top() - px(2.), "above: {popup:?} {line:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A hover goes when typing or when the editor loses the keyboard (to the find bar, say).
    #[gpui::test]
    fn hover_dismissed(cx: &mut gpui::TestAppContext) {
        let dir = std::env::temp_dir().join(format!("kiln-app-hover-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("A.kt");
        std::fs::write(&file, "val a = 1\n").unwrap();
        cx.update(|cx| cx.set_global(Theme(Palette::light())));
        let (ed, cx) = cx.add_window_view(|_, cx| Editor::new(dir.clone(), cx));
        // Focus events need an active window.
        cx.update(|w, _| w.activate_window());
        ed.update_in(cx, |ed, w, cx| ed.open(&file, None, w, cx));
        cx.run_until_parked();
        let show = |cx: &mut gpui::VisualTestContext| {
            ed.update(cx, |ed, cx| {
                ed.hover = Some((file.clone(), 0, 0, "val a: Int".into()));
                cx.notify();
            });
            cx.run_until_parked();
        };
        show(cx);
        assert!(cx.debug_bounds("hover-popup").is_some());
        let inside = cx.debug_bounds("cursor-line").unwrap().center();
        // The pointer leaves the code (for the tab bar).
        cx.simulate_mouse_move(inside, None, gpui::Modifiers::default());
        show(cx);
        cx.simulate_mouse_move(point(px(5.), px(5.)), None, gpui::Modifiers::default());
        assert!(ed.read_with(cx, |ed, _| ed.hover.is_none() && ed.rest.is_none()), "pointer left");
        // A scroll over the code.
        cx.simulate_mouse_move(inside, None, gpui::Modifiers::default());
        show(cx);
        cx.simulate_event(gpui::ScrollEvent { position: inside, delta: gpui::ScrollDelta::Pixels(point(px(0.), px(-20.))), ..Default::default() });
        assert!(ed.read_with(cx, |ed, _| ed.hover.is_none()), "scroll");
        show(cx);
        cx.simulate_input("x");
        assert!(ed.read_with(cx, |ed, _| ed.hover.is_none()), "typing");
        show(cx);
        ed.update_in(cx, |ed, w, cx| ed.open_find(w, cx));
        cx.run_until_parked();
        assert!(ed.read_with(cx, |ed, _| ed.hover.is_none()), "the find bar took the keyboard");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn completion_labels() {
        let item = |label: &str, kind, detail: Option<&str>| CompletionItem { label: label.into(), kind, detail: detail.map(String::from), insert_text: label.into() };
        // kotlin-lsp: labelDetails carries the overload's parameters and type.
        let raw = json!({"labelDetails": {"detail": "(tag: String, msg: String)", "description": "Int"}});
        let it = lsp_item(&item("d", Some(2), None), &raw);
        assert_eq!((it.label.as_str(), it.detail.as_str(), it.kind), ("d", "(tag: String, msg: String): Int", "f"));
        // A detail that is the parameter list joins the label; another detail follows it.
        assert_eq!(lsp_item(&item("e", Some(3), Some("(msg: String)")), &Value::Null).detail, "(msg: String)");
        assert_eq!(lsp_item(&item("TAG", Some(21), Some("String")), &Value::Null).detail, "  String");
        // jdtls puts the signature in the label already.
        assert_eq!(lsp_item(&item("d(String tag, String msg) : int", Some(2), Some("android.util.Log.d(String, String)")), &Value::Null).detail, "  android.util.Log.d(String, String)");
        assert_eq!((kind_mark(Some(7)), kind_mark(Some(14)), kind_mark(None)), ("C", "k", "·"));
        // No kind (kotlin-lsp): inferred from the signature, as its `Log.` items arrive.
        let bare = item("d", None, None);
        let f = lsp_item(&bare, &json!({"labelDetails": {"detail": "(tag: String?, msg: String)", "description": "Int"}}));
        let v = lsp_item(&item("ASSERT", None, None), &json!({"labelDetails": {"description": "Int"}}));
        assert_eq!((f.kind, v.kind, lsp_item(&bare, &Value::Null).kind), ("f", "v", "·"));
        // Operator (24) is a function; an unmapped kind (1, Text) uses the signature.
        assert_eq!(kind_mark(Some(24)), "f");
        let text = lsp_item(&item("x", Some(1), None), &json!({"labelDetails": {"detail": "(i: Int)"}}));
        assert_eq!(text.kind, "f");
        assert_eq!(clip("abcdef", 4), "abc…");
    }

    #[test]
    fn hover_markdown() {
        let md = "```kotlin\nfun greet(): Unit\n```\n\n\nSource: *[kiln-multi](file:///p/x.kt#3)*\n\n**Returns** the `snake_case` name, _not_ a_b.\n### Since\n";
        let lines = md_lines(md);
        let text: Vec<&str> = lines.iter().map(|(t, _)| t.as_str()).collect();
        assert_eq!(text, ["fun greet(): Unit", "", "Source: kiln-multi", "", "Returns the snake_case name, not a_b.", "Since"]);
        assert_eq!(lines[0].1.first(), Some(&(0..17)), "fenced lines are code");
        let (t, code) = &lines[4];
        assert_eq!(&t[code[0].clone()], "snake_case");
        assert_eq!(md_lines("a \\* b [x `y`](u)").first().unwrap(), &("a * b x y".to_string(), std::iter::once(8..9).collect()));
        // Unpaired marks are text: Kotlin's star projection, a leading underscore.
        assert_eq!(md_lines("Array<*> and _binding, a_b")[0].0, "Array<*> and _binding, a_b");
        assert_eq!(md_lines("see *[a_b](file:///x_y*z)*")[0].0, "see a_b");
        let diag = md_escape("Type mismatch: inferred type is `String` but *Int* was expected [x]");
        assert_eq!(md_lines(&diag)[0].0, "Type mismatch: inferred type is `String` but *Int* was expected [x]");
    }

    #[test]
    fn prefixes_filters_and_squiggles() {
        assert_eq!(prefix_len("    gre", 7), 3);
        assert_eq!(prefix_len("a.gr", 4), 2);
        assert_eq!(prefix_len("a.", 2), 0);
        let src = "package p\n\nimport androidx.compose.material3.Text\nimport a.b.*\nimport x.Y as Z\nimport static j.M.f;\nfun f() { val important = 1 }\n";
        assert_eq!(imports(&ropey::Rope::from_str(src)), ["androidx.compose.material3.Text", "a.b.*", "x.Y", "j.M.f"]);
        let it = |l: &str| Item { label: l.into(), insert: l.into(), ..Default::default() };
        assert_eq!(package(&ropey::Rope::from_str(src)), "p");
        let got: Vec<String> = filter(&[it("greet"), it("Green"), it("toString")], "gre", &[], "", true, None).into_iter().map(|i| i.label).collect();
        assert_eq!(got, ["greet", "Green"]);
        // kotlin-lsp's order for `Tex` in an Activity: Context constants first.
        let jdk = Item { label: "Text".into(), detail: " (jdk.javadoc.internal.doclets.formats.html.markup)".into(), ..Default::default() };
        let lib = Item { label: "TextLayout".into(), detail: " (okhttp3.internal.text)".into(), ..Default::default() };
        let mine = Item { label: "TextCache".into(), detail: " (com.example.app.internal)".into(), ..Default::default() };
        let class = |l: &str, pkg: &str| Item { label: l.into(), detail: format!(" ({pkg})"), kind: "C", ..Default::default() };
        let awt = class("TextArea", "java.awt");
        // As kotlin-lsp sends a JDK class: no kind, the package as the detail.
        let kindless = |l: &str, pkg: &str| Item { kind: "·", ..class(l, pkg) };
        let (input, style, jbr) = (kindless("TextInputCallback", "javax.security.auth.callback"), kindless("TextStyle", "java.time.format"), class("TextureWrapperImage", "com.jetbrains.desktop.image"));
        // A function whose signature names a JDK type isn't a class: it stays.
        let fun = Item { label: "TextOf".into(), detail: "(f: java.io.FileX)".into(), kind: "f", ..Default::default() };
        let server = [it("TEXT_SERVICES_MANAGER_SERVICE"), it("TextButton"), jdk, lib, mine, awt, input, style, jbr, fun, it("Text"), it("TextRange")];
        let have: HashSet<String> = ["java.time.format.TextStyle".to_string(), "javax.security.auth.callback.PasswordCallback".into()].into();
        let got = |android, have| -> Vec<String> { filter(&server, "Tex", &["androidx.compose.material3.Text".into()], "com.example.app.ui", android, have).into_iter().map(|i| i.label).collect() };
        assert_eq!(got(true, Some(&have)), ["Text", "TextButton", "TextCache", "TextStyle", "TextOf", "TextRange", "TEXT_SERVICES_MANAGER_SERVICE"]);
        assert_eq!(got(true, None), ["Text", "TextButton", "TextCache", "TextInputCallback", "TextStyle", "TextOf", "TextRange", "TEXT_SERVICES_MANAGER_SERVICE"], "android.jar not read yet");
        assert_eq!(
            got(false, Some(&have)),
            ["Text", "TextButton", "TextCache", "TextArea", "TextInputCallback", "TextStyle", "TextureWrapperImage", "TextOf", "TextRange", "TEXT_SERVICES_MANAGER_SERVICE"],
            "a project with no Android module keeps them"
        );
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
        // On an ASCII line UTF-16 columns are char columns: a squiggle under `=` (17:17) is
        // where the server's range starts, not a mapping slip.
        let line = "val broken: Int = \"text\"";
        assert_eq!(squiggle(&d((16, 16), (16, 17)), 16, line), Some((16, 17)));
        assert_eq!(line.chars().nth(16), Some('='));
    }
}
