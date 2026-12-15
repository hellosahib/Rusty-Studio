//! `rusty devices --watch`, `rusty shell`, `rusty pid`, and `rusty run` with the device flags
//! (--activity, --debug, --reinstall, --session-install).

use std::path::Path;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use anyhow::Context;
use kiln_android::build;
use kiln_android::adb::{self, InstallOpts};
use kiln_android::{Ctx, env, ops};

use crate::{INTERRUPTED, build_line, catch_signals, launch_line, print_line, supervised, take_flag, take_opt};

#[derive(Debug, PartialEq)]
pub enum Cmd {
    Watch,
    Shell { serial: String, cmd: String },
    Pid { serial: Option<String>, app_id: String },
    Run { serial: Option<String>, activity: Option<String>, debug: bool, delta: bool, opts: InstallOpts },
}

const RUN_FLAGS: [&str; 5] = ["--activity", "--debug", "--reinstall", "--session-install", "--delta"];

/// `[--project P] [-v] shell <serial> <command…>`, before any other parsing: takes `shell…`
/// off `a`, so the command's own options (`-l`, `-v`) stay its own.
pub fn parse_shell(a: &mut Vec<String>) -> Result<Option<Cmd>, String> {
    let mut i = 0;
    while let Some(x) = a.get(i) {
        match x.as_str() {
            "--project" => i += 2,
            "-v" | "--verbose" => i += 1,
            "shell" => break,
            _ => return Ok(None),
        }
    }
    match &a.split_off(i.min(a.len()))[..] {
        [_, serial, cmd @ ..] if !cmd.is_empty() => Ok(Some(Cmd::Shell { serial: serial.clone(), cmd: cmd.join(" ") })),
        [] => Ok(None),
        _ => Err("usage: rusty shell <serial> <command>".into()),
    }
}

/// After main took --project and -v. `None` leaves the arguments to main.
pub fn parse(a: &mut Vec<String>) -> Result<Option<Cmd>, String> {
    let first = a.first().cloned();
    let cmd = match first.as_deref() {
        Some("devices") if take_flag(a, "--watch") => Cmd::Watch,
        Some("pid") => {
            let serial = take_opt(a, "--serial")?;
            match &a[..] {
                [_, id] if !id.starts_with('-') => Cmd::Pid { serial, app_id: id.clone() },
                _ => return Err("usage: rusty pid <app-id> [--serial S]".into()),
            }
        }
        Some("run") if a.iter().any(|x| RUN_FLAGS.contains(&x.as_str())) => {
            let activity = take_opt(a, "--activity")?;
            let debug = take_flag(a, "--debug");
            let delta = take_flag(a, "--delta");
            if delta && debug {
                return Err("--delta and --debug do not combine".into());
            }
            let opts = InstallOpts { reinstall: take_flag(a, "--reinstall"), session: take_flag(a, "--session-install") };
            Cmd::Run { serial: take_opt(a, "--serial")?, activity, debug, delta, opts }
        }
        _ => return Ok(None),
    };
    let used = if matches!(cmd, Cmd::Pid { .. }) { 2 } else { 1 };
    match a.get(used) {
        Some(extra) => Err(format!("unexpected `{extra}` for `{}`", a[0])),
        None => Ok(Some(cmd)),
    }
}

pub fn run(cmd: Cmd, build_opts: &build::Opts, root: &Path, verbose: bool) -> anyhow::Result<bool> {
    match cmd {
        Cmd::Watch => {
            catch_signals();
            watch(&env::detect(root)?)
        }
        Cmd::Shell { serial, cmd } => {
            let out = adb::shell(&env::detect(root)?, &serial, &cmd)?;
            use std::io::Write;
            std::io::stdout().write_all(&out.stdout)?;
            std::io::stderr().write_all(&out.stderr)?;
            eprintln!("exit {}", out.exit);
            Ok(out.exit == 0)
        }
        Cmd::Pid { serial, app_id } => {
            let env = env::detect(root)?;
            let serial = only_device(&env, serial)?;
            if verbose {
                // Each source on its own, to compare them.
                let started = Instant::now();
                let tracked = adb::track_app_pid(&env, &serial, &app_id, Duration::from_secs(2));
                eprintln!("track-app: {tracked:?} in {} ms", started.elapsed().as_millis());
                eprintln!("pidof: {:?}", adb::pidof(&env, &serial, &app_id));
            }
            match adb::app_pid(&env, &serial, &app_id, Duration::from_secs(2)) {
                Some(pid) => {
                    println!("{pid}");
                    Ok(true)
                }
                None => {
                    eprintln!("rusty: {app_id} is not running on {serial}");
                    Ok(false)
                }
            }
        }
        Cmd::Run { serial, activity, debug, delta, opts } => {
            catch_signals();
            supervised(|sup| run_device(&Ctx::open(root, sup.clone())?, build_opts, serial.as_deref(), activity.as_deref(), debug, delta, opts, verbose, root))
        }
    }
}

/// Build `build_opts` for the device, install with `opts`, then launch `activity` (or the
/// launcher), for debug if asked.
#[allow(clippy::too_many_arguments)]
fn run_device(
    ctx: &Ctx,
    build_opts: &build::Opts,
    serial: Option<&str>,
    activity: Option<&str>,
    debug: bool,
    delta: bool,
    opts: InstallOpts,
    verbose: bool,
    root: &Path,
) -> anyhow::Result<bool> {
    let device = ops::pick_device(ctx, serial)?;
    let serial = device.serial;
    let build_opts = build::Opts { device_api: device.api, device_abi: device.abi, ..build_opts.clone() };
    let (b, trace) = ops::build(ctx, &build_opts, &INTERRUPTED, &mut |raw, line| print_line(verbose, raw, line))?;
    println!("{}", build_line(&b, trace.as_deref(), root));
    if !b.success || INTERRUPTED.load(Ordering::SeqCst) {
        return Ok(false);
    }
    let app_id = b.application_id.context("no application id: the build listed no output-metadata.json")?;
    if delta {
        // The CLI wants a class name: `.Main` and `pkg/.Main` are expanded first.
        let class = activity.map(|a| {
            let a = a.rsplit('/').next().unwrap_or(a);
            if a.starts_with('.') { format!("{app_id}{a}") } else { a.to_string() }
        });
        let r = kiln_android::delta::run(&ctx.env, &serial, &b.apks, class.as_deref())?;
        let what = match r.mode {
            kiln_android::delta::Mode::Delta { sent, instead_of } => format!("delta, sent {sent} instead of {instead_of}"),
            kiln_android::delta::Mode::Full { sent, reason } => {
                format!("full, sent {sent}{}", reason.map(|r| format!(" ({r})")).unwrap_or_default())
            }
        };
        println!("install: {what}; launched in {} ms (android run) on {serial}", r.duration.as_millis());
        return Ok(true);
    }
    let started = Instant::now();
    let how = if opts.session { "session install" } else { "adb install" };
    let what = match adb::install_with(&ctx.env, &serial, &b.apks, &app_id, opts)? {
        adb::Install::Skipped => "skipped (unchanged)".to_string(),
        adb::Install::Installed => format!("installed ({how}, {} ms)", started.elapsed().as_millis()),
    };
    println!("install: {what} on {serial}");
    if !debug {
        println!("{}", launch_line(&adb::launch_activity(&ctx.env, &serial, &app_id, activity)?));
        return Ok(true);
    }
    let (launch, fwd) = adb::launch_debug(&ctx.env, &serial, &app_id, activity)?;
    println!("{}", launch_line(&launch));
    println!("debug: JDWP for pid {} on localhost:{} (jdb -attach localhost:{}); Ctrl-C removes the forward", fwd.pid, fwd.port, fwd.port);
    while !INTERRUPTED.load(Ordering::SeqCst) {
        std::thread::sleep(Duration::from_millis(100));
    }
    let port = fwd.port;
    fwd.remove()?;
    println!("debug: removed forward tcp:{port}");
    Ok(true)
}

/// `serial`, or the only online device.
fn only_device(env: &env::Env, serial: Option<String>) -> anyhow::Result<String> {
    if let Some(s) = serial {
        return Ok(s);
    }
    let online: Vec<_> = adb::devices(env)?.into_iter().filter(|d| d.state == "device").map(|d| d.serial).collect();
    match &online[..] {
        [s] => Ok(s.clone()),
        [] => anyhow::bail!("no device online"),
        _ => anyhow::bail!("{} devices online ({}); pick one with --serial", online.len(), online.join(", ")),
    }
}

/// Print the list, then each change (`+` added, `-` gone, `~` new state) until Ctrl-C.
fn watch(env: &env::Env) -> anyhow::Result<bool> {
    let mut last: Option<Vec<adb::Device>> = None;
    adb::track_devices(env, &INTERRUPTED, &mut |now| {
        for line in changes(last.as_deref(), &now) {
            println!("{line}");
        }
        last = Some(now);
        true
    })?;
    Ok(true)
}

fn changes(before: Option<&[adb::Device]>, now: &[adb::Device]) -> Vec<String> {
    let line = |d: &adb::Device| format!("{}  {}{}", d.serial, d.state, d.model.as_ref().map_or(String::new(), |m| format!("  {m}")));
    let Some(before) = before else {
        return if now.is_empty() { vec!["no devices".into()] } else { now.iter().map(line).collect() };
    };
    let mut out = Vec::new();
    for d in now {
        match before.iter().find(|b| b.serial == d.serial) {
            None => out.push(format!("+ {}", line(d))),
            Some(b) if b.state != d.state => out.push(format!("~ {}", line(d))),
            Some(_) => {}
        }
    }
    for b in before.iter().filter(|b| !now.iter().any(|d| d.serial == b.serial)) {
        out.push(format!("- {}", b.serial));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(s: &str) -> Vec<String> {
        s.split_whitespace().map(String::from).collect()
    }

    #[test]
    fn parses() {
        let shell = |s: &str| {
            let mut a = args(s);
            parse_shell(&mut a).map(|c| (c, a))
        };
        let ls = Cmd::Shell { serial: "emulator-5554".into(), cmd: "ls -l /data".into() };
        assert_eq!(shell("shell emulator-5554 ls -l /data").unwrap(), (Some(ls), vec![]));
        let (c, rest) = shell("--project /p -v shell s echo -v").unwrap();
        assert_eq!((c, rest), (Some(Cmd::Shell { serial: "s".into(), cmd: "echo -v".into() }), args("--project /p -v")));
        assert!(shell("shell emulator-5554").is_err());
        assert_eq!(shell("devices").unwrap(), (None, args("devices")));
        assert_eq!(shell("run --activity shell").unwrap().0, None);
        assert_eq!(shell("-v").unwrap(), (None, args("-v")));
        let p = |s: &str| parse(&mut args(s));
        assert_eq!(p("devices --watch").unwrap(), Some(Cmd::Watch));
        assert_eq!(p("devices").unwrap(), None);
        assert_eq!(p("run --serial x").unwrap(), None);
        assert_eq!(p("pid a.b --serial s").unwrap(), Some(Cmd::Pid { serial: Some("s".into()), app_id: "a.b".into() }));
        assert_eq!(
            p("run --debug --activity .Main --serial s --reinstall").unwrap(),
            Some(Cmd::Run {
                serial: Some("s".into()),
                activity: Some(".Main".into()),
                debug: true,
                delta: false,
                opts: InstallOpts { reinstall: true, session: false },
            })
        );
        for bad in ["pid", "pid a b", "devices --watch x", "run --debug --wat", "run --activity"] {
            assert!(p(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn device_changes() {
        let d = |s: &str, st: &str| adb::Device {
            serial: s.into(),
            state: st.into(),
            model: None,
            api: None,
            abi: None,
            avd: None,
        };
        assert_eq!(changes(None, &[]), ["no devices"]);
        assert_eq!(changes(None, &[d("a", "device")]), ["a  device"]);
        let before = [d("a", "device"), d("b", "device")];
        assert_eq!(changes(Some(&before), &[d("a", "offline"), d("c", "unauthorized")]), ["~ a  offline", "+ c  unauthorized", "- b"]);
        assert!(changes(Some(&before), &before).is_empty());
    }
}
