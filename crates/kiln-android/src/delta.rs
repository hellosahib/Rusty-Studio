//! Opt-in delta install through Google's Android CLI (`android run --use-delta-install`), the
//! v2 option the spec allows once a stale-install test passes (docs/android-scope.md C3).
//!
//! Observed with CLI `android run`: APKs under 15 MB always fall back to a full install; above
//! that it sends a patch when that pays (a one-line edit to a 20 MB APK sent 17 KB) and the new
//! code ran, so the stale-install test passed.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};

use crate::env::Env;

#[derive(Clone, Debug, PartialEq)]
pub enum Mode {
    /// A patch was sent: (patch text, full size text), as the CLI printed them.
    Delta { sent: String, instead_of: String },
    /// A full install, with the CLI's reason when it gave one.
    Full {
        sent: String,
        reason: Option<String>,
    },
}

#[derive(Debug)]
pub struct DeltaReport {
    pub mode: Mode,
    pub duration: Duration,
}

/// The Android CLI on the captured PATH, if installed.
pub fn find(env: &Env) -> Option<PathBuf> {
    let path = env.vars.iter().find(|(k, _)| k == "PATH")?.1.clone();
    std::env::split_paths(&path)
        .map(|d| d.join("android"))
        .find(|p| p.is_file())
}

pub fn args(sdk: &Path, serial: &str, apks: &[PathBuf], activity: Option<&str>) -> Vec<String> {
    let apks: Vec<String> = apks.iter().map(|p| p.display().to_string()).collect();
    let mut a: Vec<String> = vec![
        "--no-metrics".into(),
        "-v".into(),
        format!("--sdk={}", sdk.display()),
        "run".into(),
        format!("--device={serial}"),
        format!("--apks={}", apks.join(",")),
        "--use-delta-install".into(),
    ];
    // Without --activity the CLI launches the APK's launcher activity itself.
    a.extend(activity.map(|c| format!("--activity={c}")));
    a
}

/// Install with delta install and launch `activity` (a class name, e.g. `com.x.MainActivity`),
/// or the launcher activity.
pub fn run(
    env: &Env,
    serial: &str,
    apks: &[PathBuf],
    activity: Option<&str>,
) -> anyhow::Result<DeltaReport> {
    let cli = find(env).context("the Android CLI (`android`) is not on PATH")?;
    let start = Instant::now();
    let out = crate::output_timeout(
        env.command(cli)
            .args(args(&env.sdk, serial, apks, activity)),
        Duration::from_secs(300),
    )?;
    let text =
        String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
    if !out.status.success() {
        bail!(
            "android run failed: {}",
            text.lines().last().unwrap_or_default()
        );
    }
    let mode = parse(&text).context("android run printed no install line")?;
    Ok(DeltaReport {
        mode,
        duration: start.elapsed(),
    })
}

fn parse(text: &str) -> Option<Mode> {
    let reason = text
        .lines()
        .find(|l| l.contains("Falling back to full install"))
        .map(|l| l.trim().to_string());
    for l in text.lines() {
        if let Some(rest) = l.trim().strip_prefix("Delta Install: Sent ") {
            let (sent, rest) = rest.split_once(" patch instead of ")?;
            let instead_of = rest.split(" (").next()?.to_string();
            return Some(Mode::Delta {
                sent: sent.to_string(),
                instead_of,
            });
        }
        if let Some(rest) = l.trim().strip_prefix("Standard Install: Sent ") {
            let sent = rest.split(" (").next()?.to_string();
            return Some(Mode::Full { sent, reason });
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_delta_and_fallback() {
        let delta = "Performing Delta Install for a.b\nGenerating delta...\n\
            Delta Install: Sent 17.33 KB patch instead of 19.89 MB (1 APK, 99.91% savings)\n";
        assert_eq!(
            parse(delta),
            Some(Mode::Delta {
                sent: "17.33 KB".into(),
                instead_of: "19.89 MB".into()
            })
        );
        let full = "Total APK size (833.15 KB) is below connection threshold (15.00 MB). Falling back to full install.\n\
            Standard Install: Sent 833.15 KB (1 APK)\n";
        match parse(full) {
            Some(Mode::Full {
                sent,
                reason: Some(r),
            }) => {
                assert_eq!(sent, "833.15 KB");
                assert!(r.contains("threshold"));
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(parse("nothing"), None);
    }

    #[test]
    fn args_name_the_device_and_apks() {
        let a = args(
            Path::new("/sdk"),
            "emulator-5554",
            &["/a.apk".into(), "/b.apk".into()],
            Some("x.Main"),
        );
        assert!(a.contains(&"--no-metrics".to_string()));
        assert!(a.contains(&"--apks=/a.apk,/b.apk".to_string()));
        assert!(a.contains(&"--device=emulator-5554".to_string()));
    }
}
