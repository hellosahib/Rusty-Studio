//! The static, Gradle-free view of a project: settings and build files read as text.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::bail;

/// The static, Gradle-free view of a project (spec "Open without Gradle").
#[derive(Clone, Debug)]
pub struct Project {
    pub root: PathBuf,
    pub name: String,
    /// Pre-sync hint only: the first module whose build file names the AGP application plugin.
    /// None for convention plugins and the like. Once a sync has produced a model, the model's
    /// application module wins ([`crate::sync::app_module`]).
    pub app_module: Option<String>,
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

/// Fails only for a folder with neither settings.gradle(.kts) nor build.gradle(.kts).
pub fn open(root: &Path) -> anyhow::Result<Project> {
    let read = |p: PathBuf| fs::read_to_string(p).ok();
    let build_file = |dir: &Path| {
        read(dir.join("build.gradle.kts")).or_else(|| read(dir.join("build.gradle")))
    };
    let settings = read(root.join("settings.gradle.kts")).or_else(|| read(root.join("settings.gradle")));
    if settings.is_none() && build_file(root).is_none() {
        bail!(
            "{} isn't a Gradle project: it has no settings.gradle(.kts) or build.gradle(.kts)",
            root.display()
        );
    }
    let settings = settings.unwrap_or_default();
    let name = literal_after(&settings, "rootProject.name").unwrap_or_else(|| {
        root.file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned()
    });
    let mut project = Project {
        root: root.to_path_buf(),
        name,
        app_module: None,
        application_id: None,
    };
    // The pre-sync hint. The root build file counts only in a single-module project: a
    // multi-module root names the plugin with `apply false`.
    let mut modules = includes(&settings);
    if modules.is_empty() {
        modules.push(":".into());
    }
    for module in modules {
        let Some(build) = build_file(&project.module_dir(&module)) else {
            continue;
        };
        if applies_android_app(&build) {
            project.application_id = literal_after(&build, "applicationId")
                .or_else(|| literal_after(&build, "namespace"));
            project.app_module = Some(module);
            break;
        }
    }
    Ok(project)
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
        assert_eq!(p.app_module.as_deref(), Some(":app"));
        assert_eq!(p.application_id.as_deref(), Some("dev.kiln.hello"));
        assert_eq!(p.module_dir(":app"), root.join("app"));
    }

    #[test]
    fn opens_without_a_static_app_module() {
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures");
        // AGP comes from a convention plugin in build-logic: unknown until a sync.
        let p = open(&fixtures.join("convention")).unwrap();
        assert_eq!((p.name.as_str(), p.app_module), ("convention", None));

        let dir = std::env::temp_dir().join(format!("kiln-open-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let e = open(&dir).unwrap_err().to_string();
        assert!(e.contains("isn't a Gradle project"), "{e}");
        // Single module: just a root build file.
        fs::write(
            dir.join("build.gradle"),
            "plugins { id 'com.android.application' }\nandroid { defaultConfig { applicationId 'a.b' } }",
        )
        .unwrap();
        let p = open(&dir).unwrap();
        assert_eq!(p.app_module.as_deref(), Some(":"));
        assert_eq!((p.module_dir(":"), p.application_id.as_deref()), (dir.clone(), Some("a.b")));
        let _ = fs::remove_dir_all(&dir);
    }
}
