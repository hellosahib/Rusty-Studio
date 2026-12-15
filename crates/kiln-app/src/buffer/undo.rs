//! Undo history (spec "Editor core"): a linear stack of transactions. Typing within 1 s on one
//! line coalesces into one step; the stack keeps at most 1,000 steps or 32 MB of edit text.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

const MAX_STEPS: usize = 1000;
const MAX_BYTES: usize = 32 << 20;
const COALESCE: Duration = Duration::from_secs(1);

/// One replacement, in bytes of the text it applied to: `old` at `byte` became `new`. A
/// transaction's edits, in order, are what tree-sitter, LSP didChange and anchors replay.
#[derive(Clone, Debug, PartialEq)]
pub struct Edit {
    pub byte: usize,
    pub old: String,
    pub new: String,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Source {
    User,
    /// A reload from disk (another program or an agent wrote the file).
    External,
}

/// Selections as (anchor, cursor) char positions, the primary first.
pub type Sels = Vec<(usize, usize)>;

pub struct Txn {
    pub edits: Vec<Edit>,
    pub sel_before: Sels,
    pub sel_after: Sels,
    pub source: Source,
    /// When the last edit merged into this step.
    at: Instant,
}

impl Txn {
    pub fn new(edits: Vec<Edit>, sel_before: Sels, sel_after: Sels, source: Source, at: Instant) -> Self {
        Self { edits, sel_before, sel_after, source, at }
    }

    /// The edits that undo this step, in the order to apply them.
    pub fn inverse(&self) -> Vec<Edit> {
        self.edits.iter().rev().map(|e| Edit { byte: e.byte, old: e.new.clone(), new: e.old.clone() }).collect()
    }

    fn bytes(&self) -> usize {
        self.edits.iter().map(|e| e.old.len() + e.new.len()).sum()
    }

    /// Typing: every edit types one character (one per cursor, maybe over a selection), or every
    /// edit deletes one. A newline ends the run, so a coalesced step never spans lines.
    fn kind(&self) -> Option<bool> {
        let one = |s: &str| s.chars().count() == 1 && s != "\n" && s != "\r";
        if self.edits.iter().all(|e| one(&e.new)) {
            Some(true)
        } else if self.edits.iter().all(|e| e.new.is_empty() && one(&e.old)) {
            Some(false)
        } else {
            None
        }
    }
}

#[derive(Default)]
pub struct History {
    undo: VecDeque<Txn>,
    redo: Vec<Txn>,
    /// Edit text held by both stacks.
    bytes: usize,
    /// The top step may still absorb typing (cleared by undo, redo and save).
    open: bool,
    /// The undo depth whose text is on disk, unless `lost`: an edit after undoing past it, or
    /// the cap dropping it, means no step leads back there.
    saved: usize,
    lost: bool,
}

impl History {
    pub fn push(&mut self, t: Txn) {
        self.lost |= self.saved > self.undo.len();
        self.bytes -= self.redo.drain(..).map(|t| t.bytes()).sum::<usize>();
        if self.open
            && let Some(top) = self.undo.back_mut()
            && t.source == Source::User
            && top.source == Source::User
            && t.kind().is_some()
            && t.kind() == top.kind()
            && t.sel_before == top.sel_after
            && t.at.saturating_duration_since(top.at) < COALESCE
        {
            self.bytes += t.bytes();
            top.edits.extend(t.edits);
            top.sel_after = t.sel_after;
            top.at = t.at;
        } else {
            self.bytes += t.bytes();
            self.undo.push_back(t);
        }
        self.open = true;
        // The newest step always stays, even alone over the byte cap.
        while self.undo.len() > MAX_STEPS || (self.bytes > MAX_BYTES && self.undo.len() > 1) {
            let old = self.undo.pop_front().expect("len checked");
            self.bytes -= old.bytes();
            self.lost |= self.saved == 0;
            self.saved = self.saved.saturating_sub(1);
        }
    }

    /// Move the newest undo (or redo) step to the other stack and return it.
    pub fn step(&mut self, redo: bool) -> Option<&Txn> {
        self.open = false;
        if redo {
            let t = self.redo.pop()?;
            self.undo.push_back(t);
            self.undo.back()
        } else {
            let t = self.undo.pop_back()?;
            self.redo.push(t);
            self.redo.last()
        }
    }

    pub fn len(&self) -> usize {
        self.undo.len()
    }

    /// The text now is what was last saved or loaded; the next edit starts a new step.
    pub fn mark_saved(&mut self) {
        (self.saved, self.lost, self.open) = (self.undo.len(), false, false);
    }

    pub fn is_saved(&self) -> bool {
        !self.lost && self.saved == self.undo.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ins(at: usize, s: &str) -> Edit {
        Edit { byte: at, old: String::new(), new: s.into() }
    }

    fn txn(edits: Vec<Edit>, before: usize, after: usize, at: Instant) -> Txn {
        Txn::new(edits, vec![(before, before)], vec![(after, after)], Source::User, at)
    }

    #[test]
    fn typing_coalesces_within_a_second() {
        let t0 = Instant::now();
        let mut h = History::default();
        h.push(txn(vec![ins(0, "a")], 0, 1, t0));
        h.push(txn(vec![ins(1, "b")], 1, 2, t0 + Duration::from_millis(900)));
        // 900 ms after the last keystroke, not the first.
        h.push(txn(vec![ins(2, "c")], 2, 3, t0 + Duration::from_millis(1800)));
        assert_eq!(h.len(), 1);
        h.push(txn(vec![ins(3, "d")], 3, 4, t0 + Duration::from_millis(2900)));
        assert_eq!(h.len(), 2, "over 1 s apart");
    }

    #[test]
    fn breaks_the_run() {
        let t0 = Instant::now();
        let mut h = History::default();
        h.push(txn(vec![ins(0, "a")], 0, 1, t0));
        h.push(txn(vec![ins(5, "b")], 5, 6, t0)); // the cursor moved
        h.push(txn(vec![ins(6, "\n")], 6, 7, t0)); // a newline is its own step
        h.push(txn(vec![ins(7, "c")], 7, 8, t0));
        h.push(txn(vec![ins(8, "xy")], 8, 10, t0)); // a paste
        h.push(txn(vec![Edit { byte: 9, old: "y".into(), new: String::new() }], 10, 9, t0)); // delete after insert
        assert_eq!(h.len(), 6);
        h.step(false);
        h.step(true);
        h.push(txn(vec![Edit { byte: 8, old: "x".into(), new: String::new() }], 9, 8, t0)); // after redo: closed
        assert_eq!(h.len(), 7);
        let mut ext = txn(vec![ins(0, "z")], 8, 8, t0);
        ext.source = Source::External;
        h.push(ext);
        h.push(txn(vec![ins(8, "q")], 8, 9, t0));
        assert_eq!(h.len(), 9, "an external step never merges");
    }

    #[test]
    fn multi_cursor_typing_is_one_step() {
        let t0 = Instant::now();
        let mut h = History::default();
        let sels = |v: &[usize]| v.iter().map(|&p| (p, p)).collect::<Sels>();
        h.push(Txn::new(vec![ins(4, "a"), ins(0, "a")], sels(&[0, 4]), sels(&[1, 6]), Source::User, t0));
        h.push(Txn::new(vec![ins(6, "b"), ins(1, "b")], sels(&[1, 6]), sels(&[2, 8]), Source::User, t0));
        assert_eq!(h.len(), 1);
        let t = h.step(false).unwrap();
        assert_eq!(t.edits.len(), 4);
        assert_eq!(t.inverse()[0], Edit { byte: 1, old: "b".into(), new: String::new() });
    }

    #[test]
    fn caps() {
        let t0 = Instant::now();
        let mut h = History::default();
        for i in 0..1005 {
            h.push(txn(vec![ins(0, "\n")], i, i + 1, t0));
        }
        assert_eq!(h.len(), MAX_STEPS);
        let big = "x".repeat(12 << 20);
        for _ in 0..3 {
            h.push(txn(vec![ins(0, &big)], 0, 0, t0));
        }
        assert!(h.bytes <= MAX_BYTES, "{}", h.bytes);
        assert_eq!(h.len(), 2, "the oldest went first");
        // One step alone over the cap is kept.
        h.push(txn(vec![ins(0, &"y".repeat(40 << 20))], 0, 0, t0));
        assert_eq!(h.len(), 1);
        // Redo steps count, and a new edit drops them.
        h.step(false);
        assert_eq!(h.bytes, 40 << 20);
        h.push(txn(vec![ins(0, "a")], 0, 1, t0));
        assert_eq!((h.len(), h.bytes), (1, 1));
        assert!(h.step(true).is_none());
    }

    #[test]
    fn saved_marker() {
        let t0 = Instant::now();
        let mut h = History::default();
        assert!(h.is_saved(), "a fresh file is saved");
        h.push(txn(vec![ins(0, "a")], 0, 1, t0));
        assert!(!h.is_saved());
        h.mark_saved();
        h.push(txn(vec![ins(1, "b")], 1, 2, t0)); // typing right after a save is a new step
        assert_eq!(h.len(), 2);
        h.step(false);
        assert!(h.is_saved());
        h.step(false);
        assert!(!h.is_saved());
        h.step(true);
        assert!(h.is_saved(), "redo back to it");
        h.step(false);
        h.push(txn(vec![ins(0, "c")], 0, 1, t0)); // the saved step is gone from redo
        h.step(false);
        h.step(true);
        assert!(!h.is_saved() && h.len() == 1);
        // The cap shifts the marker, and drops it with its step.
        let mut h = History::default();
        h.push(txn(vec![ins(0, "\n")], 0, 1, t0));
        h.mark_saved();
        for i in 0..MAX_STEPS - 1 {
            h.push(txn(vec![ins(0, "\n")], i, i + 1, t0));
        }
        for _ in 0..MAX_STEPS - 1 {
            h.step(false);
        }
        assert!(h.is_saved());
        for _ in 0..MAX_STEPS - 1 {
            h.step(true);
        }
        h.push(txn(vec![ins(0, "\n")], 0, 1, t0));
        h.push(txn(vec![ins(0, "\n")], 0, 1, t0)); // the saved step falls off the bottom
        while h.step(false).is_some() {
            assert!(!h.is_saved());
        }
        assert!(!h.is_saved());
    }
}
