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

/// Kiln's heap caps (spec "LSP client": JVM servers get an explicit -Xmx). kotlin-lsp's own
/// vmoptions file says -Xmx2048m; jdtls has none (the JVM takes a quarter of RAM).
pub const KOTLIN_LSP_HEAP_MB: u32 = 1536;
pub const JDTLS_HEAP_MB: u32 = 1024;

/// Source roots and jars from Kiln's synced model, so jdtls imports nothing itself.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct JavaProject {
    pub source_paths: Vec<PathBuf>,
    pub libraries: Vec<PathBuf>,
}

/// One module of the model as jdtls needs it: its folder, the variant to follow, and that
/// variant's source roots.
#[derive(Clone, Debug, PartialEq)]
pub struct JavaModule {
    pub dir: PathBuf,
    pub variant: String,
    pub sources: Vec<PathBuf>,
}

/// The variant's source roots plus, from the AGP model dumps Kiln's sync writes to
/// `<module>/build/kiln/`, its generated source folders, `bootClasspath` (android.jar of the
/// compile SDK) and class folders' jars (R.jar). Folders that do not exist yet are kept: jdtls
/// picks them up once a build makes them.
/// ponytail: no library classpath (AARs, Maven jars) until the model carries one.
pub fn java_project(modules: &[JavaModule]) -> JavaProject {
    let mut p = JavaProject::default();
    let read = |f: &Path| -> Value { fs::read(f).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or(Value::Null) };
    let paths = |v: &Value| -> Vec<PathBuf> {
        v.as_array().into_iter().flatten().filter_map(|f| f["absolutePath"].as_str().map(PathBuf::from)).collect()
    };
    let push = |list: &mut Vec<PathBuf>, x: PathBuf| {
        if !list.contains(&x) {
            list.push(x);
        }
    };
    for m in modules {
        for s in &m.sources {
            push(&mut p.source_paths, s.clone());
        }
        let dumps = m.dir.join("build/kiln");
        for jar in paths(&read(&dumps.join("BasicAndroidProject.json"))["bootClasspath"]) {
            push(&mut p.libraries, jar);
        }
        let android = read(&dumps.join("AndroidProject.json"));
        let Some(v) = android["variants"].as_array().into_iter().flatten().find(|v| v["name"] == m.variant.as_str()) else {
            continue;
        };
        for g in paths(&v["mainArtifact"]["generatedSourceFolders"]) {
            push(&mut p.source_paths, g);
        }
        for c in paths(&v["mainArtifact"]["classesFolders"]).into_iter().filter(|c| c.extension().is_some_and(|e| e == "jar")) {
            push(&mut p.libraries, c);
        }
    }
    p
}

/// How to launch: `heap_mb` None is Kiln's cap, Some(0) the server's own default; `java` feeds
/// jdtls; `trigger` is the file whose open started the server; `shrink_heap` makes kotlin-lsp
/// hand idle heap back ([`SHRINK_HEAP`]).
#[derive(Clone, Debug, Default)]
pub struct Launch {
    pub heap_mb: Option<u32>,
    pub java: Option<JavaProject>,
    pub trigger: Option<PathBuf>,
    pub shrink_heap: bool,
}

/// G1 runs a concurrent cycle after 30 s without a collection and then uncommits down to 20%
/// free heap (the JVM's defaults are 40% and 70%), so an idle kotlin-lsp gives back what its
/// import and indexing grew.
pub const SHRINK_HEAP: &str = "-XX:MinHeapFreeRatio=10 -XX:MaxHeapFreeRatio=20 -XX:G1PeriodicGCInterval=30000";

/// The launch command for `server` on the project at `root`, with Kiln's defaults.
pub fn spec(server: Server, root: &Path, dir: &Path, project_jdk: (&Path, u32)) -> anyhow::Result<ServerSpec> {
    spec_with(server, root, dir, project_jdk, &Launch::default())
}

pub fn spec_with(server: Server, root: &Path, dir: &Path, project_jdk: (&Path, u32), launch: &Launch) -> anyhow::Result<ServerSpec> {
    let home = dir.join(server.artifact().dir_name());
    let Some(files) = launch_files(server, &home) else {
        bail!("{} is not installed in {}", server.artifact().dir_name(), dir.display())
    };
    let (jdk_home, jdk_major) = project_jdk;
    let heap = |default: u32| match launch.heap_mb {
        None => Some(default),
        Some(0) => None,
        Some(n) => Some(n),
    };
    Ok(match server {
        Server::Jdtls => {
            let jdk = jdk25(dir).context("no JDK 25 to run the server: `rusty lsp install jdk`")?;
            let [launcher, config] = files;
            let data = dir.join("jdtls-data").join(format!("{:016x}", fnv1a(root.as_os_str().as_encoded_bytes())));
            let runtime = format!("JavaSE-{jdk_major}");
            // jdtls refuses `java.project.sourcePaths` for sources inside a Gradle module (its
            // InvisibleProjectImporter skips a "mature project"), so Kiln writes an Eclipse
            // project of linked source folders and jars under its cache and opens that instead.
            let java = launch.java.clone().unwrap_or_default();
            let project = dir.join("jdtls-projects").join(format!("{:016x}", fnv1a(root.as_os_str().as_encoded_bytes())));
            let name = root.file_name().map_or("project".into(), |n| n.to_string_lossy().into_owned());
            write_eclipse_project(&project, &format!("kiln-{name}"), &java, jdk_major)?;
            let settings = json!({"java": {
                "configuration": {"runtimes": [{"name": runtime, "path": jdk_home, "default": true}]},
                // Kiln's model feeds the project: no Buildship import, no Gradle daemon.
                "import": {"gradle": {"enabled": false}, "maven": {"enabled": false}},
            }});
            let mut init = json!({"settings": settings});
            if let Some(t) = &launch.trigger {
                init["triggerFiles"] = json!([crate::file_uri(t)]);
            }
            let mut args: Vec<String> = [
                "-Declipse.application=org.eclipse.jdt.ls.core.id1",
                "-Dosgi.bundles.defaultStartLevel=4",
                "-Declipse.product=org.eclipse.jdt.ls.core.product",
                "-Xms64m",
                // Periodic G1 cycles hand idle heap back to the OS.
                "-XX:+UseG1GC",
                "-XX:G1PeriodicGCInterval=30000",
                "--add-modules=ALL-SYSTEM",
                "--add-opens",
                "java.base/java.util=ALL-UNNAMED",
                "--add-opens",
                "java.base/java.lang=ALL-UNNAMED",
            ]
            .map(String::from)
            .into();
            args.extend(heap(JDTLS_HEAP_MB).map(|mb| format!("-Xmx{mb}m")));
            args.extend(["-jar".into(), path_str(&launcher), "-configuration".into(), path_str(&config), "-data".into(), path_str(&data)]);
            ServerSpec {
                name: "jdtls".into(),
                program: jdk.join("bin/java"),
                args,
                env: vec![("JAVA_HOME".into(), path_str(&jdk))],
                initialization_options: init,
                settings,
                root: Some(project),
            }
        }
        Server::KotlinLsp => {
            let [launcher, _] = files;
            let mut env = vec![
                // The launcher runs the bundled JBR 25 (product-info.json); JAVA_HOME is for the
                // Gradle import, which honours it (release notes v271.2085: "Gradle and Maven
                // import honor JAVA_HOME"): Kiln's project JDK, not whatever is on PATH.
                ("JAVA_HOME".into(), path_str(jdk_home)),
            ];
            // `bin/intellij-server --help`: "IJ_JAVA_OPTIONS: extra JVM options for the
            // intellij-server process", read by the launcher after its vmoptions file.
            let opts: Vec<String> = heap(KOTLIN_LSP_HEAP_MB).map(|mb| format!("-Xmx{mb}m")).into_iter().chain(launch.shrink_heap.then(|| SHRINK_HEAP.into())).collect();
            if !opts.is_empty() {
                env.push(("IJ_JAVA_OPTIONS".into(), opts.join(" ")));
            }
            ServerSpec {
                name: "kotlin-lsp".into(),
                program: launcher,
                // `--stdio` and `--system-path` are listed by `bin/intellij-server --help`;
                // caches and indexes stay in Kiln's cache, one folder per project.
                args: vec![
                    "--stdio".into(),
                    "--system-path".into(),
                    path_str(&dir.join("kotlin-lsp-data").join(format!("{:016x}", fnv1a(root.as_os_str().as_encoded_bytes())))),
                ],
                env,
                // No documented way to feed it a model: the help page lists Gradle, Maven and
                // Bazel importers (jetbrains.com/help/intellij-vscode/Project-import.html). Its
                // log also lists a `json` build tool, and the public repo has an
                // `exportWorkspace` command that writes workspace.json, but the format and how
                // an import picks it up are undocumented. ponytail: generate workspace.json from
                // Kiln's model once that format is documented.
                initialization_options: Value::Null,
                settings: json!({"kiln": {"projectJdk": jdk_home}}),
                root: None,
            }
        }
    })
}

/// An Eclipse `.project` with one linked folder per existing source root, and a `.classpath`
/// with those folders, the project JDK's JRE container and the jars. Rewritten only when it
/// changes, so jdtls does not reimport for nothing. Class files go to `bin/` beside them.
fn write_eclipse_project(dir: &Path, name: &str, java: &JavaProject, jdk_major: u32) -> anyhow::Result<()> {
    let esc = |p: &Path| path_str(p).replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;");
    let roots: Vec<&PathBuf> = java.source_paths.iter().filter(|p| p.is_dir()).collect();
    let links: String = roots
        .iter()
        .enumerate()
        .map(|(i, p)| format!("    <link><name>src{i}</name><type>2</type><location>{}</location></link>\n", esc(p)))
        .collect();
    let dot_project = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<projectDescription>\n  <name>{}</name>\n  <comment>Generated by Rusty Studio from its synced model.</comment>\n  <projects/>\n  <buildSpec><buildCommand><name>org.eclipse.jdt.core.javabuilder</name><arguments/></buildCommand></buildSpec>\n  <natures><nature>org.eclipse.jdt.core.javanature</nature></natures>\n  <linkedResources>\n{links}  </linkedResources>\n</projectDescription>\n",
        esc(Path::new(name))
    );
    let mut cp = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<classpath>\n");
    for i in 0..roots.len() {
        cp.push_str(&format!("  <classpathentry kind=\"src\" path=\"src{i}\"/>\n"));
    }
    cp.push_str(&format!(
        "  <classpathentry kind=\"con\" path=\"org.eclipse.jdt.launching.JRE_CONTAINER/org.eclipse.jdt.internal.debug.ui.launcher.StandardVMType/JavaSE-{jdk_major}\"/>\n"
    ));
    for jar in java.libraries.iter().filter(|p| p.is_file()) {
        cp.push_str(&format!("  <classpathentry kind=\"lib\" path=\"{}\"/>\n", esc(jar)));
    }
    cp.push_str("  <classpathentry kind=\"output\" path=\"bin\"/>\n</classpath>\n");
    fs::create_dir_all(dir)?;
    for (file, text) in [(".project", dot_project), (".classpath", cp)] {
        let path = dir.join(file);
        if fs::read_to_string(&path).ok().as_deref() != Some(text.as_str()) {
            fs::write(&path, text)?;
        }
    }
    Ok(())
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

        assert!(s.args.contains(&"-Xmx1024m".to_string()));
        assert_eq!(s.settings["java"]["import"]["gradle"]["enabled"], false);

        let k = spec(Server::KotlinLsp, Path::new("/p/app"), &d, (&jbr, 21)).unwrap();
        assert!(k.program.ends_with("kotlin-server/bin/intellij-server"));
        let env = |k: &ServerSpec| k.env.iter().map(|(a, b)| format!("{a}={b}")).collect::<Vec<_>>();
        assert_eq!(env(&k), [format!("JAVA_HOME={}", jbr.display()), "IJ_JAVA_OPTIONS=-Xmx1536m".into()]);
        let uncapped = spec_with(Server::KotlinLsp, Path::new("/p/app"), &d, (&jbr, 21), &Launch { heap_mb: Some(0), ..Default::default() }).unwrap();
        assert_eq!(env(&uncapped).len(), 1);
        let shrink = spec_with(Server::KotlinLsp, Path::new("/p/app"), &d, (&jbr, 21), &Launch { shrink_heap: true, ..Default::default() }).unwrap();
        assert_eq!(env(&shrink)[1], format!("IJ_JAVA_OPTIONS=-Xmx1536m {SHRINK_HEAP}"));

        // jdtls fed from the model: an Eclipse project of existing roots and jars.
        let (src, jar) = (d.join("core/src/main/java"), d.join("sdk/android&.jar"));
        fs::create_dir_all(&src).unwrap();
        touch(jar.clone());
        let java = JavaProject { source_paths: vec![src.clone(), d.join("gen/missing")], libraries: vec![jar, d.join("R.jar")] };
        let launch = Launch { heap_mb: Some(512), java: Some(java), trigger: Some("/p/app/core/A.java".into()), ..Default::default() };
        let j = spec_with(Server::Jdtls, Path::new("/p/app"), &d, (&jbr, 21), &launch).unwrap();
        let proj = j.root.clone().unwrap();
        assert!(proj.starts_with(d.join("jdtls-projects")));
        let dot = fs::read_to_string(proj.join(".project")).unwrap();
        assert!(dot.contains(&format!("<link><name>src0</name><type>2</type><location>{}</location></link>", src.display())));
        assert!(!dot.contains("src1") && dot.contains("<name>kiln-app</name>"));
        let cp = fs::read_to_string(proj.join(".classpath")).unwrap();
        assert!(cp.contains("android&amp;.jar") && !cp.contains("R.jar") && cp.contains("StandardVMType/JavaSE-21"));
        assert_eq!(j.initialization_options["triggerFiles"], json!(["file:///p/app/core/A.java"]));
        assert!(j.args.contains(&"-Xmx512m".to_string()));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn java_project_from_dumps() {
        let d = scratch("dumps");
        let m = d.join("core");
        fs::create_dir_all(m.join("build/kiln")).unwrap();
        let f = |p: &str| json!({"absolutePath": p});
        let basic = json!({"bootClasspath": [f("/sdk/platforms/android-36/android.jar")]});
        let android = json!({"variants": [
            {"name": "release", "mainArtifact": {"generatedSourceFolders": [f("/gen/release")]}},
            {"name": "debug", "mainArtifact": {
                "generatedSourceFolders": [f("/gen/debug")],
                "classesFolders": [f("/classes/debug"), f("/r/debug/R.jar")]}}]});
        fs::write(m.join("build/kiln/BasicAndroidProject.json"), basic.to_string()).unwrap();
        fs::write(m.join("build/kiln/AndroidProject.json"), android.to_string()).unwrap();
        let src = m.join("src/main/java");
        let mods = [
            JavaModule { dir: m.clone(), variant: "debug".into(), sources: vec![src.clone()] },
            JavaModule { dir: d.join("never-synced"), variant: "debug".into(), sources: vec![src.clone()] },
        ];
        let p = java_project(&mods);
        assert_eq!(p.source_paths, [src, PathBuf::from("/gen/debug")]);
        assert_eq!(p.libraries, [PathBuf::from("/sdk/platforms/android-36/android.jar"), PathBuf::from("/r/debug/R.jar")]);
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
