//! Multi-cursor (spec "Editor core"): a sorted list of selections, merged after every command;
//! a command runs at each cursor from last to first, inside the caller's one transaction.

use std::cmp::Reverse;

use super::Buffer;

impl Buffer {
    /// Every selection as (anchor, cursor), the primary first.
    pub fn sels(&self) -> Vec<(usize, usize)> {
        let mut v = vec![(self.anchor.unwrap_or(self.cursor), self.cursor)];
        v.extend(&self.others);
        v
    }

    /// Replace every selection; the first becomes the primary. Positions are clamped.
    pub fn set_sels(&mut self, sels: &[(usize, usize)]) {
        let n = self.rope.len_chars();
        let mut it = sels.iter().map(|&(a, c)| (a.min(n), c.min(n)));
        let (a, c) = it.next().unwrap_or((0, 0));
        (self.anchor, self.cursor) = ((a != c).then_some(a), c);
        self.others = it.collect();
    }

    /// Run a one-cursor command at every cursor, last to first, then merge what overlaps.
    pub fn each(&mut self, mut f: impl FnMut(&mut Buffer)) {
        if self.others.is_empty() {
            return f(self);
        }
        let mut sels: Vec<_> = self.sels().into_iter().enumerate().map(|(i, (a, c))| (a, c, i == 0)).collect();
        sels.sort_by_key(|s| Reverse(s.0.min(s.1)));
        let mut done: Vec<(usize, usize, bool)> = Vec::with_capacity(sels.len());
        for (a, c, primary) in sels {
            (self.anchor, self.cursor) = ((a != c).then_some(a), c);
            // ponytail: one goal column for all cursors, so each forgets it; keep one per cursor
            // if up/down through short lines with many cursors matters.
            self.goal_col = None;
            let len = self.rope.len_chars();
            f(self);
            // Cursors already done sit after this one's edit, so they shift by its length change.
            let d = self.rope.len_chars() as isize - len as isize;
            for s in &mut done {
                (s.0, s.1) = (s.0.saturating_add_signed(d), s.1.saturating_add_signed(d));
            }
            done.push((self.anchor.unwrap_or(self.cursor), self.cursor, primary));
        }
        self.restore(done);
    }

    /// Set the selections from (anchor, cursor, primary), merging overlaps and duplicates.
    fn restore(&mut self, mut v: Vec<(usize, usize, bool)>) {
        v.sort_by_key(|s| (s.0.min(s.1), s.0.max(s.1)));
        let mut out: Vec<(usize, usize, bool)> = Vec::with_capacity(v.len());
        for s in v {
            let (lo, hi) = (s.0.min(s.1), s.0.max(s.1));
            match out.last_mut() {
                Some(l) if lo < l.0.max(l.1) || (lo, hi) == (l.0.min(l.1), l.0.max(l.1)) => {
                    *l = (l.0.min(l.1), hi.max(l.0.max(l.1)), l.2 || s.2);
                }
                _ => out.push(s),
            }
        }
        let p = out.iter().position(|s| s.2).unwrap_or(0);
        let primary = out.remove(p);
        (self.anchor, self.cursor) = ((primary.0 != primary.1).then_some(primary.0), primary.1);
        self.others = out.into_iter().map(|(a, c, _)| (a, c)).collect();
    }

    /// Esc: back to the primary cursor alone. False if there was only one.
    pub fn collapse(&mut self) -> bool {
        !std::mem::take(&mut self.others).is_empty()
    }

    /// ⌘D: with no selection, select the word at the cursor; else add the next occurrence of the
    /// selected text (wrapping) as the new primary selection.
    pub fn select_next(&mut self) {
        let Some(r) = self.selection() else { return self.select_word() };
        let needle = self.rope.slice(r.clone()).to_string();
        let text = self.rope.to_string();
        let from = self.rope.char_to_byte(r.end);
        let taken: Vec<_> = self.sels().iter().map(|&(a, c)| a.min(c)).collect();
        let hits = text[from..].match_indices(&needle).map(|(i, _)| i + from).chain(text[..from].match_indices(&needle).map(|(i, _)| i));
        for b in hits {
            let s = self.rope.byte_to_char(b);
            if !taken.contains(&s) {
                self.others.push((self.anchor.unwrap_or(self.cursor), self.cursor));
                (self.anchor, self.cursor) = (Some(s), s + r.len());
                return;
            }
        }
    }

    /// Double-click: select the word (letters, digits, `_`) at the cursor, if there is one.
    pub fn select_word(&mut self) {
        let word = |c: &char| c.is_alphanumeric() || *c == '_';
        let start = self.cursor - self.rope.chars_at(self.cursor).reversed().take_while(word).count();
        let end = self.cursor + self.rope.chars_at(self.cursor).take_while(word).count();
        if start < end {
            (self.anchor, self.cursor) = (Some(start), end);
        }
    }

    /// ⌥⇧↑ / ⌥⇧↓: repeat the top (or bottom) selection's columns on the line above (or below).
    pub fn add_vertical(&mut self, down: bool) {
        let lc = |p: usize| {
            let l = self.rope.char_to_line(p);
            (l, p - self.rope.line_to_char(l))
        };
        let sels = self.sels();
        let edge = if down { sels.iter().max_by_key(|s| s.1) } else { sels.iter().min_by_key(|s| s.1) };
        let &(a, c) = edge.expect("one selection at least");
        let ((al, ac), (cl, cc)) = (lc(a), lc(c));
        let line = if down { cl + 1 } else { cl.wrapping_sub(1) };
        if line >= self.rope.len_lines() {
            return;
        }
        let ac = if al == cl { ac } else { cc };
        let mut v: Vec<_> = sels.iter().map(|&(a, c)| (a, c, false)).collect();
        v.push((self.pos(line, ac), self.pos(line, cc), true));
        self.restore(v);
    }

    /// ⌥-drag: one selection per line between the two points, at the same columns.
    pub fn column_select(&mut self, from: (usize, usize), to: (usize, usize)) {
        let lines = from.0.min(to.0)..=from.0.max(to.0);
        let v = lines.map(|l| (self.pos(l, from.1), self.pos(l, to.1), l == to.0)).collect();
        self.restore(v);
    }

    /// For drawing `line`: the selected column spans (a trailing +1 marks the line break) and
    /// the columns of the carets with nothing selected.
    pub fn marks_on_line(&self, line: usize) -> (Vec<(usize, usize)>, Vec<usize>) {
        let start = self.rope.line_to_char(line);
        let end = start + self.line_len(line);
        let (mut spans, mut carets) = (Vec::new(), Vec::new());
        for (a, c) in self.sels() {
            let (lo, hi) = (a.min(c), a.max(c));
            if lo == hi {
                if (start..=end).contains(&lo) {
                    carets.push(lo - start);
                }
            } else if lo <= end && hi > start {
                spans.push((lo.max(start) - start, hi.min(end + 1) - start));
            }
        }
        (spans, carets)
    }
}

#[cfg(test)]
mod tests {
    use super::super::undo::Source;
    use super::*;
    use std::path::Path;
    use std::time::Instant;

    fn buf(s: &str) -> Buffer {
        Buffer::from_str(Path::new("/tmp/x.kt"), s)
    }

    #[test]
    fn typing_at_every_cursor_is_one_step() {
        let mut b = buf("ab\nab\nab\n");
        b.set_sels(&[(0, 0), (3, 3), (6, 6)]);
        b.transact(Source::User, Instant::now(), |b| b.each(|b| b.insert("x")));
        assert_eq!(b.rope.to_string(), "xab\nxab\nxab\n");
        assert_eq!(b.sels(), [(1, 1), (5, 5), (9, 9)]);
        b.transact(Source::User, Instant::now(), |b| b.each(Buffer::backspace));
        b.transact(Source::User, Instant::now(), |b| b.each(Buffer::delete));
        assert_eq!(b.rope.to_string(), "b\nb\nb\n");
        assert!(b.undo(false)); // the two deletes were one run
        assert_eq!(b.rope.to_string(), "xab\nxab\nxab\n");
        assert!(b.undo(false));
        assert_eq!(b.rope.to_string(), "ab\nab\nab\n");
        assert_eq!(b.sels(), [(0, 0), (3, 3), (6, 6)]);
        assert!(b.collapse());
        assert_eq!(b.sels(), [(0, 0)]);
    }

    #[test]
    fn select_next_and_paste() {
        let mut b = buf("val a = foo\nfoo(foo)\n");
        b.set_cursor(0, 9, false);
        b.select_next(); // the word under the cursor
        assert_eq!(b.selection(), Some(8..11));
        b.select_next();
        b.select_next();
        assert_eq!(b.sels(), [(16, 19), (8, 11), (12, 15)]);
        b.select_next(); // wraps around, every one taken
        assert_eq!(b.others.len(), 2);
        b.transact(Source::User, Instant::now(), |b| b.each(|b| b.insert("barr")));
        assert_eq!(b.rope.to_string(), "val a = barr\nbarr(barr)\n");
        assert!(b.undo(false));
        assert_eq!(b.rope.to_string(), "val a = foo\nfoo(foo)\n");
    }

    /// Two matches on one line: each press takes the next one after the newest selection,
    /// then wraps to the start of the file.
    #[test]
    fn select_next_on_one_line_and_wrapping() {
        let mut b = buf("x Kiln\nKiln(Kiln)\n");
        b.set_sels(&[(2, 6)]);
        b.select_next();
        b.select_next();
        assert_eq!(b.sels(), [(12, 16), (2, 6), (7, 11)]);
        b.select_next(); // every one taken
        assert_eq!(b.sels().len(), 3);
        b.set_sels(&[(7, 11)]);
        b.select_next();
        b.select_next(); // past the end: back to the top
        assert_eq!(b.sels(), [(2, 6), (7, 11), (12, 16)]);
    }

    #[test]
    fn merges_when_cursors_meet() {
        let mut b = buf("abc");
        b.set_sels(&[(1, 1), (2, 2)]);
        b.each(Buffer::backspace); // both delete: "c" is left, cursors meet at 0
        assert_eq!((b.rope.to_string(), b.sels()), ("c".into(), vec![(0, 0)]));
        let mut b = buf("abcdef");
        b.set_sels(&[(4, 4), (0, 2), (1, 3)]);
        b.each(|b| b.right(true));
        assert_eq!(b.sels(), [(4, 5), (0, 4)]);
    }

    #[test]
    fn column_and_vertical() {
        let mut b = buf("abcd\nab\nabcd\n");
        b.column_select((0, 1), (2, 3));
        assert_eq!(b.sels(), [(9, 11), (1, 3), (6, 7)]);
        b.each(|b| b.insert("-"));
        assert_eq!(b.rope.to_string(), "a-d\na-\na-d\n");
        b.collapse();
        b.set_cursor(0, 1, false);
        b.add_vertical(true);
        b.add_vertical(true);
        b.add_vertical(true); // the last line is empty
        b.add_vertical(true); // no line below it
        assert_eq!(b.sels().len(), 4);
        b.each(|b| b.insert("|"));
        assert_eq!(b.rope.to_string(), "a|-d\na|-\na|-d\n|");
        let (spans, carets) = b.marks_on_line(1);
        assert_eq!((spans, carets), (vec![], vec![2]));
        b.set_sels(&[(0, 6)]);
        assert_eq!(b.marks_on_line(0), (vec![(0, 5)], vec![]));
        assert_eq!(b.marks_on_line(1), (vec![(0, 1)], vec![]));
    }
}
