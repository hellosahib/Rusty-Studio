//! The static, Gradle-free view of a project: settings and build files read as text.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};

/// The static, Gradle-free view of a project (spec "Open without Gradle").
#[derive(Clone, Debug)]
pub struct Project {
    pub root: PathBuf,
    pub name: String,
    /// Gradle path of the application module, e.g. ":app".
    pub app_module: String,
    /// From a literal applicationId / namespace; None when it is not a literal.
    pub application_id: Option<String>,
}

impl Project {
    /// The directory of a Gradle path such as ":app" or ":feature:home".
    pub fn module_dir(&self, module: &str) -> PathBuf {
        module
            .split(':')
            .filter(|s| !s.is_empty())
            .fold(self.root.clone(), |p, s| p.join(s))
    }
}

pub fn open(root: &Path) -> anyhow::Result<Project> {
    let read = |p: PathBuf| fs::read_to_string(p).ok();
    let settings = read(root.join("settings.gradle.kts"))
        .or_else(|| read(root.join("settings.gradle")))
        .with_context(|| format!("{} has no settings.gradle(.kts)", root.display()))?;
    let name = literal_after(&settings, "rootProject.name").unwrap_or_else(|| {
        root.file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned()
    });
    let mut project = Project {
        root: root.to_path_buf(),
        name,
        app_module: String::new(),
        application_id: None,
    };
    for module in includes(&settings) {
        let dir = project.module_dir(&module);
        let Some(build) =
            read(dir.join("build.gradle.kts")).or_else(|| read(dir.join("build.gradle")))
        else {
            continue;
        };
        if applies_android_app(&build) {
            project.application_id = literal_after(&build, "applicationId")
                .or_else(|| literal_after(&build, "namespace"));
            project.app_module = module;
            return Ok(project);
        }
    }
    bail!(
        "no module in {} applies com.android.application",
        root.display()
    )
}

/// Module paths from literal `include(":a", ":b")` / `include ':a'` calls, normalised to ":a".
fn includes(settings: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in settings.lines() {
        let Some(rest) = line.trim_start().strip_prefix("include") else {
            continue;
        };
        if !rest.starts_with(['(', ' ', '\t']) {
            continue; // includeBuild(...)
        }
        let mut parts = rest.split(['"', '\'']);
        parts.next();
        for (i, s) in parts.enumerate() {
            if i % 2 == 0 && !s.is_empty() && !s.contains('$') {
                out.push(if s.starts_with(':') {
                    s.to_string()
                } else {
                    format!(":{s}")
                });
            }
        }
    }
    out
}

fn applies_android_app(build: &str) -> bool {
    // A plugin id, or a version-catalog alias such as libs.plugins.android.application.
    build.contains("com.android.application") || build.contains("plugins.android.application")
}

/// The first `key = "literal"` / `key "literal"` / `key 'literal'`, where key is a whole word.
/// An interpolated string is not a literal.
pub(crate) fn literal_after(text: &str, key: &str) -> Option<String> {
    let ident = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '.';
    for (at, _) in text.match_indices(key) {
        if text[..at].chars().next_back().is_some_and(ident) {
            continue;
        }
        let rest = &text[at + key.len()..];
        if rest.starts_with(ident) {
            continue; // applicationIdSuffix
        }
        let rest = rest.trim_start();
        let rest = rest.strip_prefix('=').unwrap_or(rest).trim_start();
        let Some(q) = rest.chars().next().filter(|c| *c == '"' || *c == '\'') else {
            continue;
        };
        let body = &rest[1..];
        let value = &body[..body.find(q)?];
        if !value.contains('$') {
            return Some(value.to_string());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_scan() {
        let s = "pluginManagement { }\nrootProject.name = \"hello\"\ninclude(\":app\")\ninclude ':lib', 'core'\nincludeBuild(\"build-logic\")\n";
        assert_eq!(includes(s), [":app", ":lib", ":core"]);
        assert_eq!(literal_after(s, "rootProject.name").unwrap(), "hello");
        assert_eq!(includes("include(\":a\", \":b:c\")"), [":a", ":b:c"]);
    }

    #[test]
    fn literals() {
        let b = "defaultConfig { applicationIdSuffix = \".x\"; applicationId = \"dev.kiln.hello\"; minSdk = 26 }";
        assert_eq!(literal_after(b, "applicationId").unwrap(), "dev.kiln.hello");
        assert_eq!(
            literal_after("applicationId 'a.b'", "applicationId").unwrap(),
            "a.b"
        );
        assert_eq!(
            literal_after("applicationId = \"${base}.x\"", "applicationId"),
            None
        );
        assert_eq!(
            literal_after("applicationId = computeId()", "applicationId"),
            None
        );
        assert_eq!(
            literal_after("myapplicationId = \"no\"", "applicationId"),
            None
        );
    }

    #[test]
    fn opens_fixture() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/hello");
        let p = open(&root).unwrap();
        assert_eq!(p.name, "hello");
        assert_eq!(p.app_module, ":app");
        assert_eq!(p.application_id.as_deref(), Some("dev.kiln.hello"));
        assert_eq!(p.module_dir(":app"), root.join("app"));
    }
}
