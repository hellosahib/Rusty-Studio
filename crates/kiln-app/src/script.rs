//! `--edit-script <file> <script>`: run editor commands on a file without a window (the same
//! `Buffer` calls the editor's keys make) and print the text, so undo, find and multi-cursor
//! behaviour is checked without screenshots.
//!
//! Ops are separated by `;` or newlines; `\n`, `\t`, `\;` and `\\` are escapes. Positions are
//! 1-based `line:col`. Time stands still unless `wait` moves it, so typing coalesces.
//!
//! type <text> (one keystroke per char) · paste <text> · newline · backspace · delete · left ·
//! right · up · down · home · end · select-left · select-right · goto L:C · select L:C L:C ·
//! next (⌘D) · above / below (⌥⇧↑ / ⌥⇧↓) · column L:C L:C (⌥-drag) · esc · undo · redo ·
//! wait <ms> · replace-all /find/with/ · replace-regex /pattern/with/ (any delimiter, as in sed) ·
//! reload <text> · print

use std::time::{Duration, Instant};

use crate::buffer::Buffer;
use crate::editor::find::{self, Query};

pub fn run(b: &mut Buffer, script: &str) -> Result<(), String> {
    let t0 = Instant::now();
    let mut clock = Duration::ZERO;
    for op in ops(script) {
        let now = t0 + clock;
        let (name, arg) = op.split_once(' ').unwrap_or((&op, ""));
        let pos = |s: &str, b: &Buffer| -> Result<usize, String> {
            let (l, c) = s.split_once(':').ok_or(format!("bad position: {s}"))?;
            let n = |x: &str| x.trim().parse::<usize>().map_err(|_| format!("bad position: {s}"));
            Ok(b.pos(n(l)?.saturating_sub(1), n(c)?.saturating_sub(1)))
        };
        let two = |b: &Buffer| -> Result<(usize, usize), String> {
            let (x, y) = arg.split_once(' ').ok_or(format!("{name} needs two positions"))?;
            Ok((pos(x, b)?, pos(y, b)?))
        };
        let lc = |p: usize, b: &Buffer| {
            let l = b.rope.char_to_line(p);
            (l, p - b.rope.line_to_char(l))
        };
        match name {
            "type" => {
                for ch in arg.chars() {
                    let s = ch.to_string();
                    b.command(now, |b| if ch == '\n' { b.newline() } else { b.insert(&s) });
                }
            }
            "paste" => {
                b.command(now, |b| b.insert(arg));
            }
            "newline" => _ = b.command(now, Buffer::newline),
            "backspace" => _ = b.command(now, Buffer::backspace),
            "delete" => _ = b.command(now, Buffer::delete),
            "left" | "right" | "select-left" | "select-right" => {
                let select = name.starts_with("select");
                b.command(now, |b| if name.ends_with("left") { b.left(select) } else { b.right(select) });
            }
            "up" | "down" => _ = b.command(now, |b| b.vertical(name == "down", false)),
            "home" => _ = b.command(now, |b| b.home(false)),
            "end" => _ = b.command(now, |b| b.end(false)),
            "goto" => {
                let p = pos(arg, b)?;
                b.set_sels(&[(p, p)]);
            }
            "select" => {
                let (a, c) = two(b)?;
                b.set_sels(&[(a, c)]);
            }
            "next" => b.select_next(),
            "above" | "below" => b.add_vertical(name == "below"),
            "column" => {
                let (a, c) = two(b)?;
                let (from, to) = (lc(a, b), lc(c, b));
                b.column_select(from, to);
            }
            "esc" => _ = b.collapse(),
            "undo" | "redo" => _ = b.undo(name == "redo"),
            "wait" => clock += Duration::from_millis(arg.trim().parse().map_err(|_| format!("bad wait: {arg}"))?),
            "replace-all" | "replace-regex" => {
                let mut parts = arg.chars().next().map(|d| arg[d.len_utf8()..].split(d)).into_iter().flatten();
                let (Some(text), Some(with)) = (parts.next(), parts.next()) else { return Err(format!("{name} needs /find/with/")) };
                let q = Query { text: text.into(), case: true, regex: name == "replace-regex" };
                let reps = find::matches(&b.rope, &q, &q.compile()?, Some(with));
                b.collapse();
                b.command(now, |b| find::replace(b, &reps));
            }
            "reload" => b.reload(arg, now),
            "print" => println!("{}", b.rope),
            _ => return Err(format!("unknown op: {op}")),
        }
    }
    Ok(())
}

/// Split on unescaped `;` and newlines, resolving escapes.
fn ops(script: &str) -> Vec<String> {
    let mut out = vec![String::new()];
    let mut it = script.chars();
    while let Some(c) = it.next() {
        let cur = out.last_mut().expect("never empty");
        match c {
            '\\' => cur.push(match it.next() {
                Some('n') => '\n',
                Some('t') => '\t',
                Some(o) => o,
                None => '\\',
            }),
            ';' | '\n' => out.push(String::new()),
            c => cur.push(c),
        }
    }
    out.into_iter().map(|s| s.trim_start().to_string()).filter(|s| !s.is_empty()).collect()
}

/// The selections as 1-based `line:col` or `line:col-line:col`, primary first.
pub fn describe(b: &Buffer) -> String {
    let lc = |p: usize| {
        let l = b.rope.char_to_line(p);
        format!("{}:{}", l + 1, p - b.rope.line_to_char(l) + 1)
    };
    let sels: Vec<String> = b.sels().iter().map(|&(a, c)| if a == c { lc(c) } else { format!("{}-{}", lc(a), lc(c)) }).collect();
    sels.join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn run_on(text: &str, script: &str) -> Buffer {
        let mut b = Buffer::from_str(Path::new("/tmp/x.kt"), text);
        run(&mut b, script).unwrap();
        b
    }

    #[test]
    fn typing_coalesces_until_a_pause() {
        let b = run_on("", "type hello; type  world; undo");
        assert_eq!(b.rope.to_string(), "");
        let b = run_on("", "type hello; wait 1500; type  world; undo");
        assert_eq!(b.rope.to_string(), "hello");
        let b = run_on("", "type ab\\ncd; undo");
        assert_eq!(b.rope.to_string(), "ab\n", "a newline starts a new step");
        let b = run_on("x", "goto 1:2; type ab; goto 1:1; type c; undo; undo; redo");
        assert_eq!(b.rope.to_string(), "xab", "moving the cursor starts a new step");
    }

    #[test]
    fn multi_cursor_script() {
        let b = run_on("foo(foo)\nfoo\n", "goto 1:2; next; next; next; type bar; esc");
        assert_eq!(b.rope.to_string(), "bar(bar)\nbar\n");
        assert_eq!(describe(&b), "2:4");
        let b = run_on("ab\nab\nab\n", "column 1:2 3:2; type -; backspace; undo");
        assert_eq!((b.rope.to_string(), describe(&b)), ("a-b\na-b\na-b\n".into(), "3:3 1:3 2:3".into()));
        let b = run_on(r"a\;b", r"replace-regex |(\\w)|<$1>|; undo; redo");
        assert_eq!(b.rope.to_string(), r"<a>\;<b>");
        assert_eq!(ops(r"type a\;b;undo"), ["type a;b", "undo"]);
        assert!(run(&mut Buffer::from_str(Path::new("/x"), ""), "fly").is_err());
    }
}
