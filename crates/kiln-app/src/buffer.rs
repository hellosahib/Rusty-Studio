//! A text buffer with a primary cursor (and optional selection) plus extra cursors. Positions
//! are char indices. Every edit goes through [`Buffer::splice`], which logs it for undo; only
//! undo and redo themselves replay logged edits directly.

mod cursors;
pub mod undo;

use std::fs;
use std::io::{self, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::time::Instant;

use kiln_lsp::{Change, Pos};
use ropey::Rope;
use tree_sitter::{InputEdit, Point};

use undo::{Edit, History, Source, Txn};

/// Spec "Limits": refuse files we would not edit sensibly.
const MAX_BYTES: u64 = 16 << 20;

pub struct Buffer {
    pub path: PathBuf,
    pub rope: Rope,
    pub cursor: usize,
    /// The other end of the selection, when there is one.
    pub anchor: Option<usize>,
    pub dirty: bool,
    /// Bumped on every text change.
    pub version: u64,
    /// Extra cursors as (anchor, cursor); equal when nothing is selected.
    pub others: Vec<(usize, usize)>,
    /// Column kept while moving up and down through shorter lines.
    goal_col: Option<usize>,
    history: History,
    /// Edits since the current transaction began.
    log: Vec<Edit>,
    /// Edits not yet sent to a language server, as LSP ranges taken just before each edit
    /// applied, so they replay in order. None while no server follows this buffer.
    lsp: Option<Vec<Change>>,
    /// Edits not yet applied to the syntax tree, so the editor reparses incrementally.
    syntax: Vec<InputEdit>,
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
        Self {
            path: path.to_path_buf(),
            rope: Rope::from_str(text),
            cursor: 0,
            anchor: None,
            dirty: false,
            version: 0,
            others: Vec::new(),
            goal_col: None,
            history: History::default(),
            log: Vec::new(),
            lsp: None,
            syntax: Vec::new(),
        }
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
        let r = self.selection().unwrap_or(self.cursor..self.cursor);
        self.splice(r.clone(), s);
        self.cursor = r.start + s.chars().count();
        self.anchor = None;
        self.goal_col = None;
    }

    /// The one place the text changes: replace a char range and log the edit for undo.
    pub fn splice(&mut self, r: Range<usize>, s: &str) {
        if r.is_empty() && s.is_empty() {
            return;
        }
        let byte = self.rope.char_to_byte(r.start);
        let old = self.rope.slice(r.clone()).to_string();
        self.record(r.clone(), s);
        self.rope.remove(r.clone());
        self.rope.insert(r.start, s);
        self.log.push(Edit { byte, old, new: s.to_string() });
        self.changed();
    }

    /// Run a command as one undo step (typing may merge into the previous one). True if the
    /// text changed.
    pub fn transact(&mut self, source: Source, now: Instant, f: impl FnOnce(&mut Self)) -> bool {
        let before = self.sels();
        self.log.clear();
        f(self);
        let edits = std::mem::take(&mut self.log);
        if edits.is_empty() {
            return false;
        }
        self.history.push(Txn::new(edits, before, self.sels(), source, now));
        true
    }

    /// A user command run at every cursor, as one undo step.
    pub fn command(&mut self, now: Instant, f: impl FnMut(&mut Self)) -> bool {
        self.transact(Source::User, now, |b| b.each(f))
    }

    /// Undo one step, or redo one; false when there is none.
    pub fn undo(&mut self, redo: bool) -> bool {
        let Some(t) = self.history.step(redo) else { return false };
        let (edits, sels) = if redo { (t.edits.clone(), t.sel_after.clone()) } else { (t.inverse(), t.sel_before.clone()) };
        for e in &edits {
            let s = self.rope.byte_to_char(e.byte);
            let end = self.rope.byte_to_char(e.byte + e.old.len());
            self.record(s..end, &e.new);
            self.rope.remove(s..end);
            self.rope.insert(s, &e.new);
        }
        self.set_sels(&sels);
        self.goal_col = None;
        self.changed();
        self.dirty = !self.history.is_saved();
        true
    }

    /// Steps that undo can take.
    pub fn undo_len(&self) -> usize {
        self.history.len()
    }

    /// The file changed on disk: take its text as one undoable step (only the changed middle
    /// is stored).
    pub fn reload(&mut self, text: &str, now: Instant) {
        let new: Vec<char> = text.chars().collect();
        let old_len = self.rope.len_chars();
        let pre = self.rope.chars().zip(&new).take_while(|(a, b)| a == *b).count();
        let max_suf = old_len.min(new.len()) - pre;
        let suf = self.rope.chars_at(old_len).reversed().zip(new.iter().rev()).take(max_suf).take_while(|(a, b)| a == *b).count();
        if pre == old_len && pre == new.len() {
            return;
        }
        let mid: String = new[pre..new.len() - suf].iter().collect();
        self.transact(Source::External, now, |b| b.splice(pre..old_len - suf, &mid));
        let sels: Vec<_> = self.sels().into_iter().map(|(a, c)| (a.min(new.len()), c.min(new.len()))).collect();
        self.set_sels(&sels);
        self.history.mark_saved();
        self.dirty = false;
    }

    /// Start (or restart) logging edits for a language server; the server has the text as of now.
    pub fn track_changes(&mut self) {
        self.lsp = Some(Vec::new());
    }

    /// The edits since the last call, for `didChange`; empty when untracked.
    pub fn take_changes(&mut self) -> Vec<Change> {
        self.lsp.as_mut().map(std::mem::take).unwrap_or_default()
    }

    /// LSP position of a char index: line and UTF-16 column.
    pub fn lsp_pos(&self, c: usize) -> Pos {
        let line = self.rope.char_to_line(c);
        let col = self.rope.char_to_utf16_cu(c) - self.rope.char_to_utf16_cu(self.rope.line_to_char(line));
        Pos { line: line as u32, character: col as u32 }
    }

    /// The edits since the last call, for `Tree::edit` before an incremental reparse.
    pub fn take_syntax_edits(&mut self) -> Vec<InputEdit> {
        std::mem::take(&mut self.syntax)
    }

    /// Called by every change just before the rope changes (splice, undo and redo).
    fn record(&mut self, r: Range<usize>, new: &str) {
        // Rows are ropey's lines, which also break at a lone \r or U+2028; tree-sitter counts only
        // \n, so such files get off rows (Kiln reads byte ranges only), never wrong bytes.
        let point = |c: usize| {
            let row = self.rope.char_to_line(c);
            Point::new(row, self.rope.char_to_byte(c) - self.rope.line_to_byte(row))
        };
        let (start, old_end) = (point(r.start), point(r.end));
        let start_byte = self.rope.char_to_byte(r.start);
        let new_end = match new.rfind('\n') {
            Some(i) => Point::new(start.row + new.matches('\n').count(), new.len() - i - 1),
            None => Point::new(start.row, start.column + new.len()),
        };
        self.syntax.push(InputEdit {
            start_byte,
            old_end_byte: self.rope.char_to_byte(r.end),
            new_end_byte: start_byte + new.len(),
            start_position: start,
            old_end_position: old_end,
            new_end_position: new_end,
        });
        if self.lsp.is_some() {
            let c = Change::new(self.lsp_pos(r.start), self.lsp_pos(r.end), new);
            self.lsp.get_or_insert_default().push(c);
        }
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
            self.splice(self.cursor - 1..self.cursor, "");
            self.cursor -= 1;
            self.anchor = None;
        }
    }

    pub fn delete(&mut self) {
        if self.selection().is_some() {
            self.insert("");
        } else if self.cursor < self.rope.len_chars() {
            self.splice(self.cursor..self.cursor + 1, "");
            self.anchor = None;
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

    /// Char position of a line and column, both clamped.
    pub fn pos(&self, line: usize, col: usize) -> usize {
        let line = line.min(self.rope.len_lines().saturating_sub(1));
        self.rope.line_to_char(line) + col.min(self.line_len(line))
    }

    pub fn set_cursor(&mut self, line: usize, col: usize, select: bool) {
        let line = line.min(self.rope.len_lines().saturating_sub(1));
        self.goal_col = None;
        self.move_to(self.rope.line_to_char(line) + col.min(self.line_len(line)), select);
    }

    pub fn select_all(&mut self) {
        self.others.clear();
        self.anchor = Some(0);
        self.cursor = self.rope.len_chars();
    }

    pub fn save(&mut self) -> io::Result<()> {
        let mut bytes = Vec::with_capacity(self.rope.len_bytes());
        self.rope.write_to(&mut bytes)?;
        write_atomic(&self.path, &bytes)?;
        self.history.mark_saved();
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
        let t0 = Instant::now();
        let edit = |b: &mut Buffer, s: &str, ms: u64| b.transact(Source::User, t0 + std::time::Duration::from_millis(ms), |b| b.insert(s));
        edit(&mut b, "x", 0);
        edit(&mut b, "y", 2000);
        assert_eq!(b.rope.to_string(), "xyab");
        assert!(b.undo(false));
        assert_eq!((b.rope.to_string(), b.cursor), ("xab".into(), 1));
        assert!(b.undo(true));
        assert_eq!((b.rope.to_string(), b.cursor), ("xyab".into(), 2));
        assert!(b.undo(false) && b.undo(false));
        assert_eq!(b.rope.to_string(), "ab");
        assert!(!b.undo(false));
        edit(&mut b, "z", 4000); // a new edit drops the redo steps
        assert!(!b.undo(true));
        assert_eq!(b.rope.to_string(), "zab");
        // Typing within a second is one step; a selection comes back with its text.
        edit(&mut b, "1", 5100);
        edit(&mut b, "2", 5200);
        assert!(b.undo(false));
        assert_eq!(b.rope.to_string(), "zab");
        b.select_all();
        b.transact(Source::User, t0, |b| b.insert("é"));
        assert!(b.undo(false));
        assert_eq!((b.rope.to_string(), b.selection()), ("zab".into(), Some(0..3)));
    }

    /// The unsaved dot follows the history: undoing back to the saved text clears it, redoing
    /// back to it too, and an edit made after undoing past it means no step returns there.
    #[test]
    fn dirty_follows_the_saved_step() {
        let dir = std::env::temp_dir().join(format!("kiln-app-dirty-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("A.kt");
        fs::write(&path, "ab").unwrap();
        let mut b = Buffer::open(&path).unwrap();
        let t0 = Instant::now();
        b.select_all();
        b.transact(Source::User, t0, |b| b.insert("xy")); // like Replace All
        assert!(b.dirty);
        assert!(b.undo(false));
        assert!(!b.dirty, "back to the loaded text");
        assert!(b.undo(true));
        assert!(b.dirty);
        b.save().unwrap();
        b.transact(Source::User, t0, |b| b.insert("1")); // typing right after the save
        assert!(b.dirty);
        assert!(b.undo(false));
        assert!(!b.dirty);
        assert!(b.undo(false));
        assert!(b.dirty, "older than the save");
        assert!(b.undo(true));
        assert!(!b.dirty, "redo back to the saved text");
        assert!(b.undo(false));
        b.transact(Source::User, t0, |b| b.insert("z"));
        assert!(b.undo(false) && b.dirty);
        assert!(b.undo(true) && b.dirty, "the saved step is unreachable");
        b.reload("on disk", t0);
        assert!(!b.dirty);
        assert!(b.undo(false) && b.dirty);
        assert!(b.undo(true) && !b.dirty);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn reload_is_one_step() {
        let mut b = buf("fun a() {\n    x\n}\n");
        b.set_cursor(1, 5, false);
        b.reload("fun a() {\n    yy\n}\n", Instant::now());
        assert_eq!(b.rope.to_string(), "fun a() {\n    yy\n}\n");
        assert!(!b.dirty);
        b.reload("fun a() {\n    yy\n}\n", Instant::now()); // unchanged: no step
        assert_eq!(b.undo_len(), 1);
        assert!(b.undo(false));
        assert_eq!(b.rope.to_string(), "fun a() {\n    x\n}\n");
        assert_eq!(b.line_col(), (1, 5));
        b.reload("", Instant::now());
        assert_eq!((b.rope.len_chars(), b.cursor), (0, 0));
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

    /// Replay LSP changes on a String, as a server would: UTF-16 positions, in order.
    fn replay(text: &str, changes: &[Change]) -> String {
        let mut t = text.to_string();
        let byte = |t: &str, p: Pos| {
            let start: usize = t.split_inclusive('\n').take(p.line as usize).map(str::len).sum();
            let mut u = 0;
            let line = &t[start..];
            start + line.char_indices().find(|(_, c)| { let at = u >= p.character as usize; u += c.len_utf16(); at }).map_or(line.len(), |(i, _)| i)
        };
        for c in changes {
            let r = c.range.expect("incremental");
            let (s, e) = (byte(&t, r.start), byte(&t, r.end));
            t.replace_range(s..e, &c.text);
        }
        t
    }

    #[test]
    fn lsp_changes_replay() {
        let text = "a😀b\nxy😀z\n€end\n";
        let mut b = buf(text);
        b.track_changes();
        let t0 = Instant::now();
        // Three cursors, one after an emoji on each line: typing and a backspace at each.
        let starts = [2, 7, 10];
        b.set_sels(&starts.map(|c| (c, c)));
        b.command(t0, |b| b.insert("é"));
        b.command(t0, |b| b.insert("\n"));
        b.command(t0, Buffer::backspace);
        b.command(t0, Buffer::backspace);
        let c1 = b.take_changes();
        assert!(c1.len() >= 9, "{c1:?}");
        assert_eq!(replay(text, &c1), b.rope.to_string());
        // Undo and redo bypass splice but must still be logged.
        let before = b.rope.to_string();
        assert!(b.undo(false) && b.undo(false) && b.undo(true));
        assert_eq!(replay(&before, &b.take_changes()), b.rope.to_string());
        // A reload is one change of the differing middle.
        let before = b.rope.to_string();
        b.reload("fresh 😀\n", t0);
        assert_eq!(replay(&before, &b.take_changes()), "fresh 😀\n");
        assert!(buf("q").take_changes().is_empty(), "untracked");
        assert_eq!(b.lsp_pos(b.rope.len_chars()), Pos { line: 1, character: 0 });
        assert_eq!(buf("x😀y").lsp_pos(2), Pos { line: 0, character: 3 });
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
