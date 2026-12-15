//! The terminal's screen: a grid of cells that `vte` drives, with capped scrollback, a scroll
//! region and the alternate screen. Covers what shells, vim, less and htop send; unknown
//! sequences (OSC titles, DCS, mouse modes) are swallowed.

use std::collections::VecDeque;

use unicode_width::UnicodeWidthChar;
use vte::{Params, Perform};

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Color {
    #[default]
    Default,
    /// 0–15 are the theme's ANSI colours, 16–255 the xterm cube and greys.
    Idx(u8),
    Rgb(u8, u8, u8),
}

pub const BOLD: u8 = 1;
pub const UNDERLINE: u8 = 2;
pub const INVERSE: u8 = 4;
/// The left half of a double-width character.
pub const WIDE: u8 = 8;
/// The right half of one: drawn by its left neighbour.
pub const SPACER: u8 = 16;
pub const ITALIC: u8 = 32;

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Cell {
    pub c: char,
    pub fg: Color,
    pub bg: Color,
    pub flags: u8,
}

impl Default for Cell {
    fn default() -> Self {
        Cell { c: ' ', fg: Color::Default, bg: Color::Default, flags: 0 }
    }
}

pub type Row = Vec<Cell>;

#[derive(Clone, Copy, Default)]
struct Saved {
    row: usize,
    col: usize,
    pen: Cell,
}

pub struct Grid {
    pub cols: usize,
    pub rows: usize,
    screen: Vec<Row>,
    /// Rows that scrolled off the top, trailing blanks trimmed, oldest first.
    pub scrollback: VecDeque<Row>,
    pub cap: usize,
    /// Rows ever dropped from the scrollback's front, so a line keeps one absolute number
    /// (`dropped + index`) while the scrollback slides.
    pub dropped: u64,
    pub row: usize,
    pub col: usize,
    /// The cursor sits on the last column after printing there; the next character wraps.
    wrap_pending: bool,
    pen: Cell,
    top: usize,
    bottom: usize,
    /// In the alternate screen: the primary screen and its cursor, restored on leaving.
    primary: Option<(Vec<Row>, Saved)>,
    saved: Saved,
    auto_wrap: bool,
    /// G0 is DEC Special Graphics (`ESC ( 0`): letters draw boxes (htop, mc, dialog).
    line_drawing: bool,
    pub app_cursor: bool,
    pub bracketed_paste: bool,
    pub cursor_visible: bool,
    /// Answers to DSR and DA, written back to the shell by the reader.
    pub replies: Vec<u8>,
}

impl Grid {
    pub fn new(cols: usize, rows: usize, cap: usize) -> Self {
        let (cols, rows) = (cols.max(1), rows.max(1));
        Grid {
            cols,
            rows,
            screen: vec![vec![Cell::default(); cols]; rows],
            scrollback: VecDeque::new(),
            cap,
            dropped: 0,
            row: 0,
            col: 0,
            wrap_pending: false,
            pen: Cell::default(),
            top: 0,
            bottom: rows,
            primary: None,
            saved: Saved::default(),
            auto_wrap: true,
            line_drawing: false,
            app_cursor: false,
            bracketed_paste: false,
            cursor_visible: true,
            replies: Vec::new(),
        }
    }

    pub fn alt_screen(&self) -> bool {
        self.primary.is_some()
    }

    /// Scrollback plus screen.
    pub fn total_lines(&self) -> usize {
        self.scrollback.len() + self.rows
    }

    /// Line `i` of scrollback plus screen (scrollback rows may be shorter than `cols`).
    pub fn line(&self, i: usize) -> &[Cell] {
        match i.checked_sub(self.scrollback.len()) {
            None => &self.scrollback[i],
            Some(r) => &self.screen[r],
        }
    }

    /// The text of line `i`, trailing blanks trimmed.
    #[cfg(test)]
    pub fn text(&self, i: usize) -> String {
        line_text(self.line(i), 0, usize::MAX)
    }

    #[cfg(test)]
    pub fn screen_text(&self) -> Vec<String> {
        (0..self.rows).map(|r| self.text(self.scrollback.len() + r)).collect()
    }

    pub fn set_cap(&mut self, cap: usize) {
        self.cap = cap;
        self.trim_scrollback();
    }

    pub fn clear_scrollback(&mut self) {
        self.dropped += self.scrollback.len() as u64;
        self.scrollback.clear();
    }

    /// ⌘K: scrollback and screen cleared, the cursor's line kept at the top (Terminal.app).
    pub fn clear(&mut self) {
        self.clear_scrollback();
        if self.alt_screen() {
            return;
        }
        let keep = self.screen[self.row].clone();
        let blank = self.blank();
        self.screen.iter_mut().for_each(|r| r.fill(blank));
        self.screen[0] = keep;
        self.row = 0;
    }

    /// No reflow: rows are cut or padded. Rows that no longer fit above the cursor go to the
    /// scrollback.
    pub fn resize(&mut self, cols: usize, rows: usize) {
        let (cols, rows) = (cols.max(1), rows.max(1));
        if (cols, rows) == (self.cols, self.rows) {
            return;
        }
        let alt = self.alt_screen();
        if self.row >= rows {
            let n = self.row + 1 - rows;
            for r in self.screen.drain(..n).collect::<Vec<_>>() {
                if !alt {
                    self.push_scrollback(r);
                }
            }
            self.row -= n;
        }
        for screen in std::iter::once(&mut self.screen).chain(self.primary.as_mut().map(|p| &mut p.0)) {
            screen.resize(rows, vec![Cell::default(); cols]);
            screen.iter_mut().for_each(|r| r.resize(cols, Cell::default()));
        }
        if let Some((_, s)) = &mut self.primary {
            (s.row, s.col) = (s.row.min(rows - 1), s.col.min(cols - 1));
        }
        (self.cols, self.rows, self.top, self.bottom) = (cols, rows, 0, rows);
        (self.row, self.col, self.wrap_pending) = (self.row.min(rows - 1), self.col.min(cols - 1), false);
    }

    fn blank(&self) -> Cell {
        Cell { bg: self.pen.bg, ..Cell::default() }
    }

    fn push_scrollback(&mut self, mut r: Row) {
        let n = r.iter().rposition(|c| *c != Cell::default()).map_or(0, |i| i + 1);
        r.truncate(n);
        r.shrink_to_fit();
        self.scrollback.push_back(r);
        self.trim_scrollback();
    }

    fn trim_scrollback(&mut self) {
        while self.scrollback.len() > self.cap {
            self.scrollback.pop_front();
            self.dropped += 1;
        }
    }

    /// Scroll the region up by `n`: rows leave at the top (into the scrollback when the region
    /// starts at the top of the primary screen), blanks enter at the bottom.
    fn scroll_up(&mut self, n: usize) {
        let n = n.min(self.bottom - self.top);
        let blank = self.blank();
        for _ in 0..n {
            let r = self.screen.remove(self.top);
            self.screen.insert(self.bottom - 1, vec![blank; self.cols]);
            if self.top == 0 && !self.alt_screen() {
                self.push_scrollback(r);
            }
        }
    }

    fn scroll_down(&mut self, n: usize) {
        let n = n.min(self.bottom - self.top);
        let blank = self.blank();
        for _ in 0..n {
            self.screen.remove(self.bottom - 1);
            self.screen.insert(self.top, vec![blank; self.cols]);
        }
    }

    fn linefeed(&mut self) {
        self.wrap_pending = false;
        if self.row + 1 == self.bottom {
            self.scroll_up(1);
        } else if self.row + 1 < self.rows {
            self.row += 1;
        }
    }

    fn reverse_index(&mut self) {
        self.wrap_pending = false;
        if self.row == self.top {
            self.scroll_down(1);
        } else {
            self.row = self.row.saturating_sub(1);
        }
    }

    fn goto(&mut self, row: usize, col: usize) {
        (self.row, self.col, self.wrap_pending) = (row.min(self.rows - 1), col.min(self.cols - 1), false);
    }

    fn erase(&mut self, row: usize, cols: std::ops::Range<usize>) {
        let blank = self.blank();
        let end = cols.end.min(self.cols);
        self.screen[row][cols.start.min(end)..end].fill(blank);
    }

    /// Lines `n` at the cursor (IL with `insert`, else DL), inside the scroll region only.
    fn lines(&mut self, n: usize, insert: bool) {
        if self.row < self.top || self.row >= self.bottom {
            return;
        }
        let top = std::mem::replace(&mut self.top, self.row);
        if insert { self.scroll_down(n) } else { self.scroll_up_no_history(n) }
        self.top = top;
        self.col = 0;
    }

    fn scroll_up_no_history(&mut self, n: usize) {
        let n = n.min(self.bottom - self.top);
        let blank = self.blank();
        for _ in 0..n {
            self.screen.remove(self.top);
            self.screen.insert(self.bottom - 1, vec![blank; self.cols]);
        }
    }

    fn set_alt(&mut self, on: bool) {
        match (on, self.primary.is_some()) {
            (true, false) => {
                let saved = Saved { row: self.row, col: self.col, pen: self.pen };
                let alt = vec![vec![Cell::default(); self.cols]; self.rows];
                self.primary = Some((std::mem::replace(&mut self.screen, alt), saved));
                (self.top, self.bottom) = (0, self.rows);
            }
            (false, true) => {
                let (screen, s) = self.primary.take().expect("checked");
                self.screen = screen;
                (self.top, self.bottom, self.pen) = (0, self.rows, s.pen);
                self.goto(s.row, s.col);
            }
            _ => {}
        }
    }

    fn sgr(&mut self, params: &Params) {
        let ps: Vec<&[u16]> = params.iter().collect();
        if ps.is_empty() {
            self.pen = Cell::default();
            return;
        }
        let mut i = 0;
        while i < ps.len() {
            let p = ps[i];
            match p[0] {
                0 => self.pen = Cell::default(),
                1 => self.pen.flags |= BOLD,
                3 => self.pen.flags |= ITALIC,
                23 => self.pen.flags &= !ITALIC,
                4 => self.pen.flags |= UNDERLINE,
                7 => self.pen.flags |= INVERSE,
                22 => self.pen.flags &= !BOLD,
                24 => self.pen.flags &= !UNDERLINE,
                27 => self.pen.flags &= !INVERSE,
                n @ 30..=37 => self.pen.fg = Color::Idx(n as u8 - 30),
                39 => self.pen.fg = Color::Default,
                n @ 40..=47 => self.pen.bg = Color::Idx(n as u8 - 40),
                49 => self.pen.bg = Color::Default,
                n @ 90..=97 => self.pen.fg = Color::Idx(n as u8 - 90 + 8),
                n @ 100..=107 => self.pen.bg = Color::Idx(n as u8 - 100 + 8),
                n @ (38 | 48) => {
                    // 38:5:n and 38:2::r:g:b (colons), or 38;5;n and 38;2;r;g;b (semicolons).
                    let rest: Vec<u16> = if p.len() > 1 {
                        p[1..].to_vec()
                    } else {
                        let take = match ps.get(i + 1).map(|q| q[0]) {
                            Some(5) => 2,
                            Some(2) => 4,
                            _ => 1,
                        };
                        let v: Vec<u16> = ps[i + 1..].iter().take(take).map(|q| q[0]).collect();
                        i += v.len();
                        v
                    };
                    let color = match rest.as_slice() {
                        [5, n, ..] => Some(Color::Idx(*n as u8)),
                        [2, .., r, g, b] => Some(Color::Rgb(*r as u8, *g as u8, *b as u8)),
                        _ => None,
                    };
                    if let Some(c) = color {
                        if n == 38 { self.pen.fg = c } else { self.pen.bg = c }
                    }
                }
                _ => {}
            }
            i += 1;
        }
    }
}

/// DEC Special Graphics for `` ` `` to `~`; other characters pass through.
fn dec_graphics(c: char) -> char {
    const MAP: &str = "◆▒␉␌␍␊°±␤␋┘┐┌└┼⎺⎻─⎼⎽├┤┴┬│≤≥π≠£·";
    match c {
        '`'..='~' => MAP.chars().nth(c as usize - '`' as usize).unwrap_or(c),
        _ => c,
    }
}

/// Columns `from..to` of a row as text: spacers skipped, trailing blanks trimmed.
pub fn line_text(cells: &[Cell], from: usize, to: usize) -> String {
    let to = to.min(cells.len());
    let s: String = cells.get(from.min(to)..to).unwrap_or_default().iter().filter(|c| c.flags & SPACER == 0).map(|c| c.c).collect();
    s.trim_end().to_string()
}

impl Perform for Grid {
    fn print(&mut self, c: char) {
        let c = if self.line_drawing { dec_graphics(c) } else { c };
        let w = match c.width() {
            Some(w @ 1..=2) => w,
            // ponytail: combining marks and zero-width joiners are dropped; a grapheme-aware
            // cell would need a string per cell.
            _ => return,
        };
        if self.wrap_pending || self.col + w > self.cols {
            if self.auto_wrap {
                self.col = 0;
                self.linefeed();
            } else {
                self.col = self.cols.saturating_sub(w);
            }
        }
        let (row, col) = (self.row, self.col);
        // Overwriting half of a wide character blanks the other half.
        let old = self.screen[row][col].flags;
        if old & SPACER != 0 && col > 0 {
            self.screen[row][col - 1] = self.blank();
        }
        if old & WIDE != 0 && w == 1 && col + 1 < self.cols {
            self.screen[row][col + 1] = self.blank();
        }
        let mut cell = Cell { c, ..self.pen };
        if w == 2 && self.cols >= 2 {
            cell.flags |= WIDE;
            self.screen[row][col + 1] = Cell { c: ' ', flags: SPACER | (self.pen.flags & !WIDE), ..self.pen };
        }
        self.screen[row][col] = cell;
        self.col += w;
        if self.col >= self.cols {
            (self.col, self.wrap_pending) = (self.cols - 1, true);
        }
    }

    fn execute(&mut self, byte: u8) {
        match byte {
            0x08 => (self.col, self.wrap_pending) = (self.col.saturating_sub(1), false),
            0x09 => (self.col, self.wrap_pending) = (((self.col / 8) + 1) * 8, false),
            0x0A..=0x0C => self.linefeed(),
            0x0D => (self.col, self.wrap_pending) = (0, false),
            _ => {}
        }
        self.col = self.col.min(self.cols - 1);
    }

    fn csi_dispatch(&mut self, params: &Params, intermediates: &[u8], _ignore: bool, action: char) {
        let raw: Vec<u16> = params.iter().map(|p| p[0]).collect();
        let arg = |i: usize, default: u16| raw.get(i).copied().filter(|&v| v != 0).unwrap_or(default) as usize;
        let n = arg(0, 1);
        let private = intermediates.first() == Some(&b'?');
        match (action, intermediates) {
            ('A', []) => self.goto(self.row.saturating_sub(n).max(if self.row >= self.top { self.top } else { 0 }), self.col),
            ('B', []) | ('e', []) => self.goto((self.row + n).min(if self.row < self.bottom { self.bottom - 1 } else { self.rows - 1 }), self.col),
            ('C', []) | ('a', []) => self.goto(self.row, self.col + n),
            ('D', []) => self.goto(self.row, self.col.saturating_sub(n)),
            ('E', []) => self.goto(self.row + n, 0),
            ('F', []) => self.goto(self.row.saturating_sub(n), 0),
            ('G', []) | ('`', []) => self.goto(self.row, n - 1),
            ('d', []) => self.goto(n - 1, self.col),
            ('H', []) | ('f', []) => self.goto(arg(0, 1) - 1, arg(1, 1) - 1),
            ('J', []) => {
                let (row, col) = (self.row, self.col);
                let rows = match raw.first().copied().unwrap_or(0) {
                    0 => {
                        self.erase(row, col..self.cols);
                        row + 1..self.rows
                    }
                    1 => {
                        self.erase(row, 0..col + 1);
                        0..row
                    }
                    2 => 0..self.rows,
                    3 => {
                        self.clear_scrollback();
                        0..0
                    }
                    _ => 0..0,
                };
                for r in rows {
                    self.erase(r, 0..self.cols);
                }
            }
            ('K', []) => {
                let (row, col) = (self.row, self.col);
                match raw.first().copied().unwrap_or(0) {
                    0 => self.erase(row, col..self.cols),
                    1 => self.erase(row, 0..col + 1),
                    2 => self.erase(row, 0..self.cols),
                    _ => {}
                }
            }
            ('L', []) => self.lines(n, true),
            ('M', []) => self.lines(n, false),
            ('@', []) => {
                let (row, col, blank) = (self.row, self.col, self.blank());
                let line = &mut self.screen[row];
                for _ in 0..n.min(self.cols - col) {
                    line.pop();
                    line.insert(col, blank);
                }
            }
            ('P', []) => {
                let (row, col, blank) = (self.row, self.col, self.blank());
                let line = &mut self.screen[row];
                for _ in 0..n.min(self.cols - col) {
                    line.remove(col);
                    line.push(blank);
                }
            }
            ('X', []) => {
                let (row, col) = (self.row, self.col);
                self.erase(row, col..col + n);
            }
            ('S', []) => self.scroll_up_no_history(n),
            ('T', []) => self.scroll_down(n),
            ('m', []) => self.sgr(params),
            ('r', []) => {
                let (top, bottom) = (arg(0, 1) - 1, arg(1, self.rows as u16).min(self.rows));
                if top + 1 < bottom {
                    (self.top, self.bottom) = (top, bottom);
                    self.goto(0, 0);
                }
            }
            ('s', []) => self.saved = Saved { row: self.row, col: self.col, pen: self.pen },
            ('u', []) => {
                let s = self.saved;
                self.pen = s.pen;
                self.goto(s.row, s.col);
            }
            ('n', []) => match raw.first() {
                Some(5) => self.replies.extend_from_slice(b"\x1b[0n"),
                Some(6) => self.replies.extend(format!("\x1b[{};{}R", self.row + 1, self.col + 1).bytes()),
                _ => {}
            },
            ('c', []) if raw.first().copied().unwrap_or(0) == 0 => self.replies.extend_from_slice(b"\x1b[?6c"),
            ('h' | 'l', [b'?']) if private => {
                let on = action == 'h';
                for mode in &raw {
                    match mode {
                        1 => self.app_cursor = on,
                        7 => self.auto_wrap = on,
                        25 => self.cursor_visible = on,
                        47 | 1047 | 1049 => self.set_alt(on),
                        2004 => self.bracketed_paste = on,
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    fn esc_dispatch(&mut self, intermediates: &[u8], _ignore: bool, byte: u8) {
        match (byte, intermediates) {
            (b'7', []) => self.saved = Saved { row: self.row, col: self.col, pen: self.pen },
            (b'8', []) => {
                let s = self.saved;
                self.pen = s.pen;
                self.goto(s.row, s.col);
            }
            (b'D', []) => self.linefeed(),
            (b'E', []) => {
                self.col = 0;
                self.linefeed();
            }
            (b'M', []) => self.reverse_index(),
            (b'0', [b'(']) => self.line_drawing = true,
            (b'B', [b'(']) => self.line_drawing = false,
            (b'c', []) => {
                let (cols, rows, cap) = (self.cols, self.rows, self.cap);
                let sb = std::mem::take(&mut self.scrollback);
                let dropped = self.dropped;
                *self = Grid::new(cols, rows, cap);
                (self.scrollback, self.dropped) = (sb, dropped);
            }
            _ => {}
        }
    }
}

/// The parser and the grid it drives.
pub struct Term {
    parser: vte::Parser,
    pub grid: Grid,
    /// The shell's exit code once it has gone (-1: unknown).
    pub exited: Option<i32>,
}

impl Term {
    pub fn new(cols: usize, rows: usize, cap: usize) -> Self {
        Term { parser: vte::Parser::new(), grid: Grid::new(cols, rows, cap), exited: None }
    }

    pub fn feed(&mut self, bytes: &[u8]) {
        self.parser.advance(&mut self.grid, bytes);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn term(cols: usize, rows: usize, input: &str) -> Grid {
        let mut t = Term::new(cols, rows, 100);
        t.feed(input.as_bytes());
        t.grid
    }

    #[test]
    fn text_controls_and_wrap() {
        let g = term(10, 3, "ab\tc\r\nxy\x08z\r\n0123456789AB");
        // The 11th character wrapped and scrolled the first line into the scrollback.
        assert_eq!(g.screen_text(), ["xz", "0123456789", "AB"]);
        assert_eq!((g.scrollback.len(), g.text(0).as_str()), (1, "ab      c"));
        // Exactly `cols` characters, then CR: the deferred wrap keeps the cursor on that row
        // (zsh's prompt marker relies on this).
        let g = term(5, 2, "abcde\rX");
        assert_eq!(g.screen_text(), ["Xbcde", ""]);
        // A wide character that doesn't fit wraps whole and takes two cells.
        let g = term(3, 2, "ab漢x");
        assert_eq!(g.screen_text(), ["ab", "漢x"]);
        assert_eq!((g.line(1)[0].flags & WIDE, g.line(1)[1].flags & SPACER), (WIDE, SPACER));
    }

    #[test]
    fn cursor_moves_and_erase() {
        let g = term(10, 4, "1111111111\r\n2222222222\r\n3333333333\x1b[2;3H\x1b[K\x1b[3;5H\x1b[1K\x1b[1;1H\x1b[2C\x1b[1BX");
        assert_eq!(g.screen_text(), ["1111111111", "22X", "     33333", ""]);
        let g = term(6, 3, "aaaaaa\r\nbbbbbb\r\ncccccc\x1b[2;3H\x1b[J");
        assert_eq!(g.screen_text(), ["aaaaaa", "bb", ""]);
        let g = term(6, 3, "aaaaaa\r\nbbbbbb\r\ncccccc\x1b[2;3H\x1b[1J");
        assert_eq!(g.screen_text(), ["", "   bbb", "cccccc"]);
        let g = term(6, 2, "abcdef\x1b[1;2H\x1b[2P\x1b[1;1H\x1b[1@\x1b[1;5H\x1b[1X");
        assert_eq!(g.screen_text(), [" ade", ""]);
        // CUP clamps; DSR reports the 1-based position.
        let g = term(5, 3, "\x1b[9;9H\x1b[6n");
        assert_eq!((g.row, g.col, g.replies.as_slice()), (2, 4, b"\x1b[3;5R".as_slice()));
    }

    #[test]
    fn sgr_colours_and_attributes() {
        let g = term(10, 1, "\x1b[1;4;31ma\x1b[0m\x1b[38;5;200mb\x1b[38;2;1;2;3;48;2;4;5;6mc\x1b[38:2::7:8:9md\x1b[7;94;103me\x1b[22;24;27;39;49mf");
        let l = g.line(0);
        assert_eq!((l[0].fg, l[0].flags), (Color::Idx(1), BOLD | UNDERLINE));
        assert_eq!((l[1].fg, l[1].flags), (Color::Idx(200), 0));
        assert_eq!((l[2].fg, l[2].bg), (Color::Rgb(1, 2, 3), Color::Rgb(4, 5, 6)));
        assert_eq!(l[3].fg, Color::Rgb(7, 8, 9));
        assert_eq!((l[4].fg, l[4].bg, l[4].flags), (Color::Idx(12), Color::Idx(11), INVERSE));
        assert_eq!(l[5], Cell { c: 'f', ..Cell::default() });
        let g = term(4, 1, "\x1b[1;3mi\x1b[23mj\x1b[3mk\x1b[0ml");
        let l = g.line(0);
        assert_eq!([l[0].flags, l[1].flags, l[2].flags, l[3].flags], [BOLD | ITALIC, BOLD, BOLD | ITALIC, 0]);
    }

    #[test]
    fn line_drawing_charset() {
        let g = term(10, 1, "\x1b(0lqk\x1b(Bx");
        assert_eq!(g.screen_text(), ["┌─┐x"]);
    }

    #[test]
    fn scroll_region_and_index() {
        // Region rows 2–3: a linefeed at its bottom scrolls only the region, and nothing reaches
        // the scrollback.
        let g = term(4, 4, "top\r\nr2\r\nr3\r\nbot\x1b[2;3r\x1b[3;1H\nnew");
        assert_eq!(g.screen_text(), ["top", "r3", "new", "bot"]);
        assert!(g.scrollback.is_empty());
        // Reverse index at the region's top scrolls it down; IL and DL stay inside it.
        let g = term(4, 4, "a\r\nb\r\nc\r\nd\x1b[2;3r\x1b[2;1H\x1bMx");
        assert_eq!(g.screen_text(), ["a", "x", "b", "d"]);
        let g = term(4, 4, "a\r\nb\r\nc\r\nd\x1b[2;3r\x1b[2;1H\x1b[M");
        assert_eq!(g.screen_text(), ["a", "c", "", "d"]);
    }

    #[test]
    fn alternate_screen_keeps_primary() {
        let mut t = Term::new(6, 3, 100);
        t.feed(b"$ less\r\n\x1b[?1049h\x1b[H\x1b[2Jpage 1\x1b[?25l\x1b[?1h");
        assert!(t.grid.alt_screen() && !t.grid.cursor_visible && t.grid.app_cursor);
        assert_eq!(t.grid.screen_text(), ["page 1", "", ""]);
        // Lines scrolled in the alternate screen don't reach the scrollback.
        t.feed(b"\r\n\n\n\n");
        assert!(t.grid.scrollback.is_empty());
        t.feed(b"\x1b[?1049l\x1b[?25h");
        assert_eq!(t.grid.screen_text(), ["$ less", "", ""]);
        assert_eq!((t.grid.row, t.grid.col, t.grid.cursor_visible), (1, 0, true));
    }

    #[test]
    fn scrollback_is_capped_and_trimmed() {
        let mut t = Term::new(80, 3, 5);
        for i in 0..20 {
            t.feed(format!("{i}\r\n").as_bytes());
        }
        assert_eq!(t.grid.scrollback.len(), 5);
        assert_eq!(t.grid.dropped, 13);
        assert_eq!(t.grid.text(0), "13");
        // Trailing blanks are not stored.
        assert_eq!(t.grid.scrollback[0].len(), 2);
        t.grid.set_cap(2);
        assert_eq!((t.grid.scrollback.len(), t.grid.text(0).as_str()), (2, "16"));
        // ⌘K keeps only the cursor's line.
        t.feed(b"$ ");
        t.grid.clear();
        assert_eq!((t.grid.scrollback.len(), t.grid.screen_text()), (0, vec!["$".to_string(), String::new(), String::new()]));
    }

    #[test]
    fn resize_pushes_rows_above_the_cursor() {
        let mut t = Term::new(10, 4, 100);
        t.feed(b"1\r\n2\r\n3\r\n4");
        t.grid.resize(4, 2);
        assert_eq!(t.grid.screen_text(), ["3", "4"]);
        assert_eq!((t.grid.scrollback.len(), t.grid.row), (2, 1));
        t.grid.resize(6, 3);
        assert_eq!(t.grid.screen_text(), ["3", "4", ""]);
        assert_eq!(t.grid.line(t.grid.scrollback.len()).len(), 6);
    }
}
