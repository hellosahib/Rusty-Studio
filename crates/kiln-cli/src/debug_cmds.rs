//! `kiln debug --port <p> --break File.kt:LINE [--step over|into|out] [--timeout <s>]`:
//! attach over a forwarded JDWP port, stop at a line, print the thread, its frames and locals,
//! then resume and detach.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use kiln_debug::{Event, Session, StepKind, Where};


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
    let at = if target.ends_with(".kt") || target.ends_with(".java") { Where::File(target.into()) } else { Where::Class(target.into()) };
    Ok(Opts { port: port.context("--port is required")?, at, line, step, timeout })
}

pub fn run(args: &[String]) -> Result<bool> {
    let o = parse(args)?;
    let mut s = Session::attach(o.port)?;
    let (desc, vm) = s.version()?;
    println!("attached: {vm} ({})", desc.lines().next().unwrap_or_default());
    let n = s.set_breakpoint(&o.at, o.line)?;
    let place = match &o.at {
        Where::File(f) | Where::Class(f) => format!("{f}:{}", o.line),
    };
    println!("breakpoint {place}: {n} location(s) now{}", if n == 0 { ", deferred until the class loads" } else { "" });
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
        assert_eq!((o.port, o.at, o.line, o.step), (8700, Where::File("MainActivity.kt".into()), 10, Some(StepKind::Over)));
        let o = parse(&args("--break dev.kiln.Foo:3 --port 1")).unwrap();
        assert_eq!(o.at, Where::Class("dev.kiln.Foo".into()));
        assert!(parse(&args("--port 1")).is_err());
        assert!(parse(&args("--port 1 --break Foo.kt")).is_err());
        assert!(parse(&args("--port 1 --break Foo.kt:1 --step sideways")).is_err());
        assert!(parse(&args("--port")).is_err());
    }
}
