//! AVDs, and booting and stopping an emulator Kiln owns.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use kiln_proc::{Kind, TERM_LADDER};

use crate::{Ctx, adb, cache_dir, home, output_timeout, property};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Avd {
    pub name: String,
    pub dir: PathBuf,
    /// `avd.ini.displayname`, e.g. "Pixel 6 Pro".
    pub display_name: Option<String>,
    /// `abi.type`, e.g. arm64-v8a.
    pub abi: Option<String>,
    /// `hw.lcd.width`, `hw.lcd.height`, `hw.lcd.density`.
    pub lcd: Option<(u32, u32, u32)>,
    /// `hw.ramSize` in MB.
    pub ram_mb: Option<u32>,
    pub play_store: bool,
    /// From `image.sysdir.1` (`system-images/android-35/...`), else the `.ini`'s `target`: "35",
    /// "36.1", or a codename.
    pub api: Option<String>,
}

/// From `<avd home>/*.ini` and each `<name>.avd/config.ini`; the home honours
/// `ANDROID_AVD_HOME` and `ANDROID_USER_HOME` like the SDK tools do.
pub fn avds() -> Vec<Avd> {
    avds_in(&crate::avd::avd_home())
}

fn avds_in(dir: &Path) -> Vec<Avd> {
    let Ok(rd) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<Avd> = rd
        .filter_map(|e| {
            let p = e.ok()?.path();
            if p.extension()? != "ini" {
                return None;
            }
            let name = p.file_stem()?.to_string_lossy().into_owned();
            let ini = fs::read_to_string(&p).unwrap_or_default();
            // `path` is absolute and goes stale when the home folder moves; `path.rel` is
            // relative to ~/.android.
            let avd_dir = property(&ini, "path")
                .map(PathBuf::from)
                .filter(|d| d.is_dir())
                .or_else(|| {
                    let rel = property(&ini, "path.rel")?;
                    Some(dir.parent()?.join(rel)).filter(|d| d.is_dir())
                })
                .unwrap_or_else(|| dir.join(format!("{name}.avd")));
            let config = fs::read_to_string(avd_dir.join("config.ini")).unwrap_or_default();
            Some(details(name, avd_dir, &ini, &config))
        })
        .collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

fn details(name: String, dir: PathBuf, ini: &str, config: &str) -> Avd {
    let num = |k: &str| -> Option<u32> {
        let v = property(config, k)?;
        let digits: String = v.chars().take_while(char::is_ascii_digit).collect();
        let n: u32 = digits.parse().ok()?;
        // hw.ramSize is MB, sometimes written "2G" or "2048M".
        Some(if v[digits.len()..].trim().eq_ignore_ascii_case("G") {
            n * 1024
        } else {
            n
        })
    };
    let api_of = |s: &str| {
        s.split(['/', '\\'])
            .find_map(|seg| seg.strip_prefix("android-"))
            .map(|a| a.split('-').next().unwrap_or(a).to_string())
            .filter(|a| !a.is_empty())
    };
    Avd {
        display_name: property(config, "avd.ini.displayname"),
        abi: property(config, "abi.type"),
        lcd: (|| {
            Some((
                num("hw.lcd.width")?,
                num("hw.lcd.height")?,
                num("hw.lcd.density")?,
            ))
        })(),
        ram_mb: num("hw.ramSize"),
        play_store: property(config, "PlayStore.enabled")
            .is_some_and(|v| v == "true" || v == "yes"),
        api: property(config, "image.sysdir.1")
            .and_then(|s| api_of(&s))
            .or_else(|| property(ini, "target").and_then(|t| api_of(&t))),
        name,
        dir,
    }
}

fn boot_args(avd: &str, port: u16, headless: bool) -> Vec<String> {
    // A headless emulator starts no gRPC server unless asked for a port (Studio's convention:
    // console 5554 → gRPC 8554). If that port is taken it starts without one; screencap remains.
    let grpc = (port + 3000).to_string();
    let port = port.to_string();
    let mut a = vec![
        "-avd",
        avd,
        "-port",
        &port,
        "-netdelay",
        "none",
        "-netspeed",
        "full",
        "-grpc",
        &grpc,
        "-grpc-use-token",
    ];
    if headless {
        a.extend(["-no-window", "-read-only"]);
    }
    a.into_iter().map(String::from).collect()
}

/// The lowest console port (even, 5554–5682) whose serial adb does not list.
fn free_port(serials: &[String]) -> Option<u16> {
    (5554..=5682)
        .step_by(2)
        .find(|p| !serials.iter().any(|s| *s == format!("emulator-{p}")))
}

fn serial_port(serial: &str) -> Option<u16> {
    serial.strip_prefix("emulator-")?.parse().ok()
}

/// Boot `-avd <name> -port <free> -netdelay none -netspeed full -grpc <port+3000> -grpc-use-token` (plus
/// `-no-window -read-only` when headless) through the supervisor as Kind::Emulator, wait until
/// sys.boot_completed is 1 (180 s), and return the serial. The serial comes from the emulator's
/// discovery file, matched by `avd.id`; `-port` stays as the fallback, because an emulator that
/// writes no discovery file (seen on this Mac without `-grpc-use-token`) still gets a known one.
pub fn boot(ctx: &Ctx, avd: &str, headless: bool) -> anyhow::Result<String> {
    let serials: Vec<String> = adb::devices(&ctx.env)?
        .into_iter()
        .map(|d| d.serial)
        .collect();
    let port = free_port(&serials).context("no free emulator port")?;
    let mut serial = format!("emulator-{port}");
    let before: Vec<u32> = running(&ctx.env).iter().map(|r| r.pid).collect();
    // The emulator talks a lot; its output goes to a file, not a pipe nobody drains.
    let log = cache_dir().join(format!("emulator-{port}.log"));
    fs::create_dir_all(cache_dir())?;
    let out = fs::File::create(&log)?;
    let mut cmd = ctx.env.command(ctx.env.emulator());
    cmd.args(boot_args(avd, port, headless))
        .stdout(Stdio::from(out.try_clone()?))
        .stderr(Stdio::from(out));
    let mut child = ctx.sup.spawn(Kind::Emulator, &mut cmd)?;
    let deadline = Instant::now() + Duration::from_secs(180);
    let mut discovered = false;
    loop {
        if let Some(status) = child.try_wait()? {
            ctx.sup.forget(child.id());
            bail!("the emulator exited ({status}); see {}", log.display());
        }
        if !discovered && let Some(r) = ours(&running(&ctx.env), avd, child.id(), &before) {
            serial = r.serial();
            discovered = true;
        }
        let mut c = ctx.env.command(ctx.env.adb());
        c.args(["-s", &serial, "shell", "getprop", "sys.boot_completed"]);
        if output_timeout(&mut c, Duration::from_secs(5))
            .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).trim() == "1")
        {
            break;
        }
        if Instant::now() >= deadline {
            bail!("{serial} did not finish booting in 180 s");
        }
        std::thread::sleep(Duration::from_secs(1));
    }
    // Reap it whenever it exits; the ledger entry keeps tracking it meanwhile.
    std::thread::spawn(move || child.wait());
    Ok(serial)
}

/// A running emulator's discovery file, `pid_<pid>_info.ini` (`pid_<pid>.ini` also read).
#[derive(Clone, Debug, PartialEq)]
pub struct Running {
    pub pid: u32,
    /// `avd.id`: the AVD's id (the `.ini` file's stem).
    pub avd_id: String,
    pub avd_name: Option<String>,
    /// `port.serial`: the console port, so the adb serial is `emulator-<port>`.
    pub port: u16,
    pub adb_port: Option<u16>,
    pub grpc_port: Option<u16>,
}

impl Running {
    pub fn serial(&self) -> String {
        format!("emulator-{}", self.port)
    }
}

fn parse_discovery(pid: u32, text: &str) -> Option<Running> {
    let port = |k: &str| property(text, k).and_then(|v| v.parse().ok());
    Some(Running {
        pid,
        avd_id: property(text, "avd.id")?,
        avd_name: property(text, "avd.name"),
        port: port("port.serial")?,
        adb_port: port("port.adb"),
        grpc_port: port("grpc.port"),
    })
}

/// The discovery file of the emulator we just started: our child's pid, or failing that (a
/// launcher that forks) a file for `avd` that was not there before we spawned.
fn ours<'a>(running: &'a [Running], avd: &str, child: u32, before: &[u32]) -> Option<&'a Running> {
    running.iter().find(|r| r.pid == child).or_else(|| {
        running
            .iter()
            .find(|r| r.avd_id == avd && !before.contains(&r.pid))
    })
}

/// `pid_<pid>_info` (emulator 36) or `pid_<pid>` → the pid.
fn discovery_pid(stem: &str) -> Option<u32> {
    let s = stem.strip_prefix("pid_")?;
    s.strip_suffix("_info").unwrap_or(s).parse().ok()
}

/// Discovery files of live emulators. The emulator writes them under `$XDG_RUNTIME_DIR` when
/// that is set, else `~/Library/Caches/TemporaryItems`; both are read. A file whose pid is gone
/// is stale and skipped.
pub fn running(env: &crate::env::Env) -> Vec<Running> {
    discovery_files(env)
        .iter()
        .filter_map(|(pid, text)| parse_discovery(*pid, text))
        .collect()
}

/// The gRPC port and token of `serial`, only for an emulator in Kiln's ledger whose discovery
/// file carries a token (it was started with `-grpc-use-token`). Kiln never calls an emulator's
/// gRPC without the token.
pub fn grpc_endpoint(
    env: &crate::env::Env,
    sup: &kiln_proc::Supervisor,
    serial: &str,
) -> Option<(u16, String)> {
    let ours: Vec<u32> = sup
        .entries()
        .into_iter()
        .filter(|e| e.kind == Kind::Emulator)
        .map(|e| e.pid)
        .collect();
    endpoint_in(&discovery_files(env), &ours, serial)
}

fn endpoint_in(files: &[(u32, String)], ours: &[u32], serial: &str) -> Option<(u16, String)> {
    files.iter().find_map(|(pid, text)| {
        let r = parse_discovery(*pid, text).filter(|r| r.serial() == serial && ours.contains(pid))?;
        let token = property(text, "grpc.token").filter(|t| !t.is_empty())?;
        Some((r.grpc_port?, token))
    })
}

/// (pid, text) of each live emulator's discovery file, one per pid.
fn discovery_files(env: &crate::env::Env) -> Vec<(u32, String)> {
    let xdg = env
        .vars
        .iter()
        .find(|(k, _)| k == "XDG_RUNTIME_DIR")
        .map(|(_, v)| PathBuf::from(v));
    let dirs = xdg
        .into_iter()
        .chain([home().join("Library/Caches/TemporaryItems")])
        .map(|d| d.join("avd/running"));
    let mut out: Vec<(u32, String)> = Vec::new();
    for dir in dirs {
        let Ok(rd) = fs::read_dir(dir) else { continue };
        for p in rd.filter_map(|e| Some(e.ok()?.path())) {
            let Some(pid) = p.file_stem().and_then(|s| discovery_pid(s.to_str()?)) else {
                continue;
            };
            if kiln_proc::start_time(pid).is_none() || out.iter().any(|o| o.0 == pid) {
                continue;
            }
            if let Ok(text) = fs::read_to_string(&p) {
                out.push((pid, text));
            }
        }
    }
    out
}

/// `adb -s <serial> emu kill`, only for an emulator in Kiln's ledger.
pub fn kill(ctx: &Ctx, serial: &str) -> anyhow::Result<()> {
    let port = serial_port(serial).with_context(|| format!("{serial} is not an emulator"))?;
    let discovered: Vec<u32> = running(&ctx.env)
        .into_iter()
        .filter(|r| r.port == port)
        .map(|r| r.pid)
        .collect();
    let port_arg = port.to_string();
    let Some(entry) = ctx.sup.entries().into_iter().find(|e| {
        e.kind == Kind::Emulator
            && (discovered.contains(&e.pid)
                || e.argv
                    .windows(2)
                    .any(|w| w[0] == "-port" && w[1] == port_arg))
    }) else {
        bail!("{serial} was not started by Rusty Studio; stop it from its own window");
    };
    let mut c = ctx.env.command(ctx.env.adb());
    c.args(["-s", serial, "emu", "kill"]);
    let _ = output_timeout(&mut c, Duration::from_secs(10));
    let deadline = Instant::now() + Duration::from_secs(10);
    while kiln_proc::start_time(entry.pid) == Some(entry.start_time) {
        if Instant::now() >= deadline {
            ctx.sup.stop(entry.pid, TERM_LADDER);
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    ctx.sup.forget(entry.pid);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn args() {
        assert_eq!(
            boot_args("Some_AVD", 5556, false).join(" "),
            "-avd Some_AVD -port 5556 -netdelay none -netspeed full -grpc 8556 -grpc-use-token"
        );
        assert!(boot_args("a", 5554, true).ends_with(&["-no-window".into(), "-read-only".into()]));
        assert_eq!(free_port(&[]), Some(5554));
        assert_eq!(
            free_port(&["emulator-5554".into(), "R5CT".into()]),
            Some(5556)
        );
        assert_eq!(serial_port("emulator-5560"), Some(5560));
        assert_eq!(serial_port("R5CT1234"), None);
    }

    #[test]
    fn reads_avd_inis() {
        let dir = std::env::temp_dir().join(format!("kiln-avd-{}", std::process::id()));
        let avd = dir.join("avd");
        fs::create_dir_all(avd.join("A.avd")).unwrap();
        fs::create_dir_all(avd.join("B.avd")).unwrap();
        // B's absolute path is stale (a moved home folder): path.rel wins.
        fs::write(
            avd.join("B.ini"),
            "avd.ini.encoding=UTF-8\npath=/nowhere/B.avd\npath.rel=avd/B.avd\ntarget=android-34\n",
        )
        .unwrap();
        fs::write(
            avd.join("B.avd/config.ini"),
            "AvdId=B\nPlayStore.enabled=true\nabi.type=arm64-v8a\navd.ini.displayname=Phone B\n\
             hw.lcd.density=420\nhw.lcd.height=2400\nhw.lcd.width=1080\nhw.ramSize=2G\n\
             image.sysdir.1=system-images/android-36.1/google_apis_playstore/arm64-v8a/\n",
        )
        .unwrap();
        fs::write(avd.join("A.ini"), "target=android-35\n").unwrap();
        fs::write(
            avd.join("A.avd/config.ini"),
            "hw.ramSize=4096\nhw.lcd.width=1440\n",
        )
        .unwrap();
        fs::write(avd.join("notes.txt"), "").unwrap();
        let a = avds_in(&avd);
        assert_eq!(
            a.iter().map(|a| a.name.as_str()).collect::<Vec<_>>(),
            ["A", "B"]
        );
        assert_eq!(a[0].dir, avd.join("A.avd"));
        // A: no image.sysdir, so the API comes from target; an incomplete lcd is none.
        assert_eq!(
            (a[0].api.as_deref(), a[0].ram_mb, a[0].lcd, a[0].play_store),
            (Some("35"), Some(4096), None, false)
        );
        let b = &a[1];
        assert_eq!(b.dir, dir.join("avd/B.avd"));
        assert_eq!(
            (
                b.display_name.as_deref(),
                b.abi.as_deref(),
                b.api.as_deref()
            ),
            (Some("Phone B"), Some("arm64-v8a"), Some("36.1"))
        );
        assert_eq!(
            (b.lcd, b.ram_mb, b.play_store),
            (Some((1080, 2400, 420)), Some(2048), true)
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn grpc_only_for_kiln_emulators_with_a_token() {
        let file = |pid, extra: &str| (pid, format!("avd.id=A\nport.serial=5554\n{extra}"));
        let good = file(7, "grpc.port=8554\ngrpc.token=t0k\n");
        assert_eq!(endpoint_in(std::slice::from_ref(&good), &[7], "emulator-5554"), Some((8554, "t0k".into())));
        // Not in Kiln's ledger, another serial, no token, an empty token, no port: never.
        assert_eq!(endpoint_in(std::slice::from_ref(&good), &[8], "emulator-5554"), None);
        assert_eq!(endpoint_in(&[good], &[7], "emulator-5556"), None);
        assert_eq!(endpoint_in(&[file(7, "grpc.port=8554\n")], &[7], "emulator-5554"), None);
        assert_eq!(endpoint_in(&[file(7, "grpc.port=8554\ngrpc.token=\n")], &[7], "emulator-5554"), None);
        assert_eq!(endpoint_in(&[file(7, "grpc.token=t0k\n")], &[7], "emulator-5554"), None);
    }

    #[test]
    fn discovery_file_names() {
        assert_eq!(discovery_pid("pid_60971_info"), Some(60971));
        assert_eq!(discovery_pid("pid_42"), Some(42));
        assert_eq!(discovery_pid("other_1"), None);
    }

    #[test]
    fn discovery_files() {
        let text = "avd.id=Some_AVD\navd.name=Some_AVD\navd.dir=/x/Some_AVD.avd\n\
                    port.serial=5556\nport.adb=5557\ngrpc.port=8556\ngrpc.token=secret\n\
                    cmdline=\"emulator\" \"-avd\" \"Some_AVD\"\n";
        let r = parse_discovery(42, text).unwrap();
        assert_eq!(
            (r.pid, r.avd_id.as_str(), r.port, r.adb_port, r.grpc_port),
            (42, "Some_AVD", 5556, Some(5557), Some(8556))
        );
        assert_eq!(r.serial(), "emulator-5556");
        assert_eq!(parse_discovery(1, "avd.id=x\n"), None);

        let other = |pid, id: &str, port| Running {
            pid,
            avd_id: id.into(),
            avd_name: None,
            port,
            adb_port: None,
            grpc_port: None,
        };
        let all = [
            other(10, "A", 5554),
            other(11, "B", 5556),
            other(12, "A", 5558),
        ];
        // Our child's own file first; else a new file for the AVD; an older one never.
        assert_eq!(ours(&all, "A", 12, &[10, 11]).unwrap().port, 5558);
        assert_eq!(ours(&all, "A", 99, &[10, 11]).unwrap().port, 5558);
        assert_eq!(ours(&all, "A", 99, &[10, 11, 12]), None);
    }
}
