//! Crash journal: each unsaved buffer's text in
//! `~/Library/Application Support/Kiln/journal/<project hash>/<path hash>.json` ({path, text}),
//! written [`DELAY`] after the last edit and removed once the buffer is saved or closed. A clean
//! quit removes this run's entries, so any left at the next open are from a crash or a kill.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

pub const DELAY: Duration = Duration::from_secs(2);

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    pub path: PathBuf,
    pub text: String,
}

/// FNV-1a: stable across Rust versions, unlike DefaultHasher.
pub fn hash(b: &[u8]) -> String {
    let h = b.iter().fold(0xcbf29ce484222325u64, |h, &x| (h ^ x as u64).wrapping_mul(0x100000001b3));
    format!("{h:016x}")
}

/// The project's journal folder.
pub fn dir(support: &Path, root: &Path) -> PathBuf {
    support.join("journal").join(hash(root.as_os_str().as_encoded_bytes()))
}

pub struct Journal {
    dir: PathBuf,
    /// The dirty buffers at the last tick, and when that list last changed.
    seen: Vec<(PathBuf, u64)>,
    changed_at: Option<Instant>,
    /// Entries this run wrote, with the buffer version each holds.
    written: Vec<(PathBuf, u64)>,
}

impl Journal {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir, seen: Vec::new(), changed_at: None, written: Vec::new() }
    }

    fn file(&self, path: &Path) -> PathBuf {
        self.dir.join(format!("{}.json", hash(path.as_os_str().as_encoded_bytes())))
    }

    /// Entries on disk: left by an earlier run when called at open. Unreadable ones are skipped.
    pub fn pending(&self) -> Vec<Entry> {
        let mut out: Vec<Entry> = fs::read_dir(&self.dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
            .filter_map(|e| serde_json::from_slice(&fs::read(e.path()).ok()?).ok())
            .collect();
        out.sort_by(|a, b| a.path.cmp(&b.path));
        out
    }

    /// Bring the journal in line with the dirty buffers, `(path, version)` each: entries for
    /// buffers no longer dirty go at once; new text is written once edits pause for [`DELAY`].
    pub fn tick(&mut self, now: Instant, dirty: &[(PathBuf, u64)], text: impl Fn(&Path) -> Option<String>) -> io::Result<()> {
        let gone: Vec<PathBuf> = self.written.iter().filter(|(p, _)| !dirty.iter().any(|(d, _)| d == p)).map(|(p, _)| p.clone()).collect();
        for p in gone {
            self.discard(&p)?;
        }
        if dirty != self.seen.as_slice() {
            self.seen = dirty.to_vec();
            self.changed_at = Some(now);
        }
        if self.changed_at.is_some_and(|t| now.duration_since(t) >= DELAY) {
            self.changed_at = None;
            for (path, version) in dirty {
                if self.written.contains(&(path.clone(), *version)) {
                    continue;
                }
                let Some(text) = text(path) else { continue };
                fs::create_dir_all(&self.dir)?;
                let bytes = serde_json::to_vec(&Entry { path: path.clone(), text })?;
                crate::buffer::write_atomic(&self.file(path), &bytes)?;
                self.written.retain(|(p, _)| p != path);
                self.written.push((path.clone(), *version));
            }
        }
        Ok(())
    }

    /// Write every dirty buffer now (Kiln is being terminated).
    pub fn flush(&mut self, now: Instant, dirty: &[(PathBuf, u64)], text: impl Fn(&Path) -> Option<String>) -> io::Result<()> {
        self.seen = dirty.to_vec();
        self.changed_at = Some(now.checked_sub(DELAY).unwrap_or(now));
        self.tick(now, dirty, text)
    }

    /// Treat an entry left by an earlier run as this run's (its text was restored into a
    /// buffer), so saving the buffer or a clean quit removes it.
    pub fn adopt(&mut self, path: &Path) {
        if !self.written.iter().any(|(p, _)| p == path) {
            // No buffer has this version, so the next tick rewrites it.
            self.written.push((path.to_path_buf(), u64::MAX));
        }
    }

    /// Remove `path`'s entry (Discard, or the buffer was saved).
    pub fn discard(&mut self, path: &Path) -> io::Result<()> {
        self.written.retain(|(p, _)| p != path);
        match fs::remove_file(self.file(path)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => {
                let _ = fs::remove_dir(&self.dir); // only if empty
                Ok(())
            }
        }
    }

    /// Clean quit: drop what this run wrote. Entries from a crash the user hasn't answered stay.
    pub fn clear(&mut self) {
        for (p, _) in std::mem::take(&mut self.written) {
            let _ = self.discard(&p);
        }
    }
}

/// `--journal-check <project>`: each journalled file, its size, and whether it differs from disk.
pub fn print(support: &Path, root: &Path) {
    let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let j = Journal::new(dir(support, &root));
    let entries = j.pending();
    println!("journal {}: {} file(s)", j.dir.display(), entries.len());
    for e in entries {
        let state = match fs::read_to_string(&e.path) {
            Ok(disk) if disk == e.text => "same as disk",
            Ok(_) => "differs from disk",
            Err(_) => "missing on disk",
        };
        println!("{}\t{} bytes\t{state}", e.path.display(), e.text.len());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debounce_write_remove_and_clear() {
        let base = std::env::temp_dir().join(format!("kiln-journal-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let root = base.join("proj");
        let (a, b) = (root.join("A.kt"), root.join("B.kt"));
        let mut j = Journal::new(dir(&base, &root));
        let text = |p: &Path| Some(format!("text of {}", p.file_name().unwrap().to_string_lossy()));
        let t0 = Instant::now();
        let s = |n| t0 + Duration::from_millis(n);
        j.tick(s(0), &[(a.clone(), 1)], text).unwrap();
        // Still typing: nothing yet.
        j.tick(s(1500), &[(a.clone(), 2)], text).unwrap();
        j.tick(s(3000), &[(a.clone(), 2)], text).unwrap();
        assert!(j.pending().is_empty());
        // Two seconds after the last edit it lands.
        j.tick(s(3600), &[(a.clone(), 2)], text).unwrap();
        assert_eq!(j.pending().len(), 1);
        j.tick(s(3700), &[(a.clone(), 2), (b.clone(), 1)], text).unwrap();
        assert_eq!(j.pending().len(), 1);
        j.tick(s(5700), &[(a.clone(), 2), (b.clone(), 1)], text).unwrap();
        assert_eq!(j.pending(), [Entry { path: a.clone(), text: "text of A.kt".into() }, Entry { path: b.clone(), text: "text of B.kt".into() }]);
        // A save (no longer dirty) removes its entry without waiting.
        j.tick(s(5800), &[(b.clone(), 1)], text).unwrap();
        assert_eq!(j.pending().iter().map(|e| e.path.clone()).collect::<Vec<_>>(), std::slice::from_ref(&b));
        // A crash leaves entries; a new run sees them. A clean quit of that run removes only
        // what it wrote.
        drop(j);
        let mut j = Journal::new(dir(&base, &root));
        assert_eq!(j.pending().len(), 1);
        j.clear();
        assert_eq!(j.pending().len(), 1);
        // Adopted (restored) entries go with a clean quit; a flush writes without waiting.
        j.adopt(&b);
        j.clear();
        assert!(j.pending().is_empty() && !dir(&base, &root).exists());
        j.flush(s(9000), &[(a.clone(), 7)], text).unwrap();
        assert_eq!(j.pending().len(), 1);
        j.discard(&a).unwrap();
        let _ = fs::remove_dir_all(&base);
    }
}
