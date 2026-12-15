//! Session restore: `<project>/.kiln/session.json` keeps the open tabs (cursor and first visible
//! line each), the active tab, the navigator and console tabs, which side panels are open, and
//! the dock sizes. `.kiln/` holds a `.gitignore` of `*`, so none of it shows in Git.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TabState {
    pub path: PathBuf,
    /// Cursor, 0-based.
    pub line: usize,
    pub col: usize,
    /// First visible line.
    pub top: usize,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Session {
    pub tabs: Vec<TabState>,
    pub active: usize,
    /// files, search or devices.
    pub nav: String,
    pub nav_open: bool,
    pub right_open: bool,
    /// logcat, build, problems, tests or debug.
    pub pane: String,
    pub layout: Layout,
}

impl Default for Session {
    fn default() -> Self {
        Self { tabs: Vec::new(), active: 0, nav: "files".into(), nav_open: true, right_open: false, pane: "logcat".into(), layout: Layout::default() }
    }
}

/// Dock sizes in points, changed by dragging the splitters between panels.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Layout {
    pub nav_w: f32,
    pub console_h: f32,
    pub right_w: f32,
}

impl Default for Layout {
    fn default() -> Self {
        Self { nav_w: 260., console_h: 210., right_w: 340. }
    }
}

/// The splitters, each with the size it moves and its bounds.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Split {
    Nav,
    Console,
    Right,
}

impl Split {
    pub fn range(self) -> (f32, f32) {
        match self {
            Split::Nav => (180., 480.),
            Split::Console => (100., 600.),
            Split::Right => (240., 640.),
        }
    }
}

/// The editor keeps at least this much room beside and above the docks.
const MIN_EDITOR_W: f32 = 360.;
const MIN_EDITOR_H: f32 = 160.;

impl Layout {
    pub fn get(&self, s: Split) -> f32 {
        match s {
            Split::Nav => self.nav_w,
            Split::Console => self.console_h,
            Split::Right => self.right_w,
        }
    }

    /// Set a size, clamped to the splitter's bounds; NaN resets it.
    pub fn set(&mut self, s: Split, v: f32) {
        let (lo, hi) = s.range();
        let v = if v.is_nan() { Layout::default().get(s) } else { v.clamp(lo, hi) };
        match s {
            Split::Nav => self.nav_w = v,
            Split::Console => self.console_h = v,
            Split::Right => self.right_w = v,
        }
    }

    pub fn reset(&mut self, s: Split) {
        self.set(s, Layout::default().get(s));
    }

    /// Every size clamped to its bounds (a hand-edited session may hold anything).
    pub fn clamped(mut self) -> Self {
        for s in [Split::Nav, Split::Console, Split::Right] {
            self.set(s, self.get(s));
        }
        self
    }

    /// The sizes to draw in a window of `w` x `h` (the main area, between toolbar and footer):
    /// docks shrink, down to their minimums, so the editor keeps its room. The stored sizes
    /// stay, so a window made bigger again gets them back.
    pub fn fit(&self, w: f32, h: f32, nav_open: bool, right_open: bool) -> Layout {
        let mut out = self.clamped();
        let over = |size: &mut f32, min: f32, excess: f32| {
            let cut = excess.max(0.).min(*size - min);
            *size -= cut;
            excess - cut
        };
        let side = if nav_open { out.nav_w } else { 0. } + if right_open { out.right_w } else { 0. };
        let excess = side + MIN_EDITOR_W - w;
        let excess = if right_open { over(&mut out.right_w, Split::Right.range().0, excess) } else { excess };
        if nav_open {
            over(&mut out.nav_w, Split::Nav.range().0, excess);
        }
        let excess = out.console_h + MIN_EDITOR_H - h;
        over(&mut out.console_h, Split::Console.range().0, excess);
        out
    }
}

pub fn path(root: &Path) -> PathBuf {
    root.join(".kiln/session.json")
}

/// A missing or unreadable file is no session.
pub fn load(root: &Path) -> Option<Session> {
    let s: Session = serde_json::from_slice(&fs::read(path(root)).ok()?).ok()?;
    Some(Session { layout: s.layout.clamped(), ..s })
}

pub fn save(root: &Path, s: &Session) -> io::Result<()> {
    let kiln = root.join(".kiln");
    fs::create_dir_all(&kiln)?;
    let ignore = kiln.join(".gitignore");
    if !ignore.exists() {
        fs::write(&ignore, "*\n")?;
    }
    crate::buffer::write_atomic(&path(root), &serde_json::to_vec_pretty(s)?)
}

/// `--session <project>`: the saved session as JSON.
pub fn print(root: &Path) -> bool {
    let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    match load(&root) {
        Some(s) => {
            println!("{}", serde_json::to_string_pretty(&s).expect("plain struct"));
            true
        }
        None => {
            eprintln!("kiln-app: no session at {}", path(&root).display());
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_and_gitignore() {
        let root = std::env::temp_dir().join(format!("kiln-session-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        assert_eq!(load(&root), None);
        let s = Session {
            tabs: vec![TabState { path: root.join("A.kt"), line: 3, col: 4, top: 1 }, TabState { path: root.join("B.kt"), ..Default::default() }],
            active: 1,
            nav: "search".into(),
            nav_open: false,
            right_open: true,
            pane: "build".into(),
            layout: Layout { nav_w: 300., console_h: 250., right_w: 400. },
        };
        save(&root, &s).unwrap();
        assert_eq!(load(&root), Some(s));
        assert_eq!(fs::read_to_string(root.join(".kiln/.gitignore")).unwrap(), "*\n");
        // Missing keys default; out-of-range sizes are clamped.
        fs::write(path(&root), r#"{"layout": {"nav_w": 5000}}"#).unwrap();
        let s = load(&root).unwrap();
        assert_eq!((s.nav_open, s.nav.as_str(), s.layout.nav_w, s.layout.console_h), (true, "files", 480., 210.));
        fs::write(path(&root), "garbage").unwrap();
        assert_eq!(load(&root), None);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn splitter_clamps_and_fit() {
        let mut l = Layout::default();
        l.set(Split::Nav, 10.);
        l.set(Split::Console, 9000.);
        l.set(Split::Right, 300.);
        assert_eq!((l.nav_w, l.console_h, l.right_w), (180., 600., 300.));
        l.reset(Split::Console);
        assert_eq!(l.console_h, 210.);
        // Roomy window: as stored.
        let big = Layout { nav_w: 400., console_h: 500., right_w: 500. };
        assert_eq!(big.fit(2000., 1200., true, true), big);
        // Narrow: the right panel gives way first, then the navigator, never below minimums.
        let f = big.fit(1000., 1200., true, true);
        assert_eq!((f.nav_w, f.right_w), (400., 240.));
        let f = big.fit(700., 1200., true, true);
        assert_eq!((f.nav_w, f.right_w), (180., 240.));
        // A closed panel takes no room; short windows shrink the console.
        assert_eq!(big.fit(1000., 1200., true, false).nav_w, 400.);
        assert_eq!(big.fit(2000., 500., true, true).console_h, 340.);
        assert_eq!(big.fit(2000., 100., true, true).console_h, 100.);
    }
}
