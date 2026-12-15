//! `ops::build`, `ops::run` and logcat end to end against the fake adb and gradlew in
//! tests/support. The Ctx is built by hand: a temp SDK whose platform-tools/adb is the fake, a
//! temp project whose gradlew is the fake, a temp ledger, and ANDROID_ADB_SERVER_PORT on a closed
//! port so the adb socket path finds no server and every call falls back to the fake CLI. No real
//! device, adb server or Gradle is touched. `track_devices` speaks only the socket protocol, so its
//! test serves a scripted adb server on a port of its own instead.

use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use kiln_android::build::{Opts, Severity};
use kiln_android::{Ctx, adb, env::Env, logcat, ops, project};
use kiln_proc::Supervisor;

const RULES: &str = "\
devices -l\t0\tList of devices attached\\nfake-1         device product:fake model:Fake_Phone device:fake transport_id:1\\n
-s fake-1 shell getprop *\t0\t34\\narm64-v8a,armeabi-v7a\\nFake_AVD\\n
-s fake-1 install -r -t *\t0\tPerforming Streamed Install\\nSuccess\\n
-s fake-1 shell cmd package resolve-activity *\t0\tpriority=0 preferredOrder=0 match=0x108000\\ndev.kiln.fake/.MainActivity\\n
-s fake-1 shell am start -W *\t0\tStatus: ok\\nLaunchState: COLD\\nActivity: dev.kiln.fake/.MainActivity\\nTotalTime: 321\\nWaitTime: 330\\nComplete\\n
-s fake-1 shell pidof dev.kiln.fake\t0\t4242\\n
-s fake-1 logcat -v epoch,uid\t0\t1797267612.100 10150  4100  4100 I Other: not mine\\n1797267612.157 10149  4242  4242 I KilnFake: onCreate\\n
";

const BUILD_OK: &str = "\
> Task :app:compileDebugKotlin
KILN-TASK :app:compileDebugKotlin 1000 1450 EXECUTED
w: file:///p/app/src/main/java/A.kt:3:5 Variable 'x' is never used
KILN-TASK :app:packageDebug 1450 1600 EXECUTED
";

const BUILD_ERR: &str = r#"KILN-TASK :app:processDebugResources 1000 1100 FAILED
AGPBI: {"kind":"error","text":"Android resource linking failed","sources":[{"file":"/p/app/src/main/res/layout/main.xml","position":{"startLine":4,"startColumn":8}}],"tool":"AAPT"}
"#;

struct Fake {
    dir: PathBuf,
    log: PathBuf,
    ctx: Ctx,
}

impl Fake {
    fn new(name: &str, gradle_out: &str, extra: &[(&str, &str)]) -> Fake {
        let support = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/support");
        let dir = std::env::temp_dir().join(format!("kiln-fake-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let (sdk, root) = (dir.join("sdk"), dir.join("p"));
        fs::create_dir_all(sdk.join("platform-tools")).unwrap();
        fs::create_dir_all(root.join("app")).unwrap();
        symlink(support.join("adb"), sdk.join("platform-tools/adb")).unwrap();
        symlink(support.join("gradlew"), root.join("gradlew")).unwrap();
        fs::write(root.join("settings.gradle.kts"), "include(\":app\")\n").unwrap();
        fs::write(
            root.join("app/build.gradle.kts"),
            "plugins { id(\"com.android.application\") }\nandroid { defaultConfig { applicationId = \"dev.kiln.fake\" } }\n",
        )
        .unwrap();
        fs::write(dir.join("rules"), RULES).unwrap();
        fs::write(dir.join("gradle.out"), gradle_out).unwrap();
        let root = root.canonicalize().unwrap();
        let log = dir.join("calls.log");

        // Closed: bound and released, so no adb server answers there.
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let mut vars: Vec<(String, String)> = [
            ("PATH", "/usr/bin:/bin".to_string()),
            ("ANDROID_ADB_SERVER_PORT", port.to_string()),
            ("FAKE_LOG", log.display().to_string()),
            ("FAKE_ADB_RULES", dir.join("rules").display().to_string()),
            ("FAKE_GRADLE_OUT", dir.join("gradle.out").display().to_string()),
            ("FAKE_APP_ID", "dev.kiln.fake".to_string()),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
        vars.retain(|(k, _)| !extra.iter().any(|(e, _)| e == k));
        vars.extend(extra.iter().map(|(k, v)| (k.to_string(), v.to_string())));
        let env = Env {
            sdk,
            sdk_source: "test".into(),
            java_home: dir.join("no-jdk"),
            java_version: 21,
            java_source: "test".into(),
            warnings: vec![],
            vars,
        };
        let sup = Arc::new(Supervisor::open(dir.join("ledger.json")).unwrap());
        let ctx = Ctx { env, project: project::open(&root).unwrap(), sup, offline: true };
        Fake { dir, log, ctx }
    }

    fn calls(&self) -> Vec<String> {
        fs::read_to_string(&self.log).unwrap_or_default().lines().map(String::from).collect()
    }
}

impl Drop for Fake {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn ignore(_: &str, _: &kiln_android::build::Line) {}

/// Remove `~/Library/Caches/Kiln/projects/<hash>` of a temp project (the sync's and build's logs).
fn drop_logs(log: &Path) {
    let project = log.parent().and_then(Path::parent).unwrap();
    assert!(project.parent().unwrap().ends_with("Kiln/projects"), "{}", log.display());
    let _ = fs::remove_dir_all(project);
}

#[test]
fn build_end_to_end() {
    let f = Fake::new("build", BUILD_OK, &[]);
    let root = &f.ctx.project.root;
    let (b, trace) = ops::build(&f.ctx, &Opts::default(), &AtomicBool::new(false), &mut ignore).unwrap();
    drop_logs(&b.log);
    assert!(b.success && !b.cancelled, "{b:?}");
    let tasks: Vec<_> = b.tasks.iter().map(|t| (t.path.as_str(), t.end_ms - t.start_ms)).collect();
    assert_eq!(tasks, [(":app:compileDebugKotlin", 450), (":app:packageDebug", 150)]);
    assert_eq!(b.problems.len(), 1);
    assert_eq!((b.problems[0].severity, b.problems[0].line, b.problems[0].col), (Severity::Warning, Some(3), Some(5)));
    assert_eq!(b.apks, [root.join("app/build/outputs/apk/debug/app-debug.apk")]);
    assert_eq!(b.application_id.as_deref(), Some("dev.kiln.fake"));
    assert!(trace.is_some_and(|t| t.exists()));
    assert!(root.join(".kiln/last-build.json").exists());
    // The sync recorded the classpath the symbol index reads its library jars from.
    let deps = fs::read_to_string(root.join(".kiln/deps-app-debug.json")).unwrap();
    assert!(deps.contains("/fake/b-1.jar"), "{deps}");

    let calls = f.calls();
    assert_eq!(calls.len(), 3, "{calls:?}");
    assert!(calls[0].starts_with("gradlew ") && calls[0].ends_with(" --offline kilnDumpModels"), "{}", calls[0]);
    assert!(calls[1].contains(":app:kilnDumpDependencies -Pkiln.variant=debug"), "{}", calls[1]);
    for want in ["--configuration-cache", "--init-script", "--offline", ":app:assembleDebug"] {
        assert!(calls[2].contains(want), "{want} missing: {}", calls[2]);
    }
    assert!(!calls[2].contains("android.injected.build.api"), "no device, no target api");
}

#[test]
fn failed_build_reports_problems() {
    let f = Fake::new("fail", BUILD_ERR, &[("FAKE_GRADLE_EXIT", "1")]);
    let (b, _) = ops::build(&f.ctx, &Opts::default(), &AtomicBool::new(false), &mut ignore).unwrap();
    drop_logs(&b.log);
    assert!(!b.success && !b.cancelled);
    assert!(b.apks.is_empty());
    let p = &b.problems[0];
    assert_eq!((p.severity, p.line, p.col, p.source.as_str()), (Severity::Error, Some(5), Some(9), "AGPBI:AAPT"));
    assert_eq!(p.file.as_deref(), Some(Path::new("/p/app/src/main/res/layout/main.xml")));
}

#[test]
fn run_end_to_end() {
    let f = Fake::new("run", BUILD_OK, &[]);
    let r = ops::run(&f.ctx, &Opts::default(), None, &AtomicBool::new(false), &mut ignore).unwrap();
    drop_logs(&r.build.log);
    assert!(r.build.success);
    assert_eq!(r.serial, "fake-1");
    assert_eq!(r.install, Some(adb::Install::Installed));
    let l = r.launch.unwrap();
    assert_eq!(l.component, "dev.kiln.fake/.MainActivity");
    assert_eq!((l.total_time_ms, l.launch_state.as_deref(), l.pid), (Some(321), Some("COLD"), Some(4242)));
    assert!(r.trace.is_some_and(|t| t.exists()));

    let calls = f.calls();
    // The socket found no server on the closed port, so devices came from the fake CLI.
    assert!(calls.contains(&"adb devices -l".to_string()), "{calls:?}");
    let gradle = calls.iter().find(|c| c.contains(":app:assembleDebug")).unwrap();
    assert!(gradle.contains("-Pandroid.injected.build.api=34 -Pandroid.injected.build.abi=arm64-v8a"), "{gradle}");
    let apk = f.ctx.project.root.join("app/build/outputs/apk/debug/app-debug.apk");
    assert!(calls.contains(&format!("adb -s fake-1 install -r -t {}", apk.display())), "{calls:?}");
    assert!(calls.iter().any(|c| c.starts_with("adb -s fake-1 shell am start -W -S -n dev.kiln.fake/.MainActivity")));
}

#[test]
fn cancel_stops_gradlew() {
    let f = Fake::new("cancel", BUILD_OK, &[("FAKE_GRADLE_SLEEP", "30")]);
    let cancel = AtomicBool::new(false);
    let t = Instant::now();
    let b = std::thread::scope(|s| {
        s.spawn(|| {
            std::thread::sleep(Duration::from_millis(500));
            cancel.store(true, Ordering::SeqCst);
        });
        ops::build(&f.ctx, &Opts::default(), &cancel, &mut ignore).unwrap().0
    });
    drop_logs(&b.log);
    assert!(b.cancelled && !b.success);
    // SIGINT ended it: well inside the ladder's 10 s before SIGKILL.
    assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());
    // Only Gradle entries: a Kotlin daemon another build starts meanwhile may be adopted.
    assert!(!f.ctx.sup.entries().iter().any(|e| e.kind == kiln_proc::Kind::Gradle), "gradlew left the ledger");
}

#[test]
fn logcat_follows_the_app() {
    let f = Fake::new("logcat", "", &[]);
    let filter = logcat::Filter { package: Some("dev.kiln.fake".into()), ..Default::default() };
    let mut got = Vec::new();
    logcat::stream(&f.ctx, "fake-1", &filter, &AtomicBool::new(false), &mut |e| {
        got.push((e.pid, e.tag.clone(), e.msg.clone()));
        false
    })
    .unwrap();
    assert_eq!(got, [(4242, "KilnFake".to_string(), "onCreate".to_string())]);
}

/// `host:track-devices-l` from a scripted adb server: the list on connect, then after a hotplug.
#[test]
fn track_devices_follows_hotplug() {
    use std::io::{Read, Write};
    let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = server.local_addr().unwrap().port().to_string();
    std::thread::spawn(move || {
        let (mut c, _) = server.accept().unwrap();
        let mut len = [0; 4];
        c.read_exact(&mut len).unwrap();
        let mut service = vec![0; usize::from_str_radix(std::str::from_utf8(&len).unwrap(), 16).unwrap()];
        c.read_exact(&mut service).unwrap();
        assert_eq!(service, b"host:track-devices-l");
        c.write_all(b"OKAY").unwrap();
        for list in ["fake-1 device product:fake model:Fake_Phone\n", "fake-1 device product:fake model:Fake_Phone\nfake-2 offline\n"] {
            write!(c, "{:04x}{list}", list.len()).unwrap();
        }
        let _ = c.read(&mut [0]); // hold the stream open until the client hangs up
    });
    let f = Fake::new("track", "", &[("ANDROID_ADB_SERVER_PORT", &port)]);
    let mut seen = Vec::new();
    adb::track_devices(&f.ctx.env, &AtomicBool::new(false), &mut |ds| {
        seen.push(ds.iter().map(|d| format!("{} {}", d.serial, d.state)).collect::<Vec<_>>());
        seen.len() < 2
    })
    .unwrap();
    assert_eq!(seen, [vec!["fake-1 device"], vec!["fake-1 device", "fake-2 offline"]]);
    assert!(f.calls().is_empty(), "the CLI was not needed");
}
