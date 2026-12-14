//! Creating and deleting AVDs. v1 runs `avdmanager create avd`; [`write_avd`] is the v2 Rust
//! writer. Every function takes the AVD home explicitly, so tests and callers decide where
//! files go; [`avd_home`] resolves the user's. Spec: "Devices and emulator" (AVD list keys) and
//! the panel decision "SDK and AVDs".

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, bail};

use crate::{home, property, sdk};

/// `ANDROID_AVD_HOME`, else `$ANDROID_USER_HOME/avd`, else `~/.android/avd`.
pub fn avd_home() -> PathBuf {
    let var = |k: &str| {
        std::env::var_os(k)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    var("ANDROID_AVD_HOME")
        .or_else(|| var("ANDROID_USER_HOME").map(|h| h.join("avd")))
        .unwrap_or_else(|| home().join(".android/avd"))
}

/// avdmanager's rule: letters, digits, `.`, `_` and `-`. It also keeps a name from escaping the
/// AVD home.
pub fn check_name(name: &str) -> anyhow::Result<()> {
    let ok = !name.is_empty()
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b));
    if !ok {
        bail!("`{name}` is not a valid AVD name: use letters, digits, '.', '_' and '-'");
    }
    Ok(())
}

fn paths(home: &Path, name: &str) -> (PathBuf, PathBuf) {
    (
        home.join(format!("{name}.ini")),
        home.join(format!("{name}.avd")),
    )
}

/// `create avd -n <name> -k <image> -p <home>/<name>.avd [-d <device>]`. Never `-f`, which would
/// overwrite an AVD.
pub fn avdmanager_args(home: &Path, name: &str, image: &str, device: Option<&str>) -> Vec<String> {
    let dir = paths(home, name).1;
    let mut a: Vec<String> = ["create", "avd", "-n", name, "-k", image, "-p"]
        .map(String::from)
        .into();
    a.push(dir.to_string_lossy().into_owned());
    if let Some(d) = device {
        a.extend(["-d".into(), d.to_string()]);
    }
    a
}

/// Run `avdmanager` (a Command that already carries JAVA_HOME) to create `name` in `home` from
/// a system image in `sdk_root`. ANDROID_AVD_HOME is set on the child explicitly, so the `.ini`
/// lands in `home` whatever the login environment says. avdmanager has no `--sdk_root`; it
/// takes the SDK from the `com.android.sdkmanager.toolsdir` property its script sets, which
/// `AVDMANAGER_OPTS` overrides (observed on cmdline-tools 19.0). The custom hardware profile
/// question gets "no". Returns its output.
pub fn create_with_avdmanager(
    mut avdmanager: Command,
    sdk_root: &Path,
    home: &Path,
    name: &str,
    image: &str,
    device: Option<&str>,
) -> anyhow::Result<String> {
    check_name(name)?;
    let (ini, dir) = paths(home, name);
    if ini.exists() || dir.exists() {
        bail!("an AVD named {name} already exists in {}", home.display());
    }
    fs::create_dir_all(home)?;
    // Only for another SDK than avdmanager's own: the script word-splits AVDMANAGER_OPTS, so a
    // root with a space in it works only as avdmanager's own SDK.
    if !Path::new(avdmanager.get_program()).starts_with(sdk_root) {
        let toolsdir = sdk_root.join("cmdline-tools/latest");
        avdmanager.env(
            "AVDMANAGER_OPTS",
            format!("-Dcom.android.sdkmanager.toolsdir={}", toolsdir.display()),
        );
    }
    let mut child = avdmanager
        .args(avdmanager_args(home, name, image, device))
        .env("ANDROID_AVD_HOME", home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("avdmanager")?;
    let _ = child.stdin.take().expect("piped").write_all(b"no\n");
    let o = child.wait_with_output()?;
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    );
    if !o.status.success() || !ini.is_file() {
        bail!("avdmanager did not create {name}:\n{}", text.trim());
    }
    Ok(text)
}

/// The hardware the Rust writer puts in config.ini.
#[derive(Clone, Debug, PartialEq)]
pub struct Hardware {
    pub lcd_width: u32,
    pub lcd_height: u32,
    pub lcd_density: u32,
    pub ram_mb: u32,
}

impl Default for Hardware {
    /// A medium phone: 1080 × 2400 at 420 dpi, 2 GB.
    fn default() -> Self {
        Hardware {
            lcd_width: 1080,
            lcd_height: 2400,
            lcd_density: 420,
            ram_mb: 2048,
        }
    }
}

/// v2: write `<home>/<name>.ini` and `<home>/<name>.avd/config.ini` for the installed system
/// image `image` (`system-images;android-35;default;arm64-v8a`), reading ABI, tag and API level
/// from its source.properties. The keys are the ones the spec lists for the device manager;
/// the emulator fills in defaults for the rest when it first boots. The `.ini` is written last,
/// so a half-written AVD is never listed.
pub fn write_avd(
    home: &Path,
    sdk_root: &Path,
    name: &str,
    image: &str,
    hw: &Hardware,
) -> anyhow::Result<PathBuf> {
    check_name(name)?;
    if !image.starts_with("system-images;") {
        bail!("`{image}` is not a system image path");
    }
    let rel = sdk::install_dir(image)?;
    let props_path = sdk_root.join(&rel).join("source.properties");
    let props = fs::read_to_string(&props_path)
        .with_context(|| format!("{image} is not installed ({})", props_path.display()))?;
    let p = |k: &str| property(&props, k).unwrap_or_default();
    let (abi, api) = (p("SystemImage.Abi"), p("AndroidVersion.ApiLevel"));
    if abi.is_empty() || api.is_empty() {
        bail!(
            "{} has no SystemImage.Abi or AndroidVersion.ApiLevel",
            props_path.display()
        );
    }
    let tag = p("SystemImage.TagId");
    let tags = format!("{tag},{}", p("SystemImage.TagIds"));
    let target = match p("AndroidVersion.CodeName") {
        c if !c.is_empty() => format!("android-{c}"),
        _ => format!("android-{api}"),
    };
    let arch = match abi.as_str() {
        "arm64-v8a" => "arm64",
        "armeabi-v7a" => "arm",
        other => other, // x86_64, x86
    };

    let (ini, dir) = paths(home, name);
    if ini.exists() || dir.exists() {
        bail!("an AVD named {name} already exists in {}", home.display());
    }
    fs::create_dir_all(&dir)?;
    let config = [
        ("AvdId", name.to_string()),
        ("PlayStore.enabled", tags.contains("playstore").to_string()),
        ("abi.type", abi.clone()),
        ("avd.ini.displayname", name.replace('_', " ")),
        ("avd.ini.encoding", "UTF-8".into()),
        ("hw.cpu.arch", arch.into()),
        ("hw.lcd.density", hw.lcd_density.to_string()),
        ("hw.lcd.height", hw.lcd_height.to_string()),
        ("hw.lcd.width", hw.lcd_width.to_string()),
        ("hw.ramSize", hw.ram_mb.to_string()),
        ("image.sysdir.1", format!("{}/", rel.display())),
        ("tag.display", p("SystemImage.TagDisplay")),
        ("tag.id", tag),
    ];
    fs::write(dir.join("config.ini"), ini_text(&config))?;
    let mut top = vec![
        ("avd.ini.encoding", "UTF-8".to_string()),
        ("path", dir.to_string_lossy().into_owned()),
    ];
    // path.rel is relative to the directory that holds avd/, as avdmanager writes it.
    if home.file_name().is_some_and(|n| n == "avd") {
        top.push(("path.rel", format!("avd/{name}.avd")));
    }
    top.push(("target", target));
    fs::write(&ini, ini_text(&top))?;
    Ok(dir)
}

fn ini_text(pairs: &[(&str, String)]) -> String {
    pairs.iter().map(|(k, v)| format!("{k}={v}\n")).collect()
}

/// Whether an emulator process for AVD `name` is running (`-avd <name>` or `@<name>` in its
/// argv, from `ps`).
pub fn is_running(name: &str) -> bool {
    Command::new("/bin/ps")
        .args(["-axo", "command="])
        .output()
        .is_ok_and(|o| running_in(&String::from_utf8_lossy(&o.stdout), name))
}

fn running_in(ps: &str, name: &str) -> bool {
    // ponytail: matched by name only; two AVD homes with the same name look alike.
    ps.lines().any(|l| {
        let argv: Vec<&str> = l.split_whitespace().collect();
        let emulator = argv
            .first()
            .is_some_and(|p| p.contains("qemu-system") || p.ends_with("/emulator"));
        emulator
            && (argv.windows(2).any(|w| w[0] == "-avd" && w[1] == name)
                || argv.contains(&format!("@{name}").as_str()))
    })
}

/// Delete AVD `name` from `home`: `<name>.ini` and `<name>.avd`, nothing else. The `path=` in
/// the `.ini` is never followed, so a hand-edited ini cannot point the delete elsewhere.
/// Refuses while an emulator runs it.
pub fn delete(home: &Path, name: &str) -> anyhow::Result<()> {
    check_name(name)?;
    let (ini, dir) = paths(home, name);
    if !ini.exists() && !dir.exists() {
        bail!("no AVD named {name} in {}", home.display());
    }
    if is_running(name) {
        bail!("{name} is running; stop its emulator first");
    }
    if dir.exists() {
        fs::remove_dir_all(&dir)?;
    }
    if ini.exists() {
        fs::remove_file(&ini)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tempdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("kiln-avd-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn names_and_args() {
        for bad in ["", "../x", "a/b", "a b", ".hidden"] {
            assert!(check_name(bad).is_err(), "{bad}");
        }
        check_name("Test_Phone-2.1").unwrap();
        assert_eq!(
            avdmanager_args(
                Path::new("/t/avd"),
                "T",
                "system-images;android-35;default;arm64-v8a",
                Some("pixel_6")
            )
            .join(" "),
            "create avd -n T -k system-images;android-35;default;arm64-v8a -p /t/avd/T.avd -d pixel_6"
        );
        let ps = "/sdk/emulator/qemu/darwin-aarch64/qemu-system-aarch64-headless -avd Some_Phone -port 5554\n\
                  /usr/bin/vim -avd Other\n/sdk/emulator/emulator @Other -no-window\n";
        assert!(running_in(ps, "Some_Phone"));
        assert!(running_in(ps, "Other"));
        assert!(!running_in(ps, "Some"));
        assert!(!running_in("/usr/bin/vim -avd X\n", "X"));
    }

    /// Writes an AVD for a fake system image into a temp home, checks the files, lists it with
    /// the real `emulator -list-avds` when an SDK is found (read-only), then deletes it.
    #[test]
    fn writes_lists_and_deletes() {
        let dir = tempdir("write");
        let (sdk_root, home) = (dir.join("sdk"), dir.join("avd"));
        let image = "system-images;android-35;google_apis_playstore;arm64-v8a";
        let img = sdk_root.join("system-images/android-35/google_apis_playstore/arm64-v8a");
        fs::create_dir_all(&img).unwrap();
        fs::write(
            img.join("source.properties"),
            "AndroidVersion.ApiLevel=35\nSystemImage.Abi=arm64-v8a\n\
             SystemImage.TagId=google_apis_playstore\nSystemImage.TagDisplay=Google Play\n",
        )
        .unwrap();
        let name = format!("Kiln_Test_{}", std::process::id());
        let avd_dir = write_avd(&home, &sdk_root, &name, image, &Hardware::default()).unwrap();
        let config = fs::read_to_string(avd_dir.join("config.ini")).unwrap();
        for line in [
            "abi.type=arm64-v8a",
            "hw.cpu.arch=arm64",
            "hw.lcd.width=1080",
            "hw.lcd.height=2400",
            "hw.lcd.density=420",
            "hw.ramSize=2048",
            "PlayStore.enabled=true",
            "tag.id=google_apis_playstore",
            "image.sysdir.1=system-images/android-35/google_apis_playstore/arm64-v8a/",
        ] {
            assert!(config.lines().any(|l| l == line), "{line} in\n{config}");
        }
        let ini = fs::read_to_string(home.join(format!("{name}.ini"))).unwrap();
        assert!(
            ini.contains("target=android-35\n")
                && ini.contains(&format!("path.rel=avd/{name}.avd\n"))
        );
        assert_eq!(
            property(&ini, "path").map(PathBuf::from),
            Some(avd_dir.clone())
        );
        assert!(write_avd(&home, &sdk_root, &name, image, &Hardware::default()).is_err());
        assert!(
            write_avd(
                &home,
                &sdk_root,
                "x",
                "platforms;android-35",
                &Hardware::default()
            )
            .is_err()
        );

        let real_sdk = std::env::var_os("ANDROID_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| crate::home().join("Library/Android/sdk"));
        let emulator = real_sdk.join("emulator/emulator");
        if emulator.is_file() {
            let o = Command::new(&emulator)
                .arg("-list-avds")
                .env("ANDROID_AVD_HOME", &home)
                .env("ANDROID_USER_HOME", &dir)
                .output()
                .unwrap();
            let out = String::from_utf8_lossy(&o.stdout);
            assert!(
                out.lines().any(|l| l.trim() == name),
                "emulator -list-avds: {out}"
            );
        } else {
            eprintln!("no emulator found; skipped -list-avds");
        }

        delete(&home, &name).unwrap();
        assert!(fs::read_dir(&home).unwrap().next().is_none());
        assert!(delete(&home, &name).is_err());
        fs::remove_dir_all(&dir).unwrap();
    }
}
