//! What to index for a Gradle project. With a synced model (`.kiln/model.json`): every source set's
//! roots, plus from the AGP dumps Kiln's sync writes to `<module>/build/kiln/` the boot classpath
//! (android.jar of compileSdk), the default variant's generated sources and its class-folder jars
//! (R.jar), plus every library artifact of a `.kiln/deps-*.json` (a sync or `rusty deps` writes it). Gradle is
//! never run from here. Before a sync: `src/<set>/java|kotlin` under the project by convention, and
//! the SDK's android.jar for the highest `compileSdk` the build files name (else the newest
//! platform installed).

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::Options;

fn push(list: &mut Vec<PathBuf>, p: PathBuf) {
    if !list.contains(&p) {
        list.push(p);
    }
}

fn read_json(p: &Path) -> Value {
    fs::read(p).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or(Value::Null)
}

fn abs_paths(v: &Value) -> impl Iterator<Item = PathBuf> + '_ {
    v.as_array().into_iter().flatten().filter_map(|f| f["absolutePath"].as_str().map(PathBuf::from))
}

/// The index options for the project at `root`, and notes on where they came from.
pub fn options(root: &Path) -> (Options, Vec<String>) {
    let mut o = Options::default();
    let mut notes = Vec::new();
    let model = kiln_android::sync::state(root).1;
    let project = kiln_android::project::open(root).ok();
    if let Some(model) = &model {
        notes.push(format!("synced model: {} module(s)", model.modules.len()));
        for m in &model.modules {
            for s in m.all_sources() {
                push(&mut o.roots, s.to_path_buf());
            }
            let dir = project.as_ref().map_or_else(|| root.join(m.path.trim_start_matches(':').replace(':', "/")), |p| p.module_dir(&m.path));
            let dumps = dir.join("build/kiln");
            for jar in abs_paths(&read_json(&dumps.join("BasicAndroidProject.json"))["bootClasspath"]).filter(|j| j.extension().is_some_and(|e| e == "jar")) {
                push(&mut o.jars, jar);
            }
            let android = read_json(&dumps.join("AndroidProject.json"));
            let variant = m.default_variant().map(|v| v.name.clone()).unwrap_or_default();
            if let Some(v) = android["variants"].as_array().into_iter().flatten().find(|v| v["name"] == variant.as_str()) {
                for g in abs_paths(&v["mainArtifact"]["generatedSourceFolders"]).filter(|g| g.is_dir()) {
                    push(&mut o.roots, g);
                }
                for c in abs_paths(&v["mainArtifact"]["classesFolders"]).filter(|c| c.extension().is_some_and(|e| e == "jar") && c.is_file()) {
                    push(&mut o.jars, c);
                }
            }
        }
        let deps: Vec<PathBuf> = fs::read_dir(root.join(".kiln"))
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("deps-")) && p.extension().is_some_and(|e| e == "json"))
            .collect();
        for d in &deps {
            let Ok(d) = serde_json::from_slice::<kiln_android::sync::Deps>(&fs::read(d).unwrap_or_default()) else { continue };
            for lib in d.libraries.values() {
                if let Some(a) = lib.artifact.as_ref().filter(|a| a.is_file()) {
                    push(&mut o.jars, a.clone());
                }
            }
        }
        if deps.is_empty() {
            notes.push("no library jars: sync again (or run `rusty deps`) to record the classpath".into());
        }
    } else {
        notes.push("not synced: sources by convention, android.jar only".into());
        convention_roots(root, 0, &mut o.roots);
    }
    if !o.jars.iter().any(|j| j.ends_with("android.jar")) {
        match android_jar(root) {
            Some(j) => push(&mut o.jars, j),
            None => notes.push("no android.jar found in the SDK".into()),
        }
    }
    (o, notes)
}

/// `src/<set>/java` and `src/<set>/kotlin` folders, at most 4 folders below the root.
fn convention_roots(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for e in rd.flatten().filter(|e| e.file_type().is_ok_and(|t| t.is_dir())) {
        let name = e.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || name == "build" {
            continue;
        }
        if name == "src" {
            for set in fs::read_dir(e.path()).into_iter().flatten().flatten() {
                for lang in ["java", "kotlin"] {
                    let p = set.path().join(lang);
                    if p.is_dir() {
                        push(out, p);
                    }
                }
            }
        } else if depth < 4 {
            convention_roots(&e.path(), depth + 1, out);
        }
    }
}

fn sdk_dir(root: &Path) -> Option<PathBuf> {
    let local = fs::read_to_string(root.join("local.properties")).unwrap_or_default();
    let prop = local.lines().find_map(|l| l.trim().strip_prefix("sdk.dir=")).map(|v| v.replace("\\:", ":"));
    let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join("Library/Android/sdk");
    prop.map(PathBuf::from)
        .into_iter()
        .chain(["ANDROID_HOME", "ANDROID_SDK_ROOT"].iter().filter_map(|k| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from)))
        .chain([home])
        .find(|p| p.join("platforms").is_dir())
}

/// The highest `compileSdk` named as a number in the project's build files.
fn compile_sdk(root: &Path) -> Option<u32> {
    let mut best = None;
    let mut dirs = vec![(root.to_path_buf(), 0)];
    while let Some((d, depth)) = dirs.pop() {
        for e in fs::read_dir(&d).into_iter().flatten().flatten() {
            let p = e.path();
            let name = e.file_name().to_string_lossy().into_owned();
            if p.is_dir() {
                if depth < 3 && !name.starts_with('.') && !matches!(name.as_str(), "build" | "src") {
                    dirs.push((p, depth + 1));
                }
            } else if name.starts_with("build.gradle") {
                let text = fs::read_to_string(&p).unwrap_or_default();
                for l in text.lines() {
                    let l = l.trim();
                    let Some(rest) = l.strip_prefix("compileSdkVersion").or_else(|| l.strip_prefix("compileSdk")) else { continue };
                    let n: String = rest.trim_start_matches([' ', '=', '(']).chars().take_while(char::is_ascii_digit).collect();
                    if let Ok(n) = n.parse::<u32>() {
                        best = best.max(Some(n));
                    }
                }
            }
        }
    }
    best
}

/// The `java.*` and `javax.*` classes Android has (`java.util.Map.Entry`), from the project's
/// android.jar; empty when there is none.
pub fn android_java_classes(root: &Path) -> std::collections::HashSet<String> {
    let names = android_jar(root).and_then(|j| crate::classfile::names(&j).ok()).unwrap_or_default();
    names
        .iter()
        .filter(|n| n.starts_with("java/") || n.starts_with("javax/"))
        .filter_map(|n| n.strip_suffix(".class"))
        .map(|n| n.replace(['/', '$'], "."))
        .collect()
}

fn android_jar(root: &Path) -> Option<PathBuf> {
    let platforms = sdk_dir(root)?.join("platforms");
    if let Some(n) = compile_sdk(root) {
        let j = platforms.join(format!("android-{n}/android.jar"));
        if j.is_file() {
            return Some(j);
        }
    }
    // The newest installed platform with an android.jar ("android-36" before "android-35").
    let mut all: Vec<(u32, PathBuf)> = fs::read_dir(&platforms)
        .ok()?
        .flatten()
        .filter_map(|e| {
            let n = e.file_name().to_string_lossy().strip_prefix("android-")?.split('.').next()?.parse().ok()?;
            let j = e.path().join("android.jar");
            j.is_file().then_some((n, j))
        })
        .collect();
    all.sort();
    all.pop().map(|x| x.1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn convention_and_compile_sdk() {
        let d = std::env::temp_dir().join(format!("kiln-index-proj-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(d.join("app/src/main/kotlin")).unwrap();
        fs::create_dir_all(d.join("app/src/test/java")).unwrap();
        fs::create_dir_all(d.join("app/build/src/main/java")).unwrap();
        fs::write(d.join("settings.gradle.kts"), "").unwrap();
        fs::write(d.join("app/build.gradle.kts"), "android {\n    compileSdk = 35\n}\n").unwrap();
        fs::write(d.join("lib.gradle"), "").unwrap();
        let mut roots = Vec::new();
        convention_roots(&d, 0, &mut roots);
        roots.sort();
        assert_eq!(roots, [d.join("app/src/main/kotlin"), d.join("app/src/test/java")]);
        assert_eq!(compile_sdk(&d), Some(35));
        fs::write(d.join("app/build.gradle"), "android { compileSdkVersion 36 }\n").unwrap();
        // Only line starts count; the Groovy form is on one line here.
        assert_eq!(compile_sdk(&d), Some(35));
        fs::write(d.join("app/build.gradle"), "compileSdkVersion 36\n").unwrap();
        assert_eq!(compile_sdk(&d), Some(36));
        fs::remove_dir_all(&d).unwrap();
    }
}
