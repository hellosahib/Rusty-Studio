//! Android lint: `lint<Variant>` for one module, its `lint-results-<variant>.xml` read into
//! problems (source "lint:<IssueId>").

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use serde::{Deserialize, Serialize};

use crate::build::{self, BuildResult, Line, Problem, Severity};
use crate::xml::{Ev, attr, parse};
use crate::{Ctx, sync};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LintReport {
    pub build: BuildResult,
    pub task: String,
    /// The XML report; read only when the lint task ran in this build.
    pub report: PathBuf,
    pub ran: bool,
    pub problems: Vec<Problem>,
}

/// Run lint for one module and variant (defaults as for builds; syncs first when needed).
pub fn run(
    ctx: &Ctx,
    module: Option<&str>,
    variant: Option<&str>,
    cancel: &AtomicBool,
    on_line: &mut dyn FnMut(&str, &Line),
) -> anyhow::Result<LintReport> {
    sync::ensure(ctx, cancel, on_line)?;
    let model = sync::state(&ctx.project.root).1;
    let (module, variant) = build::module_variant(&ctx.project, model.as_ref(), module, variant)?;
    let task = format!(
        "{}:lint{}",
        module.trim_end_matches(':'),
        build::upper_first(&variant)
    );
    let opts = build::Opts {
        task: Some(task.clone()),
        ..Default::default()
    };
    let result = build::run(ctx, &opts, cancel, on_line)?;
    let ran = result
        .tasks
        .iter()
        .any(|t| t.path == task && t.result != "SKIPPED");
    // ponytail: the conventional build dir, as in testrun.
    let dir = ctx.project.module_dir(&module);
    let report = dir.join(format!("build/reports/lint-results-{variant}.xml"));
    let problems = match fs::read_to_string(&report) {
        Ok(text) if ran => parse_lint(&text, &dir),
        _ => Vec::new(),
    };
    Ok(LintReport {
        build: result,
        task,
        report,
        ran,
        problems,
    })
}

/// `<issues><issue id severity message …><location file line column/>…</issue></issues>`.
/// The first location is the problem's; a relative file is taken from `module_dir`.
pub fn parse_lint(xml: &str, module_dir: &Path) -> Vec<Problem> {
    let mut out = Vec::new();
    let mut cur: Option<(Problem, bool)> = None;
    for ev in parse(xml) {
        match ev {
            Ev::Open("issue", a, closed) => {
                let severity = match attr(&a, "severity") {
                    Some("Fatal" | "Error") => Severity::Error,
                    _ => Severity::Warning,
                };
                let p = Problem {
                    severity,
                    file: None,
                    line: None,
                    col: None,
                    message: attr(&a, "message").unwrap_or_default().to_string(),
                    source: format!("lint:{}", attr(&a, "id").unwrap_or("?")),
                };
                if closed {
                    out.push(p);
                } else {
                    cur = Some((p, false));
                }
            }
            Ev::Open("location", a, _) => {
                if let Some((p, located @ false)) = &mut cur {
                    p.file = attr(&a, "file").map(|f| module_dir.join(f));
                    p.line = attr(&a, "line").and_then(|n| n.parse().ok());
                    p.col = attr(&a, "column").and_then(|n| n.parse().ok());
                    *located = true;
                }
            }
            Ev::Close("issue") => out.extend(cur.take().map(|(p, _)| p)),
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn issues_from_report() {
        let x = fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/lint-results.xml"),
        )
        .unwrap();
        let ps = parse_lint(&x, Path::new("/p/app"));
        assert_eq!(ps.len(), 2);
        let p = &ps[1];
        assert_eq!(
            (p.severity, p.source.as_str()),
            (Severity::Warning, "lint:SetTextI18n")
        );
        assert_eq!(
            p.file.as_deref(),
            Some(Path::new(
                "/p/app/src/main/java/dev/kiln/multi/MainActivity.kt"
            ))
        );
        assert_eq!((p.line, p.col), (Some(12), Some(21)));
        assert_eq!(
            p.message,
            "String literal in `setText` can not be translated. Use Android resources instead."
        );
        assert_eq!(ps[0].source, "lint:MissingApplicationIcon");
    }

    #[test]
    fn severities_and_locations() {
        let x = r#"<?xml version="1.0" encoding="UTF-8"?>
<issues format="6" by="lint 8.13.0">
    <issue id="HardcodedText" severity="Warning" message="Hardcoded string &quot;Greet&quot;, should use `@string` resource" category="Internationalization">
        <location file="src/main/res/layout/a.xml" line="7" column="9"/>
        <location file="src/main/res/layout/b.xml" line="1" column="1"/>
    </issue>
    <issue id="MissingClass" severity="Fatal" message="Class referenced in the manifest was not found">
        <location file="/abs/AndroidManifest.xml" line="12" column="27"/>
    </issue>
    <issue id="Info" severity="Information" message="no location"/>
</issues>"#;
        let ps = parse_lint(x, Path::new("/p/app"));
        assert_eq!(ps.len(), 3);
        assert_eq!(ps[0].severity, Severity::Warning);
        assert_eq!(
            ps[0].message,
            "Hardcoded string \"Greet\", should use `@string` resource"
        );
        assert_eq!(
            ps[0].file.as_deref(),
            Some(Path::new("/p/app/src/main/res/layout/a.xml"))
        );
        assert_eq!(
            (ps[0].line, ps[0].col, ps[0].source.as_str()),
            (Some(7), Some(9), "lint:HardcodedText")
        );
        assert_eq!(ps[1].severity, Severity::Error);
        assert_eq!(
            ps[1].file.as_deref(),
            Some(Path::new("/abs/AndroidManifest.xml"))
        );
        assert_eq!(
            (ps[2].file.as_ref(), ps[2].source.as_str()),
            (None, "lint:Info")
        );
    }
}
