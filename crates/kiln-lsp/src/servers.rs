//! Hosting: where each language server lives, what it needs, and how to launch it.
//!
//! Install location: `~/Library/Caches/kiln/servers/<name>-<version>/`. Both servers need a
//! JDK 25 to run (jdtls's README: "Java 25 (at a minimum)"; kotlin-lsp since v262), which is
//! found with `java_home -v 25` or in the same cache. The project's own JDK (21, from the Gradle
//! JDK ladder in kiln-android's env) is what jdtls compiles against.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, bail};
use serde_json::{Value, json};

use crate::ServerSpec;
use crate::download::Artifact;

/// Eclipse jdtls milestone 1.64.0, from download.eclipse.org/jdtls/milestones/1.64.0/.
pub const JDTLS: Artifact = Artifact {
    name: "jdtls",
    version: "1.64.0",
    url: "https://download.eclipse.org/jdtls/milestones/1.64.0/jdt-language-server-1.64.0-202612071418.tar.gz",
    sha256: "3621cbc4649c676873676bfde8bcf07bf3ed08da19e04bd98ab8aff5debdf6fd",
    sha256_source: "https://download.eclipse.org/jdtls/milestones/1.64.0/jdt-language-server-1.64.0-202612071418.tar.gz.sha256",
    size: Some(48_300_000), // listed as "48.3M"
};

/// JetBrains kotlin-lsp v271.3588.0 (latest release), macOS arm64 standalone. v262 builds carry
/// an expiry date: v262.9593.0 refused to start in December 2026 ("This build has expired").
pub const KOTLIN_LSP: Artifact = Artifact {
    name: "kotlin-lsp",
    version: "271.3588.0",
    url: "https://download.jetbrains.com/language-server/kotlin-server/271.3588.0/kotlin-server-271.3588.0-aarch64.sit",
    sha256: "db72f02b4a70936133d66ffbe7540bbed1da3740ab4822dc6684edd04e51b296",
    sha256_source: "https://download.jetbrains.com/language-server/kotlin-server/271.3588.0/kotlin-server-271.3588.0-aarch64.sit.sha256",
    size: Some(365_630_939), // Content-Length
};

/// Temurin JDK 25 for macOS aarch64, to run both servers (never registered with java_home).
pub const JDK25: Artifact = Artifact {
    name: "jdk",
    version: "25.0.5.1+2",
    url: "https://github.com/adoptium/temurin25-binaries/releases/download/jdk-25.0.5.1%2B2/OpenJDK25U-jdk_aarch64_mac_hotspot_25.0.5.1_2.tar.gz",
    sha256: "248353ea41be39d5d2c1c67c7ce0ae4d1668966aacd0c5308464bc1be42f677b",
    sha256_source: "https://api.adoptium.net/v3/assets/latest/25/hotspot?architecture=aarch64&image_type=jdk&os=mac&vendor=eclipse",
    size: Some(136_452_381),
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Server {
    Jdtls,
    KotlinLsp,
}

impl Server {
    pub const ALL: [Server; 2] = [Server::Jdtls, Server::KotlinLsp];

    pub fn name(self) -> &'static str {
        self.artifact().name
    }

    pub fn from_name(name: &str) -> Option<Server> {
        Server::ALL.into_iter().find(|s| s.name() == name)
    }

    pub fn artifact(self) -> &'static Artifact {
        match self {
            Server::Jdtls => &JDTLS,
            Server::KotlinLsp => &KOTLIN_LSP,
        }
    }

    /// LSP languageId for a file this server handles.
    pub fn language_id(self) -> &'static str {
        match self {
            Server::Jdtls => "java",
            Server::KotlinLsp => "kotlin",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Status {
    Installed { path: PathBuf, version: String },
    /// `what` names every missing download; `size_hint` is their sum in bytes when known.
    NeedsDownload { what: String, size_hint: Option<u64> },
    /// The project JDK the server compiles against is missing.
    NoJdk { need: u32 },
}

/// `~/Library/Caches/kiln/servers`.
pub fn servers_dir() -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join("Library/Caches/kiln/servers")
}

/// What `server` still needs downloaded into `dir`: the server itself, and a JDK 25 to run it.
pub fn missing(server: Server, dir: &Path) -> Vec<&'static Artifact> {
    let mut m = Vec::new();
    if launch_files(server, &dir.join(server.artifact().dir_name())).is_none() {
        m.push(server.artifact());
    }
    if jdk25(dir).is_none() {
        m.push(&JDK25);
    }
    m
}

/// `project_jdk` is the project's JDK home and major version (kiln-android `env::detect`).
pub fn status(server: Server, dir: &Path, project_jdk: Option<(&Path, u32)>) -> Status {
    if server == Server::Jdtls && project_jdk.is_none() {
        return Status::NoJdk { need: 21 };
    }
    let missing = missing(server, dir);
    if missing.is_empty() {
        let a = server.artifact();
        return Status::Installed { path: dir.join(a.dir_name()), version: a.version.to_string() };
    }
    Status::NeedsDownload {
        what: missing.iter().map(|a| a.dir_name()).collect::<Vec<_>>().join(" + "),
        size_hint: missing.iter().map(|a| a.size).sum(),
    }
}

/// A JDK 25 home: Kiln's cache first (it is the pinned one), then `java_home -v 25`, accepted
/// only if its `release` file says 25.
pub fn jdk25(dir: &Path) -> Option<PathBuf> {
    let cached = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("jdk-25")))
        .map(|p| find_under(&p, "Contents/Home").unwrap_or(p))
        .find(|h| release_major(h) == Some(25));
    cached.or_else(|| {
        let out = Command::new("/usr/libexec/java_home").args(["-v", "25"]).output().ok()?;
        let home = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
        (out.status.success() && release_major(&home) == Some(25)).then_some(home)
    })
}

/// The launch command for `server` on the project at `root`.
pub fn spec(server: Server, root: &Path, dir: &Path, project_jdk: (&Path, u32)) -> anyhow::Result<ServerSpec> {
    let home = dir.join(server.artifact().dir_name());
    let Some(files) = launch_files(server, &home) else {
        bail!("{} is not installed in {}", server.artifact().dir_name(), dir.display())
    };
    let jdk = jdk25(dir).context("no JDK 25 to run the server: `kiln lsp install jdk`")?;
    let (jdk_home, jdk_major) = project_jdk;
    Ok(match server {
        Server::Jdtls => {
            let [launcher, config] = files;
            let data = dir.join("jdtls-data").join(format!("{:016x}", fnv1a(root.as_os_str().as_encoded_bytes())));
            let runtime = format!("JavaSE-{jdk_major}");
            let settings = json!({"java": {
                "configuration": {"runtimes": [{"name": runtime, "path": jdk_home, "default": true}]},
                "import": {"gradle": {"java": {"home": jdk_home}}},
            }});
            ServerSpec {
                name: "jdtls".into(),
                program: jdk.join("bin/java"),
                args: [
                    "-Declipse.application=org.eclipse.jdt.ls.core.id1",
                    "-Dosgi.bundles.defaultStartLevel=4",
                    "-Declipse.product=org.eclipse.jdt.ls.core.product",
                    // Modest heap; periodic G1 cycles hand idle heap back to the OS.
                    "-Xms64m",
                    "-Xmx768m",
                    "-XX:+UseG1GC",
                    "-XX:G1PeriodicGCInterval=30000",
                    "--add-modules=ALL-SYSTEM",
                    "--add-opens",
                    "java.base/java.util=ALL-UNNAMED",
                    "--add-opens",
                    "java.base/java.lang=ALL-UNNAMED",
                    "-jar",
                ]
                .into_iter()
                .map(String::from)
                .chain([path_str(&launcher), "-configuration".into(), path_str(&config)])
                .chain(["-data".into(), path_str(&data)])
                .collect(),
                env: vec![("JAVA_HOME".into(), path_str(&jdk))],
                initialization_options: json!({"settings": settings}),
                settings,
            }
        }
        Server::KotlinLsp => {
            let [launcher, _] = files;
            ServerSpec {
                name: "kotlin-lsp".into(),
                program: launcher,
                // `--stdio` and `--system-path` are listed by `bin/intellij-server --help` (v262).
                // The archive bundles its own JBR 25, which the native launcher uses; caches and
                // indexes stay in Kiln's cache, one folder per project.
                args: vec![
                    "--stdio".into(),
                    "--system-path".into(),
                    path_str(&dir.join("kotlin-lsp-data").join(format!("{:016x}", fnv1a(root.as_os_str().as_encoded_bytes())))),
                ],
                // JAVA_HOME only in the child: it runs the server, not the project build.
                env: vec![("JAVA_HOME".into(), path_str(&jdk))],
                // v262 documents no setting for the project JDK: its import uses the Gradle
                // toolchain JDK (release notes). Kiln still answers workspace/configuration.
                initialization_options: Value::Null,
                settings: json!({"kiln": {"projectJdk": jdk_home}}),
            }
        }
    })
}

/// jdtls: [equinox launcher jar, config dir]; kotlin-lsp: [bin/intellij-server, its home].
/// Archives may unpack flat or into one top folder, so one level down is searched too.
fn launch_files(server: Server, home: &Path) -> Option<[PathBuf; 2]> {
    match server {
        Server::Jdtls => {
            let plugins = find_under(home, "plugins")?;
            let launcher = fs::read_dir(&plugins).ok()?.filter_map(|e| e.ok()).map(|e| e.path()).find(|p| {
                let n = p.file_name().unwrap_or_default().to_string_lossy();
                n.starts_with("org.eclipse.equinox.launcher_") && n.ends_with(".jar")
            })?;
            let base = plugins.parent()?;
            let arm = cfg!(target_arch = "aarch64").then(|| base.join("config_mac_arm"));
            let config = arm.filter(|p| p.is_dir()).unwrap_or_else(|| base.join("config_mac"));
            config.is_dir().then_some([launcher, config])
        }
        Server::KotlinLsp => {
            let launcher = find_under(home, "bin/intellij-server")?;
            Some([launcher, home.to_path_buf()])
        }
    }
}

/// `dir/rel`, or `dir/<one child>/rel`.
fn find_under(dir: &Path, rel: &str) -> Option<PathBuf> {
    let direct = dir.join(rel);
    if direct.exists() {
        return Some(direct);
    }
    fs::read_dir(dir).ok()?.filter_map(|e| e.ok()).map(|e| e.path().join(rel)).find(|p| p.exists())
}

fn release_major(home: &Path) -> Option<u32> {
    let text = fs::read_to_string(home.join("release")).ok()?;
    let v = text.lines().find_map(|l| l.strip_prefix("JAVA_VERSION="))?.trim_matches('"');
    v.split(['.', '+', '-']).next()?.parse().ok()
}

fn path_str(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

/// Stable across Rust releases, unlike DefaultHasher; names the per-project jdtls workspace.
fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf29ce484222325, |h, &b| (h ^ b as u64).wrapping_mul(0x100000001b3))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("kiln-lsp-servers-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn touch(p: PathBuf) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, "").unwrap();
    }

    #[test]
    fn status_and_spec_from_a_fake_install() {
        let d = scratch("install");
        let jbr = d.join("jbr21");
        fs::create_dir_all(&jbr).unwrap();
        let project = Some((jbr.as_path(), 21));

        assert_eq!(status(Server::Jdtls, &d, None), Status::NoJdk { need: 21 });
        match status(Server::Jdtls, &d, project) {
            Status::NeedsDownload { what, .. } => assert!(what.starts_with("jdtls-1.64.0"), "{what}"),
            s => panic!("{s:?}"),
        }

        // A flat jdtls, a nested kotlin-lsp, and a Temurin-shaped JDK 25.
        let j = d.join(JDTLS.dir_name());
        touch(j.join("plugins/org.eclipse.equinox.launcher_1.7.0.v2025.jar"));
        touch(j.join("plugins/org.eclipse.equinox.launcher.cocoa.macosx_1.0.jar"));
        fs::create_dir_all(j.join("config_mac")).unwrap();
        fs::create_dir_all(j.join("config_mac_arm")).unwrap();
        touch(d.join(KOTLIN_LSP.dir_name()).join("kotlin-server/bin/intellij-server"));
        let jdk = d.join("jdk-25.0.5.1+2/jdk-25.0.5.1+2/Contents/Home");
        fs::create_dir_all(&jdk).unwrap();
        fs::write(jdk.join("release"), "JAVA_VERSION=\"25.0.5\"\n").unwrap();

        assert_eq!(jdk25(&d), Some(jdk.clone()));
        assert!(matches!(status(Server::KotlinLsp, &d, None), Status::Installed { .. }));
        let s = spec(Server::Jdtls, Path::new("/p/app"), &d, (&jbr, 21)).unwrap();
        assert_eq!(s.program, jdk.join("bin/java"));
        let launcher = s.args.iter().position(|a| a == "-jar").map(|i| &s.args[i + 1]).unwrap();
        assert!(launcher.ends_with("launcher_1.7.0.v2025.jar"), "{launcher}");
        let config = s.args.iter().position(|a| a == "-configuration").map(|i| &s.args[i + 1]).unwrap();
        let expect = if cfg!(target_arch = "aarch64") { "config_mac_arm" } else { "config_mac" };
        assert!(config.ends_with(expect), "{config}");
        assert_eq!(s.settings["java"]["configuration"]["runtimes"][0]["name"], "JavaSE-21");
        let data = s.args.last().unwrap();
        assert!(data.contains("jdtls-data/"), "{data}");
        let other = spec(Server::Jdtls, Path::new("/p/other"), &d, (&jbr, 21)).unwrap();
        assert_ne!(other.args.last(), s.args.last(), "one workspace per project");

        let k = spec(Server::KotlinLsp, Path::new("/p/app"), &d, (&jbr, 21)).unwrap();
        assert!(k.program.ends_with("kotlin-server/bin/intellij-server"));
        assert_eq!(k.env, [("JAVA_HOME".to_string(), path_str(&jdk))]);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn pinned_artifacts_are_complete() {
        for a in [JDTLS, KOTLIN_LSP, JDK25] {
            assert!(a.url.starts_with("https://") && a.sha256.len() == 64, "{a:?}");
            assert!(a.sha256_source.starts_with("https://"));
        }
    }
}
