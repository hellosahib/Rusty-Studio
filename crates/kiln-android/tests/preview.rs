//! `preview::run` against the fake Android CLI in tests/support: success, a compile error, and
//! no CLI on PATH. The child goes through a temp ledger, and is gone from it afterwards.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use kiln_android::env::Env;
use kiln_android::preview;
use kiln_proc::Supervisor;

struct Fake {
    dir: PathBuf,
    root: PathBuf,
    env: Env,
    sup: Supervisor,
}

impl Fake {
    fn new(name: &str, path: &Path, extra: &[(&str, &str)]) -> Fake {
        let dir = std::env::temp_dir().join(format!("kiln-fake-preview-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let root = dir.join("p");
        fs::create_dir_all(&root).unwrap();
        let root = root.canonicalize().unwrap();
        let mut vars = vec![
            ("PATH".to_string(), format!("{}:/usr/bin:/bin", path.display())),
            ("FAKE_LOG".to_string(), dir.join("calls.log").display().to_string()),
        ];
        vars.extend(extra.iter().map(|(k, v)| (k.to_string(), v.to_string())));
        let env = Env {
            sdk: dir.join("sdk"),
            sdk_source: "test".into(),
            java_home: PathBuf::from("/fake/jdk"),
            java_version: 21,
            java_source: "test".into(),
            warnings: vec![],
            vars,
        };
        let sup = Supervisor::open(dir.join("ledger.json")).unwrap();
        Fake { dir, root, env, sup }
    }

    fn render(&self) -> (Result<PathBuf, String>, String) {
        let cli = preview::cli(&self.env).expect("the fake CLI is on PATH");
        let job = preview::job(&self.root, &cli, &self.env.java_home, "com.example.MainKt.GreetingPreview", ":app", Some("debug"));
        let pid = AtomicU32::new(0);
        let r = preview::run(&self.env, &self.sup, &job, &pid, &mut Vec::new()).map(|(png, _)| png);
        assert_eq!(pid.load(Ordering::Relaxed), 0);
        assert!(self.sup.entries().is_empty(), "left in the ledger: {:?}", self.sup.entries());
        (r, fs::read_to_string(self.dir.join("calls.log")).unwrap_or_default())
    }
}

impl Drop for Fake {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn support() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/support")
}

#[test]
fn renders_one_preview() {
    let f = Fake::new("ok", &support(), &[]);
    let (r, calls) = f.render();
    let png = f.root.join(".kiln/previews/com/example/MainKt/GreetingPreview_fake_0.png");
    assert_eq!(r, Ok(png.clone()));
    assert!(png.exists());
    assert_eq!(preview::latest_png(&preview::out_dir(&f.root), "com.example.MainKt.GreetingPreview"), Some(png));
    let want = format!(
        "{} android --no-metrics preview render --daemon --format=json -o {}/.kiln/previews --fqn=com.example.MainKt.GreetingPreview :app@debug -- -Dorg.gradle.java.home=/fake/jdk -Dorg.gradle.daemon.idletimeout=900000\n",
        f.root.display(),
        f.root.display()
    );
    assert_eq!(calls, want, "one render, one --fqn, run from the project root");
}

#[test]
fn compile_error_is_the_first_e_line() {
    let line = "e: file:///p/app/src/main/java/com/example/Main.kt:32:34 Unresolved reference 'nope'.";
    let f = Fake::new("err", &support(), &[("FAKE_ANDROID_ERROR", line)]);
    assert_eq!(f.render().0, Err(line.to_string()));
    assert!(!f.root.join(".kiln/previews/com").exists());
}

#[test]
fn no_cli_on_path() {
    let f = Fake::new("none", Path::new("/nonexistent"), &[]);
    assert_eq!(preview::cli(&f.env), None);
}

/// `--daemon` renders: the renderer our CLI starts is adopted; a second render, reusing it, adds
/// nothing. Two windows hold it: the first to let go stops nothing, the last stops it by pid. A
/// renderer something else started is never adopted, so never stopped.
#[test]
fn renderer_is_ours_by_parentage_and_stops_with_the_last_holder() {
    let tmp = std::env::temp_dir().join(format!("kiln-fake-renderer-{}", std::process::id()));
    let bin = tmp.join("packs/1/preview/renderer");
    fs::create_dir_all(bin.parent().unwrap()).unwrap();
    // A native program at .../preview/renderer, like the real one. (A copy of /bin/sleep is
    // killed by code signing.) `cc` is the linker the build already needs.
    let mut cc = std::process::Command::new("cc").args(["-x", "c", "-o"]).arg(&bin).arg("-").stdin(std::process::Stdio::piped()).spawn().unwrap();
    std::io::Write::write_all(&mut cc.stdin.take().unwrap(), b"#include <unistd.h>\nint main(void) { sleep(60); return 0; }\n").unwrap();
    assert!(cc.wait().unwrap().success());
    let f = Fake::new("renderer", &support(), &[("FAKE_RENDERER", bin.to_str().unwrap())]);
    let cli = preview::cli(&f.env).unwrap();
    let job = preview::job(&f.root, &cli, &f.env.java_home, "com.example.MainKt.GreetingPreview", ":app", None);
    let render = || preview::run(&f.env, &f.sup, &job, &AtomicU32::new(0), &mut Vec::new());
    let renderers = || f.sup.entries().into_iter().filter(|e| preview::is_renderer(e.pid)).map(|e| e.pid).collect::<Vec<_>>();
    let alive = |pid: u32| unsafe { libc_kill(pid as i32, 0) } == 0;

    preview::hold(&f.sup);
    assert!(render().is_ok());
    let r = renderers();
    assert_eq!(r.len(), 1, "the renderer our CLI started is in the ledger: {:?}", f.sup.entries());
    assert!(render().is_ok());
    assert_eq!(renderers(), r, "a second render reuses it and adds nothing");
    preview::hold(&f.sup);
    assert_eq!(preview::let_go(&f.sup), Vec::<u32>::new(), "another window still holds it");
    assert!(alive(r[0]));
    assert_eq!(preview::let_go(&f.sup), r, "the last holder stops it");
    assert!(!alive(r[0]) && f.sup.entries().is_empty());

    // Started by something else: not a descendant of our CLI.
    let mut other = std::process::Command::new(&bin).arg("60").spawn().unwrap();
    preview::hold(&f.sup);
    assert!(render().is_ok());
    assert!(renderers().is_empty());
    assert!(preview::let_go(&f.sup).is_empty());
    assert!(alive(other.id()), "never ours, never stopped");
    other.kill().unwrap();
    other.wait().unwrap();
    let _ = fs::remove_dir_all(&tmp);
}

unsafe extern "C" {
    #[link_name = "kill"]
    fn libc_kill(pid: i32, sig: i32) -> i32;
}
