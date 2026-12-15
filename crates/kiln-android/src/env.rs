//! SDK and JDK detection, and the login-shell environment children run with.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use anyhow::bail;

use crate::{home, output_timeout, property};

/// Spec "Environment and JDK". The login-shell environment is captured once
/// (`$SHELL -l -i -c '/usr/bin/env -0'`, 5 s timeout) and passed to children; never stored
/// or logged.
#[derive(Clone)]
pub struct Env {
    pub sdk: PathBuf,
    pub sdk_source: String,
    pub java_home: PathBuf,
    /// Major version read from `$JAVA_HOME/release`, never from java_home's exit code.
    pub java_version: u32,
    /// Which rung of the ladder found it, for the build chip.
    pub java_source: String,
    pub warnings: Vec<String>,
    pub vars: Vec<(String, String)>,
}

/// Hand-written so `{:?}` never prints the captured environment.
impl std::fmt::Debug for Env {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Env")
            .field("sdk", &self.sdk)
            .field("sdk_source", &self.sdk_source)
            .field("java_home", &self.java_home)
            .field("java_version", &self.java_version)
            .field("java_source", &self.java_source)
            .field("warnings", &self.warnings)
            .field("vars", &format_args!("<{} redacted>", self.vars.len()))
            .finish()
    }
}

/// SDK: local.properties sdk.dir, then ANDROID_HOME / ANDROID_SDK_ROOT, then
/// ~/Library/Android/sdk. JDK, first hit wins: gradle/gradle-daemon-jvm.properties,
/// org.gradle.java.home, .idea/gradle.xml gradleJvm, `java_home -v 21` (verified 21), Android
/// Studio's bundled JBR 21 (D5), then `-v 17` (verified) with a warning, else error.
pub fn detect(project_root: &Path) -> anyhow::Result<Env> {
    let mut warnings = Vec::new();
    let vars = match login_env() {
        Some(v) => v,
        None => {
            warnings.push("could not read the login shell environment; using Rusty Studio's own".into());
            std::env::vars().collect()
        }
    };
    let var = |k: &str| {
        vars.iter()
            .find(|(n, _)| n == k)
            .map(|(_, v)| v.clone())
            .or_else(|| std::env::var(k).ok())
            .filter(|v| !v.is_empty())
    };

    let local = fs::read_to_string(project_root.join("local.properties")).unwrap_or_default();
    let sdk_candidates = [
        (property(&local, "sdk.dir"), "local.properties sdk.dir"),
        (var("ANDROID_HOME"), "ANDROID_HOME"),
        (var("ANDROID_SDK_ROOT"), "ANDROID_SDK_ROOT"),
        (
            Some(
                home()
                    .join("Library/Android/sdk")
                    .to_string_lossy()
                    .into_owned(),
            ),
            "~/Library/Android/sdk",
        ),
    ];
    let mut sdk = None;
    for (path, source) in sdk_candidates {
        let Some(path) = path.map(PathBuf::from) else {
            continue;
        };
        if path.is_dir() {
            sdk = Some((path, source.to_string()));
            break;
        }
        warnings.push(format!(
            "{source} points to {}, which does not exist",
            path.display()
        ));
    }
    let Some((sdk, sdk_source)) = sdk else {
        bail!("no Android SDK found: set sdk.dir in local.properties or ANDROID_HOME")
    };

    let (java_home, java_version, java_source) = find_jdk(project_root, &var, &mut warnings)?;
    Ok(Env {
        sdk,
        sdk_source,
        java_home,
        java_version,
        java_source,
        warnings,
        vars,
    })
}

impl Env {
    pub fn adb(&self) -> PathBuf {
        self.sdk.join("platform-tools/adb")
    }
    pub fn emulator(&self) -> PathBuf {
        self.sdk.join("emulator/emulator")
    }
    /// A Command with the captured environment plus JAVA_HOME and ANDROID_HOME set.
    pub fn command(&self, program: impl AsRef<std::ffi::OsStr>) -> Command {
        let mut cmd = Command::new(program);
        cmd.env_clear()
            .envs(self.vars.iter().map(|(k, v)| (k, v)))
            .env("JAVA_HOME", &self.java_home)
            .env("ANDROID_HOME", &self.sdk)
            // AGP rejects ANDROID_SDK_ROOT when it disagrees with ANDROID_HOME.
            .env_remove("ANDROID_SDK_ROOT");
        cmd
    }
}

/// The JDK ladder. Each rung that names a version is accepted only if the home's `release`
/// file says that major version.
fn find_jdk(
    root: &Path,
    var: &dyn Fn(&str) -> Option<String>,
    warnings: &mut Vec<String>,
) -> anyhow::Result<(PathBuf, u32, String)> {
    let read = |p: PathBuf| fs::read_to_string(p).unwrap_or_default();

    let daemon_jvm = read(root.join("gradle/gradle-daemon-jvm.properties"));
    if let Some(v) = property(&daemon_jvm, "toolchainVersion") {
        match v
            .parse::<u32>()
            .ok()
            .and_then(|n| java_home_v(n).map(|h| (h, n)))
        {
            Some((h, n)) => return Ok((h, n, "gradle-daemon-jvm.properties".into())),
            None => warnings.push(format!(
                "gradle-daemon-jvm.properties asks for JDK {v}, which is not installed"
            )),
        }
    }

    // Gradle lets ~/.gradle/gradle.properties override the project's.
    let user_props = read(home().join(".gradle/gradle.properties"));
    let proj_props = read(root.join("gradle.properties"));
    if let Some(p) = property(&user_props, "org.gradle.java.home")
        .or_else(|| property(&proj_props, "org.gradle.java.home"))
    {
        match release_major(Path::new(&p)) {
            Some(n) => return Ok((p.into(), n, "org.gradle.java.home".into())),
            None => warnings.push(format!("org.gradle.java.home {p} is not a JDK")),
        }
    }

    if let Some(jvm) = gradle_jvm(&read(root.join(".idea/gradle.xml"))) {
        let home = match jvm.as_str() {
            "#JAVA_HOME" => var("JAVA_HOME"),
            "#GRADLE_LOCAL_JAVA_HOME" => {
                property(&read(root.join(".gradle/config.properties")), "java.home")
            }
            p if p.starts_with('/') => Some(p.to_string()),
            // ponytail: IDE JDK-table names are only resolved where the IDE downloads JDKs.
            name => Some(
                home()
                    .join("Library/Java/JavaVirtualMachines")
                    .join(name)
                    .join("Contents/Home")
                    .to_string_lossy()
                    .into_owned(),
            ),
        };
        match home.and_then(|h| Some((release_major(Path::new(&h))?, h))) {
            Some((n, h)) => return Ok((h.into(), n, ".idea/gradle.xml gradleJvm".into())),
            None => warnings.push(format!(
                ".idea/gradle.xml gradleJvm {jvm} did not resolve to a JDK"
            )),
        }
    }

    if let Some(h) = java_home_v(21) {
        return Ok((h, 21, "java_home -v 21".into()));
    }
    if let Some(h) = studio_jbr(&[PathBuf::from("/Applications"), home().join("Applications")]) {
        return Ok((h, 21, "Android Studio JBR".into()));
    }
    if let Some(h) = java_home_v(17) {
        warnings.push("JDK 21 not found; building with JDK 17".into());
        return Ok((h, 17, "java_home -v 17".into()));
    }
    bail!("no JDK 21 or 17 found: install one, or set org.gradle.java.home")
}

/// `/usr/libexec/java_home -v <n>`, accepted only if the home really is JDK `n`: java_home
/// exits 0 and prints another version when `n` is missing.
fn java_home_v(n: u32) -> Option<PathBuf> {
    let out = output_timeout(
        Command::new("/usr/libexec/java_home").args(["-v", &n.to_string()]),
        Duration::from_secs(5),
    )
    .ok()?;
    let home = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
    (out.status.success() && release_major(&home) == Some(n)).then_some(home)
}

/// The JBR 21 bundled in `Android Studio*.app` under `dirs`, stable Studio first, then other
/// channels by name. A JBR whose `release` file is not 21 is skipped.
fn studio_jbr(dirs: &[PathBuf]) -> Option<PathBuf> {
    let mut apps: Vec<PathBuf> = dirs
        .iter()
        .filter_map(|d| fs::read_dir(d).ok())
        .flatten()
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            let n = p.file_name().unwrap_or_default().to_string_lossy();
            n.starts_with("Android Studio") && n.ends_with(".app")
        })
        .collect();
    apps.sort_by_key(|p| (!p.ends_with("Android Studio.app"), p.clone()));
    apps.into_iter()
        .map(|a| a.join("Contents/jbr/Contents/Home"))
        .find(|h| release_major(h) == Some(21))
}

fn release_major(home: &Path) -> Option<u32> {
    parse_java_version(&fs::read_to_string(home.join("release")).ok()?)
}

/// `JAVA_VERSION="17.0.14"` → 17, `"1.8.0_392"` → 8.
fn parse_java_version(release: &str) -> Option<u32> {
    let v = property(release, "JAVA_VERSION")?;
    let mut parts = v.trim_matches('"').split(['.', '_', '+', '-']);
    match parts.next()?.parse().ok()? {
        1 => parts.next()?.parse().ok(),
        n => Some(n),
    }
}

/// `<option name="gradleJvm" value="..." />` from .idea/gradle.xml.
fn gradle_jvm(xml: &str) -> Option<String> {
    let at = xml.find("name=\"gradleJvm\"")?;
    let rest = &xml[at..];
    let rest = &rest[rest.find("value=\"")? + 7..];
    Some(rest[..rest.find('"')?].to_string())
}

/// `$SHELL -l -i -c '/usr/bin/env -0'`, 5 s timeout. None on any failure.
fn login_env() -> Option<Vec<(String, String)>> {
    let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".into());
    let out = output_timeout(
        Command::new(shell).args(["-l", "-i", "-c", "/usr/bin/env -0"]),
        Duration::from_secs(5),
    )
    .ok()?;
    let vars = parse_env0(&out.stdout);
    (out.status.success() && !vars.is_empty()).then_some(vars)
}

/// NUL-separated `K=V`. Rc files may print junk first, so keep only identifier keys.
fn parse_env0(b: &[u8]) -> Vec<(String, String)> {
    String::from_utf8_lossy(b)
        .split('\0')
        .filter_map(|kv| {
            let (k, v) = kv.split_once('=')?;
            let ident = k
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
            let skip = matches!(k, "_" | "PWD" | "OLDPWD" | "SHLVL");
            (ident && !skip).then(|| (k.to_string(), v.to_string()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn java_versions() {
        assert_eq!(
            parse_java_version("IMPLEMENTOR=\"x\"\nJAVA_VERSION=\"17.0.14\"\n"),
            Some(17)
        );
        assert_eq!(parse_java_version("JAVA_VERSION=\"21\"\n"), Some(21));
        assert_eq!(parse_java_version("JAVA_VERSION=\"1.8.0_392\"\n"), Some(8));
        assert_eq!(parse_java_version("nothing"), None);
    }

    #[test]
    fn gradle_xml() {
        let xml = r##"<GradleProjectSettings>
          <option name="externalProjectPath" value="$PROJECT_DIR$" />
          <option name="gradleJvm" value="#GRADLE_LOCAL_JAVA_HOME" />"##;
        assert_eq!(gradle_jvm(xml).unwrap(), "#GRADLE_LOCAL_JAVA_HOME");
        assert_eq!(gradle_jvm("<x/>"), None);
    }

    #[test]
    fn env0() {
        let b = b"motd junk\nPATH=/usr/bin:/bin\0HOME=/h\0_=/usr/bin/env\0BAD KEY=x\0EMPTY=\0MULTI=a\nb\0";
        let v = parse_env0(b);
        let keys: Vec<_> = v.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(keys, ["HOME", "EMPTY", "MULTI"]);
        assert_eq!(v[2].1, "a\nb");
    }

    #[test]
    fn debug_redacts_vars() {
        let e = Env {
            sdk: "/s".into(),
            sdk_source: "x".into(),
            java_home: "/j".into(),
            java_version: 17,
            java_source: "x".into(),
            warnings: vec![],
            vars: vec![("SECRET".into(), "hunter2".into())],
        };
        let s = format!("{e:?}");
        assert!(!s.contains("hunter2") && !s.contains("SECRET"), "{s}");
    }

    #[test]
    fn studio_jbr_prefers_stable_and_checks_release() {
        let dir = std::env::temp_dir().join(format!("kiln-jbr-{}", std::process::id()));
        let jbr = |app: &str, v: &str| {
            let h = dir.join(app).join("Contents/jbr/Contents/Home");
            fs::create_dir_all(&h).unwrap();
            fs::write(h.join("release"), format!("JAVA_VERSION=\"{v}\"\n")).unwrap();
            h
        };
        assert_eq!(studio_jbr(std::slice::from_ref(&dir)), None);
        let preview = jbr("Android Studio Preview.app", "21.0.10");
        assert_eq!(studio_jbr(std::slice::from_ref(&dir)), Some(preview.clone()));
        jbr("Android Studio.app", "17.0.9");
        assert_eq!(studio_jbr(std::slice::from_ref(&dir)), Some(preview), "17 is skipped");
        let stable = jbr("Android Studio.app", "21.0.6");
        assert_eq!(studio_jbr(std::slice::from_ref(&dir)), Some(stable));
        let _ = fs::remove_dir_all(&dir);
    }

    /// On a machine with a JDK, detection resolves one whose release file matches its rung.
    #[test]
    fn detect_here() {
        let dir = std::env::temp_dir().join(format!("kiln-env-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        match detect(&dir) {
            Ok(e) => {
                assert_eq!(release_major(&e.java_home), Some(e.java_version));
                assert!(e.sdk.is_dir());
            }
            Err(e) => eprintln!("skipped: {e}"),
        }
        let _ = fs::remove_dir_all(&dir);
    }
}
