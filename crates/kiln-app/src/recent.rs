//! Recent projects: `~/Library/Application Support/Kiln/recent.json`, a JSON array of absolute
//! paths, most recent first, at most [`MAX`]. Written on every successful open.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

pub const MAX: usize = 10;

pub fn path() -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join("Library/Application Support/Kiln/recent.json")
}

/// A missing or unreadable file is an empty list.
pub fn load(file: &Path) -> Vec<PathBuf> {
    fs::read(file).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

/// Move `root` to the front.
pub fn push(file: &Path, root: &Path) -> io::Result<()> {
    let mut list = load(file);
    list.retain(|p| p != root);
    list.insert(0, root.to_path_buf());
    list.truncate(MAX);
    save(file, &list)
}

pub fn remove(file: &Path, root: &Path) -> io::Result<()> {
    let mut list = load(file);
    list.retain(|p| p != root);
    save(file, &list)
}

fn save(file: &Path, list: &[PathBuf]) -> io::Result<()> {
    if let Some(dir) = file.parent() {
        fs::create_dir_all(dir)?;
    }
    // Temp file + rename: the app and a second instance never see half a file.
    let tmp = file.with_extension("json.tmp");
    fs::write(&tmp, serde_json::to_vec_pretty(list)?)?;
    fs::rename(tmp, file)
}

/// `--recent`: one line per project, `missing` for folders that are gone.
pub fn print(file: &Path) {
    for p in load(file) {
        println!("{}{}", p.display(), if p.is_dir() { "" } else { "  (missing)" });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cap_order_missing() {
        let dir = std::env::temp_dir().join(format!("kiln-recent-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let file = dir.join("Kiln/recent.json");
        assert!(load(&file).is_empty());
        for i in 0..12 {
            push(&file, &dir.join(format!("p{i}"))).unwrap();
        }
        let list = load(&file);
        assert_eq!(list.len(), MAX);
        assert_eq!((list[0].clone(), list[9].clone()), (dir.join("p11"), dir.join("p2")));
        // Reopening moves it to the front without a duplicate.
        push(&file, &dir.join("p5")).unwrap();
        let list = load(&file);
        assert_eq!((list.len(), list[0].clone(), list[1].clone()), (MAX, dir.join("p5"), dir.join("p11")));
        // Missing folders stay listed (greyed in the UI) until removed.
        fs::create_dir_all(dir.join("p11")).unwrap();
        assert!(list[1].is_dir() && !list[0].is_dir());
        remove(&file, &dir.join("p5")).unwrap();
        assert_eq!(load(&file)[0], dir.join("p11"));
        fs::write(&file, "not json").unwrap();
        assert!(load(&file).is_empty());
        let _ = fs::remove_dir_all(&dir);
    }
}
