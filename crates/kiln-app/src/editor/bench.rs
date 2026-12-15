//! `--bench-editor <file>`: time the editor's model work on a big file without a window (gate
//! G0): open, first parse, keystrokes (edit, incremental reparse, the visible rows' spans and
//! text, as `rows()` builds them), scrolling page by page, find all, Replace All, undo, redo,
//! save (to a temp file beside it, removed after). Glyph shaping and painting are not in it:
//! run the app with `GPUI_MEASUREMENTS=1` for frame times.

use std::path::Path;
use std::time::{Duration, Instant};

use super::{HIGHLIGHT_MAX, Tab, find, reparse};
use crate::buffer::Buffer;
use crate::highlight::{Highlighter, Lang};

/// Rows in view in the default 1440×880 window.
const VIEW: usize = 40;
const KEYS: usize = 500;

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1e3
}

fn mb(b: u64) -> f64 {
    b as f64 / (1 << 20) as f64
}

/// p50 / p95 / p99 / max of `v` in ms.
fn pct(v: &mut [Duration]) -> String {
    v.sort();
    let at = |p: f64| ms(v[((v.len() - 1) as f64 * p).round() as usize]);
    format!("p50 {:.3} p95 {:.3} p99 {:.3} max {:.3} ms (n={})", at(0.5), at(0.95), at(0.99), at(1.0), v.len())
}

/// What `rows()` computes for lines `top..top+VIEW` before it builds elements.
fn view(hl: &Highlighter, tab: &Tab, top: usize) -> usize {
    let b = &tab.buf;
    let end = (top + VIEW).min(b.rope.len_lines());
    let bytes = b.rope.line_to_byte(top)..b.rope.line_to_byte(end);
    let spans = match (tab.lang, &tab.tree) {
        (Some(lang), Some(t)) => hl.spans(lang, t, &b.rope, bytes),
        _ => Vec::new(),
    };
    spans.len() + (top..end).map(|l| b.line_text(l).len()).sum::<usize>()
}

pub fn run(file: &Path) -> i32 {
    let file = &std::path::absolute(file).unwrap_or_else(|_| file.to_path_buf());
    let pid = std::process::id();
    let mem = || (kiln_proc::rss(pid).unwrap_or(0), kiln_proc::footprint(pid).unwrap_or(0));
    let mut hl = Highlighter::new();
    let (rss0, fp0) = mem();
    let t = Instant::now();
    let buf = match Buffer::open(file) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("kiln-app: {}: {e}", file.display());
            return 1;
        }
    };
    let t_read = t.elapsed();
    let mut tab = Tab::new(buf);
    let lang = tab.lang;
    let t = Instant::now();
    reparse(&mut hl, &mut tab);
    let t_parse = t.elapsed();
    let t = Instant::now();
    view(&hl, &tab, 0);
    let t_view = t.elapsed();
    let (rss1, fp1) = mem();
    let (lines, bytes) = (tab.buf.rope.len_lines(), tab.buf.rope.len_bytes());
    let longest = (0..lines).map(|l| tab.buf.rope.line(l).len_bytes()).max().unwrap_or(0);
    println!("file\t{} lines, {bytes} bytes, longest line {longest} bytes", lines.saturating_sub(1));
    println!(
        "highlight\t{} (limit {HIGHLIGHT_MAX} bytes)",
        if tab.tree.is_some() {
            "on"
        } else if Lang::for_path(file).is_none() {
            "off: no grammar"
        } else if lang.is_none() {
            "off: a line over 64 KB"
        } else {
            "off: over the size limit"
        }
    );
    println!(
        "open\tread {:.2} ms + parse {:.2} ms + first view {:.2} ms = {:.2} ms",
        ms(t_read),
        ms(t_parse),
        ms(t_view),
        ms(t_read + t_parse + t_view)
    );
    println!("memory\t+{:.1} MB RSS, +{:.1} MB footprint (buffer and tree)", mb(rss1.saturating_sub(rss0)), mb(fp1.saturating_sub(fp0)));

    // Typing in the middle of the file, a newline every 25 keys, as one key per command.
    let mid = lines / 2;
    tab.buf.set_cursor(mid, 8, false);
    let top = mid.saturating_sub(VIEW / 2);
    let (mut edit, mut parse, mut rows, mut total) = (vec![], vec![], vec![], vec![]);
    let t0 = Instant::now();
    for i in 0..KEYS {
        // Keys 1.5 s apart would each be an undo step; 30 ms apart they coalesce, as typing does.
        let now = t0 + Duration::from_millis(30 * i as u64);
        let a = Instant::now();
        tab.buf.command(now, |b| if i % 25 == 24 { b.newline() } else { b.insert("x") });
        let b = Instant::now();
        reparse(&mut hl, &mut tab);
        let c = Instant::now();
        view(&hl, &tab, top);
        let d = Instant::now();
        edit.push(b - a);
        parse.push(c - b);
        rows.push(d - c);
        total.push(d - a);
    }
    println!("key: edit\t{}", pct(&mut edit));
    println!("key: reparse\t{}", pct(&mut parse));
    println!("key: rows\t{}", pct(&mut rows));
    println!("key: total\t{}", pct(&mut total));

    // Scroll top to bottom a page at a time.
    let mut pages = vec![];
    let t = Instant::now();
    for top in (0..tab.buf.rope.len_lines()).step_by(VIEW) {
        let a = Instant::now();
        view(&hl, &tab, top);
        pages.push(a.elapsed());
    }
    let t_scroll = t.elapsed();
    println!("scroll page\t{}; whole file {:.1} ms", pct(&mut pages), ms(t_scroll));

    for q in ["count", "e"] {
        let q = find::Query { text: q.into(), case: true, regex: false };
        let re = q.compile().expect("escaped text compiles");
        let t = Instant::now();
        let n = find::matches(&tab.buf.rope, &q, &re, None).len();
        let t_find = t.elapsed();
        let all = re.find_iter(&tab.buf.rope.to_string()).count();
        println!("find all \"{}\"\t{:.2} ms, {n} matches kept of {all}", q.text, ms(t_find));
    }

    let q = find::Query { text: "count".into(), case: true, regex: false };
    let re = q.compile().expect("escaped text compiles");
    let t = Instant::now();
    let reps = find::matches(&tab.buf.rope, &q, &re, Some("total"));
    tab.buf.collapse();
    tab.buf.command(Instant::now(), |b| find::replace(b, &reps));
    let t_edit = t.elapsed();
    reparse(&mut hl, &mut tab);
    let t_rep = t.elapsed();
    println!("replace all\t{:.2} ms ({:.2} ms edit, then reparse), {} replaced", ms(t_rep), ms(t_edit), reps.len());
    for redo in [false, true] {
        let t = Instant::now();
        tab.buf.undo(redo);
        reparse(&mut hl, &mut tab);
        println!("{} that step\t{:.2} ms", if redo { "redo" } else { "undo" }, ms(t.elapsed()));
    }

    let name = file.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let tmp = file.with_file_name(format!(".{name}.bench-save"));
    tab.buf.path = tmp.clone();
    let t = Instant::now();
    let saved = tab.buf.save();
    let t_save = t.elapsed();
    let _ = std::fs::remove_file(&tmp);
    if let Err(e) = saved {
        eprintln!("kiln-app: save: {e}");
        return 1;
    }
    println!("save\t{:.2} ms (atomic: temp file, fsync, rename)", ms(t_save));
    let (rss2, fp2) = mem();
    println!("memory at end\t{:.1} MB RSS, {:.1} MB footprint (process)", mb(rss2), mb(fp2));
    0
}
