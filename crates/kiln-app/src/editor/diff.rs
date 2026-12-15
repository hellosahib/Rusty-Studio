//! MCP's `open_file` and `show_diff` in the app, and the read-only diff view `show_diff` opens
//! in the editor. Nothing here writes a file.

use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;

use gpui::{Context, SharedString, Window, div, prelude::*, px};
use kiln_mcp::{Call, Done, Outcome};
use serde_json::json;

use super::Editor;
use crate::services::Ev;
use crate::theme::Palette;

/// What an MCP call asks the window to show.
pub enum McpUi {
    Open { path: PathBuf, line: Option<u32>, column: Option<u32> },
    Diff { path: PathBuf, new_text: String },
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Tag {
    Same,
    Removed,
    Added,
    /// Unchanged lines left out: their count.
    Skipped(usize),
}

/// Unchanged lines kept around each change.
const CONTEXT: usize = 3;
/// The changed middle is diffed line by line up to this many cells (old × new lines).
const LCS_MAX: usize = 2_000_000;

/// The lines of `old` → `new`, with unchanged runs beyond [`CONTEXT`] collapsed.
pub fn diff<'a>(old: &'a str, new: &'a str) -> Vec<(Tag, &'a str)> {
    let (a, b): (Vec<&str>, Vec<&str>) = (old.lines().collect(), new.lines().collect());
    let pre = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let suf = a[pre..].iter().rev().zip(b[pre..].iter().rev()).take_while(|(x, y)| x == y).count();
    let (am, bm) = (&a[pre..a.len() - suf], &b[pre..b.len() - suf]);
    let mut out: Vec<(Tag, &str)> = a[..pre].iter().map(|l| (Tag::Same, *l)).collect();
    if am.len() * bm.len() <= LCS_MAX {
        // LCS lengths of the suffixes, then walk forward.
        let w = bm.len() + 1;
        let mut t = vec![0u32; (am.len() + 1) * w];
        for i in (0..am.len()).rev() {
            for j in (0..bm.len()).rev() {
                t[i * w + j] = if am[i] == bm[j] { t[(i + 1) * w + j + 1] + 1 } else { t[(i + 1) * w + j].max(t[i * w + j + 1]) };
            }
        }
        let (mut i, mut j) = (0, 0);
        while i < am.len() || j < bm.len() {
            if i < am.len() && j < bm.len() && am[i] == bm[j] {
                out.push((Tag::Same, am[i]));
                (i, j) = (i + 1, j + 1);
            } else if j < bm.len() && (i == am.len() || t[i * w + j + 1] >= t[(i + 1) * w + j]) {
                out.push((Tag::Added, bm[j]));
                j += 1;
            } else {
                out.push((Tag::Removed, am[i]));
                i += 1;
            }
        }
    } else {
        // ponytail: a huge changed middle shows as all removed then all added; Myers if it matters.
        out.extend(am.iter().map(|l| (Tag::Removed, *l)));
        out.extend(bm.iter().map(|l| (Tag::Added, *l)));
    }
    out.extend(a[a.len() - suf..].iter().map(|l| (Tag::Same, *l)));
    collapse(out)
}

fn collapse(lines: Vec<(Tag, &str)>) -> Vec<(Tag, &str)> {
    let changed: Vec<usize> = lines.iter().enumerate().filter(|(_, (t, _))| *t != Tag::Same).map(|(i, _)| i).collect();
    let near = |i: usize| changed.iter().any(|&c| c.abs_diff(i) <= CONTEXT);
    let mut out = Vec::new();
    let mut skipped = 0;
    for (i, l) in lines.into_iter().enumerate() {
        if l.0 == Tag::Same && !near(i) {
            skipped += 1;
            continue;
        }
        if skipped > 0 {
            out.push((Tag::Skipped(skipped), ""));
            skipped = 0;
        }
        out.push(l);
    }
    if skipped > 0 {
        out.push((Tag::Skipped(skipped), ""));
    }
    out
}

/// The diff view's state: the file and its rows.
pub struct DiffView {
    pub path: PathBuf,
    pub rows: Vec<(Tag, SharedString)>,
    pub added: usize,
    pub removed: usize,
    /// What the breadcrumb calls it; None: an MCP proposal.
    pub title: Option<String>,
}

impl DiffView {
    pub fn new(path: PathBuf, old: &str, new: &str) -> Self {
        let rows: Vec<(Tag, SharedString)> = diff(old, new).into_iter().map(|(t, l)| (t, SharedString::from(l.to_string()))).collect();
        let count = |tag| rows.iter().filter(|(t, _)| *t == tag).count();
        let (added, removed) = (count(Tag::Added), count(Tag::Removed));
        Self { path, rows, added, removed, title: None }
    }
}

/// The app's side of open_file and show_diff, on the MCP server's thread: check the path, hand
/// the window the work, answer at once.
pub fn mcp_call(root: &Path, tx: &Sender<Ev>, call: Call) -> Outcome {
    match call {
        Call::OpenFile { path, line, column } => {
            let path = kiln_mcp::project_file(root, &path)?;
            let value = json!({"opened": path, "line": line, "column": column});
            let _ = tx.send(Ev::Mcp(McpUi::Open { path, line, column }));
            Ok(Done { value, ..Default::default() })
        }
        Call::ShowDiff { path, new_text } => {
            let path = kiln_mcp::project_file(root, &path)?;
            let old = std::fs::read_to_string(&path)?;
            let v = DiffView::new(path.clone(), &old, &new_text);
            let value = json!({"shown": path, "added": v.added, "removed": v.removed, "written": false});
            let _ = tx.send(Ev::Mcp(McpUi::Diff { path, new_text }));
            Ok(Done { value, ..Default::default() })
        }
        _ => unreachable!("only calls that need the app come here"),
    }
}

impl Editor {
    /// MCP open_file: open at the 1-based position, if any.
    pub fn mcp_open(&mut self, path: &Path, line: Option<u32>, column: Option<u32>, window: &mut Window, cx: &mut Context<Self>) {
        let pos = line.map(|l| (l as usize - 1, column.map_or(0, |c| c as usize - 1)));
        self.open(path, pos, window, cx);
    }

    /// MCP show_diff: the file against `new_text`, read-only, until Esc.
    pub fn show_diff(&mut self, path: &Path, new_text: &str, cx: &mut Context<Self>) {
        match std::fs::read_to_string(path) {
            Ok(old) => self.diff = Some(DiffView::new(path.to_path_buf(), &old, new_text)),
            Err(e) => self.note = Some(format!("Can't diff {}: {e}", path.display())),
        }
        cx.notify();
    }

    pub(super) fn diff_rows(&self, range: Range<usize>, p: &Palette) -> Vec<gpui::AnyElement> {
        let Some(v) = &self.diff else { return Vec::new() };
        v.rows[range.start.min(v.rows.len())..range.end.min(v.rows.len())]
            .iter()
            .map(|(tag, text)| {
                let (mark, bg, color) = match tag {
                    Tag::Same => (" ", None, p.text),
                    Tag::Removed => ("−", Some(p.err_tint), p.text),
                    Tag::Added => ("+", Some(p.accent_tint), p.text),
                    Tag::Skipped(_) => ("⋯", None, p.muted),
                };
                let text = match tag {
                    Tag::Skipped(n) => SharedString::from(format!("{n} unchanged line{}", if *n == 1 { "" } else { "s" })),
                    _ => text.clone(),
                };
                div()
                    .h(px(self.line_h()))
                    .w_full()
                    .flex()
                    .items_center()
                    .whitespace_nowrap()
                    .when_some(bg, |d, bg| d.bg(bg))
                    .text_color(color)
                    .child(div().w(px(40.)).flex_none().text_center().text_color(p.muted).child(mark))
                    .child(text)
                    .into_any_element()
            })
            .collect()
    }

    /// The breadcrumb line while a diff shows.
    pub(super) fn diff_title(&self) -> Option<String> {
        let v = self.diff.as_ref()?;
        let name = v.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        Some(match &v.title {
            Some(t) => format!("{t} · +{} −{} · Esc closes", v.added, v.removed),
            None => format!("Proposed change to {name} · +{} −{} · not applied · Esc closes", v.added, v.removed),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tags(old: &str, new: &str) -> Vec<(Tag, String)> {
        diff(old, new).into_iter().map(|(t, l)| (t, l.to_string())).collect()
    }

    #[test]
    fn line_diff() {
        use Tag::*;
        let s = |t, l: &str| (t, l.to_string());
        assert_eq!(tags("a\nb\nc\n", "a\nB\nc\nd\n"), [s(Same, "a"), s(Added, "B"), s(Removed, "b"), s(Same, "c"), s(Added, "d")]);
        assert_eq!(tags("x\n", "x\n"), [s(Skipped(1), "")]);
        assert_eq!(tags("", "new\n"), [s(Added, "new")]);
        // Unchanged runs beyond three lines of context collapse.
        let old: String = (0..20).map(|i| format!("{i}\n")).collect();
        let new = old.replace("10\n", "ten\n");
        let got = tags(&old, &new);
        assert_eq!(got.first(), Some(&s(Skipped(7), "")));
        assert_eq!(got.iter().filter(|(t, _)| *t == Same).count(), 6);
        assert_eq!(got.last(), Some(&s(Skipped(6), "")));
        let v = DiffView::new("A.kt".into(), &old, &new);
        assert_eq!((v.added, v.removed), (1, 1));
    }

    /// The app's MCP hook: paths confined to the project, nothing written, the window told.
    #[test]
    fn mcp_calls() {
        let dir = std::env::temp_dir().join(format!("kiln-app-diff-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("A.kt"), "val a = 1\n").unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let d = mcp_call(&dir, &tx, Call::ShowDiff { path: "A.kt".into(), new_text: "val a = 2\n".into() }).unwrap();
        assert_eq!((d.value["added"].as_u64(), d.value["removed"].as_u64(), d.value["written"].as_bool()), (Some(1), Some(1), Some(false)));
        assert_eq!(std::fs::read_to_string(dir.join("A.kt")).unwrap(), "val a = 1\n");
        assert!(matches!(rx.try_recv(), Ok(Ev::Mcp(McpUi::Diff { .. }))));
        let d = mcp_call(&dir, &tx, Call::OpenFile { path: dir.join("A.kt"), line: Some(1), column: None }).unwrap();
        assert_eq!(d.value["line"], 1);
        assert!(matches!(rx.try_recv(), Ok(Ev::Mcp(McpUi::Open { line: Some(1), .. }))));
        assert!(mcp_call(&dir, &tx, Call::OpenFile { path: "/etc/hosts".into(), line: None, column: None }).is_err());
        assert!(rx.try_recv().is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
