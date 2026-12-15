//! Git in the window, through kiln-git (the git CLI): a status poll (every few seconds while
//! the window is active, and on focus, on save, after a write and when the active tab changes),
//! per-file marks in the navigator with a folder roll-up, the gutter's change markers, the
//! Source Control tab (staged and changed files, stage, unstage, diff, commit) and the branch
//! pill's switcher. Every git call runs on a background thread; the pump drains the results.

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

use gpui::{AnyElement, Context, Entity, FontWeight, Hsla, Subscription, Window, div, prelude::*, px};
use kiln_git::{Branch, File, Hunk, Repo, Status};

use super::{Menu, Workspace, menu_header, menu_row};
use crate::icons::icon;
use crate::input::{LineInput, Submitted};
use crate::theme::{MONO_FONT, Palette};

const POLL: Duration = Duration::from_secs(3);
/// Rows drawn per list; the rest are counted.
// ponytail: a plain list; a uniform_list if thousands of changes ever need to scroll smoothly.
const LIST_MAX: usize = 300;
const COMMIT: &str = "Committing…";
const SWITCH: &str = "Switching…";

/// A file's mark in the navigator. Declared weakest first: a folder shows its strongest.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Mark {
    Untracked,
    Added,
    Deleted,
    Renamed,
    Modified,
    Conflicted,
}

impl Mark {
    /// Against HEAD, as IntelliJ colours files: what the index says first, then the worktree.
    pub fn of(f: &File) -> Mark {
        match (f.x, f.y) {
            _ if f.conflict => Mark::Conflicted,
            ('?', _) => Mark::Untracked,
            ('A', _) => Mark::Added,
            ('D', _) | (_, 'D') => Mark::Deleted,
            ('R' | 'C', _) => Mark::Renamed,
            _ => Mark::Modified,
        }
    }

    pub fn letter(self) -> &'static str {
        match self {
            Mark::Untracked => "?",
            Mark::Added => "A",
            Mark::Deleted => "D",
            Mark::Renamed => "R",
            Mark::Modified => "M",
            Mark::Conflicted => "U",
        }
    }

    pub fn color(self, p: &Palette) -> Hsla {
        match self {
            Mark::Untracked => p.git,
            Mark::Added => p.ok,
            Mark::Deleted => p.muted,
            Mark::Renamed | Mark::Modified => p.accent,
            Mark::Conflicted => p.err,
        }
    }
}

/// Each changed file's mark by absolute path, plus every folder between it and the top level
/// with the strongest mark below it.
pub fn marks(top: &Path, files: &[File]) -> HashMap<PathBuf, Mark> {
    let mut out = HashMap::new();
    for f in files {
        let mark = Mark::of(f);
        let path = top.join(&f.path);
        for dir in path.ancestors().skip(1).take_while(|d| d.starts_with(top)) {
            let m = out.entry(dir.to_path_buf()).or_insert(mark);
            *m = (*m).max(mark);
        }
        out.insert(path, mark);
    }
    out
}

/// The pill's text: the branch (or a detached HEAD's commit) and the upstream counts.
pub fn branch_label(s: &Status) -> String {
    let mut l = match (&s.branch, &s.oid) {
        (Some(b), _) => b.clone(),
        (None, Some(oid)) => oid.chars().take(7).collect(),
        (None, None) => "HEAD".into(),
    };
    if s.ahead > 0 {
        l += &format!(" ↑{}", s.ahead);
    }
    if s.behind > 0 {
        l += &format!(" ↓{}", s.behind);
    }
    l
}

type Polled = (Repo, Status, Option<(PathBuf, Vec<Hunk>)>);

enum Msg {
    Polled(Result<Polled, String>),
    Wrote(&'static str, Result<String, String>),
    Branches(Vec<Branch>),
    Diff(PathBuf, bool, Result<(String, String), String>),
}

pub struct GitUi {
    message: Entity<LineInput>,
    repo: Option<Repo>,
    status: Option<Status>,
    pub marks: HashMap<PathBuf, Mark>,
    branches: Vec<Branch>,
    /// Why there is no status (not a repository, git missing).
    problem: Option<String>,
    /// What a running write is doing; polls wait for it.
    working: Option<&'static str>,
    polling: bool,
    due: bool,
    last: Option<Instant>,
    was_active: bool,
    /// The file the gutter markers were last asked for.
    hunks_for: Option<PathBuf>,
    /// The last write's outcome in git's own words (a hook's output, a refused switch); ok?
    output: Option<(bool, String)>,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    /// The user's login environment once the project's services have captured it; git and its
    /// hooks run with it (gpg, node or ktlint from Homebrew), as Gradle does.
    env: Option<kiln_git::Env>,
    _sub: Subscription,
}

impl GitUi {
    pub fn new(cx: &mut Context<Workspace>) -> Self {
        let message = cx.new(|cx| LineInput::new("", "Commit message", cx));
        // Escape clears the field and submits it empty: not a commit.
        let _sub = cx.subscribe(&message, |w, _, Submitted(text), cx| {
            if !text.is_empty() {
                w.git_commit(cx)
            }
        });
        let (tx, rx) = channel();
        Self {
            message,
            repo: None,
            status: None,
            marks: HashMap::new(),
            branches: Vec::new(),
            problem: None,
            working: None,
            polling: false,
            due: false,
            last: None,
            was_active: false,
            hunks_for: None,
            output: None,
            tx,
            rx,
            env: None,
            _sub,
        }
    }

    /// The login environment arrived: reopen the repository with it at the next poll.
    pub fn set_env(&mut self, vars: Vec<(String, String)>) {
        self.env = Some(std::sync::Arc::new(vars));
        (self.repo, self.due) = (None, true);
    }

    /// A project opened: forget the last one's repository. A fresh channel, so a poll or write
    /// still running for the old project can't bring its repository back.
    pub fn reset(&mut self) {
        (self.repo, self.status, self.problem, self.output, self.last, self.hunks_for) = (None, None, None, None, None, None);
        (self.polling, self.working, self.due) = (false, None, false);
        (self.tx, self.rx) = channel();
        self.marks.clear();
        self.branches.clear();
    }
}

impl Workspace {
    /// From the pump: take finished git work, then start a poll if one is due.
    pub(super) fn git_tick(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.note.as_deref() == Some(&format!("Git: {UNSAVED}")[..]) && !self.editor.as_ref().is_some_and(|e| e.read(cx).has_unsaved()) {
            self.note = None;
        }
        let msgs: Vec<Msg> = self.git.rx.try_iter().collect();
        for m in msgs {
            self.on_git(m, window, cx);
        }
        let Some(root) = self.root.clone() else { return };
        let active_file = self.editor.as_ref().and_then(|e| e.read(cx).active_path().map(Path::to_path_buf));
        let active = window.is_window_active();
        let g = &mut self.git;
        g.due |= (active && !g.was_active) || active_file != g.hunks_for;
        g.was_active = active;
        let stale = g.repo.is_some() && active && g.last.is_none_or(|t| t.elapsed() >= POLL);
        if (g.due || stale || g.last.is_none()) && !g.polling && g.working.is_none() {
            (g.polling, g.due, g.last, g.hunks_for) = (true, false, Some(Instant::now()), active_file.clone());
            let (repo, tx, env) = (g.repo.clone(), g.tx.clone(), g.env.clone());
            std::thread::spawn(move || {
                let r = poll(repo, env, &root, active_file).map_err(|e| e.to_string());
                let _ = tx.send(Msg::Polled(r));
            });
        }
    }

    /// Saved a file: refresh marks and the gutter now.
    pub(super) fn git_saved(&mut self) {
        self.git.due = true;
    }

    fn on_git(&mut self, m: Msg, window: &mut Window, cx: &mut Context<Self>) {
        match m {
            Msg::Polled(Ok((repo, status, hunks))) => {
                let g = &mut self.git;
                g.polling = false;
                // Files that came, went or changed (here or in another app) go to the index; a new
                // HEAD (branch switch, pull, reset) re-reads the project. Not on the first poll,
                // while the index is being built.
                let (paths, head) = match &g.status {
                    Some(old) if *old != status => (status_delta(&repo.top, old, &status), old.branch != status.branch || old.oid != status.oid),
                    _ => (Vec::new(), false),
                };
                if g.status.as_ref() != Some(&status) {
                    g.marks = marks(&repo.top, &status.files);
                    self.branch = Some(branch_label(&status));
                    g.status = Some(status);
                    cx.notify();
                }
                (g.repo, g.problem) = (Some(repo), None);
                if head {
                    self.refresh_index(cx);
                } else if let Some(ix) = self.editor.as_ref().and_then(|e| e.read(cx).index.as_ref()).filter(|_| !paths.is_empty()) {
                    ix.changed(&paths.iter().map(PathBuf::as_path).collect::<Vec<_>>());
                }
                if let (Some(ed), Some(h)) = (&self.editor, hunks) {
                    ed.update(cx, |ed, cx| {
                        if ed.git_hunks.as_ref() != Some(&h) {
                            ed.git_hunks = Some(h);
                            cx.notify();
                        }
                    });
                }
            }
            Msg::Polled(Err(e)) => {
                let g = &mut self.git;
                g.polling = false;
                if g.problem.as_ref() != Some(&e) {
                    eprintln!("kiln-app: git status: {e}");
                    (g.repo, g.status, g.problem) = (None, None, Some(e));
                    g.marks.clear();
                    cx.notify();
                }
            }
            Msg::Wrote(what, r) => {
                (self.git.working, self.git.due) = (None, true);
                match r {
                    Ok(out) => {
                        if what == COMMIT {
                            self.git.message.update(cx, |m, cx| m.set("", cx));
                        }
                        if what == SWITCH {
                            self.after_switch(cx);
                        }
                        if !out.is_empty() {
                            eprintln!("kiln-app: git: {out}");
                        }
                        self.git.output = (what == COMMIT || what == SWITCH).then_some((true, out));
                    }
                    Err(e) => self.git_failed(e),
                }
                cx.notify();
            }
            Msg::Branches(b) => {
                self.git.branches = b;
                cx.notify();
            }
            Msg::Diff(path, staged, Ok((old, new))) => {
                let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                let title = format!("{} {name}", if staged { "Staged changes to" } else { "Changes to" });
                self.sdk.open = false;
                if let Some(ed) = &self.editor {
                    ed.update(cx, |ed, cx| ed.show_git_diff(&path, &old, &new, title, window, cx));
                }
            }
            Msg::Diff(_, _, Err(e)) => self.git_failed(e),
        }
    }

    fn git_failed(&mut self, e: String) {
        eprintln!("kiln-app: git failed: {e}");
        self.note = e.lines().next().map(|l| format!("Git: {l}"));
        self.git.output = Some((false, e));
    }

    /// Run a write on a background thread; one at a time.
    fn git_write(&mut self, what: &'static str, cx: &mut Context<Self>, f: impl FnOnce(&Repo) -> io::Result<String> + Send + 'static) {
        let Some(repo) = self.git.repo.clone() else { return };
        if self.git.working.is_some() {
            return;
        }
        self.git.working = Some(what);
        let tx = self.git.tx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(Msg::Wrote(what, f(&repo).map_err(|e| e.to_string())));
        });
        cx.notify();
    }

    fn git_stage(&mut self, f: &File, stage: bool, cx: &mut Context<Self>) {
        let Some(top) = self.git.repo.as_ref().map(|r| r.top.clone()) else { return };
        // A staged rename unstages both of its paths.
        let paths: Vec<PathBuf> = std::iter::once(&f.path).chain(f.orig.iter()).map(|p| top.join(p)).collect();
        if stage {
            self.git_write("Staging…", cx, move |r| r.stage(&paths));
        } else {
            self.git_write("Unstaging…", cx, move |r| r.unstage(&paths));
        }
    }

    pub(super) fn git_commit(&mut self, cx: &mut Context<Self>) {
        let msg = self.git.message.read(cx).text.clone();
        let staged = self.git.status.as_ref().is_some_and(|s| s.files.iter().any(File::staged));
        if msg.trim().is_empty() || !staged {
            self.git.output = Some((false, if staged { "Enter a commit message." } else { "Nothing is staged: stage changes first." }.into()));
            return cx.notify();
        }
        self.git_write(COMMIT, cx, move |r| r.commit(&msg));
    }

    fn git_diff(&mut self, f: &File, staged: bool) {
        let Some(repo) = self.git.repo.clone() else { return };
        let (path, tx) = (repo.top.join(&f.path), self.git.tx.clone());
        std::thread::spawn(move || {
            let r = repo.file_diff(&path, staged).map_err(|e| e.to_string());
            let _ = tx.send(Msg::Diff(path, staged, r));
        });
    }

    /// The branch pill: open its menu and load the branches.
    pub(super) fn branch_menu(&mut self, cx: &mut Context<Self>) {
        self.toggle_menu(Menu::Branch, cx);
        if self.menu == Some(Menu::Branch)
            && let Some(repo) = self.git.repo.clone()
        {
            let tx = self.git.tx.clone();
            std::thread::spawn(move || {
                let _ = tx.send(Msg::Branches(repo.branches().unwrap_or_default()));
            });
        }
    }

    fn switch_branch(&mut self, name: String, cx: &mut Context<Self>) {
        self.menu = None;
        // Git can't see unsaved buffers: saving one after the switch would write the old
        // branch's text onto the new one.
        if self.editor.as_ref().is_some_and(|e| e.read(cx).has_unsaved()) {
            self.git_failed(UNSAVED.into());
            return cx.notify();
        }
        self.git_write(SWITCH, cx, move |r| r.switch(&name));
    }

    /// The files under the editor and the tree changed on disk.
    fn after_switch(&mut self, cx: &mut Context<Self>) {
        if let Some(ed) = &self.editor {
            let n = ed.update(cx, |ed, cx| ed.reload_clean(cx));
            eprintln!("kiln-app: branch switched, {n} open file(s) reloaded");
        }
        if let Some(root) = &self.root {
            let mut t = crate::tree::Node::root(root);
            if let Some(p) = self.editor.as_ref().and_then(|e| e.read(cx).active_path().map(Path::to_path_buf)) {
                t.reveal(&p);
            }
            self.rows = t.rows();
            self.tree = Some(t);
        }
    }

    pub(super) fn branch_menu_view(&self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let mut col = div().flex().flex_col().child(menu_header("Local Branches", p));
        if self.git.branches.is_empty() {
            col = col.child(div().px(px(10.)).py(px(4.)).text_color(p.muted).child("Loading…"));
        }
        for (ix, b) in self.git.branches.iter().enumerate() {
            let name = b.name.clone();
            col = col.child(menu_row(("branch-row", ix), b.name.clone(), String::new(), b.current, p).when(!b.current, |d| {
                d.on_click(cx.listener(move |w, _, _, cx| w.switch_branch(name.clone(), cx)))
            }));
        }
        col.child(
            div()
                .mt(px(4.))
                .pt(px(6.))
                .px(px(10.))
                .border_t_1()
                .border_color(p.hair)
                .text_size(px(12.))
                .text_color(p.muted)
                .child("Git refuses a switch that would overwrite local changes"),
        )
    }

    /// A navigator row's mark: the file's letter, or a dot for a folder with changes below.
    pub(super) fn tree_mark(&self, path: &Path, is_dir: bool, p: &Palette) -> Option<AnyElement> {
        let m = *self.git.marks.get(path)?;
        let c = m.color(p);
        Some(if is_dir {
            div().ml_auto().flex_none().size(px(6.)).rounded_full().bg(c).into_any_element()
        } else {
            div().ml_auto().flex_none().text_size(px(11.)).font_weight(FontWeight::SEMIBOLD).text_color(c).child(m.letter()).into_any_element()
        })
    }

    /// The navigator's Source Control tab.
    pub(super) fn git_panel(&self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let g = &self.git;
        let panel = div().flex_1().min_h(px(0.)).flex().flex_col().gap(px(8.));
        let Some(s) = &g.status else {
            let why = g.problem.clone().unwrap_or_else(|| "Reading Git status…".into());
            return panel.child(div().px(px(6.)).text_size(px(12.)).text_color(p.muted).child(why));
        };
        let staged: Vec<&File> = s.files.iter().filter(|f| f.staged()).collect();
        let changes: Vec<&File> = s.files.iter().filter(|f| f.unstaged()).collect();
        let upstream = s.upstream.as_ref().map(|u| format!("↔ {u}")).unwrap_or_else(|| "no upstream".into());
        let busy = g.working.is_some();
        panel
            .child(
                div()
                    .px(px(6.))
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .text_size(px(13.))
                    .child(icon("branch", 14., p.muted))
                    .child(div().font_weight(FontWeight::SEMIBOLD).child(branch_label(s)))
                    .child(div().ml_auto().text_size(px(11.)).text_color(p.muted).truncate().child(upstream)),
            )
            .child(div().h(px(28.)).px(px(8.)).flex().items_center().rounded(px(8.)).bg(p.ctl).text_size(px(13.)).child(g.message.clone()))
            .child(
                div()
                    .id("git-commit")
                    .h(px(28.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(8.))
                    .text_size(px(13.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .bg(p.accent)
                    .text_color(p.on_accent)
                    .when(busy, |d| d.opacity(0.5))
                    .when(!busy, |d| d.cursor_pointer().on_click(cx.listener(|w, _, _, cx| w.git_commit(cx))))
                    .child(match g.working {
                        Some(w) => w.to_string(),
                        None => format!("Commit {}", if staged.len() == 1 { "1 file".into() } else { format!("{} files", staged.len()) }),
                    }),
            )
            .when_some(g.output.clone(), |d, (ok, text)| {
                d.child(
                    div()
                        .id("git-output")
                        .max_h(px(120.))
                        .overflow_y_scroll()
                        .px(px(8.))
                        .py(px(6.))
                        .rounded(px(8.))
                        .bg(if ok { p.ctl } else { p.err_tint })
                        .font_family(MONO_FONT)
                        .text_size(px(11.))
                        .children(text.lines().map(|l| div().child(l.to_string())).collect::<Vec<_>>()),
                )
            })
            .child(
                div()
                    .id("git-lists")
                    .flex_1()
                    .min_h(px(0.))
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .child(self.git_list("Staged", &staged, true, p, cx))
                    .child(self.git_list("Changes", &changes, false, p, cx)),
            )
    }

    fn git_list(&self, title: &'static str, files: &[&File], staged: bool, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let top = self.git.repo.as_ref().map(|r| r.top.clone()).unwrap_or_default();
        let root = self.root.clone().unwrap_or_default();
        let header = div()
            .px(px(6.))
            .pt(px(6.))
            .pb(px(2.))
            .flex()
            .text_size(px(11.))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(p.muted)
            .child(format!("{title} · {}", files.len()));
        let rows = files.iter().take(LIST_MAX).enumerate().map(|(ix, f)| {
            let f = (*f).clone();
            let m = Mark::of(&f);
            // Paths as the project sees them, else as the repository does.
            let full = top.join(&f.path);
            let shown = full.strip_prefix(&root).unwrap_or(&f.path);
            let name = shown.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let dir = shown.parent().map(|d| d.display().to_string()).unwrap_or_default();
            let (f2, f3) = (f.clone(), f.clone());
            div()
                .id((title, ix))
                .h(px(24.))
                .px(px(6.))
                .flex()
                .items_center()
                .gap(px(6.))
                .rounded(px(6.))
                .text_size(px(12.))
                .whitespace_nowrap()
                .overflow_hidden()
                .cursor_pointer()
                .hover(|s| s.bg(p.hov))
                .on_click(cx.listener(move |w, _, _, _| w.git_diff(&f2, staged)))
                .child(div().w(px(10.)).flex_none().font_weight(FontWeight::SEMIBOLD).text_color(m.color(p)).child(m.letter()))
                .child(div().flex_none().text_color(m.color(p)).child(name))
                .child(div().flex_1().min_w(px(0.)).truncate().text_color(p.muted).child(dir))
                .child(
                    div()
                        .id((if staged { "unstage" } else { "stage" }, ix))
                        .flex_none()
                        .size(px(20.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(px(5.))
                        .hover(|s| s.bg(p.ctl))
                        .on_click(cx.listener(move |w, _, _, cx| {
                            cx.stop_propagation();
                            w.git_stage(&f3, !staged, cx);
                        }))
                        .child(if staged { div().text_color(p.muted).child("−").into_any_element() } else { icon("plus", 13., p.muted).into_any_element() }),
                )
        });
        let more = files.len().saturating_sub(LIST_MAX);
        div()
            .flex()
            .flex_col()
            .child(header)
            .children(rows)
            .when(more > 0, |d| d.child(div().px(px(22.)).text_size(px(11.)).text_color(p.muted).child(format!("{more} more"))))
    }
}

const UNSAVED: &str = "Save or close unsaved files before switching branches.";

/// The files whose status entry appeared, went or changed between two polls (renames' sources
/// too), as absolute paths.
fn status_delta(top: &Path, old: &Status, new: &Status) -> Vec<PathBuf> {
    let gone = old.files.iter().filter(|f| !new.files.contains(f));
    let came = new.files.iter().filter(|f| !old.files.contains(f));
    gone.chain(came).flat_map(|f| std::iter::once(&f.path).chain(&f.orig)).map(|p| top.join(p)).collect()
}

fn poll(repo: Option<Repo>, env: Option<kiln_git::Env>, root: &Path, active: Option<PathBuf>) -> io::Result<Polled> {
    let repo = match repo {
        Some(r) => r,
        None => Repo::open_with_env(root, env)?,
    };
    let status = repo.status()?;
    // Markers only for a tracked file with changes; the others have none to show.
    let hunks = active.map(|p| {
        let changed = repo.rel(&p).is_ok_and(|rel| status.files.iter().any(|f| f.path == rel && !f.untracked() && !f.conflict));
        let h = if changed { repo.diff_hunks(&p).unwrap_or_default() } else { Vec::new() };
        (p, h)
    });
    Ok((repo, status, hunks))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(path: &str, x: char, y: char, conflict: bool) -> File {
        File { path: path.into(), orig: None, x, y, conflict }
    }

    /// What the index is told after a poll: entries that came, went or changed, and a rename's
    /// source.
    #[test]
    fn delta_between_polls() {
        let st = |files: Vec<File>| Status { branch: Some("main".into()), oid: None, upstream: None, ahead: 0, behind: 0, files };
        let mut moved = file("b/New.kt", 'R', '.', false);
        moved.orig = Some("b/Old.kt".into());
        let old = st(vec![file("a/Same.kt", '.', 'M', false), file("a/Staged.kt", '.', 'M', false), file("a/Gone.kt", '?', '?', false)]);
        let new = st(vec![file("a/Same.kt", '.', 'M', false), file("a/Staged.kt", 'M', '.', false), moved]);
        let got = status_delta(Path::new("/r"), &old, &new);
        let want: Vec<PathBuf> = ["/r/a/Staged.kt", "/r/a/Gone.kt", "/r/a/Staged.kt", "/r/b/New.kt", "/r/b/Old.kt"].iter().map(PathBuf::from).collect();
        assert_eq!(got, want);
    }

    #[test]
    fn status_mapping_and_rollup() {
        let files = [
            file("app/src/A.kt", '.', 'M', false),
            file("app/src/B.kt", 'A', 'M', false),
            file("app/res/C.xml", '?', '?', false),
            file("lib/D.kt", 'U', 'U', true),
            file("lib/E.kt", '.', 'D', false),
            file("F.kt", 'R', '.', false),
            file("G.kt", 'M', 'D', false),
        ];
        let letters: Vec<&str> = files.iter().map(|f| Mark::of(f).letter()).collect();
        assert_eq!(letters, ["M", "A", "?", "U", "D", "R", "D"]);

        let top = Path::new("/r");
        let m = marks(top, &files);
        assert_eq!(m[Path::new("/r/app/src/A.kt")], Mark::Modified);
        assert_eq!(m[Path::new("/r/app/res")], Mark::Untracked);
        // A folder shows its strongest mark: Modified beats Added and Untracked, a conflict
        // beats everything.
        assert_eq!(m[Path::new("/r/app/src")], Mark::Modified);
        assert_eq!(m[Path::new("/r/app")], Mark::Modified);
        assert_eq!(m[Path::new("/r/lib")], Mark::Conflicted);
        assert_eq!(m[Path::new("/r")], Mark::Conflicted);
        assert!(!m.contains_key(Path::new("/")));
        assert_eq!(m.len(), 7 + 5);

        let mut s = Status { branch: Some("main".into()), ahead: 2, ..Default::default() };
        assert_eq!(branch_label(&s), "main ↑2");
        (s.branch, s.oid, s.ahead, s.behind) = (None, Some("0123456789".into()), 0, 1);
        assert_eq!(branch_label(&s), "0123456 ↓1");
    }

    /// The window against a throwaway repository: the poll fills the pill, the tree's marks and
    /// the gutter; stage and commit go through the background writes. The repository's git
    /// config is local to it.
    #[gpui::test]
    fn poll_stage_commit(cx: &mut gpui::TestAppContext) {
        use crate::services::Mock;
        use crate::theme::Theme;
        use crate::workspace::Auto;
        let dir = std::env::temp_dir().join(format!("kiln-app-git-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("app")).unwrap();
        let dir = dir.canonicalize().unwrap();
        let git = |args: &[&str]| {
            let o = std::process::Command::new("git").arg("-C").arg(&dir).args(args).env_remove("GIT_DIR").env_remove("GIT_INDEX_FILE").output().unwrap();
            assert!(o.status.success(), "{args:?}: {}", String::from_utf8_lossy(&o.stderr));
        };
        git(&["init", "-q", "-b", "main"]);
        let hooks = dir.join(".git/hooks").display().to_string();
        for (k, v) in [("user.name", "Kiln Test"), ("user.email", "test@example.invalid"), ("commit.gpgsign", "false"), ("core.hooksPath", hooks.as_str())] {
            git(&["config", k, v]);
        }
        std::fs::write(dir.join("settings.gradle.kts"), "rootProject.name = \"g\"\n").unwrap();
        std::fs::write(dir.join("app/A.kt"), "val a = 1\nval b = 2\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "init"]);
        git(&["branch", "other"]);
        std::fs::write(dir.join("app/A.kt"), "val a = 1\nval b = 3\nval c = 4\n").unwrap();
        std::fs::write(dir.join("app/New.kt"), "x\n").unwrap();

        cx.update(|cx| {
            cx.set_global(Theme(Palette::light()));
            cx.bind_keys(crate::editor::bindings());
        });
        let (w, cx) = cx.add_window_view(|window, cx| Workspace::new(Some(dir.clone()), Auto::default(), Some(Mock::Ok), None, window, cx));
        let settle = |cx: &mut gpui::VisualTestContext, done: &dyn Fn(&Workspace) -> bool| {
            for _ in 0..300 {
                if w.read_with(cx, |w, _| done(w)) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(10)); // git runs on real threads
                cx.executor().advance_clock(Duration::from_millis(50));
                cx.run_until_parked();
            }
            panic!("git work didn't finish");
        };
        w.update_in(cx, |w, window, cx| {
            let ed = w.editor.clone().unwrap();
            ed.update(cx, |ed, cx| ed.open(&dir.join("app/A.kt"), None, window, cx));
        });
        settle(cx, &|w| w.git.status.is_some() && !w.git.polling && w.git.hunks_for.as_deref() == Some(&dir.join("app/A.kt")));
        let (branch, marks) = w.read_with(cx, |w, _| (w.branch.clone(), w.git.marks.clone()));
        assert_eq!(branch.as_deref(), Some("main"));
        assert_eq!(marks[&dir.join("app/A.kt")], Mark::Modified);
        assert_eq!(marks[&dir.join("app/New.kt")], Mark::Untracked);
        assert_eq!(marks[&dir.join("app")], Mark::Modified);
        let hunks = w.read_with(cx, |w, cx| w.editor.as_ref().unwrap().read(cx).git_hunks.clone());
        assert_eq!(hunks.map(|h| h.1), Some(vec![Hunk { change: kiln_git::Change::Modified, start: 1, len: 2 }]));

        // Commit with nothing staged is refused before git runs.
        w.update(cx, |w, cx| w.git_commit(cx));
        assert!(w.read_with(cx, |w, _| w.git.output.as_ref().is_some_and(|(ok, t)| !ok && t.starts_with("Nothing is staged"))));
        let a = w.read_with(cx, |w, _| w.git.status.as_ref().unwrap().files.iter().find(|f| f.path == Path::new("app/A.kt")).cloned().unwrap());
        w.update(cx, |w, cx| w.git_stage(&a, true, cx));
        settle(cx, &|w| w.git.working.is_none() && w.git.status.as_ref().is_some_and(|s| s.files.iter().any(File::staged)));
        w.update(cx, |w, cx| {
            w.git.message.update(cx, |m, cx| m.set("change b", cx));
            w.git_commit(cx);
        });
        settle(cx, &|w| w.git.working.is_none() && !w.git.polling && w.git.status.as_ref().is_some_and(|s| !s.files.iter().any(File::staged)));
        let (out, msg, files) = w.read_with(cx, |w, cx| (w.git.output.clone(), w.git.message.read(cx).text.clone(), w.git.status.clone().unwrap().files));
        assert!(out.is_some_and(|(ok, t)| ok && t.ends_with("change b")));
        assert_eq!(msg, "");
        assert_eq!(files.len(), 1); // New.kt, still untracked

        // Switching: refused while a buffer is unsaved, then by git while A.kt has a change
        // `other` would overwrite; with the file back as committed, it switches.
        cx.simulate_input("z");
        w.update(cx, |w, cx| w.switch_branch("other".into(), cx));
        let refused = w.read_with(cx, |w, _| (w.git.working, w.git.output.clone()));
        assert!(refused.0.is_none() && refused.1.is_some_and(|(ok, t)| !ok && t.starts_with("Save or close")));
        cx.simulate_keystrokes("cmd-s");
        settle(cx, &|w| w.git.status.as_ref().is_some_and(|s| s.files.len() == 2) && !w.git.polling);
        w.update(cx, |w, cx| w.switch_branch("other".into(), cx));
        settle(cx, &|w| w.git.working.is_none());
        let out = w.read_with(cx, |w, _| w.git.output.clone().unwrap());
        assert!(!out.0 && out.1.contains("would be overwritten"), "{out:?}");
        std::fs::write(dir.join("app/A.kt"), "val a = 1\nval b = 3\nval c = 4\n").unwrap();
        w.update(cx, |w, cx| w.switch_branch("other".into(), cx));
        settle(cx, &|w| w.git.working.is_none() && !w.git.polling && w.branch.as_deref() == Some("other"));
        let out = w.read_with(cx, |w, _| w.git.output.clone().unwrap());
        assert!(out.0 && out.1.contains("Switched to branch 'other'"), "{out:?}");
        assert_eq!(std::fs::read_to_string(dir.join("app/A.kt")).unwrap(), "val a = 1\nval b = 2\n");
        // The open tab took the branch's text: nothing unsaved, and saving changes nothing.
        cx.simulate_keystrokes("cmd-s");
        assert!(w.read_with(cx, |w, cx| !w.editor.as_ref().unwrap().read(cx).has_unsaved()));
        assert_eq!(std::fs::read_to_string(dir.join("app/A.kt")).unwrap(), "val a = 1\nval b = 2\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
