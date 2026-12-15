//! Devices, install (skipped when unchanged), launch, process tracking and debug launch. The
//! adb server socket ([`adbsock`]) where it helps; the adb CLI as the fallback and for the
//! rest, so every step stays a command a user could run by hand.

use std::fmt;
use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};

use crate::adbsock::{self, Conn, ShellOutput};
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

/// A connection to the adb server; if it is not running, `adb start-server` once, then retry.
/// The port is the one the adb CLI children see: ANDROID_ADB_SERVER_PORT in the captured
/// environment, else 5037. (Tests point it at a closed port so only a fake adb CLI answers.)
fn sock(env: &env::Env, timeout: Duration) -> io::Result<Conn> {
    let port = env
        .vars
        .iter()
        .find(|(k, _)| k == "ANDROID_ADB_SERVER_PORT")
        .and_then(|(_, v)| v.parse().ok())
        .unwrap_or(adbsock::ADDR.1);
    adbsock::connect_or_start(SocketAddr::from((adbsock::ADDR.0, port)), timeout, || {
        let _ = adb_raw(env, None, &["start-server"], TIMEOUT);
    })
}

/// `cmd` in a device shell: shell v2 over the socket, else `adb shell` (whose exit status is
/// the command's on shell-v2 devices). The fallback runs only if the socket never handed the
/// command over, so a command never runs twice.
pub fn shell(env: &env::Env, serial: &str, cmd: &str) -> anyhow::Result<ShellOutput> {
    if let Ok(c) = sock(env, TIMEOUT).and_then(|c| adbsock::open_shell(c, serial, cmd)) {
        return Ok(c.shell_output()?);
    }
    let out = adb_raw(env, Some(serial), &["shell", cmd], TIMEOUT)?;
    Ok(ShellOutput {
        stdout: out.stdout,
        stderr: out.stderr,
        exit: out.status.code().unwrap_or(255) as u8,
    })
}

/// `host-serial:<serial>:features` (shell_v2, abb_exec, track_app, …).
pub fn features(env: &env::Env, serial: &str) -> anyhow::Result<Vec<String>> {
    let f = adbsock::host_query(
        sock(env, TIMEOUT)?,
        &format!("host-serial:{serial}:features"),
    )?;
    Ok(f.trim().split(',').map(str::to_string).collect())
}

/// `host:devices-l` over the socket (`adb devices -l` if that fails), then each online
/// device's API level, ABI and AVD name in one shell call.
pub fn devices(env: &env::Env) -> anyhow::Result<Vec<Device>> {
    let list = match sock(env, TIMEOUT).and_then(|c| adbsock::host_query(c, "host:devices-l")) {
        Ok(l) => l,
        Err(_) => adb(env, None, &["devices", "-l"])?,
    };
    let mut devices = parse_devices(&list);
    for d in devices.iter_mut().filter(|d| d.state == "device") {
        let props = "getprop ro.build.version.sdk; getprop ro.product.cpu.abilist; \
                     getprop ro.boot.qemu.avd_name";
        if let Ok(out) = shell(env, &d.serial, props) {
            let out = String::from_utf8_lossy(&out.stdout);
            let mut lines = out.lines().map(str::trim);
            d.api = lines.next().and_then(|l| l.parse().ok());
            d.abi = lines
                .next()
                .and_then(|l| l.split(',').next())
                .map(str::to_string)
                .filter(|a| !a.is_empty());
            d.avd = lines.next().map(str::to_string).filter(|n| !n.is_empty());
        }
        if d.avd.is_none() && d.serial.starts_with("emulator-") {
            // Older images lack the property. Prints the name, then "OK".
            d.avd = adb(env, Some(&d.serial), &["emu", "avd", "name"])
                .ok()
                .and_then(|o| o.lines().next().map(|l| l.trim().to_string()))
                .filter(|n| !n.is_empty() && n != "OK");
        }
    }
    Ok(devices)
}

/// `host:track-devices-l`: `f` gets the device list (serial, state, model) on connect and after
/// every hotplug or state change, until it returns false or `stop` is set.
pub fn track_devices(
    env: &env::Env,
    stop: &AtomicBool,
    f: &mut dyn FnMut(Vec<Device>) -> bool,
) -> anyhow::Result<()> {
    let c = sock(env, TIMEOUT)?;
    adbsock::track_devices(c, &|| stop.load(Ordering::SeqCst), &mut |text| {
        f(parse_devices(text))
    })?;
    Ok(())
}

/// `adb devices -l` / `host:devices-l`: `<serial> <state> product:… model:… device:…
/// transport_id:…`. States: device, offline, unauthorized, authorizing, connecting, …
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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InstallOpts {
    /// On a signature mismatch, uninstall (which deletes the app's data) and install again.
    /// Only on the user's explicit request; never a default.
    pub reinstall: bool,
    /// Session install over the socket (`abb_exec package install-create/-write/-commit`),
    /// falling back to the CLI when the device lacks `abb_exec`.
    pub session: bool,
}

/// What a failed install means for the user.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum InstallFailure {
    /// The installed app is signed with another key.
    SignatureMismatch,
    VersionDowngrade,
    InsufficientStorage,
    OlderSdk,
    NoMatchingAbis,
    NoCertificates,
    InvalidApk,
    DuplicatePermission,
    UserRestricted,
    Aborted,
    Other,
}

impl InstallFailure {
    fn from_code(code: &str) -> Self {
        use InstallFailure::*;
        match code {
            "INSTALL_FAILED_UPDATE_INCOMPATIBLE"
            | "INSTALL_FAILED_SHARED_USER_INCOMPATIBLE"
            | "INSTALL_PARSE_FAILED_INCONSISTENT_CERTIFICATES" => SignatureMismatch,
            "INSTALL_FAILED_VERSION_DOWNGRADE" => VersionDowngrade,
            "INSTALL_FAILED_INSUFFICIENT_STORAGE" | "INSTALL_FAILED_MEDIA_UNAVAILABLE" => {
                InsufficientStorage
            }
            "INSTALL_FAILED_OLDER_SDK" => OlderSdk,
            "INSTALL_FAILED_NO_MATCHING_ABIS" | "INSTALL_FAILED_CPU_ABI_INCOMPATIBLE" => {
                NoMatchingAbis
            }
            "INSTALL_PARSE_FAILED_NO_CERTIFICATES" => NoCertificates,
            "INSTALL_FAILED_DUPLICATE_PERMISSION" => DuplicatePermission,
            "INSTALL_FAILED_USER_RESTRICTED" => UserRestricted,
            "INSTALL_FAILED_ABORTED" => Aborted,
            c if c == "INSTALL_FAILED_INVALID_APK" || c.starts_with("INSTALL_PARSE_FAILED_") => {
                InvalidApk
            }
            _ => Other,
        }
    }

    /// The fix, in words a user can act on.
    pub fn fix(self) -> &'static str {
        use InstallFailure::*;
        match self {
            SignatureMismatch => {
                "the installed app is signed with a different key: uninstall it and retry \
                 (this deletes the app's data), e.g. `rusty run --reinstall`"
            }
            VersionDowngrade => {
                "the device has a newer versionCode: raise versionCode, or uninstall the app \
                 first (this deletes its data)"
            }
            InsufficientStorage => "free space on the device, or uninstall apps you don't need",
            OlderSdk => "the device's API level is below the app's minSdk: use a newer device",
            NoMatchingAbis => {
                "the APK has no native code for the device's ABI: build for it (abiFilters) \
                 or use a device that matches"
            }
            NoCertificates => "the APK is not signed: build a variant with a signingConfig",
            InvalidApk => "the APK is damaged or not an APK: rebuild it and retry",
            DuplicatePermission => {
                "another installed app defines the same permission: uninstall it or rename \
                 the permission"
            }
            UserRestricted => {
                "the device blocks installs over adb: allow \"Install via USB\" in Developer \
                 options"
            }
            Aborted => "the install was cancelled on the device: retry and accept the prompt",
            Other => "see the package manager's message",
        }
    }
}

/// A failed install, classified. Returned inside `anyhow::Error`, so a UI can
/// `downcast_ref::<InstallError>()` to offer the fix.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstallError {
    pub kind: InstallFailure,
    /// `INSTALL_FAILED_…`, `INSTALL_PARSE_FAILED_…`, or what `Failure [` held.
    pub code: String,
    /// The package manager's line.
    pub message: String,
}

impl fmt::Display for InstallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "install failed: {} ({})", self.message, self.kind.fix())
    }
}

impl std::error::Error for InstallError {}

/// Find the failure in `pm`/`adb install` output: an `INSTALL_(PARSE_)FAILED_*` code anywhere,
/// else a `Failure [reason]`. `None` when neither appears.
pub fn classify_install(text: &str) -> Option<InstallError> {
    let line = text
        .lines()
        .map(str::trim)
        .find(|l| l.contains("INSTALL_FAILED_") || l.contains("INSTALL_PARSE_FAILED_"))
        .or_else(|| {
            text.lines()
                .map(str::trim)
                .find(|l| l.contains("Failure ["))
        })?;
    let code = ["INSTALL_FAILED_", "INSTALL_PARSE_FAILED_"]
        .iter()
        .filter_map(|p| line.find(p))
        .min()
        .map(|i| {
            line[i..]
                .chars()
                .take_while(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || *c == '_')
                .collect::<String>()
        })
        .unwrap_or_else(|| {
            let inner = line.split_once("Failure [").map_or("", |(_, r)| r);
            inner
                .split([':', ']'])
                .next()
                .unwrap_or("")
                .trim()
                .to_string()
        });
    Some(InstallError {
        kind: InstallFailure::from_code(&code),
        code,
        message: line.to_string(),
    })
}

/// An install error from output that lacked `Success`.
fn install_error(text: &str) -> anyhow::Error {
    match classify_install(text) {
        Some(e) => e.into(),
        None => anyhow::anyhow!("install failed: {}", text.trim()),
    }
}

pub fn install(
    env: &env::Env,
    serial: &str,
    apks: &[PathBuf],
    app_id: &str,
) -> anyhow::Result<Install> {
    install_with(env, serial, apks, app_id, InstallOpts::default())
}

pub fn install_with(
    env: &env::Env,
    serial: &str,
    apks: &[PathBuf],
    app_id: &str,
    opts: InstallOpts,
) -> anyhow::Result<Install> {
    anyhow::ensure!(!apks.is_empty(), "no APK to install");
    if unchanged(env, serial, apks, app_id).unwrap_or(false) {
        return Ok(Install::Skipped);
    }
    match install_once(env, serial, apks, opts.session) {
        Err(e)
            if opts.reinstall
                && e.downcast_ref::<InstallError>()
                    .is_some_and(|e| e.kind == InstallFailure::SignatureMismatch) =>
        {
            adb(env, Some(serial), &["uninstall", app_id])?;
            install_once(env, serial, apks, opts.session)?;
        }
        r => r?,
    }
    Ok(Install::Installed)
}

fn install_once(
    env: &env::Env,
    serial: &str,
    apks: &[PathBuf],
    session: bool,
) -> anyhow::Result<()> {
    if session && features(env, serial)?.iter().any(|f| f == "abb_exec") {
        return session_install(env, serial, apks);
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
        return Err(install_error(&text));
    }
    Ok(())
}

/// `package <args…>` through `abb_exec`, streaming `input` after the request.
fn abb(
    env: &env::Env,
    serial: &str,
    args: &[&str],
    input: Option<&mut dyn io::Read>,
) -> anyhow::Result<String> {
    let c = sock(env, Duration::from_secs(300))?;
    Ok(adbsock::abb_exec(c, serial, args, input)?)
}

/// Studio's session install: install-create with its flags, one install-write per APK
/// (bytes streamed over the socket), install-commit; install-abandon if a step fails.
fn session_install(env: &env::Env, serial: &str, apks: &[PathBuf]) -> anyhow::Result<()> {
    let mut sizes = Vec::new();
    for apk in apks {
        sizes.push(
            std::fs::metadata(apk)
                .with_context(|| apk.display().to_string())?
                .len(),
        );
    }
    let total = sizes.iter().sum::<u64>().to_string();
    let flags = [
        "-r",
        "-t",
        "--user",
        "current",
        "--full",
        "--dont-kill",
        "-S",
    ];
    let mut args = vec!["package", "install-create"];
    args.extend(flags);
    args.push(&total);
    let out = abb(env, serial, &args, None)?;
    // "Success: created install session [1234]"
    let id = out
        .split_once('[')
        .and_then(|(_, r)| r.split_once(']'))
        .map(|(id, _)| id.to_string())
        .filter(|id| id.parse::<u64>().is_ok())
        .ok_or_else(|| install_error(&out))?;
    let steps = || -> anyhow::Result<()> {
        for (apk, size) in apks.iter().zip(&sizes) {
            let name = apk
                .file_name()
                .map(|n| n.to_string_lossy())
                .unwrap_or_default();
            let size = size.to_string();
            let mut f = std::fs::File::open(apk)?;
            let args = ["package", "install-write", "-S", &size, &id, &name, "-"];
            let out = abb(env, serial, &args, Some(&mut f))?;
            if !out.contains("Success") {
                return Err(install_error(&out));
            }
        }
        let out = abb(env, serial, &["package", "install-commit", &id], None)?;
        if !out.lines().any(|l| l.trim() == "Success") {
            return Err(install_error(&out));
        }
        Ok(())
    };
    let r = steps();
    if r.is_err() {
        // Gone already when the commit itself failed; harmless then.
        let _ = abb(env, serial, &["package", "install-abandon", &id], None);
    }
    r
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
    launch_activity(env, serial, app_id, None)
}

/// [`launch`] with a chosen activity (`pkg/.Activity`, or `.Activity` within `app_id`), or
/// the launcher activity when `None`.
pub fn launch_activity(
    env: &env::Env,
    serial: &str,
    app_id: &str,
    activity: Option<&str>,
) -> anyhow::Result<Launch> {
    let component = match activity {
        Some(a) => full_component(app_id, a),
        None => launcher_activity(env, serial, app_id)?,
    };
    let args = launch_command(&component);
    let out = adb(
        env,
        Some(serial),
        &args.iter().map(String::as_str).collect::<Vec<_>>(),
    )?;
    let mut launch = parse_am_start(&out)?;
    launch.component = component;
    launch.pid = pidof(env, serial, app_id);
    Ok(launch)
}

fn full_component(app_id: &str, activity: &str) -> String {
    if activity.contains('/') {
        activity.to_string()
    } else {
        format!("{app_id}/{activity}")
    }
}

/// The package has no launcher activity. `activities` lists what it has, for a picker;
/// `rusty run --activity <component>` launches one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NoLauncherActivity {
    pub app_id: String,
    pub activities: Vec<String>,
}

impl fmt::Display for NoLauncherActivity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} has no launcher activity", self.app_id)?;
        if self.activities.is_empty() {
            return write!(f, ", and no activity the device would list");
        }
        write!(f, "; pick one with --activity:")?;
        for a in &self.activities {
            write!(f, "\n  {a}")?;
        }
        Ok(())
    }
}

impl std::error::Error for NoLauncherActivity {}

/// `cmd package resolve-activity --brief -c LAUNCHER <appId>`, last line; a
/// [`NoLauncherActivity`] error when it names no component.
fn launcher_activity(env: &env::Env, serial: &str, app_id: &str) -> anyhow::Result<String> {
    let resolved = adb(
        env,
        Some(serial),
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
        // "No activity found"
        let activities = activities(env, serial, app_id).unwrap_or_default();
        return Err(NoLauncherActivity {
            app_id: app_id.to_string(),
            activities,
        }
        .into());
    }
    Ok(component)
}

/// The package's activities that have an intent filter: the "Activity Resolver Table" of
/// `dumpsys package <appId>`. (`cmd package query-activities` needs an intent that matches,
/// and lists nothing for a MAIN-only activity.)
// ponytail: activities with no intent filter are missing; read the APK manifest
// (`aapt2 dump xmltree`) if a picker needs them.
pub fn activities(env: &env::Env, serial: &str, app_id: &str) -> anyhow::Result<Vec<String>> {
    let out = shell(env, serial, &format!("dumpsys package {app_id}"))?;
    Ok(parse_activities(
        &String::from_utf8_lossy(&out.stdout),
        app_id,
    ))
}

fn parse_activities(dumpsys: &str, app_id: &str) -> Vec<String> {
    let prefix = format!("{app_id}/");
    let mut v: Vec<String> = Vec::new();
    let table = dumpsys
        .lines()
        .skip_while(|l| l.trim_end() != "Activity Resolver Table:")
        .skip(1);
    // The table ends at the next unindented section header.
    for l in table.take_while(|l| l.is_empty() || l.starts_with(' ')) {
        for c in l.split_whitespace().filter(|w| w.starts_with(&prefix)) {
            if !v.iter().any(|x| x == c) {
                v.push(c.to_string());
            }
        }
    }
    v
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

/// The app's pid from the socket's `track-app` (waiting up to `timeout` for it to appear),
/// else `pidof`. track-app lists only debuggable and profileable processes.
pub fn app_pid(env: &env::Env, serial: &str, app_id: &str, timeout: Duration) -> Option<u32> {
    track_app_pid(env, serial, app_id, timeout)
        .ok()
        .flatten()
        .or_else(|| pidof(env, serial, app_id))
}

/// track-app alone, no pidof: `Ok(None)` when no process matched within `timeout` (or
/// several unnamed ones share the package's uid).
pub fn track_app_pid(
    env: &env::Env,
    serial: &str,
    app_id: &str,
    timeout: Duration,
) -> anyhow::Result<Option<u32>> {
    let uid = package_uid(env, serial, app_id);
    let deadline = Instant::now() + timeout;
    let mut found = None;
    let c = sock(env, TIMEOUT)?;
    adbsock::track_app(c, serial, &|| Instant::now() >= deadline, &mut |procs| {
        match pick_pid(procs, app_id, uid) {
            Pick::Found(pid) => found = Some(pid),
            Pick::Ambiguous => return false,
            Pick::None => {}
        }
        found.is_none() && Instant::now() < deadline
    })?;
    Ok(found)
}

#[derive(Debug, PartialEq)]
enum Pick {
    Found(u32),
    /// Several unnamed processes share the uid: leave it to pidof.
    Ambiguous,
    None,
}

/// By process name when the device sends one; else by the package's uid.
fn pick_pid(procs: &[adbsock::AppProcess], app_id: &str, uid: Option<u32>) -> Pick {
    if let Some(p) = procs.iter().find(|p| p.process_name == app_id) {
        return Pick::Found(p.pid);
    }
    let same: Vec<u32> = procs
        .iter()
        .filter(|p| p.process_name.is_empty() && Some(p.uid) == uid)
        .map(|p| p.pid)
        .collect();
    match same[..] {
        [] => Pick::None,
        [pid] => Pick::Found(pid),
        _ => Pick::Ambiguous,
    }
}

/// `pm list packages -U <appId>` → `package:<appId> uid:10149`. The filter is a substring, so
/// the line must name the package exactly.
fn package_uid(env: &env::Env, serial: &str, app_id: &str) -> Option<u32> {
    let out = shell(env, serial, &format!("pm list packages -U {app_id}")).ok()?;
    parse_uid(&String::from_utf8_lossy(&out.stdout), app_id)
}

fn parse_uid(out: &str, app_id: &str) -> Option<u32> {
    out.lines().find_map(|l| {
        let rest = l.trim().strip_prefix("package:")?.strip_prefix(app_id)?;
        rest.strip_prefix(" uid:")?
            .split([' ', ','])
            .next()?
            .parse()
            .ok()
    })
}

/// `adb forward tcp:<port> jdwp:<pid>`, owned by Kiln: removed by [`JdwpForward::remove`],
/// or on drop.
pub struct JdwpForward {
    env: env::Env,
    pub serial: String,
    pub port: u16,
    pub pid: u32,
    removed: bool,
}

impl JdwpForward {
    pub fn remove(mut self) -> anyhow::Result<()> {
        self.removed = true;
        let port = format!("tcp:{}", self.port);
        adb(
            &self.env,
            Some(&self.serial),
            &["forward", "--remove", &port],
        )
        .map(|_| ())
    }
}

impl Drop for JdwpForward {
    fn drop(&mut self) {
        if !self.removed {
            let port = format!("tcp:{}", self.port);
            let _ = adb(
                &self.env,
                Some(&self.serial),
                &["forward", "--remove", &port],
            );
        }
    }
}

/// The debug launch command. No `-W`: with `-D` it would block until a debugger attaches.
pub fn debug_launch_command(component: &str) -> Vec<String> {
    let mut c = launch_command(component);
    c.retain(|a| a != "-W");
    c.insert(3, "-D".into());
    c
}

/// Debug launch: `am start -D -S -n <component> …` (the app waits for a debugger), the pid
/// from track-app, then `adb forward tcp:0 jdwp:<pid>` (adb picks a free port and prints it).
/// A debugger attaches to `localhost:<port>`.
pub fn launch_debug(
    env: &env::Env,
    serial: &str,
    app_id: &str,
    activity: Option<&str>,
) -> anyhow::Result<(Launch, JdwpForward)> {
    let component = match activity {
        Some(a) => full_component(app_id, a),
        None => launcher_activity(env, serial, app_id)?,
    };
    let args = debug_launch_command(&component);
    let out = adb(
        env,
        Some(serial),
        &args.iter().map(String::as_str).collect::<Vec<_>>(),
    )?;
    let mut launch = parse_am_start(&out)?;
    let pid = app_pid(env, serial, app_id, Duration::from_secs(10))
        .with_context(|| format!("{app_id} did not start"))?;
    launch.component = component;
    launch.pid = Some(pid);
    let out = adb(
        env,
        Some(serial),
        &["forward", "tcp:0", &format!("jdwp:{pid}")],
    )?;
    let port = out
        .trim()
        .parse()
        .with_context(|| format!("adb forward printed {out:?}"))?;
    let fwd = JdwpForward {
        env: env.clone(),
        serial: serial.to_string(),
        port,
        pid,
        removed: false,
    };
    Ok((launch, fwd))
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

    #[test]
    fn install_failures() {
        let e = classify_install(
            "Performing Streamed Install\nadb: failed to install app-debug.apk: Failure \
             [INSTALL_FAILED_UPDATE_INCOMPATIBLE: Existing package dev.kiln.hello signatures \
             do not match newer version; ignoring!]\n",
        )
        .unwrap();
        assert_eq!(e.kind, InstallFailure::SignatureMismatch);
        assert_eq!(e.code, "INSTALL_FAILED_UPDATE_INCOMPATIBLE");
        assert!(e.to_string().contains("--reinstall"), "{e}");
        let kind = |t: &str| classify_install(t).map(|e| (e.kind, e.code));
        assert_eq!(
            kind(
                "Failure [INSTALL_PARSE_FAILED_NOT_APK: Failed to parse /data/app/x.tmp/base.apk]"
            ),
            Some((
                InstallFailure::InvalidApk,
                "INSTALL_PARSE_FAILED_NOT_APK".into()
            ))
        );
        assert_eq!(
            kind(
                "Failure [INSTALL_FAILED_OLDER_SDK: Requires newer sdk version #36 (current version is #35)]"
            ),
            Some((InstallFailure::OlderSdk, "INSTALL_FAILED_OLDER_SDK".into()))
        );
        assert_eq!(
            kind("Failure [INSTALL_FAILED_VERSION_DOWNGRADE]").map(|k| k.0),
            Some(InstallFailure::VersionDowngrade)
        );
        assert_eq!(
            kind("Failure [-99]"),
            Some((InstallFailure::Other, "-99".into()))
        );
        assert_eq!(kind("Performing Streamed Install\nSuccess\n"), None);
    }

    #[test]
    fn activity_names() {
        assert_eq!(full_component("a.b", ".Main"), "a.b/.Main");
        assert_eq!(full_component("a.b", "a.b/x.Y"), "a.b/x.Y");
        let out = "Activity Resolver Table:\n  Non-Data Actions:\n      android.intent.action.MAIN:\n\
                   \x20       1f2fb30 dev.kiln.hello/.MainActivity filter 41dc3a9\n\
                   \x20         Action: \"android.intent.action.MAIN\"\n\
                   \x20     android.intent.action.VIEW:\n\
                   \x20       2a dev.kiln.hello/.Other filter 3b\n\
                   \x20       4c dev.kiln.hello/.MainActivity filter 5d\n\n\
                   Receiver Resolver Table:\n  x dev.kiln.hello/.Receiver filter y\n";
        assert_eq!(
            parse_activities(out, "dev.kiln.hello"),
            ["dev.kiln.hello/.MainActivity", "dev.kiln.hello/.Other"]
        );
        assert!(parse_activities("Key Set Manager:\n", "a.b").is_empty());
        let e = NoLauncherActivity {
            app_id: "a.b".into(),
            activities: vec!["a.b/.X".into()],
        };
        assert_eq!(
            e.to_string(),
            "a.b has no launcher activity; pick one with --activity:\n  a.b/.X"
        );
        assert_eq!(
            debug_launch_command("a.b/.X")[..7],
            ["shell", "am", "start", "-D", "-S", "-n", "a.b/.X"]
        );
    }

    #[test]
    fn pid_from_track_app() {
        assert_eq!(
            parse_uid("package:dev.kiln.hello uid:10149\n", "dev.kiln.hello"),
            Some(10149)
        );
        // The filter is a substring: dev.kiln.multi also lists dev.kiln.multi.free.
        let out = "package:dev.kiln.multi.free uid:10151\npackage:dev.kiln.multi uid:10150\n";
        assert_eq!(parse_uid(out, "dev.kiln.multi"), Some(10150));
        assert_eq!(parse_uid("", "dev.kiln.multi"), None);

        let p = |pid, uid, name: &str| adbsock::AppProcess {
            pid,
            uid,
            process_name: name.into(),
            ..Default::default()
        };
        let procs = [p(1940, 10148, ""), p(2130, 10149, "")];
        assert_eq!(pick_pid(&procs, "x", Some(10149)), Pick::Found(2130));
        assert_eq!(pick_pid(&procs, "x", Some(1)), Pick::None);
        assert_eq!(pick_pid(&procs, "x", None), Pick::None);
        let named = [p(5, 10149, "x:remote"), p(6, 10149, "x")];
        assert_eq!(pick_pid(&named, "x", Some(10149)), Pick::Found(6));
        let shared = [p(5, 10149, ""), p(6, 10149, "")];
        assert_eq!(pick_pid(&shared, "x", Some(10149)), Pick::Ambiguous);
    }
}
