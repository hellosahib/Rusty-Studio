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
        let r = preview::run(&self.env, &self.sup, &job, &pid, &mut Vec::new());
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
        "{} android --no-metrics preview render --daemon --format=json -o {}/.kiln/previews --fqn=com.example.MainKt.GreetingPreview :app@debug -- -Dorg.gradle.java.home=/fake/jdk\n",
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

/// Renders keep the renderer (`--daemon`); `release` asks the CLI to stop it, through the ledger.
#[test]
fn renders_keep_the_renderer_and_release_stops_it() {
    let f = Fake::new("release", &support(), &[]);
    let (r, calls) = f.render();
    assert!(r.is_ok(), "{r:?}");
    assert!(calls.contains("preview render --daemon "), "{calls}");
    let cli = preview::cli(&f.env).unwrap();
    preview::release(&f.env, &f.sup, &cli, &f.root).unwrap();
    assert!(fs::read_to_string(f.dir.join("calls.log")).unwrap().lines().last().unwrap().ends_with("android --no-metrics preview release"));
    assert!(f.sup.entries().is_empty(), "left in the ledger: {:?}", f.sup.entries());
}
