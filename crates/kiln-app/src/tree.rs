//! The project file tree. Directories load when first expanded; chains of single-directory
//! folders show as one row ("src/main").

use std::fs;
use std::path::{Path, PathBuf};

const SKIP: &[&str] = &["build", ".gradle", ".kotlin", ".kiln", ".git", ".idea", ".DS_Store"];

pub struct Node {
    pub name: String,
    pub path: PathBuf,
    pub is_dir: bool,
    pub expanded: bool,
    children: Option<Vec<Node>>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub depth: usize,
    pub name: String,
    pub path: PathBuf,
    pub is_dir: bool,
    pub expanded: bool,
}

impl Node {
    pub fn root(path: &Path) -> Self {
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| path.display().to_string());
        let mut n = Node { name, path: path.to_path_buf(), is_dir: true, expanded: false, children: None };
        n.set_expanded(true);
        n
    }

    fn set_expanded(&mut self, on: bool) {
        self.expanded = on;
        if on && self.children.is_none() {
            self.children = Some(list(&self.path));
        }
    }

    pub fn rows(&self) -> Vec<Row> {
        let mut out = Vec::new();
        self.push_rows(0, &mut out);
        out
    }

    fn push_rows(&self, depth: usize, out: &mut Vec<Row>) {
        out.push(Row { depth, name: self.name.clone(), path: self.path.clone(), is_dir: self.is_dir, expanded: self.expanded });
        if self.expanded {
            for c in self.children.iter().flatten() {
                c.push_rows(depth + 1, out);
            }
        }
    }

    fn find(&mut self, path: &Path) -> Option<&mut Node> {
        if self.path == path {
            return Some(self);
        }
        if !path.starts_with(&self.path) {
            return None;
        }
        self.children.as_mut()?.iter_mut().find_map(|c| c.find(path))
    }

    pub fn toggle(&mut self, path: &Path) {
        if let Some(n) = self.find(path) {
            let on = !n.expanded;
            n.set_expanded(on);
        }
    }

    /// Expand every folder on the way to `file`.
    pub fn reveal(&mut self, file: &Path) {
        if !file.starts_with(&self.path) {
            return;
        }
        if self.is_dir {
            self.set_expanded(true);
        }
        if let Some(c) = self.children.as_mut().and_then(|cs| cs.iter_mut().find(|c| file.starts_with(&c.path))) {
            c.reveal(file);
        }
    }
}

fn list(dir: &Path) -> Vec<Node> {
    let Ok(rd) = fs::read_dir(dir) else { return Vec::new() };
    let mut out: Vec<Node> = rd
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            if SKIP.contains(&name.as_str()) {
                return None;
            }
            let is_dir = e.file_type().ok()?.is_dir();
            let mut node = Node { name, path: e.path(), is_dir, expanded: false, children: None };
            if is_dir {
                compact(&mut node);
            }
            Some(node)
        })
        .collect();
    out.sort_by(|a, b| b.is_dir.cmp(&a.is_dir).then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())));
    out
}

/// Merge a folder whose only entry is a folder into one row.
fn compact(node: &mut Node) {
    loop {
        let Ok(rd) = fs::read_dir(&node.path) else { return };
        let entries: Vec<_> = rd.flatten().filter(|e| !SKIP.contains(&e.file_name().to_string_lossy().as_ref())).take(2).collect();
        match entries.as_slice() {
            [only] if only.file_type().is_ok_and(|t| t.is_dir()) => {
                node.name = format!("{}/{}", node.name, only.file_name().to_string_lossy());
                node.path = only.path();
            }
            _ => return,
        }
    }
}

/// The first Kotlin source under `root/*/src/main`, to open when a project opens.
pub fn first_source(root: &Path) -> Option<PathBuf> {
    fn walk(dir: &Path, depth: usize) -> Option<PathBuf> {
        if depth > 8 {
            return None;
        }
        let mut entries: Vec<_> = fs::read_dir(dir).ok()?.flatten().map(|e| e.path()).collect();
        entries.sort();
        if let Some(kt) = entries.iter().find(|p| p.extension().is_some_and(|e| e == "kt") && p.is_file()) {
            return Some(kt.clone());
        }
        entries.iter().filter(|p| p.is_dir()).find_map(|p| walk(p, depth + 1))
    }
    let mut modules: Vec<_> = fs::read_dir(root).ok()?.flatten().map(|e| e.path().join("src/main")).filter(|p| p.is_dir()).collect();
    modules.sort();
    modules.iter().find_map(|m| walk(m, 0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tree_compacts_skips_and_reveals() {
        let root = std::env::temp_dir().join(format!("kiln-app-tree-{}", std::process::id()));
        let src = root.join("app/src/main/java/dev/kiln");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(root.join("app/build/tmp")).unwrap();
        fs::create_dir_all(root.join(".gradle")).unwrap();
        fs::write(root.join("app/src/main/AndroidManifest.xml"), "").unwrap();
        fs::write(src.join("Main.kt"), "").unwrap();
        fs::write(root.join("settings.gradle.kts"), "").unwrap();
        fs::write(root.join("app/build.gradle.kts"), "").unwrap();

        let mut t = Node::root(&root);
        let names = |t: &Node| t.rows().iter().skip(1).map(|r| format!("{}{}", " ".repeat(r.depth), r.name)).collect::<Vec<_>>();
        assert_eq!(names(&t), [" app", " settings.gradle.kts"]);

        t.toggle(&root.join("app"));
        assert_eq!(names(&t), [" app", "  src/main", "  build.gradle.kts", " settings.gradle.kts"]);

        let file = first_source(&root).unwrap();
        assert_eq!(file, src.join("Main.kt"));
        t.reveal(&file);
        assert_eq!(
            names(&t),
            [" app", "  src/main", "   java/dev/kiln", "    Main.kt", "   AndroidManifest.xml", "  build.gradle.kts", " settings.gradle.kts"]
        );
        fs::remove_dir_all(&root).unwrap();
    }
}
