//! Project search (⇧⌘F): the files under the root that .gitignore keeps (never build/, .gradle/
//! or .kiln/), searched on background threads and streamed one file at a time. Dropping the
//! receiver or setting the flag cancels a search.

use std::fs;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
use std::sync::mpsc::{Receiver, channel};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use ignore::{WalkBuilder, WalkState};
use regex::Regex;

use crate::editor::find::Query;

/// Result lines kept per search.
pub const CAP: usize = 2000;
const SKIP_DIRS: [&str; 3] = ["build", ".gradle", ".kiln"];
/// Larger files are skipped, as the editor refuses them.
const MAX_FILE: u64 = 16 << 20;
/// Preview length, in bytes.
const PREVIEW: usize = 160;

/// One line with a match: 0-based line, char column of the first match, and the line's text
/// with the match's byte range in it.
#[derive(Debug)]
pub struct Hit {
    pub line: usize,
    pub col: usize,
    pub preview: String,
    pub mark: Range<usize>,
}

pub enum Msg {
    File(PathBuf, Vec<Hit>),
    Done { files: usize, hits: usize, capped: bool, elapsed: Duration },
}

/// Start a search for `query` (plain text; case-sensitive only when it has a capital).
pub fn start(root: &Path, query: &str) -> (Receiver<Msg>, Arc<AtomicBool>) {
    let (tx, rx) = channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let re = Query { text: query.into(), case: query.chars().any(char::is_uppercase), regex: false }.compile().expect("escaped text compiles");
    let (root, stop) = (root.to_path_buf(), cancel.clone());
    thread::spawn(move || {
        let t0 = Instant::now();
        let (hits, files) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let walk = WalkBuilder::new(&root)
            .require_git(false)
            .filter_entry(|e| !(e.file_type().is_some_and(|t| t.is_dir()) && SKIP_DIRS.iter().any(|d| e.file_name() == *d)))
            .build_parallel();
        walk.run(|| {
            let (tx, re, stop, hits, files) = (tx.clone(), &re, &stop, &hits, &files);
            Box::new(move |entry| {
                if stop.load(Relaxed) || hits.load(Relaxed) >= CAP {
                    return WalkState::Quit;
                }
                let Some(e) = entry.ok().filter(|e| e.file_type().is_some_and(|t| t.is_file())) else { return WalkState::Continue };
                let mut found = search_file(e.path(), re);
                if found.is_empty() {
                    return WalkState::Continue;
                }
                let before = hits.fetch_add(found.len(), Relaxed);
                if before >= CAP {
                    return WalkState::Quit;
                }
                found.truncate(CAP - before);
                files.fetch_add(1, Relaxed);
                if tx.send(Msg::File(e.into_path(), found)).is_err() {
                    stop.store(true, Relaxed);
                    return WalkState::Quit;
                }
                WalkState::Continue
            })
        });
        let n = hits.load(Relaxed);
        let _ = tx.send(Msg::Done { files: files.load(Relaxed), hits: n.min(CAP), capped: n >= CAP, elapsed: t0.elapsed() });
    });
    (rx, cancel)
}

fn search_file(path: &Path, re: &Regex) -> Vec<Hit> {
    if fs::metadata(path).map_or(true, |m| m.len() > MAX_FILE) {
        return Vec::new();
    }
    let Ok(bytes) = fs::read(path) else { return Vec::new() };
    if bytes[..bytes.len().min(8192)].contains(&0) {
        return Vec::new(); // binary
    }
    std::str::from_utf8(&bytes).map(|t| search_text(t, re)).unwrap_or_default()
}

/// The lines of `text` with a match, the first match of each.
pub fn search_text(text: &str, re: &Regex) -> Vec<Hit> {
    let floor = |mut i: usize| {
        while !text.is_char_boundary(i) {
            i -= 1;
        }
        i
    };
    let (mut out, mut line, mut pos) = (Vec::new(), 0, 0);
    for m in re.find_iter(text).filter(|m| !m.is_empty()) {
        let seen = out.last().map(|h: &Hit| h.line);
        line += text[pos..m.start()].bytes().filter(|b| *b == b'\n').count();
        pos = m.start();
        if seen == Some(line) {
            continue;
        }
        let start = text[..m.start()].rfind('\n').map_or(0, |i| i + 1);
        let end = text[m.start()..].find('\n').map_or(text.len(), |i| m.start() + i);
        // Indentation is dropped; a match far along a long line is shown with some lead-in.
        let mut from = start + (text[start..end].len() - text[start..end].trim_start().len());
        if m.start() - from > 80 {
            from = floor(m.start() - 40);
        }
        let to = floor(end.min(from + PREVIEW).max(m.start()));
        let preview = text[from..to].trim_end().to_string();
        let mark = (m.start() - from).min(preview.len())..(m.end().min(to) - from).min(preview.len());
        out.push(Hit { line, col: text[start..m.start()].chars().count(), preview, mark });
    }
    out
}

/// `--search <text>`: print results grouped by file (sorted), and the count and time.
pub fn print(root: &Path, query: &str) {
    let (rx, _cancel) = start(root, query);
    let mut groups = Vec::new();
    for msg in rx {
        match msg {
            Msg::File(path, hits) => groups.push((path, hits)),
            Msg::Done { files, hits, capped, elapsed } => {
                groups.sort_by(|a, b| a.0.cmp(&b.0));
                for (path, hits) in &groups {
                    println!("{}", path.strip_prefix(root).unwrap_or(path).display());
                    for h in hits {
                        println!("  {}:{}: {}", h.line + 1, h.col + 1, h.preview);
                    }
                }
                let more = if capped { format!(" (capped at {CAP})") } else { String::new() };
                eprintln!("kiln-app: {hits} results in {files} files{more} in {:.1} ms", elapsed.as_secs_f64() * 1e3);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn collect(root: &Path, q: &str) -> (Vec<(String, Vec<Hit>)>, bool) {
        let (rx, _) = start(root, q);
        let (mut groups, mut capped) = (Vec::new(), false);
        for msg in rx {
            match msg {
                Msg::File(p, h) => groups.push((p.strip_prefix(root).unwrap().to_string_lossy().into_owned(), h)),
                Msg::Done { capped: c, .. } => capped = c,
            }
        }
        groups.sort_by(|a, b| a.0.cmp(&b.0));
        (groups, capped)
    }

    #[test]
    fn walks_what_git_keeps() {
        let dir = std::env::temp_dir().join(format!("kiln-app-search-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        for d in ["sub", "build", "app/build", ".gradle"] {
            fs::create_dir_all(dir.join(d)).unwrap();
        }
        let files: [(&str, &[u8]); 8] = [
            ("A.kt", b"fun foo() {\n    val Foo = 1 // foo\n}\n"),
            ("sub/B.java", b"\tfooBar();\n"),
            ("build/X.kt", b"foo\n"),
            ("app/build/Y.kt", b"foo\n"),
            (".gradle/z", b"foo\n"),
            (".gitignore", b"ignored.txt\n"),
            ("ignored.txt", b"foo\n"),
            ("bin.dat", b"foo\0"),
        ];
        for (f, body) in files {
            fs::write(dir.join(f), body).unwrap();
        }
        let (groups, capped) = collect(&dir, "foo");
        let names: Vec<_> = groups.iter().map(|g| g.0.as_str()).collect();
        assert_eq!(names, ["A.kt", "sub/B.java"]);
        assert!(!capped);
        let a = &groups[0].1;
        assert_eq!((a.len(), a[1].line, a[1].col, a[1].preview.as_str()), (2, 1, 8, "val Foo = 1 // foo"), "one hit per line, smart case");
        assert_eq!(&groups[1].1[0].preview[groups[1].1[0].mark.clone()], "foo");
        assert!(collect(&dir, "Foo").0.iter().all(|g| g.0 == "A.kt"));

        fs::write(dir.join("many.txt"), "foo\n".repeat(CAP + 500)).unwrap();
        let (groups, capped) = collect(&dir, "foo");
        assert!(capped);
        assert_eq!(groups.iter().map(|g| g.1.len()).sum::<usize>(), CAP);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn long_line_preview() {
        let line = format!("{}é needle {}", "x".repeat(300), "y".repeat(300));
        let hits = search_text(&line, &Regex::new("needle").unwrap());
        let h = &hits[0];
        assert_eq!(&h.preview[h.mark.clone()], "needle");
        assert!(h.preview.len() <= PREVIEW && h.col == 302);
    }
}
