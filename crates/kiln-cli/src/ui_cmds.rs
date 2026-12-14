//! Device and emulator commands: screenshot, ui, tap, swipe, type, key, avds, and
//! `logcat --filter <query> [--binary]`. They take the raw arguments before `main`'s parser,
//! so text and coordinates that start with `-` reach them intact.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use kiln_android::{Ctx, adb, device, emulator, env, logcat};

#[derive(Debug, Default, PartialEq)]
struct Ui {
    project: Option<PathBuf>,
    serial: Option<String>,
    filter: Option<String>,
    until: Option<String>,
    timeout: Option<Duration>,
    binary: bool,
    cmd: String,
    pos: Vec<String>,
}

/// Ok(None) when the command is not one of these, whatever else is wrong with the arguments.
fn parse(args: &[String]) -> Result<Option<Ui>, String> {
    let mut u = Ui::default();
    let mut err = None;
    let mut i = 0;
    while i < args.len() {
        let x = args[i].as_str();
        let takes_value = matches!(x, "--project" | "--serial" | "--filter" | "--until" | "--timeout");
        if takes_value {
            let Some(v) = args.get(i + 1).cloned() else {
                err.get_or_insert(format!("{x} needs a value"));
                break;
            };
            match x {
                "--project" => u.project = Some(v.into()),
                "--serial" => u.serial = Some(v),
                "--filter" => u.filter = Some(v),
                "--until" => u.until = Some(v),
                _ => match v.parse::<f64>() {
                    Ok(s) if s > 0.0 && s.is_finite() => u.timeout = Some(Duration::from_secs_f64(s)),
                    _ => drop(err.get_or_insert(format!("--timeout wants seconds, got `{v}`"))),
                },
            }
            i += 2;
            continue;
        }
        match x {
            "--binary" => u.binary = true,
            "-v" | "--verbose" => {}
            _ if u.cmd.is_empty() => u.cmd = x.to_string(),
            _ => u.pos.push(x.to_string()),
        }
        i += 1;
    }
    let ours = matches!(u.cmd.as_str(), "screenshot" | "ui" | "tap" | "swipe" | "type" | "key" | "avds")
        || (u.cmd == "logcat" && (u.filter.is_some() || u.binary));
    if !ours {
        return Ok(None);
    }
    if let Some(e) = err {
        return Err(e);
    }
    let want = match u.cmd.as_str() {
        "tap" => 2..=2,
        "swipe" => 4..=5,
        "type" => 1..=usize::MAX,
        "key" => 1..=1,
        _ => 0..=0,
    };
    if !want.contains(&u.pos.len()) {
        return Err(format!("wrong arguments for `{}`", u.cmd));
    }
    if u.cmd != "logcat" && (u.filter.is_some() || u.until.is_some() || u.timeout.is_some() || u.binary) {
        return Err(format!("logcat options do not apply to `{}`", u.cmd));
    }
    if u.cmd == "avds" && u.serial.is_some() {
        return Err("--serial does not apply to `avds`".into());
    }
    Ok(Some(u))
}

/// Run the command if it is one of these; None hands the arguments to `main`'s parser.
pub fn main(args: &[String]) -> Option<ExitCode> {
    let u = match parse(args) {
        Ok(None) => return None,
        Ok(Some(u)) => u,
        Err(e) => {
            eprintln!("kiln: {e}\n{}", crate::USAGE);
            return Some(ExitCode::from(2));
        }
    };
    let root = match u.project.clone().map_or_else(std::env::current_dir, std::path::absolute) {
        Ok(r) => r.canonicalize().unwrap_or(r),
        Err(e) => {
            eprintln!("kiln: project path: {e}");
            return Some(ExitCode::from(2));
        }
    };
    Some(match run(u, &root) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(e) => {
            eprintln!("kiln: {e:#}");
            ExitCode::FAILURE
        }
    })
}

fn num(s: &str) -> anyhow::Result<i32> {
    s.parse().map_err(|_| anyhow::anyhow!("`{s}` is not a number"))
}

fn run(u: Ui, root: &Path) -> anyhow::Result<bool> {
    if u.cmd == "avds" {
        return avds(root);
    }
    if u.cmd == "logcat" {
        crate::catch_signals();
        return crate::supervised(|sup| logcat(&Ctx::open(root, sup.clone())?, &u));
    }
    let env = env::detect(root)?;
    let serial = device::pick_serial(&env, u.serial.as_deref())?;
    let p = &u.pos;
    match u.cmd.as_str() {
        "screenshot" => {
            let t = Instant::now();
            let s = device::screenshot(&env, &serial)?;
            let kb = std::fs::metadata(&s.path).map_or(0, |m| m.len() / 1024);
            println!(
                "screenshot: {}  {}x{} -> {}x{}  {kb} KB  {:.2} s",
                s.path.display(),
                s.width,
                s.height,
                s.scaled_width,
                s.scaled_height,
                t.elapsed().as_secs_f64()
            );
        }
        "ui" => {
            let nodes = device::ui_tree(&env, &serial)?;
            for n in &nodes {
                println!("{}", node_line(n));
            }
            println!("{} nodes", nodes.len());
        }
        "tap" => device::tap(&env, &serial, num(&p[0])?, num(&p[1])?)?,
        "swipe" => {
            let ms = p.get(4).map_or(Ok(300), |m| num(m))?;
            device::swipe(&env, &serial, (num(&p[0])?, num(&p[1])?), (num(&p[2])?, num(&p[3])?), ms.max(0) as u32)?
        }
        "type" => device::type_text(&env, &serial, &p.join(" "))?,
        "key" => device::key(&env, &serial, &p[0])?,
        _ => unreachable!("parse() accepts only these"),
    }
    Ok(true)
}

/// `[0,84][1440,252]  (720,168)  click  Button "Greet"  id=… desc=…  dev.kiln.multi`
fn node_line(n: &device::Node) -> String {
    let [x1, y1, x2, y2] = n.bounds;
    let (cx, cy) = n.center();
    let class = n.class.rsplit('.').next().unwrap_or(&n.class);
    let mut s = format!(
        "[{x1},{y1}][{x2},{y2}]  ({cx},{cy})  {}  {class}",
        if n.clickable { "click" } else { "     " }
    );
    if !n.text.is_empty() {
        s.push_str(&format!(" {:?}", n.text));
    }
    for (k, v) in [("id", &n.id), ("desc", &n.desc)] {
        if !v.is_empty() {
            s.push_str(&format!("  {k}={v:?}"));
        }
    }
    s.push_str(&format!("  {}", n.package));
    s
}

fn avds(root: &Path) -> anyhow::Result<bool> {
    let list = emulator::avds();
    if list.is_empty() {
        println!("no AVDs in ~/.android/avd");
        return Ok(true);
    }
    // Which are running: the discovery files, else what adb says each emulator runs.
    let env = env::detect(root).ok();
    let found = env.as_ref().map(emulator::running).unwrap_or_default();
    let devices = env.as_ref().and_then(|e| adb::devices(e).ok()).unwrap_or_default();
    for a in &list {
        let mut parts = vec![a.name.clone()];
        if let Some(d) = a.display_name.as_ref().filter(|d| **d != a.name) {
            parts.push(format!("{d:?}"));
        }
        parts.extend(a.api.as_ref().map(|v| format!("API {v}")));
        parts.extend(a.abi.clone());
        parts.extend(a.lcd.map(|(w, h, d)| format!("{w}x{h} {d}dpi")));
        parts.extend(a.ram_mb.map(|m| format!("RAM {m} MB")));
        if a.play_store {
            parts.push("Play Store".into());
        }
        let mut serials: Vec<String> = found.iter().filter(|r| r.avd_id == a.name).map(|r| r.serial()).collect();
        for d in devices.iter().filter(|d| d.avd.as_deref() == Some(a.name.as_str())) {
            if !serials.contains(&d.serial) {
                serials.push(d.serial.clone());
            }
        }
        if !serials.is_empty() {
            parts.push(format!("running as {}", serials.join(", ")));
        }
        println!("{}", parts.join("  "));
    }
    Ok(true)
}

fn logcat(ctx: &Ctx, u: &Ui) -> anyhow::Result<bool> {
    // `package:mine` is the last build's id (flavours add suffixes), else the static one.
    let mine = kiln_android::build::last(&ctx.project.root)
        .and_then(|b| b.application_id)
        .or_else(|| ctx.project.application_id.clone());
    let query = logcat::Query::parse(u.filter.as_deref().unwrap_or(""), mine.as_deref())
        .map_err(anyhow::Error::msg)?;
    let serial = device::pick_serial(&ctx.env, u.serial.as_deref())?;
    let (until, timeout) = (u.until.as_deref(), u.timeout);
    let stop = AtomicBool::new(false);
    let timed_out = AtomicBool::new(false);
    let mut found = false;
    let r = std::thread::scope(|s| {
        s.spawn(|| {
            let deadline = timeout.map(|t| Instant::now() + t);
            while !stop.load(Ordering::SeqCst) {
                if crate::INTERRUPTED.load(Ordering::SeqCst) {
                    stop.store(true, Ordering::SeqCst);
                } else if deadline.is_some_and(|d| Instant::now() >= d) {
                    timed_out.store(true, Ordering::SeqCst);
                    stop.store(true, Ordering::SeqCst);
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        });
        let mut out = std::io::stdout().lock();
        let r = logcat::stream_query(ctx, &serial, &query, u.binary, &stop, &mut |e| {
            let line = crate::entry_line(&e);
            if writeln!(out, "{line}").is_err() {
                return false; // reader went away (`| head`)
            }
            if until.is_some_and(|t| line.contains(t)) {
                found = true;
                return false;
            }
            true
        });
        stop.store(true, Ordering::SeqCst);
        r
    });
    r?;
    let timed_out = timed_out.load(Ordering::SeqCst);
    if timed_out && !found {
        eprintln!("kiln: logcat: timed out after {} s", timeout.unwrap_or_default().as_secs_f64());
    }
    Ok(found || (until.is_none() && !timed_out))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &[&str]) -> Result<Option<Ui>, String> {
        parse(&s.iter().map(|x| x.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn parses_ui_commands() {
        let u = p(&["--project", "/x", "tap", "720", "168", "--serial", "emulator-5554"]).unwrap().unwrap();
        assert_eq!(
            (u.cmd.as_str(), u.pos.clone(), u.serial.as_deref(), u.project),
            ("tap", vec!["720".to_string(), "168".into()], Some("emulator-5554"), Some(PathBuf::from("/x")))
        );
        // Text that looks like an option is text.
        assert_eq!(p(&["type", "-h", "hello world"]).unwrap().unwrap().pos, ["-h", "hello world"]);
        let u = p(&["logcat", "--filter", "package:mine level:W", "--binary", "--until", "tap"]).unwrap().unwrap();
        assert_eq!((u.filter.as_deref(), u.binary, u.until.as_deref()), (Some("package:mine level:W"), true, Some("tap")));
        assert!(p(&["swipe", "1", "2", "3", "4", "500"]).unwrap().is_some());
        assert!(p(&["avds"]).unwrap().is_some());
    }

    #[test]
    fn leaves_other_commands_to_main() {
        for other in [&["logcat"][..], &["logcat", "--until", "x"], &["build", "--wat"], &["-h"], &[], &["run", "--serial"]] {
            assert_eq!(p(other), Ok(None), "{other:?}");
        }
    }

    #[test]
    fn rejects_bad_usage() {
        for bad in [
            &["tap", "1"][..],
            &["swipe", "1", "2", "3"],
            &["key"],
            &["type"],
            &["screenshot", "--filter", "x"],
            &["avds", "--serial", "x"],
            &["logcat", "--binary", "--timeout", "soon"],
            &["ui", "--serial"],
        ] {
            assert!(p(bad).is_err(), "{bad:?}");
        }
    }
}
