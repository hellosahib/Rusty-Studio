//! Running Devices, both paths, measured the same way on one emulator (docs/report.md Q1):
//! `cargo run -p kiln-emu --example bench -- <grpc|screencap> [seconds]`.
//!
//! Each frame gets the work the app does before it can draw it: screencap decodes the PNG and
//! scales it to 480 px; both swap RGBA to BGRA. Phases: a static screen, the launcher's app
//! drawer opening and closing (driven by `adb shell input swipe`, the same for both paths),
//! 20 volume-key presses timed to the first changed frame, then 10 s with the stream dropped.

use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use kiln_android::{device, emulator};

const WIDTH: u32 = 480;
/// The app's screencap rate (kiln-app workspace/devices.rs).
const SCREENCAP_FPS: f64 = 4.0;

enum Source {
    Grpc(kiln_emu::Stream),
    Screencap(std::sync::mpsc::Receiver<anyhow::Result<device::Frame>>),
}

impl Source {
    /// The next frame as the app would draw it (BGRA, 480 px wide), or None on timeout.
    fn next(&self, timeout: Duration) -> Option<Vec<u8>> {
        let mut px = match self {
            Source::Grpc(s) => s.next(timeout)?.unwrap().rgba,
            Source::Screencap(rx) => {
                let f = rx.recv_timeout(timeout).ok()?.unwrap();
                let img = image::load_from_memory_with_format(&f.png, image::ImageFormat::Png).unwrap();
                let h = img.height() * WIDTH / img.width();
                img.thumbnail(WIDTH, h).into_rgba8().into_raw()
            }
        };
        for p in px.as_chunks_mut::<4>().0 {
            p.swap(0, 2);
        }
        Some(px)
    }
}

/// CPU seconds of `pid` from ps (`[[h:]m:]s.ss`).
fn cpu(pid: u32) -> f64 {
    let o = Command::new("ps").args(["-o", "time=", "-p", &pid.to_string()]).output().unwrap();
    String::from_utf8_lossy(&o.stdout).trim().split(':').fold(0., |acc, p| acc * 60. + p.parse::<f64>().unwrap_or(0.))
}

/// This process plus its reaped children (the `adb exec-out` per screencap frame).
fn own_cpu() -> f64 {
    let t = |who| {
        let mut r: libc::rusage = unsafe { std::mem::zeroed() };
        unsafe { libc::getrusage(who, &mut r) };
        let tv = |v: libc::timeval| v.tv_sec as f64 + v.tv_usec as f64 / 1e6;
        tv(r.ru_utime) + tv(r.ru_stime)
    };
    t(libc::RUSAGE_SELF) + t(libc::RUSAGE_CHILDREN)
}

fn threads() -> usize {
    let o = Command::new("ps").args(["-M", "-p", &std::process::id().to_string()]).output().unwrap();
    String::from_utf8_lossy(&o.stdout).lines().count().saturating_sub(1)
}

struct Meter {
    emu: u32,
    adb: Option<u32>,
    t: Instant,
    own: f64,
    emu_cpu: f64,
    adb_cpu: f64,
    foot: Vec<u64>,
    emu_foot: Vec<u64>,
}

impl Meter {
    fn start(emu: u32, adb: Option<u32>) -> Self {
        Meter { emu, adb, t: Instant::now(), own: own_cpu(), emu_cpu: cpu(emu), adb_cpu: adb.map_or(0., cpu), foot: vec![], emu_foot: vec![] }
    }
    fn sample(&mut self) {
        self.foot.push(kiln_proc::footprint(std::process::id()).unwrap_or(0));
        self.emu_foot.push(kiln_proc::footprint(self.emu).unwrap_or(0));
    }
    fn report(&self, name: &str, frames: usize) {
        let s = self.t.elapsed().as_secs_f64();
        let pct = |c: f64| 100. * c / s;
        let mb = |v: &[u64], f: fn(&[u64]) -> u64| f(v) as f64 / 1048576.;
        let avg = |v: &[u64]| v.iter().sum::<u64>() / v.len().max(1) as u64;
        let max = |v: &[u64]| v.iter().copied().max().unwrap_or(0);
        println!(
            "{name}: {frames} frames in {s:.1} s = {:.2} fps | rusty cpu {:.1}% footprint avg {:.0} MB max {:.0} MB | emulator cpu {:.1}% footprint avg {:.0} MB | adb server cpu {:.1}%",
            frames as f64 / s,
            pct(own_cpu() - self.own),
            mb(&self.foot, avg),
            mb(&self.foot, max),
            pct(cpu(self.emu) - self.emu_cpu),
            mb(&self.emu_foot, avg),
            pct(self.adb.map_or(0., cpu) - self.adb_cpu),
        );
    }
}

/// Count frames for `secs`, sampling memory once a second.
fn run(src: &Source, m: &mut Meter, secs: u64) -> usize {
    let end = Instant::now() + Duration::from_secs(secs);
    let (mut n, mut tick) = (0, Instant::now());
    while Instant::now() < end {
        if src.next(Duration::from_millis(100)).is_some() {
            n += 1;
        }
        if tick.elapsed() >= Duration::from_secs(1) {
            m.sample();
            tick = Instant::now();
        }
    }
    n
}

fn adb(env: &kiln_android::env::Env, serial: &str, args: &[&str]) {
    let mut c = env.command(env.adb());
    c.args(["-s", serial, "shell"]).args(args).stdout(std::process::Stdio::null());
    let _ = c.status();
}

fn main() {
    let mut args = std::env::args().skip(1);
    let mode = args.next().unwrap_or_default();
    let secs: u64 = args.next().and_then(|s| s.parse().ok()).unwrap_or(60);
    let env = kiln_android::env::detect(std::path::Path::new(env!("CARGO_MANIFEST_DIR"))).unwrap();
    let sup = kiln_proc::Supervisor::open(kiln_proc::Supervisor::default_ledger_path()).unwrap();
    let serial = "emulator-5554".to_string();
    let emu = emulator::running(&env).into_iter().find(|r| r.serial() == serial).expect("no discovery file for emulator-5554").pid;
    let adb_pid = kiln_proc::find_by_arg("adb", "fork-server").first().copied();
    adb(&env, &serial, &["input", "keyevent", "KEYCODE_HOME"]);
    std::thread::sleep(Duration::from_secs(5));

    let mut m = Meter::start(emu, adb_pid);
    std::thread::sleep(Duration::from_secs(10));
    m.sample();
    m.report("baseline (no stream)", 0);

    let threads_before = threads();
    let src = match mode.as_str() {
        "grpc" => {
            let (port, token) = emulator::grpc_endpoint(&env, &sup, &serial).expect("no gRPC endpoint");
            Source::Grpc(kiln_emu::open(port, &token, WIDTH).unwrap())
        }
        "screencap" => Source::Screencap(device::frames(env.clone(), serial.clone(), SCREENCAP_FPS)),
        _ => panic!("usage: bench <grpc|screencap> [seconds]"),
    };

    let mut m = Meter::start(emu, adb_pid);
    let n = run(&src, &mut m, secs);
    m.report("steady (static launcher)", n);
    let threads_streaming = threads();

    // The app drawer opens and closes once a second: a 300 ms swipe, then the settle.
    let stop = Arc::new(AtomicBool::new(false));
    let driver = {
        let (stop, env, serial) = (stop.clone(), env.clone(), serial.clone());
        std::thread::spawn(move || {
            let mut up = true;
            while !stop.load(Ordering::Relaxed) {
                let (a, b) = if up { ("2600", "800") } else { ("800", "2600") };
                adb(&env, &serial, &["input", "swipe", "720", a, "720", b, "300"]);
                up = !up;
                std::thread::sleep(Duration::from_millis(500));
            }
        })
    };
    let mut m = Meter::start(emu, adb_pid);
    let n = run(&src, &mut m, secs);
    m.report("animating (app drawer open/close)", n);
    stop.store(true, Ordering::Relaxed);
    driver.join().unwrap();
    adb(&env, &serial, &["input", "keyevent", "KEYCODE_HOME"]);
    std::thread::sleep(Duration::from_secs(2));

    // Input to the first changed frame, through each path's own input route.
    let (mut lat, mut last) = (Vec::new(), None);
    for i in 0..20 {
        let (w3c, code) = if i % 2 == 0 { ("AudioVolumeUp", "KEYCODE_VOLUME_UP") } else { ("AudioVolumeDown", "KEYCODE_VOLUME_DOWN") };
        // The newest frame of a settled screen is the reference (gRPC sends none while nothing
        // changes, so the last one seen stands).
        let settle = Instant::now() + Duration::from_millis(600);
        while Instant::now() < settle {
            if let Some(f) = src.next(Duration::from_millis(50)) {
                last = Some(f);
            }
        }
        let t = Instant::now();
        match &src {
            Source::Grpc(s) => s.send(kiln_emu::Input::Key(w3c.into())),
            Source::Screencap(_) => {
                let (env, serial) = (env.clone(), serial.clone());
                std::thread::spawn(move || device::key(&env, &serial, code).unwrap());
            }
        }
        let deadline = t + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Some(f) = src.next(Duration::from_millis(50)) {
                if last.as_ref() != Some(&f) {
                    lat.push(t.elapsed().as_secs_f64() * 1000.);
                    break;
                }
                last = Some(f);
            }
        }
        std::thread::sleep(Duration::from_millis(700));
    }
    lat.sort_by(f64::total_cmp);
    let pc = |p: f64| lat.get(((lat.len() as f64 * p).ceil() as usize).saturating_sub(1)).copied().unwrap_or(f64::NAN);
    println!("input→frame: {} of 20 samples, p50 {:.0} ms, p95 {:.0} ms, all {:?}", lat.len(), pc(0.5), pc(0.95), lat.iter().map(|v| *v as u32).collect::<Vec<_>>());

    // The pane hidden: the stream dropped. Its thread (and for gRPC, the runtime) must be gone.
    drop(src);
    std::thread::sleep(Duration::from_secs(1));
    let mut m = Meter::start(emu, adb_pid);
    std::thread::sleep(Duration::from_secs(10));
    m.sample();
    m.report("idle (stream dropped)", 0);
    println!("threads: {threads_before} before the stream, {threads_streaming} while streaming, {} after it was dropped", threads());
}
