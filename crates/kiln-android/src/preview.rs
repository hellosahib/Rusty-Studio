//! Light Compose previews (D13): one `@Preview` rendered to a PNG by the Android CLI
//! (`android preview render`), out of process, through the supervisor (`Kind::Preview`).

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};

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

/// `android --no-metrics preview render --format=json -o <out> --fqn=<fqn> :<module>[@<variant>]
/// -- -Dorg.gradle.java.home=<jdk>`. The JDK is Rusty Studio's, so the build runs on its Gradle
/// daemon instead of starting a second one under the CLI's own JDK.
pub fn job(root: &Path, cli: &Path, java_home: &Path, fqn: &str, module: &str, variant: Option<&str>) -> Job {
    let target = match variant {
        Some(v) => format!("{module}@{v}"),
        None => module.to_string(),
    };
    let args = [
        "--no-metrics".to_string(),
        "preview".into(),
        "render".into(),
        "--format=json".into(),
        "-o".into(),
        out_dir(root).to_string_lossy().into_owned(),
        format!("--fqn={fqn}"),
        target,
        "--".into(),
        format!("-Dorg.gradle.java.home={}", java_home.display()),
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
/// pid while it runs (0 otherwise), so its window can stop it. Ok is the PNG; Err is the first
/// compiler error line (`e: file:///…:line:col message`), else the CLI's error.
pub fn run(env: &Env, sup: &Supervisor, job: &Job, pid: &AtomicU32) -> Result<PathBuf, String> {
    let t0 = now_us();
    let (mut out, child) = {
        // stdout and stderr share one pipe, as the feasibility run read them.
        let (r, w) = std::io::pipe().map_err(|e| e.to_string())?;
        let mut cmd: Command = env.command(&job.cli);
        cmd.args(&job.args).current_dir(&job.root);
        cmd.stdout(w.try_clone().map_err(|e| e.to_string())?).stderr(w);
        let child = sup.spawn(Kind::Preview, &mut cmd).map_err(|e| format!("{}: {e}", job.cli.display()))?;
        (r, child) // `cmd` drops here with our copies of the write end, so the read sees EOF
    };
    let mut child = child;
    pid.store(child.id(), Ordering::Relaxed);
    let mut text = Vec::new();
    let _ = out.read_to_end(&mut text);
    let status = child.wait();
    sup.forget(child.id());
    pid.store(0, Ordering::Relaxed);
    adopt_daemons(sup, t0);
    let text = String::from_utf8_lossy(&text);
    parse(&text).map_err(|e| match status {
        Ok(s) if !s.success() && e.is_empty() => format!("android preview render failed ({s})"),
        _ => e,
    })
}

fn now_us() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_micros() as u64).unwrap_or(0)
}

/// A render whose build found no idle Gradle daemon on Rusty Studio's JDK starts one, and the
/// compile may start a Kotlin daemon; both outlive the CLI. Record them as builds do (started
/// after the render did and unknown to the ledger), so they are stopped like any other.
fn adopt_daemons(sup: &Supervisor, since_us: u64) {
    let known: Vec<u32> = sup.entries().iter().map(|e| e.pid).collect();
    for (class, kind) in [
        ("org.gradle.launcher.daemon.bootstrap.GradleDaemon", Kind::GradleDaemon),
        ("org.jetbrains.kotlin.daemon.KotlinCompileDaemon", Kind::KotlinDaemon),
    ] {
        for p in kiln_proc::find_by_arg("java", class) {
            if !known.contains(&p) && kiln_proc::start_time(p).is_some_and(|t| t >= since_us) {
                let _ = sup.adopt(kind, p);
            }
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
    image_path: Option<PathBuf>,
}

/// The CLI's output: progress and "Build log:" lines, then the JSON from the first line that is
/// exactly `{`. Ok is the first result's image; Err the first `e: ` line, else `globalError`,
/// else empty (the caller names the exit status).
pub fn parse(text: &str) -> Result<PathBuf, String> {
    let json = text.find("\n{\n").map(|i| &text[i + 1..]).or(text.strip_prefix("{\n").map(|_| text));
    let out = json.and_then(|j| serde_json::Deserializer::from_str(j).into_iter::<Output>().next()?.ok());
    if let Some(o) = &out
        && o.success
        && let Some(p) = o.results.iter().find_map(|r| r.image_path.clone())
    {
        return Ok(p);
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
        assert_eq!(parse(out), Ok(PathBuf::from("/o/a/BKt/P_748aa731_0.png")));
    }

    #[test]
    fn parse_failure_prefers_the_compiler_line() {
        let out = "> Task :app:compileDebugKotlin FAILED\ne: file:///p/app/src/main/java/a/B.kt:32:34 Unresolved reference 'nope'.\ne: file:///p/B.kt:40:1 second\n{\n  \"success\": false,\n  \"globalError\": \"Runfiles command failed with exit code 1\",\n  \"results\": []\n}\n";
        assert_eq!(parse(out), Err("e: file:///p/app/src/main/java/a/B.kt:32:34 Unresolved reference 'nope'.".into()));
        let out = "{\n\"success\": false, \"globalError\": \"Runfiles command failed with exit code 1\", \"results\": []}\n";
        assert_eq!(parse(out), Err("Runfiles command failed with exit code 1".into()));
        assert_eq!(parse("android: unknown command\n"), Err(String::new()));
    }

    #[test]
    fn command_line() {
        let j = job(Path::new("/p"), Path::new("/bin/android"), Path::new("/jdk 21"), "a.BKt.P", ":app", Some("debug"));
        assert_eq!(
            j.line(),
            "/bin/android --no-metrics preview render --format=json -o /p/.kiln/previews --fqn=a.BKt.P :app@debug -- '-Dorg.gradle.java.home=/jdk 21'"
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
}
