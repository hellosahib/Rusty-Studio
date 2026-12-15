//! `rusty debug --port <p> --break File.kt:LINE [--step over|into|out] [--timeout <s>]`:
//! attach over a forwarded JDWP port, stop at a line, print the thread, its frames and locals,
//! then resume and detach. `File.kt` may also be a path; a bare name is looked up under the
//! project for its `package` line.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use kiln_debug::{BpState, Event, Session, StepKind, Where};

struct Opts {
    port: u16,
    at: Where,
    line: i32,
    step: Option<StepKind>,
    timeout: Duration,
}

fn parse(a: &[String]) -> Result<Opts> {
    let (mut port, mut brk, mut step, mut timeout) = (None, None, None, Duration::from_secs(60));
    let mut it = a.iter();
    while let Some(k) = it.next() {
        let v = it.next().with_context(|| format!("{k} needs a value"))?;
        match k.as_str() {
            "--port" => port = Some(v.parse::<u16>().with_context(|| format!("--port: `{v}`"))?),
            "--break" => brk = Some(v.clone()),
            "--step" => {
                step = Some(match v.as_str() {
                    "over" => StepKind::Over,
                    "into" => StepKind::Into,
                    "out" => StepKind::Out,
                    _ => bail!("--step wants over, into or out"),
                })
            }
            "--timeout" => match v.parse::<f64>() {
                Ok(s) if s > 0.0 && s.is_finite() => timeout = Duration::from_secs_f64(s),
                _ => bail!("--timeout wants seconds, got `{v}`"),
            },
            _ => bail!("unknown option {k}"),
        }
    }
    let brk = brk.context("--break is required")?;
    let (target, line) = brk.rsplit_once(':').with_context(|| format!("--break wants <file or class>:<line>, got `{brk}`"))?;
    let line = line.parse().with_context(|| format!("--break line `{line}`"))?;
    let at = if target.ends_with(".kt") || target.ends_with(".java") {
        Where::File { name: target.into(), package: None }
    } else {
        Where::Class(target.into())
    };
    Ok(Opts { port: port.context("--port is required")?, at, line, step, timeout })
}

/// Turns `Where::File`'s name (a bare file name or a path) into the file name plus the package
/// its source declares. A bare name is searched for under `root`.
fn resolve(at: Where, root: &Path) -> Result<Where> {
    let Where::File { name, .. } = at else { return Ok(at) };
    let file = Path::new(&name).file_name().map_or(name.clone(), |f| f.to_string_lossy().into_owned());
    // Every source set's roots (main, flavours, build types) from the synced model, else the tree.
    let roots = kiln_android::sync::load(root).and_then(|s| s.model).map(|m| m.modules.iter().flat_map(|m| m.all_sources().map(Path::to_path_buf)).collect::<Vec<_>>());
    let paths = if name.contains('/') {
        vec![PathBuf::from(&name)]
    } else {
        let mut found = Vec::new();
        for dir in roots.clone().unwrap_or_else(|| vec![root.to_path_buf()]) {
            find_files(&root.join(dir), &file, &mut found);
        }
        found
    };
    let packages: BTreeSet<String> =
        paths.iter().filter_map(|p| std::fs::read_to_string(p).ok()).map(|src| kiln_debug::package_of(&src)).collect();
    let package = match packages.len() {
        0 => {
            let place = if roots.is_some() { "in the synced source roots" } else { "under the project" };
            println!("note: {name} not found {place} ({}); matching loaded classes by file name", root.display());
            None
        }
        1 => packages.into_iter().next(),
        _ => bail!("{file} is in several packages ({}); pass its path", packages.into_iter().collect::<Vec<_>>().join(", ")),
    };
    Ok(Where::File { name: file, package })
}

fn find_files(dir: &Path, name: &str, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let n = e.file_name();
        let n = n.to_string_lossy();
        let Ok(t) = e.file_type() else { continue };
        if t.is_dir() && !n.starts_with('.') && n != "build" && n != "node_modules" {
            find_files(&e.path(), name, out);
        } else if t.is_file() && n == name {
            out.push(e.path());
        }
    }
}

pub fn run(args: &[String], root: &Path) -> Result<bool> {
    let mut o = parse(args)?;
    o.at = resolve(o.at, root)?;
    let mut s = Session::attach(o.port)?;
    let (desc, vm) = s.version()?;
    println!("attached: {vm} ({})", desc.lines().next().unwrap_or_default());
    let bp = s.set_breakpoint(&o.at, o.line)?;
    let (label, what) = match &o.at {
        Where::File { name, package } => {
            let pkg = package.as_ref().map_or(String::new(), |p| format!(" (package {})", if p.is_empty() { "<default>" } else { p }));
            (format!("{name}:{}{pkg}", o.line), name.clone())
        }
        Where::Class(c) => (format!("{c}:{}", o.line), c.clone()),
    };
    let status = match bp.state {
        BpState::Pending if matches!(o.at, Where::File { .. }) => format!("pending: no loaded class compiled from {what} yet"),
        BpState::Pending => format!("pending: {what} not loaded yet"),
        BpState::NoCode { nearest } => {
            let near = nearest.map_or(String::new(), |n| format!(" (nearest: {n})"));
            format!("no code on line {} of {what}{near}", o.line)
        }
        BpState::Set { locations } => format!("{locations} location(s)"),
    };
    println!("breakpoint {label}: {status}");
    if matches!(bp.state, BpState::NoCode { .. }) {
        s.detach()?;
        return Ok(false);
    }
    s.resume()?;
    let Some(thread) = wait(&mut s, o.timeout, true)? else {
        println!("no hit within {:.0} s", o.timeout.as_secs_f64());
        return Ok(false);
    };
    let name = s.threads()?.into_iter().find(|t| t.id == thread).map_or("?".into(), |t| t.name);
    println!("thread: {name}");
    print_stop(&mut s, thread)?;
    if let Some(kind) = o.step {
        s.step(thread, kind)?;
        if wait(&mut s, o.timeout, false)?.is_none() {
            println!("step did not finish within {:.0} s", o.timeout.as_secs_f64());
            return Ok(false);
        }
        print_stop(&mut s, thread)?;
    }
    s.resume()?;
    s.detach()?;
    println!("resumed and detached");
    Ok(true)
}

/// Waits for a breakpoint hit (or a finished step) and returns its thread.
fn wait(s: &mut Session, timeout: Duration, breakpoint: bool) -> Result<Option<u64>> {
    loop {
        match s.next_event(Some(timeout))? {
            None => return Ok(None),
            Some(Event::VmDeath) => bail!("the VM went away"),
            Some(Event::BreakpointHit { thread, file, line, .. }) if breakpoint => {
                println!("hit: {file}:{line}");
                return Ok(Some(thread));
            }
            Some(Event::StepDone { thread, file, line, .. }) if !breakpoint => {
                println!("step: {file}:{line}");
                return Ok(Some(thread));
            }
            Some(_) => {}
        }
    }
}

fn print_stop(s: &mut Session, thread: u64) -> Result<()> {
    let frames = s.frames(thread)?;
    println!("frames:");
    for (i, f) in frames.iter().enumerate() {
        let at = if f.line < 0 { f.file.clone() } else { format!("{}:{}", f.file, f.line) };
        println!("  #{i:<2} {}.{} ({at})", f.class, f.method);
    }
    if let Some(top) = frames.first() {
        println!("locals:");
        for l in s.locals(top)? {
            println!("  {} = {}", l.name, l.text);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(s: &str) -> Vec<String> {
        s.split_whitespace().map(String::from).collect()
    }

    #[test]
    fn parses() {
        let o = parse(&args("--port 8700 --break MainActivity.kt:10 --step over")).unwrap();
        let file = Where::File { name: "MainActivity.kt".into(), package: None };
        assert_eq!((o.port, o.at, o.line, o.step), (8700, file, 10, Some(StepKind::Over)));
        let o = parse(&args("--break dev.kiln.Foo:3 --port 1")).unwrap();
        assert_eq!(o.at, Where::Class("dev.kiln.Foo".into()));
        assert!(parse(&args("--port 1")).is_err());
        assert!(parse(&args("--port 1 --break Foo.kt")).is_err());
        assert!(parse(&args("--port 1 --break Foo.kt:1 --step sideways")).is_err());
        assert!(parse(&args("--port")).is_err());
    }

    #[test]
    fn resolves_package_from_project() {
        let root = std::env::temp_dir().join(format!("kiln-debug-resolve-{}", std::process::id()));
        let src = root.join("app/src/main/java/a/b");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(root.join("app/build/x")).unwrap();
        std::fs::write(src.join("Main.kt"), "// hi\npackage a.b\nclass Main\n").unwrap();
        std::fs::write(root.join("app/build/x/Main.kt"), "package generated\n").unwrap();
        let file = |n: &str| Where::File { name: n.into(), package: None };
        let got = resolve(file("Main.kt"), &root).unwrap();
        assert_eq!(got, Where::File { name: "Main.kt".into(), package: Some("a.b".into()) });
        let path = src.join("Main.kt").to_string_lossy().into_owned();
        assert_eq!(resolve(file(&path), &root).unwrap(), got);
        assert_eq!(resolve(file("Gone.kt"), &root).unwrap(), file("Gone.kt"));
        std::fs::create_dir_all(root.join("lib/a/c")).unwrap();
        std::fs::write(root.join("lib/a/c/Main.kt"), "package a.c\n").unwrap();
        assert!(resolve(file("Main.kt"), &root).is_err());

        // With a synced model only its source roots count, so lib/ no longer makes it ambiguous.
        let model = format!(
            r#"{{"model":{{"agp":null,"errors":[],"modules":[{{"path":":app","kind":"APPLICATION","namespace":null,
            "variants":[],"sources":[{:?}],"res":[],"manifest":null}}]}},"files":[],"failed":null}}"#,
            root.join("app/src/main/java")
        );
        std::fs::create_dir_all(root.join(".kiln")).unwrap();
        std::fs::write(root.join(".kiln/model.json"), model).unwrap();
        assert!(kiln_android::sync::load(&root).and_then(|s| s.model).is_some());
        assert_eq!(resolve(file("Main.kt"), &root).unwrap(), got);
        std::fs::remove_dir_all(&root).unwrap();
    }
}
