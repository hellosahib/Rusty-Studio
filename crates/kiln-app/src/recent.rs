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

pub fn home() -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
}

/// `p` for a narrow row or a menu: the home folder as `~`, and at most `max` chars, the middle
/// given up for an ellipsis (both ends name the project best).
pub fn short(p: &Path, home: &Path, max: usize) -> String {
    let s = match p.strip_prefix(home) {
        Ok(rest) if !home.as_os_str().is_empty() && rest.as_os_str().is_empty() => "~".to_string(),
        Ok(rest) if !home.as_os_str().is_empty() => format!("~/{}", rest.display()),
        _ => p.display().to_string(),
    };
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= max || max < 3 {
        return s;
    }
    let head = (max - 1) / 2;
    let tail = max - 1 - head;
    format!("{}…{}", chars[..head].iter().collect::<String>(), chars[chars.len() - tail..].iter().collect::<String>())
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
    fn short_paths() {
        let home = Path::new("/Users/me");
        assert_eq!(short(Path::new("/Users/me/AndroidStudioProjects/Hello"), home, 40), "~/AndroidStudioProjects/Hello");
        assert_eq!(short(Path::new("/Users/me"), home, 40), "~");
        assert_eq!(short(Path::new("/Users/meg/x"), home, 40), "/Users/meg/x", "a sibling of home isn't under it");
        assert_eq!(short(Path::new("/opt/p"), Path::new(""), 40), "/opt/p");
        let long = short(Path::new("/Users/me/work/clients/a-very-long-client-name/android/MyApplication"), home, 30);
        assert_eq!(long, "~/work/clients…d/MyApplication");
        assert_eq!(long.chars().count(), 30);
        assert_eq!(short(Path::new("/Users/me/ééééééééééé"), home, 8), "~/é…éééé", "cut on chars, not bytes");
    }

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
