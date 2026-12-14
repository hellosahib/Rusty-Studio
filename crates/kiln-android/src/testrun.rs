//! Unit tests (`test<Variant>UnitTest`) and instrumented tests (`connected<Variant>AndroidTest`)
//! for one module, with results read from the JUnit XML Gradle writes.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use serde::{Deserialize, Serialize};

use crate::build::{self, BuildResult, Line};
use crate::xml::{Ev, attr, parse};
use crate::{Ctx, sync};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Status {
    Passed,
    Failed,
    Error,
    Skipped,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Case {
    pub class: String,
    pub name: String,
    pub time_s: f64,
    pub status: Status,
    /// The failure's message attribute.
    pub message: Option<String>,
    /// The failure's body: the stack trace.
    pub stack: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Suite {
    pub name: String,
    pub cases: Vec<Case>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TestReport {
    pub build: BuildResult,
    /// ":core:testDebugUnitTest".
    pub task: String,
    /// False when the test task never ran (say, compilation failed): no results are read then,
    /// so stale XML from an earlier run is never reported.
    pub ran: bool,
    pub suites: Vec<Suite>,
}

impl TestReport {
    pub fn count(&self, s: Status) -> usize {
        self.suites
            .iter()
            .flat_map(|x| &x.cases)
            .filter(|c| c.status == s)
            .count()
    }
}

/// Run one module's tests. Module and variant default as for builds; the model is synced first
/// when it is never-synced or stale, so the default variant is a real one.
pub fn run(
    ctx: &Ctx,
    module: Option<&str>,
    variant: Option<&str>,
    connected: bool,
    cancel: &AtomicBool,
    on_line: &mut dyn FnMut(&str, &Line),
) -> anyhow::Result<TestReport> {
    sync::ensure(ctx, cancel, on_line)?;
    let model = sync::state(&ctx.project.root).1;
    let (module, variant) = build::module_variant(&ctx.project, model.as_ref(), module, variant)?;
    let v = build::upper_first(&variant);
    let name = if connected {
        format!("connected{v}AndroidTest")
    } else {
        format!("test{v}UnitTest")
    };
    let task = format!("{}:{name}", module.trim_end_matches(':'));
    let opts = build::Opts {
        task: Some(task.clone()),
        ..Default::default()
    };
    let result = build::run(ctx, &opts, cancel, on_line)?;
    let ran = result
        .tasks
        .iter()
        .any(|t| t.path == task && t.result != "SKIPPED");
    // ponytail: the conventional build dir; a module with a custom buildDir needs the model's
    // BasicAndroidProject.buildFolder.
    let build_dir = ctx.project.module_dir(&module).join("build");
    let dir = if connected {
        build_dir.join("outputs/androidTest-results/connected")
    } else {
        build_dir.join("test-results").join(&name)
    };
    let mut suites = Vec::new();
    if ran {
        for f in xml_files(&dir) {
            if let Ok(text) = fs::read_to_string(&f) {
                suites.extend(parse_junit(&text));
            }
        }
    }
    Ok(TestReport {
        build: result,
        task,
        ran,
        suites,
    })
}

/// Every `TEST-*.xml` under `dir`, sorted.
fn xml_files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut dirs = vec![dir.to_path_buf()];
    while let Some(d) = dirs.pop() {
        for e in fs::read_dir(&d).into_iter().flatten().flatten() {
            let p = e.path();
            let name = e.file_name().to_string_lossy().into_owned();
            if p.is_dir() {
                dirs.push(p);
            } else if name.starts_with("TEST-") && name.ends_with(".xml") {
                out.push(p);
            }
        }
    }
    out.sort();
    out
}

/// `<testsuite name=…><testcase name classname time>[<failure message type>stack</failure>
/// | <error …> | <skipped/>]</testcase>…</testsuite>`, also wrapped in `<testsuites>`.
pub fn parse_junit(xml: &str) -> Vec<Suite> {
    let mut suites: Vec<Suite> = Vec::new();
    let mut case: Option<Case> = None;
    let mut in_failure = false;
    for ev in parse(xml) {
        match ev {
            Ev::Open("testsuite", a, _) => suites.push(Suite {
                name: attr(&a, "name").unwrap_or_default().to_string(),
                cases: Vec::new(),
            }),
            Ev::Open("testcase", a, closed) => {
                let c = Case {
                    class: attr(&a, "classname").unwrap_or_default().to_string(),
                    name: attr(&a, "name").unwrap_or_default().to_string(),
                    time_s: attr(&a, "time").and_then(|t| t.parse().ok()).unwrap_or(0.0),
                    status: Status::Passed,
                    message: None,
                    stack: None,
                };
                if closed {
                    push(&mut suites, c);
                } else {
                    case = Some(c);
                }
            }
            Ev::Open(tag @ ("failure" | "error" | "skipped"), a, closed) => {
                if let Some(c) = &mut case {
                    c.status = match tag {
                        "failure" => Status::Failed,
                        "error" => Status::Error,
                        _ => Status::Skipped,
                    };
                    c.message = attr(&a, "message").map(String::from);
                    in_failure = !closed && tag != "skipped";
                }
            }
            Ev::Text(t) if in_failure => {
                if let Some(c) = &mut case {
                    c.stack.get_or_insert_with(String::new).push_str(&t);
                }
            }
            Ev::Close("failure" | "error") => in_failure = false,
            Ev::Close("testcase") => {
                if let Some(mut c) = case.take() {
                    c.stack = c.stack.map(|s| s.trim().to_string());
                    push(&mut suites, c);
                }
            }
            _ => {}
        }
    }
    suites
}

fn push(suites: &mut Vec<Suite>, c: Case) {
    if suites.is_empty() {
        suites.push(Suite {
            name: String::new(),
            cases: Vec::new(),
        });
    }
    suites.last_mut().unwrap().cases.push(c);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn data(name: &str) -> String {
        fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/data")
                .join(name),
        )
        .unwrap()
    }

    #[test]
    fn passing_suite() {
        let s = parse_junit(&data("TEST-pass.xml"));
        assert_eq!(s.len(), 1);
        assert_eq!(s[0].name, "dev.kiln.core.GreeterTest");
        assert_eq!(s[0].cases.len(), 1);
        let c = &s[0].cases[0];
        assert_eq!(
            (c.class.as_str(), c.name.as_str(), c.status),
            ("dev.kiln.core.GreeterTest", "greets", Status::Passed)
        );
        assert_eq!((c.message.as_ref(), c.stack.as_ref()), (None, None));
    }

    #[test]
    fn failing_suite() {
        let s = parse_junit(&data("TEST-fail.xml"));
        let c = &s[0].cases[0];
        assert_eq!(c.status, Status::Failed);
        assert!(
            c.message
                .as_deref()
                .unwrap()
                .contains("expected:<Hello, [nope]> but was:<Hello, [tap]>"),
            "{c:?}"
        );
        let stack = c.stack.as_deref().unwrap();
        assert!(stack.starts_with("org.junit.ComparisonFailure"), "{stack}");
        assert!(
            stack.contains("dev.kiln.core.GreeterTest.greets(GreeterTest.java:10)"),
            "{stack}"
        );
    }

    #[test]
    fn error_skip_and_wrapper() {
        let x = r#"<testsuites><testsuite name="S" tests="3">
            <testcase name="a" classname="C" time="0.5"><error message="boom &amp; bust" type="E">E: boom
	at C.a(C.java:1)</error></testcase>
            <testcase name="b" classname="C" time="0"><skipped/></testcase>
            <testcase name="c" classname="C" time="0.25"/>
            <system-out><![CDATA[noise]]></system-out></testsuite></testsuites>"#;
        let s = parse_junit(x);
        let st: Vec<_> = s[0].cases.iter().map(|c| c.status).collect();
        assert_eq!(st, [Status::Error, Status::Skipped, Status::Passed]);
        assert_eq!(s[0].cases[0].message.as_deref(), Some("boom & bust"));
        assert_eq!(
            s[0].cases[0].stack.as_deref(),
            Some("E: boom\n\tat C.a(C.java:1)")
        );
        assert_eq!(s[0].cases[0].time_s, 0.5);
        assert_eq!(s[0].cases[1].stack, None);
    }
}
