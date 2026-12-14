//! Devices, install (skipped when unchanged), launch and pidof, through the adb CLI.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::Duration;

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};

use crate::{env, output_timeout};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Device {
    pub serial: String,
    /// device, offline, unauthorized...
    pub state: String,
    pub model: Option<String>,
    pub api: Option<u32>,
    pub abi: Option<String>,
    /// For emulators: `adb emu avd name`.
    pub avd: Option<String>,
}

const TIMEOUT: Duration = Duration::from_secs(30);

/// `adb [-s serial] args…` with a timeout. Returns the raw output, whatever the exit status.
fn adb_raw(
    env: &env::Env,
    serial: Option<&str>,
    args: &[&str],
    timeout: Duration,
) -> anyhow::Result<Output> {
    let mut cmd = env.command(env.adb());
    if let Some(s) = serial {
        cmd.args(["-s", s]);
    }
    cmd.args(args);
    output_timeout(&mut cmd, timeout).with_context(|| format!("adb {}", args.join(" ")))
}

/// Like [`adb_raw`], but a non-zero exit is an error. Returns stdout.
fn adb(env: &env::Env, serial: Option<&str>, args: &[&str]) -> anyhow::Result<String> {
    let out = adb_raw(env, serial, args, TIMEOUT)?;
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    if !out.status.success() {
        bail!(
            "adb {} failed: {}{}",
            args.join(" "),
            stdout.trim(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(stdout)
}

pub fn devices(env: &env::Env) -> anyhow::Result<Vec<Device>> {
    let mut devices = parse_devices(&adb(env, None, &["devices", "-l"])?);
    for d in devices.iter_mut().filter(|d| d.state == "device") {
        let s = Some(d.serial.as_str());
        if let Ok(props) = adb(
            env,
            s,
            &[
                "shell",
                "getprop ro.build.version.sdk; getprop ro.product.cpu.abilist",
            ],
        ) {
            let mut lines = props.lines();
            d.api = lines.next().and_then(|l| l.trim().parse().ok());
            d.abi = lines
                .next()
                .and_then(|l| l.split(',').next())
                .map(|a| a.trim().to_string())
                .filter(|a| !a.is_empty());
        }
        if d.serial.starts_with("emulator-") {
            // Prints the name, then "OK".
            d.avd = adb(env, s, &["emu", "avd", "name"])
                .ok()
                .and_then(|o| o.lines().next().map(|l| l.trim().to_string()))
                .filter(|n| !n.is_empty() && n != "OK");
        }
    }
    Ok(devices)
}

/// `adb devices -l`: `<serial> <state> product:… model:… device:… transport_id:…`.
fn parse_devices(out: &str) -> Vec<Device> {
    out.lines()
        .filter(|l| !l.starts_with("List of devices") && !l.starts_with('*'))
        .filter_map(|l| {
            let mut it = l.split_whitespace();
            let serial = it.next()?.to_string();
            let state = it.next()?.to_string();
            let model = l
                .split_whitespace()
                .find_map(|t| t.strip_prefix("model:"))
                .map(str::to_string);
            Some(Device {
                serial,
                state,
                model,
                api: None,
                abi: None,
                avd: None,
            })
        })
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Install {
    /// Every path `pm path` lists has the same sha256 as the local APK it matches, and the
    /// counts agree.
    Skipped,
    Installed,
}

/// The exact install command for `apks`, for the trace.
pub fn install_command(serial: &str, apks: &[PathBuf]) -> Vec<String> {
    let verb = if apks.len() == 1 {
        "install"
    } else {
        "install-multiple"
    };
    let mut c: Vec<String> = ["-s", serial, verb, "-r", "-t"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    c.extend(apks.iter().map(|p| p.to_string_lossy().into_owned()));
    c
}

pub fn install(
    env: &env::Env,
    serial: &str,
    apks: &[PathBuf],
    app_id: &str,
) -> anyhow::Result<Install> {
    anyhow::ensure!(!apks.is_empty(), "no APK to install");
    if unchanged(env, serial, apks, app_id).unwrap_or(false) {
        return Ok(Install::Skipped);
    }
    let args = install_command(serial, apks);
    let args: Vec<&str> = args.iter().skip(2).map(String::as_str).collect();
    let out = adb_raw(env, Some(serial), &args, Duration::from_secs(300))?;
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    if !out.status.success() || !text.lines().any(|l| l.trim() == "Success") {
        // INSTALL_FAILED_* lines name the fix.
        let why = text
            .lines()
            .find(|l| l.contains("INSTALL_FAILED") || l.contains("Failure"))
            .unwrap_or(text.trim());
        bail!("install failed: {why}");
    }
    Ok(Install::Installed)
}

/// `pm path` on the device, then `sha256sum` of each path there vs `shasum -a 256` here.
fn unchanged(env: &env::Env, serial: &str, apks: &[PathBuf], app_id: &str) -> anyhow::Result<bool> {
    // Exit 1 with no output when the package is not installed.
    let out = adb_raw(env, Some(serial), &["shell", "pm", "path", app_id], TIMEOUT)?;
    let paths: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| l.trim().strip_prefix("package:").map(str::to_string))
        .collect();
    if paths.is_empty() || paths.len() != apks.len() {
        return Ok(false);
    }
    let quoted: Vec<String> = paths.iter().map(|p| format!("'{p}'")).collect();
    let remote = parse_sums(&adb(
        env,
        Some(serial),
        &["shell", &format!("sha256sum {}", quoted.join(" "))],
    )?);
    let local = output_timeout(
        Command::new("/usr/bin/shasum")
            .arg("-a")
            .arg("256")
            .args(apks),
        TIMEOUT,
    )?;
    anyhow::ensure!(local.status.success(), "shasum failed");
    let local = parse_sums(&String::from_utf8_lossy(&local.stdout));
    Ok(same_apks(&remote, &local))
}

/// `<hex>  <path>` lines from sha256sum / shasum.
fn parse_sums(out: &str) -> Vec<(String, String)> {
    out.lines()
        .filter_map(|l| {
            let (hash, path) = l.split_once(char::is_whitespace)?;
            Some((
                path.trim().trim_start_matches('*').to_string(),
                hash.to_string(),
            ))
        })
        .collect()
}

/// Each device path matches the local APK of the same file name; a lone base.apk matches the
/// lone local APK whatever it is called (app-debug.apk). Counts must agree.
fn same_apks(remote: &[(String, String)], local: &[(String, String)]) -> bool {
    let name = |p: &str| {
        Path::new(p)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    };
    if remote.is_empty() || remote.len() != local.len() {
        return false;
    }
    if let ([(_, r)], [(_, l)]) = (remote, local) {
        return r == l;
    }
    remote.iter().all(|(rp, rh)| {
        local
            .iter()
            .any(|(lp, lh)| name(lp) == name(rp) && lh == rh)
    })
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Launch {
    pub component: String,
    pub total_time_ms: Option<u32>,
    pub launch_state: Option<String>,
    pub pid: Option<u32>,
}

/// The exact launch command, for the trace.
pub fn launch_command(component: &str) -> Vec<String> {
    let c = [
        "shell",
        "am",
        "start",
        "-W",
        "-S",
        "-n",
        component,
        "-a",
        "android.intent.action.MAIN",
        "-c",
    ];
    c.iter()
        .chain(&["android.intent.category.LAUNCHER"])
        .map(|s| s.to_string())
        .collect()
}

/// resolve-activity, then `am start -W -S -n <component> -a MAIN -c LAUNCHER` (-S force-stops
/// first, so every Run is a real cold start with a fresh pid, as in Studio), then pidof.
pub fn launch(env: &env::Env, serial: &str, app_id: &str) -> anyhow::Result<Launch> {
    let s = Some(serial);
    let resolved = adb(
        env,
        s,
        &[
            "shell",
            "cmd",
            "package",
            "resolve-activity",
            "--brief",
            "-c",
            "android.intent.category.LAUNCHER",
            app_id,
        ],
    )?;
    let component = resolved
        .lines()
        .map(str::trim)
        .rfind(|l| !l.is_empty())
        .unwrap_or_default()
        .to_string();
    if !component.contains('/') {
        bail!("{app_id} has no launcher activity ({component})");
    }
    let args = launch_command(&component);
    let out = adb(env, s, &args.iter().map(String::as_str).collect::<Vec<_>>())?;
    let mut launch = parse_am_start(&out)?;
    launch.component = component;
    launch.pid = pidof(env, serial, app_id);
    Ok(launch)
}

/// `am start -W` output: Status, LaunchState, TotalTime; an `Error:` line fails.
fn parse_am_start(out: &str) -> anyhow::Result<Launch> {
    if let Some(e) = out.lines().find(|l| l.starts_with("Error")) {
        bail!("am start: {e}");
    }
    let field = |k: &str| {
        out.lines()
            .find_map(|l| l.trim().strip_prefix(k))
            .map(|v| v.trim().to_string())
    };
    Ok(Launch {
        component: String::new(),
        total_time_ms: field("TotalTime:").and_then(|v| v.parse().ok()),
        launch_state: field("LaunchState:"),
        pid: None,
    })
}

pub fn pidof(env: &env::Env, serial: &str, app_id: &str) -> Option<u32> {
    let out = adb_raw(env, Some(serial), &["shell", "pidof", app_id], TIMEOUT).ok()?;
    String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

/// Stop the app (am force-stop). Used by Stop in the toolbar.
pub fn force_stop(env: &env::Env, serial: &str, app_id: &str) -> anyhow::Result<()> {
    adb(env, Some(serial), &["shell", "am", "force-stop", app_id]).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn devices_list() {
        let out = "* daemon started successfully\nList of devices attached\n\
                   emulator-5554          device product:sdk_phone64_arm64 model:Android_SDK_built_for_arm64 device:emu64a transport_id:2\n\
                   R5CT1234 unauthorized usb:1-1 transport_id:3\n\n";
        let d = parse_devices(out);
        assert_eq!(d.len(), 2);
        assert_eq!(
            (d[0].serial.as_str(), d[0].state.as_str()),
            ("emulator-5554", "device")
        );
        assert_eq!(d[0].model.as_deref(), Some("Android_SDK_built_for_arm64"));
        assert_eq!(
            (d[1].state.as_str(), d[1].model.as_deref()),
            ("unauthorized", None)
        );
    }

    #[test]
    fn install_skip_matching() {
        let r = |p: &str, h: &str| (p.to_string(), h.to_string());
        let remote = parse_sums("aa  /data/app/~~x==/dev.kiln.hello-y==/base.apk\n");
        let local = parse_sums("aa  /p/app/build/outputs/apk/debug/app-debug.apk\n");
        assert!(same_apks(&remote, &local));
        assert!(!same_apks(&remote, &[r("/p/app-debug.apk", "bb")]));
        assert!(!same_apks(&remote, &[]));
        // Splits match by file name, and every one must match.
        let remote = [
            r("/d/base.apk", "1"),
            r("/d/split_config.arm64_v8a.apk", "2"),
        ];
        assert!(same_apks(
            &remote,
            &[
                r("/l/split_config.arm64_v8a.apk", "2"),
                r("/l/base.apk", "1")
            ]
        ));
        assert!(!same_apks(
            &remote,
            &[
                r("/l/split_config.arm64_v8a.apk", "2"),
                r("/l/base.apk", "9")
            ]
        ));
        assert!(!same_apks(&remote, &[r("/l/base.apk", "1")]));
    }

    #[test]
    fn am_start_output() {
        let out = "Starting: Intent { act=android.intent.action.MAIN cat=[android.intent.category.LAUNCHER] cmp=dev.kiln.hello/.MainActivity }\n\
                   Status: ok\nLaunchState: COLD\nActivity: dev.kiln.hello/.MainActivity\nTotalTime: 848\nWaitTime: 850\nComplete\n";
        let l = parse_am_start(out).unwrap();
        assert_eq!(
            (l.total_time_ms, l.launch_state.as_deref()),
            (Some(848), Some("COLD"))
        );
        assert!(
            parse_am_start("Starting: Intent {}\nError: Activity class {x/.Y} does not exist.\n")
                .is_err()
        );
    }
}
