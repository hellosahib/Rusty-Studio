//! The operations every front end shares. Each records a span in a trace.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::SystemTime;

use anyhow::{Context, bail};
use kiln_proc::{Kind, Supervisor, TERM_LADDER};
use kiln_trace::Trace;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::{Ctx, adb, build, sync};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RunReport {
    pub build: build::BuildResult,
    pub serial: String,
    pub install: Option<adb::Install>,
    pub launch: Option<adb::Launch>,
    pub trace: Option<PathBuf>,
}

/// Pick the device: `serial` if given, else the only online device, else an error.
pub fn pick_device(ctx: &Ctx, serial: Option<&str>) -> anyhow::Result<adb::Device> {
    let devices = adb::devices(&ctx.env)?;
    if let Some(s) = serial {
        let d = devices
            .into_iter()
            .find(|d| d.serial == s)
            .with_context(|| format!("no device {s}"))?;
        anyhow::ensure!(d.state == "device", "{s} is {}", d.state);
        return Ok(d);
    }
    let mut online: Vec<_> = devices
        .into_iter()
        .filter(|d| d.state == "device")
        .collect();
    match online.len() {
        0 => bail!("no device online: start an emulator or connect a phone"),
        1 => Ok(online.remove(0)),
        _ => bail!(
            "{} devices online ({}); pick one with a serial",
            online.len(),
            online
                .iter()
                .map(|d| d.serial.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// The build with its span: the Gradle daemon's RSS when the build reached it and at the end.
fn traced_build(
    ctx: &Ctx,
    opts: &build::Opts,
    trace: &mut Trace,
    cancel: &AtomicBool,
    on_line: &mut dyn FnMut(&str, &build::Line),
) -> anyhow::Result<build::BuildResult> {
    let start = SystemTime::now();
    let (mut daemon, mut rss_start) = (None, None);
    let result = build::run(ctx, opts, cancel, &mut |l, p| {
        if let build::Line::Daemon(pid) = p {
            daemon = Some(*pid);
            rss_start = kiln_proc::rss(*pid);
        }
        on_line(l, p)
    })?;
    let rss_end = daemon.and_then(kiln_proc::rss);
    trace.span(
        "build",
        "kiln",
        start,
        SystemTime::now(),
        json!({
            "command": result.command, "success": result.success, "daemon_pid": daemon,
            "rss_start": rss_start, "rss_end": rss_end, "config_cache_fallback": result.config_cache_fallback,
        }),
    );
    trace.tasks(&result.tasks);
    Ok(result)
}

/// Sync first unless the model is synced (spec: Build and Run do). A failed sync stops the
/// build only when there is no last good model to build with.
fn traced_sync(
    ctx: &Ctx,
    trace: &mut Trace,
    cancel: &AtomicBool,
    on_line: &mut dyn FnMut(&str, &build::Line),
) -> anyhow::Result<()> {
    let start = SystemTime::now();
    // The sync's own tasks and BUILD SUCCESSFUL are not the build's: callers count tasks and
    // take Finished as the end of the build, so pass them on as plain text.
    let mut forward = |raw: &str, line: &build::Line| match line {
        build::Line::Finished { .. } | build::Line::Task(_) => on_line(raw, &build::Line::Other),
        l => on_line(raw, l),
    };
    let Some(r) = sync::ensure(ctx, cancel, &mut forward)? else {
        return Ok(());
    };
    trace.span(
        "sync",
        "kiln",
        start,
        SystemTime::now(),
        json!({ "command": r.command, "success": r.success }),
    );
    if !r.success && r.model.is_none() && !cancel.load(Ordering::Relaxed) {
        let why: Vec<_> = r.problems.iter().map(|p| p.message.as_str()).collect();
        // The reason first: the app shows the first line in its status pill.
        bail!("sync failed: {}\nlog: {}", why.join("\n"), r.log.display());
    }
    Ok(())
}

/// Build only, traced: `opts` picks module, variant and APK or AAB (defaults: the app module,
/// its first debuggable variant, APK).
pub fn build(
    ctx: &Ctx,
    opts: &build::Opts,
    cancel: &AtomicBool,
    on_line: &mut dyn FnMut(&str, &build::Line),
) -> anyhow::Result<(build::BuildResult, Option<PathBuf>)> {
    let mut trace = Trace::new();
    traced_sync(ctx, &mut trace, cancel, on_line)?;
    let result = traced_build(ctx, opts, &mut trace, cancel, on_line)?;
    Ok((result, trace.write(&ctx.project.root).ok()))
}

/// Build the APK of `opts`' module and variant for the device, install (skipping when
/// unchanged), launch; one trace for all.
pub fn run(
    ctx: &Ctx,
    opts: &build::Opts,
    serial: Option<&str>,
    cancel: &AtomicBool,
    on_line: &mut dyn FnMut(&str, &build::Line),
) -> anyhow::Result<RunReport> {
    // With no usable device the build still runs (untargeted), so a compile error is never
    // hidden behind "no device"; the device error comes after a successful build.
    let device = pick_device(ctx, serial);
    let target = device.as_ref().ok();
    let opts = build::Opts {
        task: None,
        kind: build::OutputKind::Apk,
        device_api: target.and_then(|d| d.api),
        device_abi: target.and_then(|d| d.abi.clone()),
        ..opts.clone()
    };
    let mut trace = Trace::new();
    let result = traced_sync(ctx, &mut trace, cancel, on_line).and_then(|()| match device {
        Ok(d) => steps(ctx, &d.serial, &opts, &mut trace, cancel, on_line),
        Err(e) => {
            let build = traced_build(ctx, &opts, &mut trace, cancel, on_line)?;
            if !build.success || cancel.load(Ordering::Relaxed) {
                return Ok(RunReport { build, serial: String::new(), install: None, launch: None, trace: None });
            }
            Err(e.context("built, but cannot install"))
        }
    });
    // Written on failure too: the trace shows where it stopped.
    let path = trace.write(&ctx.project.root).ok();
    let mut report = result?;
    report.trace = path;
    Ok(report)
}

fn steps(
    ctx: &Ctx,
    serial: &str,
    opts: &build::Opts,
    trace: &mut Trace,
    cancel: &AtomicBool,
    on_line: &mut dyn FnMut(&str, &build::Line),
) -> anyhow::Result<RunReport> {
    let build = traced_build(ctx, opts, trace, cancel, on_line)?;
    let mut report = RunReport {
        build,
        serial: serial.to_string(),
        install: None,
        launch: None,
        trace: None,
    };
    if !report.build.success || cancel.load(Ordering::Relaxed) {
        return Ok(report);
    }
    let app_id = report
        .build
        .application_id
        .clone()
        .context("no application id: the build listed no output-metadata.json")?;
    anyhow::ensure!(!report.build.apks.is_empty(), "the build listed no APK");

    let adb_cmd = |args: Vec<String>| format!("{} {}", ctx.env.adb().display(), args.join(" "));
    let start = SystemTime::now();
    let install = adb::install(&ctx.env, serial, &report.build.apks, &app_id);
    trace.span(
        "install",
        "kiln",
        start,
        SystemTime::now(),
        json!({ "command": adb_cmd(adb::install_command(serial, &report.build.apks)), "result": format!("{install:?}") }),
    );
    report.install = Some(install?);
    if cancel.load(Ordering::Relaxed) {
        return Ok(report);
    }

    let start = SystemTime::now();
    let launch = adb::launch(&ctx.env, serial, &app_id);
    let component = launch
        .as_ref()
        .map(|l| l.component.clone())
        .unwrap_or_default();
    let mut cmd = vec!["-s".to_string(), serial.to_string()];
    cmd.extend(adb::launch_command(&component));
    trace.span(
        "launch",
        "kiln",
        start,
        SystemTime::now(),
        json!({ "command": adb_cmd(cmd), "result": format!("{launch:?}") }),
    );
    report.launch = Some(launch?);
    Ok(report)
}

/// The app id `package:mine` means: the last app build's (flavours add suffixes), else the
/// synced model's application module's default variant's, else the build files' literal.
pub fn mine(ctx: &Ctx) -> Option<String> {
    let root = &ctx.project.root;
    if let Some(b) = build::last(root).filter(|b| !b.apks.is_empty()) {
        return b.application_id;
    }
    sync::load(root)
        .and_then(|s| s.model)
        .and_then(|m| m.app_module()?.default_variant()?.application_id.clone())
        .or_else(|| ctx.project.application_id.clone())
}

/// Stop the Gradle and Kotlin daemons in the ledger (by pid, never `--stop`).
pub fn stop_daemons(sup: &Supervisor) -> Vec<u32> {
    sup.entries()
        .into_iter()
        .filter(|e| matches!(e.kind, Kind::GradleDaemon | Kind::KotlinDaemon))
        .filter(|e| sup.stop(e.pid, TERM_LADDER))
        .map(|e| e.pid)
        .collect()
}
