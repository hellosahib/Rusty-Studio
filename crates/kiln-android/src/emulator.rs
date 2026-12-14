//! AVDs, and booting and stopping an emulator Kiln owns.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use kiln_proc::{Kind, TERM_LADDER};

use crate::{Ctx, adb, cache_dir, home, output_timeout, property};

#[derive(Clone, Debug)]
pub struct Avd {
    pub name: String,
    pub dir: PathBuf,
}

/// From ~/.android/avd/*.ini.
pub fn avds() -> Vec<Avd> {
    avds_in(&home().join(".android/avd"))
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
            let avd_dir = property(&ini, "path")
                .map(PathBuf::from)
                .unwrap_or_else(|| dir.join(format!("{name}.avd")));
            Some(Avd { name, dir: avd_dir })
        })
        .collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

fn boot_args(avd: &str, port: u16, headless: bool) -> Vec<String> {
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

/// Boot `-avd <name> -netdelay none -netspeed full` (plus `-no-window -read-only` when
/// headless) through the supervisor as Kind::Emulator, wait until sys.boot_completed is 1
/// (180 s), and return the serial.
pub fn boot(ctx: &Ctx, avd: &str, headless: bool) -> anyhow::Result<String> {
    let serials: Vec<String> = adb::devices(&ctx.env)?
        .into_iter()
        .map(|d| d.serial)
        .collect();
    let port = free_port(&serials).context("no free emulator port")?;
    let serial = format!("emulator-{port}");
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
    loop {
        if let Some(status) = child.try_wait()? {
            ctx.sup.forget(child.id());
            bail!("the emulator exited ({status}); see {}", log.display());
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

/// `pid_<pid>.ini` discovery files: (pid, port.serial).
fn running() -> Vec<(u32, u16)> {
    let dir = home().join("Library/Caches/TemporaryItems/avd/running");
    let Ok(rd) = fs::read_dir(dir) else {
        return Vec::new();
    };
    rd.filter_map(|e| {
        let p = e.ok()?.path();
        let pid = p
            .file_stem()?
            .to_str()?
            .strip_prefix("pid_")?
            .parse()
            .ok()?;
        let port = property(&fs::read_to_string(&p).ok()?, "port.serial")?
            .parse()
            .ok()?;
        Some((pid, port))
    })
    .collect()
}

/// `adb -s <serial> emu kill`, only for an emulator in Kiln's ledger.
pub fn kill(ctx: &Ctx, serial: &str) -> anyhow::Result<()> {
    let port = serial_port(serial).with_context(|| format!("{serial} is not an emulator"))?;
    let discovered: Vec<u32> = running()
        .into_iter()
        .filter(|(_, p)| *p == port)
        .map(|(pid, _)| pid)
        .collect();
    let port_arg = port.to_string();
    let Some(entry) = ctx.sup.entries().into_iter().find(|e| {
        e.kind == Kind::Emulator
            && (discovered.contains(&e.pid)
                || e.argv
                    .windows(2)
                    .any(|w| w[0] == "-port" && w[1] == port_arg))
    }) else {
        bail!("{serial} was not started by Kiln; stop it from its own window");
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
            "-avd Some_AVD -port 5556 -netdelay none -netspeed full"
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
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("B.ini"),
            "avd.ini.encoding=UTF-8\npath=/x/B.avd\ntarget=android-35\n",
        )
        .unwrap();
        fs::write(dir.join("A.ini"), "target=android-35\n").unwrap();
        fs::write(dir.join("notes.txt"), "").unwrap();
        let a = avds_in(&dir);
        assert_eq!(
            a.iter().map(|a| a.name.as_str()).collect::<Vec<_>>(),
            ["A", "B"]
        );
        assert_eq!(
            (a[0].dir.clone(), a[1].dir.clone()),
            (dir.join("A.avd"), PathBuf::from("/x/B.avd"))
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
