//! A text buffer with one cursor and an optional selection. Positions are char indices.

use std::fs;
use std::io::{self, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};

use ropey::Rope;

/// Spec "Limits": refuse files we would not edit sensibly.
const MAX_BYTES: u64 = 16 << 20;
/// Undo steps kept per buffer.
const UNDO_MAX: usize = 1000;

pub struct Buffer {
    pub path: PathBuf,
    pub rope: Rope,
    pub cursor: usize,
    /// The other end of the selection, when there is one.
    pub anchor: Option<usize>,
    pub dirty: bool,
    /// Bumped on every text change.
    pub version: u64,
    /// Column kept while moving up and down through shorter lines.
    goal_col: Option<usize>,
    /// Text and cursor before each edit, and the steps undone since the last edit.
    undo: Vec<(Rope, usize)>,
    redo: Vec<(Rope, usize)>,
}

impl Buffer {
    pub fn open(path: &Path) -> io::Result<Self> {
        if fs::metadata(path)?.len() > MAX_BYTES {
            return Err(io::Error::other("file is larger than 16 MB"));
        }
        let bytes = fs::read(path)?;
        if bytes[..bytes.len().min(8192)].contains(&0) {
            return Err(io::Error::other("binary file"));
        }
        let text = String::from_utf8(bytes).map_err(|_| io::Error::other("not UTF-8"))?;
        Ok(Self::from_str(path, &text))
    }

    pub fn from_str(path: &Path, text: &str) -> Self {
        Self { path: path.to_path_buf(), rope: Rope::from_str(text), cursor: 0, anchor: None, dirty: false, version: 0, goal_col: None, undo: Vec::new(), redo: Vec::new() }
    }

    pub fn name(&self) -> String {
        self.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
    }

    pub fn line_col(&self) -> (usize, usize) {
        let line = self.rope.char_to_line(self.cursor);
        (line, self.cursor - self.rope.line_to_char(line))
    }

    /// Chars in `line`, without its line break.
    pub fn line_len(&self, line: usize) -> usize {
        let l = self.rope.line(line);
        let n = l.len_chars();
        let brk = l.chars_at(n).reversed().take_while(|c| *c == '\n' || *c == '\r').count();
        n - brk
    }

    pub fn line_text(&self, line: usize) -> String {
        let s = self.rope.line(line);
        s.slice(..self.line_len(line)).to_string()
    }

    pub fn selection(&self) -> Option<Range<usize>> {
        let a = self.anchor?;
        (a != self.cursor).then(|| a.min(self.cursor)..a.max(self.cursor))
    }

    /// Replace the selection (or insert at the cursor).
    pub fn insert(&mut self, s: &str) {
        let at = match self.selection() {
            Some(r) => {
                self.rope.remove(r.clone());
                r.start
            }
            None => self.cursor,
        };
        self.rope.insert(at, s);
        self.cursor = at + s.chars().count();
        self.anchor = None;
        self.goal_col = None;
        self.changed();
    }

    /// Remember the state from before an edit that changed the text.
    // ponytail: one step per edit (each keystroke), no grouping; ropes share nodes, so a step
    // costs little. Group typing runs if single-char undo annoys.
    pub fn record(&mut self, before: (Rope, usize)) {
        self.redo.clear();
        if self.undo.len() == UNDO_MAX {
            self.undo.remove(0);
        }
        self.undo.push(before);
    }

    /// Undo one step, or redo one; false when there is none.
    pub fn undo(&mut self, redo: bool) -> bool {
        let (from, to) = if redo { (&mut self.redo, &mut self.undo) } else { (&mut self.undo, &mut self.redo) };
        let Some((rope, cursor)) = from.pop() else { return false };
        to.push((std::mem::replace(&mut self.rope, rope), self.cursor));
        self.cursor = cursor.min(self.rope.len_chars());
        self.anchor = None;
        self.goal_col = None;
        self.changed();
        true
    }

    fn changed(&mut self) {
        self.dirty = true;
        self.version += 1;
    }

    /// Replace a char range (used by the platform text input).
    pub fn replace(&mut self, range: Range<usize>, s: &str) {
        let end = range.end.min(self.rope.len_chars());
        let start = range.start.min(end);
        self.anchor = Some(start);
        self.cursor = end;
        if start == end {
            self.anchor = None;
            self.cursor = start;
        }
        self.insert(s);
    }

    pub fn newline(&mut self) {
        let (line, _) = self.line_col();
        let indent: String = self.rope.line(line).chars().take_while(|c| *c == ' ' || *c == '\t').collect();
        self.insert(&format!("\n{indent}"));
    }

    pub fn backspace(&mut self) {
        if self.selection().is_some() {
            self.insert("");
        } else if self.cursor > 0 {
            self.rope.remove(self.cursor - 1..self.cursor);
            self.cursor -= 1;
            self.anchor = None;
            self.changed();
        }
    }

    pub fn delete(&mut self) {
        if self.selection().is_some() {
            self.insert("");
        } else if self.cursor < self.rope.len_chars() {
            self.rope.remove(self.cursor..self.cursor + 1);
            self.anchor = None;
            self.changed();
        }
    }

    fn move_to(&mut self, pos: usize, select: bool) {
        if select {
            self.anchor.get_or_insert(self.cursor);
        } else {
            self.anchor = None;
        }
        self.cursor = pos.min(self.rope.len_chars());
    }

    pub fn left(&mut self, select: bool) {
        self.goal_col = None;
        match self.selection() {
            Some(r) if !select => self.move_to(r.start, false),
            _ => self.move_to(self.cursor.saturating_sub(1), select),
        }
    }

    pub fn right(&mut self, select: bool) {
        self.goal_col = None;
        match self.selection() {
            Some(r) if !select => self.move_to(r.end, false),
            _ => self.move_to(self.cursor + 1, select),
        }
    }

    pub fn vertical(&mut self, down: bool, select: bool) {
        let (line, col) = self.line_col();
        let goal = *self.goal_col.get_or_insert(col);
        let target = if down { line + 1 } else { line.wrapping_sub(1) };
        if target >= self.rope.len_lines() {
            let pos = if down { self.rope.len_chars() } else { 0 };
            self.move_to(pos, select);
        } else {
            self.move_to(self.rope.line_to_char(target) + goal.min(self.line_len(target)), select);
        }
        self.goal_col = Some(goal);
    }

    pub fn home(&mut self, select: bool) {
        let (line, _) = self.line_col();
        self.goal_col = None;
        self.move_to(self.rope.line_to_char(line), select);
    }

    pub fn end(&mut self, select: bool) {
        let (line, _) = self.line_col();
        self.goal_col = None;
        self.move_to(self.rope.line_to_char(line) + self.line_len(line), select);
    }

    pub fn set_cursor(&mut self, line: usize, col: usize, select: bool) {
        let line = line.min(self.rope.len_lines().saturating_sub(1));
        self.goal_col = None;
        self.move_to(self.rope.line_to_char(line) + col.min(self.line_len(line)), select);
    }

    pub fn select_all(&mut self) {
        self.anchor = Some(0);
        self.cursor = self.rope.len_chars();
    }

    pub fn save(&mut self) -> io::Result<()> {
        let mut bytes = Vec::with_capacity(self.rope.len_bytes());
        self.rope.write_to(&mut bytes)?;
        write_atomic(&self.path, &bytes)?;
        self.dirty = false;
        Ok(())
    }
}

/// Write to a temp file in the same directory, fsync it, then rename over `path`, so a crash
/// leaves either the old file or the new one.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let dir = path.parent().ok_or_else(|| io::Error::other("no parent directory"))?;
    let name = path.file_name().ok_or_else(|| io::Error::other("no file name"))?.to_string_lossy();
    let tmp = dir.join(format!(".{name}.kiln-{}.tmp", std::process::id()));
    let result = (|| {
        let mut f = fs::File::create(&tmp)?;
        if let Ok(meta) = fs::metadata(path) {
            f.set_permissions(meta.permissions())?;
        }
        f.write_all(bytes)?;
        f.sync_all()?;
        fs::rename(&tmp, path)?;
        // Persist the rename itself.
        fs::File::open(dir)?.sync_all()
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn buf(s: &str) -> Buffer {
        Buffer::from_str(Path::new("/tmp/x.kt"), s)
    }

    #[test]
    fn undo_and_redo() {
        let mut b = buf("ab");
        let edit = |b: &mut Buffer, s: &str| {
            let before = (b.rope.clone(), b.cursor);
            b.insert(s);
            b.record(before);
        };
        edit(&mut b, "x");
        edit(&mut b, "y");
        assert_eq!(b.rope.to_string(), "xyab");
        assert!(b.undo(false));
        assert_eq!((b.rope.to_string(), b.cursor), ("xab".into(), 1));
        assert!(b.undo(true));
        assert_eq!(b.rope.to_string(), "xyab");
        assert!(b.undo(false) && b.undo(false));
        assert_eq!(b.rope.to_string(), "ab");
        assert!(!b.undo(false));
        edit(&mut b, "z"); // a new edit drops the redo steps
        assert!(!b.undo(true));
        assert_eq!(b.rope.to_string(), "zab");
    }

    #[test]
    fn edit_and_move() {
        let mut b = buf("fun a() {\n    x\n}\n");
        b.set_cursor(1, 5, false);
        b.newline();
        assert_eq!(b.rope.to_string(), "fun a() {\n    x\n    \n}\n");
        assert_eq!(b.line_col(), (2, 4));
        b.insert("y");
        b.backspace();
        b.backspace();
        assert_eq!(b.line_col(), (2, 3));
        b.vertical(false, false);
        assert_eq!(b.line_col(), (1, 3));
        b.end(false);
        assert_eq!(b.line_col(), (1, 5));
        b.vertical(true, false); // shorter line clamps
        b.vertical(true, false); // goal column is kept
        assert_eq!(b.line_col(), (3, 1));
        b.vertical(true, false);
        assert_eq!(b.cursor, b.rope.len_chars());
        b.home(false);
        b.left(false);
        assert_eq!(b.line_col(), (3, 1));
        assert!(b.dirty);
    }

    #[test]
    fn selection_replace_and_delete() {
        let mut b = buf("hello world");
        b.set_cursor(0, 0, false);
        for _ in 0..5 {
            b.right(true);
        }
        assert_eq!(b.selection(), Some(0..5));
        b.insert("bye");
        assert_eq!(b.rope.to_string(), "bye world");
        b.select_all();
        b.delete();
        assert_eq!(b.rope.to_string(), "");
        b.replace(0..0, "ab");
        b.replace(0..1, "X");
        assert_eq!(b.rope.to_string(), "Xb");
        assert_eq!(b.cursor, 1);
    }

    #[test]
    fn crlf_line_len() {
        let b = buf("ab\r\ncd");
        assert_eq!(b.line_len(0), 2);
        assert_eq!(b.line_text(1), "cd");
    }

    #[test]
    fn atomic_save() {
        let dir = std::env::temp_dir().join(format!("kiln-app-save-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("A.kt");
        fs::write(&path, "old").unwrap();
        let mut b = Buffer::open(&path).unwrap();
        b.select_all();
        b.insert("new");
        b.save().unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "new");
        assert!(!b.dirty);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1, "temp file left behind");
        fs::write(dir.join("bin"), [0u8, 1, 2]).unwrap();
        assert!(Buffer::open(&dir.join("bin")).is_err());
        fs::remove_dir_all(&dir).unwrap();
    }
}
