//! The symbol picker over the index: ⇧⌘O lists the active file's outline (filtered here as you
//! type), ⌘T asks the index's workspace symbols for each query. Enter or a click opens the
//! symbol; a library symbol has no source, so it shows a note instead.

use std::path::{Path, PathBuf};
use std::sync::mpsc::Receiver;

use gpui::{Context, Entity, Focusable, Subscription, Window, div, prelude::*, px};
use serde_json::json;

use super::Editor;
use crate::index::{Reply, Sym, syms};
use crate::input::{Cancelled, LineInput, Submitted};
use crate::theme::Palette;

const ROWS: usize = 12;

pub struct Picker {
    /// The outline of this file; None: the project's symbols.
    file: Option<PathBuf>,
    input: Entity<LineInput>,
    typed: String,
    /// The outline, or the last answer for the query.
    all: Vec<Sym>,
    shown: Vec<Sym>,
    sel: usize,
    rx: Option<Receiver<Reply>>,
    _subs: Vec<Subscription>,
}

impl Picker {
    fn refilter(&mut self) {
        let q = self.typed.to_lowercase();
        self.shown = match &self.file {
            Some(_) => self.all.iter().filter(|s| s.name.to_lowercase().contains(&q)).cloned().collect(),
            None => self.all.clone(),
        };
        self.sel = 0;
    }
}

impl Editor {
    /// ⇧⌘O (`in_file`) or ⌘T: open the picker with its field focused.
    pub fn open_symbols(&mut self, in_file: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ix) = &self.index else {
            self.hint = Some("The symbol index is off (settings.json `index_enabled`)".into());
            return cx.notify();
        };
        let file = match (in_file, self.active_path()) {
            (true, Some(p)) => Some(p.to_path_buf()),
            (true, None) => return,
            (false, _) => None,
        };
        let rx = file.as_ref().map(|f| ix.call("outline", json!({ "file": f })));
        let input = cx.new(|cx| LineInput::new("", if in_file { "Go to symbol in file" } else { "Go to symbol in project" }, cx));
        let subs = vec![
            cx.observe(&input, |ed, i, cx| {
                let text = i.read(cx).text.clone();
                ed.picker_typed(text, cx);
            }),
            // Escape sends an empty Submitted, then Cancelled: accept after both, so a closed
            // picker accepts nothing.
            cx.subscribe_in(&input, window, |_, _, Submitted(_), w, cx| cx.defer_in(w, |ed, w, cx| ed.picker_accept(w, cx))),
            cx.subscribe_in(&input, window, |ed, _, Cancelled, w, cx| ed.close_picker(w, cx)),
        ];
        window.focus(&input.focus_handle(cx), cx);
        self.picker = Some(Picker { file, input, typed: String::new(), all: Vec::new(), shown: Vec::new(), sel: 0, rx, _subs: subs });
        cx.notify();
    }

    fn picker_typed(&mut self, text: String, cx: &mut Context<Self>) {
        let Some(p) = &mut self.picker else { return };
        if p.typed == text {
            return;
        }
        p.typed = text;
        if p.file.is_none() {
            // The newest query's answer replaces the last; an empty query shows nothing.
            p.rx = self.index.as_ref().filter(|_| !p.typed.trim().is_empty()).map(|ix| ix.call("symbols", json!({ "query": p.typed, "limit": 50 })));
            if p.rx.is_none() {
                p.all.clear();
            }
        }
        p.refilter();
        cx.notify();
    }

    /// Every tick: take the index's answer.
    /// True when the answer arrived (the caller repaints the window).
    pub(super) fn picker_poll(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(p) = &mut self.picker else { return false };
        let Some(Ok(reply)) = p.rx.as_ref().map(Receiver::try_recv) else { return false };
        p.rx = None;
        match reply {
            Ok(v) => p.all = syms(&v),
            Err(e) => eprintln!("kiln-app: index symbols: {e}"),
        }
        p.refilter();
        cx.notify();
        true
    }

    /// Up and Down while the picker is open.
    pub(super) fn picker_move(&mut self, down: bool, cx: &mut Context<Self>) -> bool {
        let Some(p) = &mut self.picker else { return false };
        let n = p.shown.len();
        if n > 0 {
            p.sel = if down { (p.sel + 1) % n } else { (p.sel + n - 1) % n };
        }
        cx.notify();
        true
    }

    pub(super) fn close_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.picker.take().is_some() {
            window.focus(&self.focus, cx);
            cx.notify();
        }
    }

    fn picker_accept(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(s) = self.picker.as_ref().and_then(|p| p.shown.get(p.sel).cloned()) else { return };
        self.close_picker(window, cx);
        self.open_sym(&s, window, cx);
    }

    fn open_sym(&mut self, s: &Sym, window: &mut Window, cx: &mut Context<Self>) {
        match s.line {
            Some(line) => {
                let col = s.col.unwrap_or(0);
                self.goto(Path::new(&s.path), line as usize, |l| crate::index::char_col(l, col), window, cx);
            }
            None => self.hint = Some(format!("{}  {} (library, no source) · index", s.fqn, s.sig)),
        }
        cx.notify();
    }

    pub(super) fn symbol_picker(&self, p: &Palette, cx: &mut Context<Self>) -> Option<impl IntoElement + use<>> {
        let pk = self.picker.as_ref()?;
        let first = pk.sel.saturating_sub(ROWS - 1);
        let root = self.root.clone();
        let rows = pk.shown.iter().enumerate().skip(first).take(ROWS).map(|(ix, s)| {
            let on = ix == pk.sel;
            let place = match (&pk.file, s.line) {
                (Some(_), Some(l)) => format!("{}", l + 1),
                (None, Some(l)) => format!("{}:{}", Path::new(&s.path).strip_prefix(&root).unwrap_or(Path::new(&s.path)).display(), l + 1),
                (_, None) => Path::new(&s.path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
            };
            let sym = s.clone();
            div()
                .id(("symbol", ix))
                .h(px(24.))
                .px(px(8.))
                .flex()
                .items_center()
                .gap(px(8.))
                .rounded(px(6.))
                .whitespace_nowrap()
                .overflow_hidden()
                .cursor_pointer()
                .when(on, |d| d.bg(p.accent).text_color(p.on_accent))
                .when(!on, |d| d.hover(|s| s.bg(p.hov)))
                .on_click(cx.listener(move |ed, _, w, cx| {
                    ed.close_picker(w, cx);
                    ed.open_sym(&sym, w, cx);
                }))
                .child(div().w(px(14.)).flex_none().child(crate::index::item(s).kind))
                .child(s.name.clone())
                .child(div().text_color(if on { p.on_accent } else { p.muted }).child(super::intel::clip(&s.container, 40)))
                .child(div().ml_auto().text_color(if on { p.on_accent } else { p.muted }).child(place))
        });
        let status = match (&pk.rx, pk.shown.len()) {
            (Some(_), _) => "…".to_string(),
            (None, 0) if pk.typed.is_empty() && pk.file.is_none() => "Type a symbol name".into(),
            (None, 0) => "No symbols".into(),
            (None, n) => format!("{n}"),
        };
        Some(
            div()
                .key_context("SymbolPicker")
                .flex_none()
                .px(px(16.))
                .py(px(6.))
                .flex()
                .flex_col()
                .gap(px(2.))
                .border_b_1()
                .border_color(p.hair)
                .text_size(px(12.))
                .child(
                    div()
                        .h(px(26.))
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .child(div().w(px(320.)).h(px(24.)).px(px(8.)).flex().items_center().rounded(px(6.)).bg(p.ctl).child(pk.input.clone()))
                        .child(div().text_color(p.muted).child(status))
                        .child(div().ml_auto().text_size(px(10.)).text_color(p.muted).child("index")),
                )
                .children(rows),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::{Palette, Theme};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    /// `rusty`, built into this target folder (`cargo build -p kiln-cli`).
    fn kiln() -> PathBuf {
        let exe = std::env::current_exe().unwrap();
        exe.ancestors().map(|d| d.join("rusty")).find(|p| p.is_file()).unwrap_or_default()
    }

    /// The real `rusty index serve` child on a two-file project, with no language server:
    /// completion and definition across files come from the index, ⇧⌘O lists the file's
    /// outline, ⌘T the project's symbols; closing the project stops the child (ledger empty).
    #[gpui::test]
    fn index_answers_without_a_server(cx: &mut gpui::TestAppContext) {
        if !kiln().is_file() {
            return eprintln!("skipped: {} not built (cargo build -p kiln-cli)", kiln().display());
        }
        let dir = std::env::temp_dir().join(format!("kiln-app-index-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let src = dir.join("app/src/main/kotlin/a");
        std::fs::create_dir_all(&src).unwrap();
        let dir = dir.canonicalize().unwrap();
        let src = dir.join("app/src/main/kotlin/a");
        std::fs::write(dir.join("settings.gradle.kts"), "include(\":app\")\n").unwrap();
        let greeter = src.join("Greeter.kt");
        std::fs::write(&greeter, "package a\n\nclass Greeter {\n    fun greet(name: String): String = \"hi $name\"\n    val count = 1\n}\n").unwrap();
        let main = src.join("Main.kt");
        std::fs::write(&main, "package a\n\nfun main() {\n    val g = Greeter()\n    g.greet(\"x\")\n    val n = Gree\n}\n// note\nval s = \"a ${n.x}\"\n").unwrap();
        let sup = Arc::new(kiln_proc::Supervisor::open(dir.join("ledger.json")).unwrap());
        cx.update(|cx| {
            cx.set_global(Theme(Palette::light()));
            cx.bind_keys(crate::editor::bindings());
            cx.bind_keys(crate::input::bindings());
        });
        let (ed, cx) = cx.add_window_view(|_, cx| Editor::new(dir.clone(), cx));
        cx.update(|w, _| w.activate_window());
        let (root, s2) = (dir.clone(), sup.clone());
        ed.update(cx, |ed, _| ed.index = Some(crate::index::Index::start(s2, kiln(), &root, Some(root.join("cache")))));
        // The workspace's tick, with the child's replies arriving on real threads.
        let pump = |cx: &mut gpui::VisualTestContext, what: &str, f: &dyn Fn(&Editor) -> bool| {
            let end = Instant::now() + Duration::from_secs(20);
            while !ed.read_with(cx, |ed, _| f(ed)) {
                assert!(Instant::now() < end, "timed out: {what}");
                std::thread::sleep(Duration::from_millis(10));
                ed.update_in(cx, |ed, w, cx| ed.lsp_tick(w, cx));
                cx.run_until_parked();
            }
        };
        pump(cx, "index ready", &|ed| ed.index.as_ref().unwrap().state() == crate::index::State::Ready);
        assert!(sup.entries().iter().any(|e| e.kind == kiln_proc::Kind::Indexer));

        // Completion after `Gree`, no server: the index's items, badged.
        ed.update_in(cx, |ed, w, cx| {
            ed.open(&main, Some((5, 16)), w, cx);
            ed.complete_now(cx);
        });
        pump(cx, "completion", &|ed| ed.completion.is_some());
        let (items, badge) = ed.read_with(cx, |ed, _| (ed.completion.as_ref().unwrap().0.clone(), ed.from_index));
        assert!(badge);
        assert_eq!(items.replace, 4);
        let g = items.items.iter().find(|i| i.label == "Greeter").expect("Greeter offered");
        assert_eq!((g.kind, g.insert.as_str()), ("C", "Greeter"));

        // Typing in a string or a comment asks for nothing; in code, or in `${…}` inside a string, it does.
        let asks = |line: usize, col: usize, cx: &mut gpui::VisualTestContext| {
            ed.update_in(cx, |ed, w, cx| {
                ed.completion = None;
                ed.complete_due = None;
                ed.open(&main, Some((line, col)), w, cx);
                ed.typed(cx, |b| b.insert("y"));
                let due = ed.complete_due.is_some();
                ed.edit(cx, |b| {
                    b.undo(false);
                });
                due
            })
        };
        assert!(!asks(4, 14, cx), "in a string");
        assert!(!asks(7, 7, cx), "in a comment");
        assert!(asks(8, 16, cx), "in `${{…}}` inside a string");
        assert!(asks(5, 16, cx), "in code");
        ed.update(cx, |ed, _| ed.complete_due = None);

        // kotlin-lsp cancels a completion while it imports the project: the index's list instead.
        let (tx, _rx) = std::sync::mpsc::channel();
        ed.update_in(cx, |ed, w, cx| {
            ed.completion = None;
            ed.open(&main, Some((5, 16)), w, cx);
            let mut lsp = crate::lsp::Lsp::new(tx);
            lsp.fake_reply(crate::lsp::Ask::Completion, ed.buf().unwrap(), (5, 16), Err(anyhow::anyhow!("cancelled")));
            ed.lsp = Some(lsp);
        });
        pump(cx, "completion after a cancelled server request", &|ed| ed.completion.is_some());
        assert!(ed.read_with(cx, |ed, _| ed.from_index && ed.completion.as_ref().unwrap().0.items.iter().any(|i| i.label == "Greeter")));
        ed.update(cx, |ed, _| (ed.lsp, ed.completion) = (None, None));

        // F12 just after `Greeter` in Main.kt: Greeter.kt at the class.
        ed.update_in(cx, |ed, w, cx| {
            ed.completion = None;
            ed.open(&main, Some((3, 19)), w, cx);
            ed.definition(cx);
        });
        pump(cx, "definition", &|ed| ed.active_path() == Some(greeter.as_path()));
        assert_eq!(ed.read_with(cx, |ed, _| ed.line_col()), Some((2, 6)));

        // ⇧⌘O on Greeter.kt: its outline; typing filters it; Enter opens the symbol.
        ed.update_in(cx, |ed, w, cx| ed.open_symbols(true, w, cx));
        pump(cx, "outline", &|ed| ed.picker.as_ref().is_some_and(|p| p.rx.is_none()));
        let names = |cx: &mut gpui::VisualTestContext| ed.read_with(cx, |ed, _| ed.picker.as_ref().map(|p| p.shown.iter().map(|s| s.name.clone()).collect::<Vec<_>>()));
        assert_eq!(names(cx), Some(vec!["Greeter".into(), "greet".into(), "count".into()]));
        cx.simulate_keystrokes("down down up");
        assert_eq!(ed.read_with(cx, |ed, _| ed.picker.as_ref().unwrap().sel), 1, "Up and Down move the selection");
        cx.simulate_input("cou");
        assert_eq!(names(cx), Some(vec!["count".into()]));
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert!(ed.read_with(cx, |ed, _| ed.picker.is_none()));
        assert_eq!(ed.read_with(cx, |ed, _| ed.line_col()), Some((4, 8)));

        // ⌘T: the project's symbols for the query; Escape closes without opening anything.
        ed.update_in(cx, |ed, w, cx| ed.open_symbols(false, w, cx));
        cx.simulate_input("greet");
        pump(cx, "symbols", &|ed| ed.picker.as_ref().is_some_and(|p| !p.shown.is_empty()));
        assert!(names(cx).unwrap().contains(&"greet".to_string()));
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert!(ed.read_with(cx, |ed, _| ed.picker.is_none()));
        assert_eq!(ed.read_with(cx, |ed, _| ed.line_col()), Some((4, 8)), "Escape opened nothing");

        // The project closes: the child saves, exits and leaves the ledger.
        let pid = ed.read_with(cx, |ed, _| ed.index.as_ref().unwrap().pid().unwrap());
        ed.update(cx, |ed, _| ed.index = None);
        let end = Instant::now() + Duration::from_secs(10);
        while !sup.entries().is_empty() || kiln_proc::start_time(pid).is_some() {
            assert!(Instant::now() < end, "index child still running: {:?}", sup.entries());
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(dir.join("cache").read_dir().unwrap().next().is_some(), "the cache was written");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
