//! End to end on a real device: build, install, launch twice, then wait for the app's log line.
//!
//! `cargo run -p kiln-android --example smoke -- <project copy> <ledger.json> [--stop-daemons]`
//!
//! `… -- <project copy> <ledger.json> --build` builds once and prints the problems.
//!
//! Use a copy of fixtures/hello and a private ledger, so only what this run adopted is touched.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use kiln_android::{Ctx, build::Line, logcat, ops};
use kiln_proc::Supervisor;

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (Some(root), Some(ledger)) = (args.first(), args.get(1)) else {
        anyhow::bail!("usage: smoke <project> <ledger.json> [--stop-daemons]");
    };
    let sup = Arc::new(Supervisor::open(PathBuf::from(ledger))?);
    let t = Instant::now();
    let ctx = Ctx::open(root.as_ref(), sup.clone())?;
    println!(
        "open {:?}: {:?}\n  project {:?}",
        t.elapsed(),
        ctx.env,
        ctx.project
    );

    let cancel = AtomicBool::new(false);
    if args.iter().any(|a| a == "--build") {
        // KILN_SMOKE_CANCEL_MS=<ms> cancels the build after that long, to try the stop ladder.
        let cancel_ms = std::env::var("KILN_SMOKE_CANCEL_MS")
            .ok()
            .and_then(|v| v.parse().ok());
        let cancel = Arc::new(AtomicBool::new(false));
        if let Some(ms) = cancel_ms {
            let c = cancel.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(ms));
                c.store(true, Ordering::Relaxed);
            });
        }
        let t = Instant::now();
        let (r, trace) = ops::build(&ctx, &Default::default(), &cancel, &mut |l, p| {
            if l.starts_with("AGPBI") || matches!(p, Line::DaemonStarted | Line::Daemon(_)) {
                println!("  | {l}");
            }
        })?;
        println!(
            "build {:?}: success={} cancelled={} problems={:#?} trace={trace:?}",
            t.elapsed(),
            r.success,
            r.cancelled,
            r.problems
        );
        println!(
            "ledger: {:?}",
            sup.entries()
                .iter()
                .map(|e| (e.kind, e.pid))
                .collect::<Vec<_>>()
        );
        return Ok(());
    }
    for label in ["first", "second"] {
        let (mut daemon, mut started) = (None, false);
        let t = Instant::now();
        let r = ops::run(&ctx, &Default::default(), None, &cancel, &mut |_, l| match l {
            Line::Daemon(p) => daemon = Some(*p),
            Line::DaemonStarted => started = true,
            _ => {}
        })?;
        let b = &r.build;
        let count = |k: &str| b.tasks.iter().filter(|t| t.result.contains(k)).count();
        println!(
            "{label} run {:?}: build {} ms success={} cc_fallback={} tasks={} (executed {}, up-to-date {}, from-cache {}, skipped {}) \
             KILN-DAEMON={daemon:?} started_daemon={started}\n  apks={:?}\n  install={:?} launch={:?}\n  trace={:?} log={:?}\n  problems={:?}",
            t.elapsed(),
            b.duration_ms,
            b.success,
            b.config_cache_fallback,
            b.tasks.len(),
            count("EXECUTED"),
            count("UP-TO-DATE"),
            count("FROM-CACHE"),
            count("SKIPPED"),
            b.apks,
            r.install,
            r.launch,
            r.trace,
            b.log,
            b.problems,
        );
        anyhow::ensure!(b.success && r.launch.is_some(), "{label} run failed");
    }

    let stop = Arc::new(AtomicBool::new(false));
    let s2 = stop.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(30));
        s2.store(true, Ordering::Relaxed);
    });
    let device = ops::pick_device(&ctx, None)?;
    let filter = logcat::Filter {
        package: ctx.project.application_id.clone(),
        ..Default::default()
    };
    // Attach first, then relaunch (am start -S gives a new pid): the stream must follow the
    // restart and deliver the new process's onCreate. The relaunch thread ends the stream once
    // it is seen (or after 10 s).
    let on_create_pids = Arc::new(std::sync::Mutex::new(Vec::new()));
    let (env, serial, app, pids, s3) = (
        ctx.env.clone(),
        device.serial.clone(),
        ctx.project.application_id.clone().unwrap_or_default(),
        on_create_pids.clone(),
        stop.clone(),
    );
    let relaunch = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(1500));
        let l = kiln_android::adb::launch(&env, &serial, &app);
        println!("relaunch while streaming: {l:?}");
        let pid = l.ok().and_then(|l| l.pid);
        let t = Instant::now();
        while t.elapsed() < Duration::from_secs(10) && !pids.lock().unwrap().contains(&pid) {
            std::thread::sleep(Duration::from_millis(50));
        }
        s3.store(true, Ordering::Relaxed);
        pid
    });
    let (t, mut seen) = (Instant::now(), 0);
    logcat::stream(&ctx, &device.serial, &filter, &stop, &mut |e| {
        seen += 1;
        if e.tag == "KilnHello" && e.msg == "onCreate" {
            on_create_pids.lock().unwrap().push(Some(e.pid));
        }
        true
    })?;
    let new_pid = relaunch.join().unwrap();
    let found = on_create_pids
        .lock()
        .unwrap()
        .contains(&new_pid)
        .then_some(new_pid);
    println!(
        "logcat: {seen} app entries, onCreate of relaunched pid {found:?}, stream ended after {:?}",
        t.elapsed()
    );
    anyhow::ensure!(found.is_some(), "KilnHello onCreate not seen");

    println!(
        "ledger after: {:?}",
        sup.entries()
            .iter()
            .map(|e| (e.kind, e.pid))
            .collect::<Vec<_>>()
    );
    if args.iter().any(|a| a == "--stop-daemons") {
        println!("stopped daemons: {:?}", ops::stop_daemons(&sup));
    }
    Ok(())
}
