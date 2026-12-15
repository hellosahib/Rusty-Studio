//! Light Compose previews (D13): one `@Preview` rendered to a PNG by the Android CLI
//! (`android preview render`), out of process, through the supervisor (`Kind::Preview`).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, mpsc};
use std::time::{Duration, Instant};

use kiln_proc::{Kind, Supervisor};
use serde::Deserialize;

use crate::env::Env;

/// One render: the program, its arguments and the folder it runs in.
#[derive(Clone, Debug, PartialEq)]
pub struct Job {
    pub cli: PathBuf,
    pub args: Vec<String>,
    pub root: PathBuf,
}

impl Job {
    /// The command as the panel shows it.
    pub fn line(&self) -> String {
        std::iter::once(self.cli.to_string_lossy().into_owned())
            .chain(self.args.iter().cloned())
            .map(|a| if a.contains([' ', '"', '\'']) { format!("'{}'", a.replace('\'', "'\\''")) } else { a })
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// `<project>/.kiln/previews`, the `-o` folder (`.kiln/` is git-ignored).
pub fn out_dir(root: &Path) -> PathBuf {
    root.join(".kiln/previews")
}

/// `android --no-metrics preview render --daemon --format=json -o <out> --fqn=<fqn>
/// :<module>[@<variant>] -- -Dorg.gradle.java.home=<jdk> -Dorg.gradle.daemon.idletimeout=900000`.
/// The JDK is Rusty Studio's, so the build runs on its Gradle daemon instead of starting a second
/// one under the CLI's own JDK; a daemon it starts and a quit leaves behind stops after 15 idle
/// minutes like a build's, not Gradle's 3 hours. `--daemon`
/// keeps the renderer between renders (an edit renders in about 1.7 s instead of 4); the app
/// stops it by pid once renders stop, so it lives only while the user is editing.
pub fn job(root: &Path, cli: &Path, java_home: &Path, fqn: &str, module: &str, variant: Option<&str>) -> Job {
    let target = match variant {
        Some(v) => format!("{module}@{v}"),
        None => module.to_string(),
    };
    let args = [
        "--no-metrics".to_string(),
        "preview".into(),
        "render".into(),
        "--daemon".into(),
        "--format=json".into(),
        "-o".into(),
        out_dir(root).to_string_lossy().into_owned(),
        format!("--fqn={fqn}"),
        target,
        "--".into(),
        format!("-Dorg.gradle.java.home={}", java_home.display()),
        format!("-Dorg.gradle.daemon.idletimeout={}", crate::build::DAEMON_IDLE_MS),
    ];
    Job { cli: cli.to_path_buf(), args: args.into(), root: root.to_path_buf() }
}

/// The Android CLI on the login shell's PATH.
pub fn cli(env: &Env) -> Option<PathBuf> {
    let path = env.vars.iter().find(|(k, _)| k == "PATH").map(|(_, v)| v.as_str()).unwrap_or_default();
    crate::sdk::android_cli(path.as_ref())
}

/// The CLI keeps its renderer in `~/.android/cli/packs/<version>/preview`, downloaded (about
/// 280 MB) on the first render.
/// ponytail: any version's pack counts; a CLI update that wants a new pack downloads on render.
pub fn renderer_present(home: &Path) -> bool {
    let Ok(rd) = fs::read_dir(home.join(".android/cli/packs")) else { return false };
    rd.flatten().any(|e| fs::read_dir(e.path().join("preview")).is_ok_and(|mut d| d.next().is_some()))
}

/// The newest PNG the CLI wrote for `fqn` (`<out>/<pkg/Class path>/<fun>_<hash>_<n>.png`),
/// for a window that has no image of it in memory yet.
pub fn latest_png(out: &Path, fqn: &str) -> Option<PathBuf> {
    let (class, fun) = fqn.rsplit_once('.')?;
    let dir = out.join(class.replace('.', "/"));
    let prefix = format!("{fun}_");
    fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter(|e| {
            let n = e.file_name();
            let n = n.to_string_lossy();
            n.starts_with(&prefix) && n.ends_with(".png")
        })
        .max_by_key(|e| e.metadata().and_then(|m| m.modified()).ok())
        .map(|e| e.path())
}

/// Run `job` through the supervisor (`Kind::Preview`) and wait for it. `pid` holds the child's
/// pid while it runs (0 otherwise), so its window can stop it; `daemons` gets the Gradle and
/// Kotlin daemons it started (adopted into the ledger). Ok is the PNG and, for a preview that
/// declares both themes, the dark one ([`parse`]); Err is the first compiler error line
/// (`e: file:///…:line:col message`), else the CLI's error.
pub fn run(env: &Env, sup: &Supervisor, job: &Job, pid: &AtomicU32, daemons: &mut Vec<u32>) -> Result<(PathBuf, Option<PathBuf>), String> {
    let (rx, mut child) = {
        // stdout and stderr share one pipe, as the feasibility run read them.
        let (r, w) = std::io::pipe().map_err(|e| e.to_string())?;
        let mut cmd: Command = env.command(&job.cli);
        cmd.args(&job.args).current_dir(&job.root);
        cmd.stdout(w.try_clone().map_err(|e| e.to_string())?).stderr(w);
        let child = sup.spawn(Kind::Preview, &mut cmd).map_err(|e| format!("{}: {e}", job.cli.display()))?;
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || crate::pump_lines(r, tx));
        (rx, child) // `cmd` drops here with our copies of the write end
    };
    let me = child.id();
    pid.store(me, Ordering::Relaxed);
    let (mut text, mut exited_at) = (String::new(), None::<Instant>);
    loop {
        match rx.recv_timeout(Duration::from_millis(200)) {
            Ok(line) => {
                text.push_str(&line);
                text.push('\n');
                continue;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        adopt_daemons(sup, me, daemons);
        // A daemon that inherited the pipe must not keep the render "running".
        let gone = child.try_wait().ok().flatten().is_some() || kiln_proc::start_time(me).is_none();
        if gone && exited_at.get_or_insert_with(Instant::now).elapsed() > Duration::from_secs(1) {
            break;
        }
    }
    let status = child.wait();
    sup.forget(me);
    pid.store(0, Ordering::Relaxed);
    match (parse(&text), status) {
        (Ok(png), _) => Ok(png),
        (Err(e), _) if !e.is_empty() => Err(e),
        // stop() reaped it: the window closed or the app quit.
        (Err(_), Err(_)) => Err("stopped".into()),
        (Err(_), Ok(s)) => Err(format!("android preview render failed ({s})")),
    }
}

/// Whether `pid` is the CLI's preview renderer, a native executable at
/// `~/.android/cli/packs/<version>/preview/renderer`.
pub fn is_renderer(pid: u32) -> bool {
    kiln_proc::exe(pid).is_some_and(|e| e.ends_with("/preview/renderer"))
}

/// Per ledger: how many windows hold the renderer `--daemon` renders keep. The renderer may be
/// shared by every render on the machine, so one window letting go must not stop it under another.
static HOLDS: Mutex<BTreeMap<PathBuf, usize>> = Mutex::new(BTreeMap::new());

/// A window's renders keep the renderer: count it until [`let_go`]. Call before the render starts.
pub fn hold(sup: &Supervisor) {
    *HOLDS.lock().unwrap().entry(sup.ledger_path().to_path_buf()).or_default() += 1;
}

/// A window lets the renderer go. If it was the last, stop by pid every renderer this ledger
/// adopted, and return their pids. A renderer another tool started was never a descendant of our
/// CLI, so it is not in the ledger and is left alone (`android preview release` would stop it).
/// The stop runs under the lock, so a window that starts rendering meanwhile waits for it.
pub fn let_go(sup: &Supervisor) -> Vec<u32> {
    let mut holds = HOLDS.lock().unwrap();
    let n = holds.entry(sup.ledger_path().to_path_buf()).or_default();
    *n = n.saturating_sub(1);
    if *n > 0 {
        return Vec::new();
    }
    let pids: Vec<u32> = sup.entries().into_iter().filter(|e| e.kind == Kind::Preview && is_renderer(e.pid)).map(|e| e.pid).collect();
    for &pid in &pids {
        sup.stop(pid, kiln_proc::TERM_LADDER);
    }
    pids
}

/// A render whose build finds no idle Gradle daemon on Rusty Studio's JDK starts one, and the
/// compile may start a Kotlin daemon; Gradle detaches both from the CLI's process group and they
/// outlive it. `--daemon` keeps the renderer the same way. While the CLI runs they are ours by
/// parentage (D5): record them in the ledger (the renderer as `Kind::Preview`, stopped with the
/// app), where builds reuse and stop the daemons like their own. One already running (another
/// tool's, or this app's from an earlier render) is reused but never a descendant, so never ours.
/// ponytail: sampled every 200 ms; a daemon whose parent exits between samples is missed and
/// lives to Gradle's idle timeout.
fn adopt_daemons(sup: &Supervisor, root: u32, seen: &mut Vec<u32>) {
    for p in kiln_proc::descendants(root) {
        if seen.contains(&p) {
            continue;
        }
        let kind = [
            ("org.gradle.launcher.daemon.bootstrap.GradleDaemon", Kind::GradleDaemon),
            ("org.jetbrains.kotlin.daemon.KotlinCompileDaemon", Kind::KotlinDaemon),
        ]
        .into_iter()
        .find(|(main, _)| kiln_proc::has_arg(p, main))
        .map(|(_, k)| k)
        .or_else(|| is_renderer(p).then_some(Kind::Preview));
        if let Some(kind) = kind
            && sup.adopt(kind, p).is_ok()
        {
            seen.push(p);
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Output {
    success: bool,
    #[serde(default)]
    results: Vec<Rendered>,
    global_error: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Rendered {
    preview_id: Option<String>,
    image_path: Option<PathBuf>,
}

/// The CLI's output: progress and "Build log:" lines, then the JSON from the first line that is
/// exactly `{`. Ok is the first result's image, and a dark one only when the preview declares
/// both themes (`@PreviewLightDark`: one render returns `…_Light_…` and `…_Dark_…` previewIds;
/// then the light one comes first). The owner: no dark variant of a plain `@Preview` ("Only
/// declared ones"). Err is the first `e: ` line, else `globalError`, else empty (the caller
/// names the exit status).
pub fn parse(text: &str) -> Result<(PathBuf, Option<PathBuf>), String> {
    let json = text.find("\n{\n").map(|i| &text[i + 1..]).or(text.strip_prefix("{\n").map(|_| text));
    let out = json.and_then(|j| serde_json::Deserializer::from_str(j).into_iter::<Output>().next()?.ok());
    if let Some(o) = &out
        && o.success
    {
        let themed = |t: &str| o.results.iter().find(|r| r.preview_id.as_deref().is_some_and(|i| i.contains(t))).and_then(|r| r.image_path.clone());
        if let (Some(light), Some(dark)) = (themed("_Light_"), themed("_Dark_")) {
            return Ok((light, Some(dark)));
        }
        return o.results.iter().find_map(|r| r.image_path.clone()).map(|p| (p, None)).ok_or_else(|| "no preview with this name was rendered".into());
    }
    let first_error = text.lines().map(str::trim_start).find(|l| l.starts_with("e: "));
    Err(first_error
        .map(str::to_string)
        .or_else(|| out.and_then(|o| o.global_error))
        .unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_success_after_progress_lines() {
        let out = "Downloading preview pack [=====>   ] 50%\nBuild log: /tmp/b.log\n{\n  \"success\": true,\n  \"results\": [{\"previewId\": \"x\", \"methodFqn\": \"a.BKt.P\", \"imagePath\": \"/o/a/BKt/P_748aa731_0.png\"}]\n}\n";
        assert_eq!(parse(out), Ok((PathBuf::from("/o/a/BKt/P_748aa731_0.png"), None)));
        // @PreviewLightDark: both, light first, whatever the order.
        let r = |id: &str, n: u8| format!("{{\"previewId\": \"a.BKt.P_{id}_x\", \"imagePath\": \"/o/P_{n}.png\"}}");
        let out = format!("{{\n\"success\": true, \"results\": [{}, {}]}}\n", r("Dark", 1), r("Light", 0));
        assert_eq!(parse(&out), Ok((PathBuf::from("/o/P_0.png"), Some(PathBuf::from("/o/P_1.png")))));
        // Only one of them (no pair): no toggle.
        let out = format!("{{\n\"success\": true, \"results\": [{}]}}\n", r("Dark", 1));
        assert_eq!(parse(&out), Ok((PathBuf::from("/o/P_1.png"), None)));
    }

    #[test]
    fn parse_failure_prefers_the_compiler_line() {
        let out = "> Task :app:compileDebugKotlin FAILED\ne: file:///p/app/src/main/java/a/B.kt:32:34 Unresolved reference 'nope'.\ne: file:///p/B.kt:40:1 second\n{\n  \"success\": false,\n  \"globalError\": \"Runfiles command failed with exit code 1\",\n  \"results\": []\n}\n";
        assert_eq!(parse(out), Err("e: file:///p/app/src/main/java/a/B.kt:32:34 Unresolved reference 'nope'.".into()));
        let out = "{\n\"success\": false, \"globalError\": \"Runfiles command failed with exit code 1\", \"results\": []}\n";
        assert_eq!(parse(out), Err("Runfiles command failed with exit code 1".into()));
        assert_eq!(parse("android: unknown command\n"), Err(String::new()));
        assert_eq!(parse("{\n\"success\": true, \"results\": []}\n"), Err("no preview with this name was rendered".into()));
    }

    #[test]
    fn command_line() {
        let j = job(Path::new("/p"), Path::new("/bin/android"), Path::new("/jdk 21"), "a.BKt.P", ":app", Some("debug"));
        assert_eq!(
            j.line(),
            "/bin/android --no-metrics preview render --daemon --format=json -o /p/.kiln/previews --fqn=a.BKt.P :app@debug -- '-Dorg.gradle.java.home=/jdk 21' -Dorg.gradle.daemon.idletimeout=900000"
        );
        assert!(job(Path::new("/p"), Path::new("a"), Path::new("/j"), "f", ":lib", None).args.contains(&":lib".to_string()));
    }

    #[test]
    fn newest_png_for_a_preview() {
        let dir = std::env::temp_dir().join(format!("kiln-preview-png-{}", std::process::id()));
        let d = dir.join("a/b/CKt");
        fs::create_dir_all(&d).unwrap();
        for (n, age) in [("P_1_0.png", 20), ("P_2_0.png", 10), ("PX_3_0.png", 0), ("P_4_0.txt", 0)] {
            let f = d.join(n);
            fs::write(&f, b"x").unwrap();
            let t = std::time::SystemTime::now() - std::time::Duration::from_secs(age);
            fs::File::options().write(true).open(&f).unwrap().set_modified(t).unwrap();
        }
        assert_eq!(latest_png(&dir, "a.b.CKt.P"), Some(d.join("P_2_0.png")));
        assert_eq!(latest_png(&dir, "a.b.CKt.Q"), None);
        let _ = fs::remove_dir_all(&dir);
    }

    /// Live: `KILN_LIVE_PROJECT=<project> [KILN_LIVE_FQN=<fqn>] [KILN_LIVE_LIST=1] cargo test -p
    /// kiln-android live_render -- --ignored --nocapture`. Needs the Android CLI with its renderer
    /// already downloaded. Runs through a temp ledger, prints the time and the CLI tree's peak
    /// footprint and RSS, then stops (by pid) every daemon the render was found to start.
    #[test]
    #[ignore]
    fn live_render() {
        use std::sync::Arc;
        let root = PathBuf::from(std::env::var("KILN_LIVE_PROJECT").expect("KILN_LIVE_PROJECT"));
        let fqn = std::env::var("KILN_LIVE_FQN").unwrap_or("com.example.previewprobe.MainActivityKt.GreetingPreview".into());
        let env = crate::env::detect(&root).unwrap();
        let dir = std::env::temp_dir().join(format!("kiln-live-preview-{}", std::process::id()));
        let sup = Supervisor::open(dir.join("ledger.json")).unwrap();
        let cli = cli(&env).expect("android on PATH");
        let mut j = job(&root, &cli, &env.java_home, &fqn, ":app", Some("debug"));
        if std::env::var("KILN_LIVE_LIST").is_ok() {
            j.args = ["--no-metrics", "preview", "list", "--format=json", ":app", "--"].map(String::from).into();
            j.args.push(format!("-Dorg.gradle.java.home={}", env.java_home.display()));
        }
        eprintln!("command: {}", j.line());
        let pid = Arc::new(AtomicU32::new(0));
        let peak = Arc::new(std::sync::Mutex::new((0u64, 0u64)));
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let sampler = {
            let (pid, peak, done) = (pid.clone(), peak.clone(), done.clone());
            std::thread::spawn(move || {
                while !done.load(Ordering::Relaxed) {
                    let p = pid.load(Ordering::Relaxed);
                    if p != 0 {
                        // The CLI's own tree; daemons are counted apart.
                        let tree: Vec<u32> = std::iter::once(p)
                            .chain(kiln_proc::descendants(p))
                            .filter(|&q| !kiln_proc::has_arg(q, "org.gradle.launcher.daemon.bootstrap.GradleDaemon") && !kiln_proc::has_arg(q, "org.jetbrains.kotlin.daemon.KotlinCompileDaemon"))
                            .collect();
                        let f: u64 = tree.iter().filter_map(|&q| kiln_proc::footprint(q)).sum();
                        let r: u64 = tree.iter().filter_map(|&q| kiln_proc::rss(q)).sum();
                        let mut pk = peak.lock().unwrap();
                        *pk = (pk.0.max(f), pk.1.max(r));
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            })
        };
        let t = Instant::now();
        let r = if std::env::var("KILN_LIVE_LIST").is_ok() {
            let (rx, mut child) = {
                let (rd, w) = std::io::pipe().unwrap();
                let mut cmd = env.command(&j.cli);
                cmd.args(&j.args).current_dir(&j.root).stdout(w.try_clone().unwrap()).stderr(w);
                let child = sup.spawn(Kind::Preview, &mut cmd).unwrap();
                let (tx, rx) = mpsc::channel();
                std::thread::spawn(move || crate::pump_lines(rd, tx));
                (rx, child)
            };
            pid.store(child.id(), Ordering::Relaxed);
            let mut seen = Vec::new();
            loop {
                match rx.recv_timeout(Duration::from_millis(200)) {
                    Ok(l) => println!("{l}"),
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    Err(_) => adopt_daemons(&sup, child.id(), &mut seen),
                }
            }
            let _ = child.wait();
            sup.forget(child.id());
            Err("listed".into())
        } else {
            run(&env, &sup, &j, &pid, &mut Vec::new())
        };
        let secs = t.elapsed().as_secs_f64();
        done.store(true, Ordering::Relaxed);
        sampler.join().unwrap();
        let (f, rss) = *peak.lock().unwrap();
        eprintln!("result: {r:?}\ntime: {secs:.1} s\npeak CLI tree: footprint {} MB, RSS {} MB", f >> 20, rss >> 20);
        if let Ok((png, _)) = &r {
            let img = std::fs::read(png).unwrap();
            // PNG IHDR: width and height, big-endian, at bytes 16..24.
            let (w, h) = (u32::from_be_bytes(img[16..20].try_into().unwrap()), u32::from_be_bytes(img[20..24].try_into().unwrap()));
            eprintln!("image: {w}×{h} ({} KB decoded)", (w as u64 * h as u64 * 4) >> 10);
        }
        for e in sup.entries() {
            eprintln!("started {:?} pid {} footprint {} MB; stopping it", e.kind, e.pid, kiln_proc::footprint(e.pid).unwrap_or(0) >> 20);
            let _ = std::fs::OpenOptions::new().create(true).append(true).open(std::env::var("KILN_LIVE_PIDS").unwrap_or("/dev/null".into())).and_then(|mut f| std::io::Write::write_all(&mut f, format!("{} {:?}\n", e.pid, e.kind).as_bytes()));
            assert!(sup.stop(e.pid, kiln_proc::TERM_LADDER), "pid {} still running", e.pid);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
