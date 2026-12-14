//! Project-model commands: sync, model, test, lint, wrapper, plus the module / variant / AAB
//! flags that build and run share.

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use kiln_android::build::{self, OutputKind, Problem, Severity};
use kiln_android::sync::{self, Model, State};
use kiln_android::testrun::{self, Status};
use kiln_android::{Ctx, lint};

use super::{build_line, plural, print_line, secs, short, supervised, take_flag, take_opt};

pub const COMMANDS: [&str; 5] = ["sync", "model", "test", "lint", "wrapper"];

#[derive(Debug, Default, PartialEq)]
pub struct Flags {
    pub module: Option<String>,
    pub variant: Option<String>,
    pub aab: bool,
    pub connected: bool,
    pub gradle_version: Option<String>,
    pub gradle: Option<PathBuf>,
}

pub fn take_flags(a: &mut Vec<String>) -> Result<Flags, String> {
    Ok(Flags {
        module: take_opt(a, "--module")?,
        variant: take_opt(a, "--variant")?,
        aab: take_flag(a, "--aab"),
        connected: take_flag(a, "--connected"),
        gradle_version: take_opt(a, "--gradle-version")?,
        gradle: take_opt(a, "--gradle")?.map(PathBuf::from),
    })
}

/// Reject a flag given to a command it does not apply to.
pub fn check(f: &Flags, cmd: &str) -> Result<(), String> {
    let targets = matches!(cmd, "build" | "run" | "test" | "lint");
    let misplaced = [
        ("--module", f.module.is_some() && !targets),
        ("--variant", f.variant.is_some() && !targets),
        ("--aab", f.aab && cmd != "build"),
        ("--connected", f.connected && cmd != "test"),
        ("--gradle-version", f.gradle_version.is_some() && cmd != "wrapper"),
        ("--gradle", f.gradle.is_some() && cmd != "wrapper"),
    ];
    if let Some((opt, _)) = misplaced.iter().find(|(_, bad)| *bad) {
        return Err(format!("{opt} does not apply to `{cmd}`"));
    }
    if cmd == "wrapper" && f.gradle_version.is_none() {
        return Err("wrapper needs --gradle-version <v>".into());
    }
    Ok(())
}

/// Build options from the flags.
pub fn opts(f: &Flags) -> build::Opts {
    build::Opts {
        module: f.module.clone(),
        variant: f.variant.clone(),
        kind: if f.aab { OutputKind::Aab } else { OutputKind::Apk },
        ..Default::default()
    }
}

pub fn run(cmd: &str, f: &Flags, root: &Path, verbose: bool, cancel: &AtomicBool) -> anyhow::Result<bool> {
    if cmd == "model" {
        // Reads .kiln/model.json and stamps only: never starts a JVM.
        let (state, model) = sync::state(root);
        print_model(&state, model.as_ref(), root);
        return Ok(true);
    }
    supervised(|sup| {
        let ctx = Ctx::open(root, sup.clone())?;
        let on_line = &mut |raw: &str, line: &build::Line| print_line(verbose, raw, line);
        match cmd {
            "sync" => {
                let r = sync::run(&ctx, cancel, on_line)?;
                let status = if r.success { "OK" } else { "FAILED" };
                println!("SYNC {status} in {} · log {}", secs(r.duration_ms), r.log.display());
                print_problems(&r.problems);
                let (state, model) = sync::state(root);
                print_model(&state, model.as_ref(), root);
                Ok(r.success)
            }
            "test" => {
                let r = testrun::run(&ctx, f.module.as_deref(), f.variant.as_deref(), f.connected, cancel, on_line)?;
                println!("{}", build_line(&r.build, None, root));
                for c in r.suites.iter().flat_map(|s| &s.cases) {
                    if matches!(c.status, Status::Failed | Status::Error) {
                        println!("{:?}: {}.{}: {}", c.status, c.class, c.name, c.message.as_deref().unwrap_or(""));
                        for l in c.stack.as_deref().unwrap_or("").lines().take(8) {
                            println!("    {l}");
                        }
                    }
                }
                let failed = r.count(Status::Failed) + r.count(Status::Error);
                if !r.ran {
                    println!("TESTS {} did not run", r.task);
                } else {
                    println!(
                        "TESTS {} · {} passed · {} failed · {} skipped",
                        r.task,
                        r.count(Status::Passed),
                        failed,
                        r.count(Status::Skipped)
                    );
                }
                Ok(r.build.success && r.ran && failed == 0)
            }
            "lint" => {
                let r = lint::run(&ctx, f.module.as_deref(), f.variant.as_deref(), cancel, on_line)?;
                println!("{}", build_line(&r.build, None, root));
                for p in &r.problems {
                    println!("{}", problem_line(p, root));
                }
                let errors = r.problems.iter().filter(|p| p.severity == Severity::Error).count();
                if r.ran {
                    println!(
                        "LINT {} · {} · {} · report {}",
                        r.task,
                        plural(errors, "error"),
                        plural(r.problems.len() - errors, "warning"),
                        short(&r.report, root)
                    );
                } else {
                    println!("LINT {} did not run", r.task);
                }
                Ok(r.build.success && r.ran)
            }
            "wrapper" => {
                let v = f.gradle_version.as_deref().unwrap_or_default();
                let ok = build::wrapper(&ctx, v, f.gradle.as_deref(), cancel, on_line)?;
                println!("wrapper: {}", if ok { "gradlew written" } else { "failed (run with -v for Gradle's output)" });
                Ok(ok)
            }
            _ => anyhow::bail!("unknown command {cmd}"),
        }
    })
}

fn print_problems(ps: &[Problem]) {
    for p in ps {
        println!("{}", p.message);
    }
}

/// `w: app/src/main/res/layout/a.xml:7:9: msg [HardcodedText]`
fn problem_line(p: &Problem, root: &Path) -> String {
    let mut at = p.file.as_ref().map_or(String::new(), |f| short(f, root));
    for n in [p.line, p.col].into_iter().flatten() {
        at.push_str(&format!(":{n}"));
    }
    let sev = if p.severity == Severity::Error { "e" } else { "w" };
    let id = p.source.strip_prefix("lint:").unwrap_or(&p.source);
    if at.is_empty() { format!("{sev}: {} [{id}]", p.message) } else { format!("{sev}: {at}: {} [{id}]", p.message) }
}

/// Variants list the source directories they compile that exist on disk, lowest priority first.
fn print_model(state: &State, model: Option<&Model>, root: &Path) {
    let s = match state {
        State::NeverSynced => "never synced (run `kiln sync`)".to_string(),
        State::Synced => "synced".into(),
        State::Stale => "stale: a build file changed since the last sync".into(),
        State::Failed(e) => format!("failed, last good model kept: {e}"),
    };
    println!("state: {s}");
    let Some(m) = model else { return };
    if let Some(agp) = &m.agp {
        println!("AGP {agp}");
    }
    for module in &m.modules {
        println!("{}  {}  {}", module.path, module.kind, module.namespace.as_deref().unwrap_or("-"));
        for v in &module.variants {
            let mut line = format!("  {:<14}", v.name);
            if let Some(id) = &v.application_id {
                line.push_str(&format!(" {id}"));
            }
            if let Some(n) = v.min_sdk {
                line.push_str(&format!("  minSdk {n}"));
            }
            line.push_str(&format!("  {}", v.assemble_task));
            if let Some(b) = &v.bundle_task {
                line.push_str(&format!(" {b}"));
            }
            if v.debuggable {
                line.push_str("  debuggable");
            }
            if v.apk_listing.is_some() && !v.signed {
                line.push_str("  unsigned");
            }
            println!("{line}");
            let dirs: Vec<_> = module.variant_sources(v).into_iter().filter(|d| d.is_dir()).map(|d| short(d, root)).collect();
            if !dirs.is_empty() {
                println!("      sources: {}", dirs.join(", "));
            }
        }
    }
    for e in &m.errors {
        println!("error: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flags(s: &str) -> Flags {
        take_flags(&mut s.split_whitespace().map(String::from).collect()).unwrap()
    }

    #[test]
    fn flags_and_checks() {
        let f = flags("--module :app --variant freeDebug --aab");
        assert_eq!((f.module.as_deref(), f.variant.as_deref(), f.aab), (Some(":app"), Some("freeDebug"), true));
        let o = opts(&f);
        assert_eq!((o.kind, o.task), (OutputKind::Aab, None));
        assert!(check(&f, "build").is_ok());
        assert!(check(&f, "run").is_err()); // --aab
        assert!(check(&flags("--connected"), "test").is_ok());
        assert!(check(&flags("--connected"), "lint").is_err());
        assert!(check(&flags("--module :a"), "sync").is_err());
        assert!(check(&flags(""), "wrapper").is_err());
        assert!(check(&flags("--gradle-version 9.0.0 --gradle /g"), "wrapper").is_ok());
        assert!(check(&flags("--gradle-version 9.0.0"), "build").is_err());
    }

    #[test]
    fn lint_problem_line() {
        let p = Problem {
            severity: Severity::Warning,
            file: Some("/p/app/src/a.xml".into()),
            line: Some(7),
            col: Some(9),
            message: "Hardcoded".into(),
            source: "lint:HardcodedText".into(),
        };
        assert_eq!(problem_line(&p, Path::new("/p")), "w: app/src/a.xml:7:9: Hardcoded [HardcodedText]");
    }
}
