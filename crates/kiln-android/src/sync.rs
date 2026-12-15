//! Project sync: AGP's v2 models dumped by Kiln's init script, read into a small [`Model`] saved
//! at `<root>/.kiln/model.json`. Opening a project never syncs; a sync runs on `rusty sync`, or on
//! Build/Run while the model is never-synced or stale ([`ensure`]).

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use anyhow::Context;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::build::{self, Line, Problem};
use crate::{Ctx, cache_dir};

const INIT_SCRIPT: &str = include_str!("kiln.sync.init.gradle.kts");
const MODELS: [&str; 4] = [
    "BasicAndroidProject",
    "AndroidProject",
    "AndroidDsl",
    "Versions",
];

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Model {
    /// AGP version, from Versions.
    pub agp: Option<String>,
    pub modules: Vec<Module>,
    /// One per KILN-MODEL-ERROR line or unreadable dump: "<path> <message>".
    pub errors: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Module {
    /// Gradle path, ":app".
    pub path: String,
    /// projectType: APPLICATION, LIBRARY, DYNAMIC_FEATURE, …
    pub kind: String,
    pub namespace: Option<String>,
    pub variants: Vec<Variant>,
    /// main source set: java and kotlin directories.
    pub sources: Vec<PathBuf>,
    pub res: Vec<PathBuf>,
    pub manifest: Option<PathBuf>,
    /// Every source set the module declares, main first: build types, flavors, flavor
    /// combinations and variants. Directories are listed whether or not they exist.
    #[serde(default)]
    pub source_sets: Vec<SourceSet>,
}

/// One source set ("main", "debug", "free", "freeDebug").
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SourceSet {
    pub name: String,
    /// java and kotlin directories.
    pub sources: Vec<PathBuf>,
    pub res: Vec<PathBuf>,
    pub manifest: Option<PathBuf>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Variant {
    pub name: String,
    pub build_type: Option<String>,
    pub debuggable: bool,
    /// The variant's signingConfig is set (release without one builds an unsigned APK).
    pub signed: bool,
    pub application_id: Option<String>,
    pub min_sdk: Option<u32>,
    /// Task names without the module path: "assembleFreeDebug".
    pub assemble_task: String,
    /// The redirect file that points at output-metadata.json.
    pub apk_listing: Option<PathBuf>,
    pub bundle_task: Option<String>,
    pub bundle_listing: Option<PathBuf>,
    /// The source sets it compiles, lowest priority first: main, its flavors (last dimension
    /// first), the flavor combination, the build type, the variant itself.
    #[serde(default)]
    pub source_sets: Vec<String>,
}

impl Model {
    pub fn module(&self, path: &str) -> Option<&Module> {
        self.modules.iter().find(|m| m.path == path)
    }

    /// The first application module by Gradle path (":app" before ":app-catalog"); users pick
    /// another explicitly.
    pub fn app_module(&self) -> Option<&Module> {
        self.modules
            .iter()
            .filter(|m| m.kind == "APPLICATION")
            .min_by_key(|m| &m.path)
    }
}

/// The application module: the model's whenever a sync has produced one, else the build-file
/// hint ([`crate::project::Project::app_module`]).
pub fn app_module(project: &crate::project::Project, model: Option<&Model>) -> Option<String> {
    match model {
        Some(m) => m.app_module().map(|m| m.path.clone()),
        None => project.app_module.clone(),
    }
}

/// [`app_module`], or the error that says why there is none.
pub fn require_app_module(
    project: &crate::project::Project,
    model: Option<&Model>,
) -> anyhow::Result<String> {
    app_module(project, model).with_context(|| match (model, load(&project.root).and_then(|s| s.failed)) {
        (Some(_), _) => "no application module in the synced model".to_string(),
        // ensure() carries on after a failed sync; its reason is the useful error here.
        (None, Some(why)) => format!("sync failed: {why}"),
        (None, None) => "no application module known yet: sync the project (`rusty sync`)".to_string(),
    })
}

impl Module {
    pub fn variant(&self, name: &str) -> Option<&Variant> {
        self.variants.iter().find(|v| v.name == name)
    }

    pub fn source_set(&self, name: &str) -> Option<&SourceSet> {
        self.source_sets.iter().find(|s| s.name == name)
    }

    /// The java and kotlin directories `v` compiles, lowest priority first.
    pub fn variant_sources(&self, v: &Variant) -> Vec<&Path> {
        v.source_sets
            .iter()
            .filter_map(|n| self.source_set(n))
            .flat_map(|s| s.sources.iter().map(PathBuf::as_path))
            .collect()
    }

    /// Every java and kotlin directory of every source set.
    /// Every source root of every source set; just main's for a model saved before source
    /// sets were recorded.
    pub fn all_sources(&self) -> impl Iterator<Item = &Path> {
        let sets = self.source_sets.iter().flat_map(|s| s.sources.iter());
        let main = self.sources.iter().filter(|_| self.source_sets.is_empty());
        sets.chain(main).map(PathBuf::as_path)
    }

    /// The variants that compile `file`.
    pub fn variants_for(&self, file: &Path) -> Vec<&Variant> {
        self.variants
            .iter()
            .filter(|v| self.variant_sources(v).iter().any(|d| file.starts_with(d)))
            .collect()
    }

    /// The first debuggable variant ("debug", "freeDebug"), else the first.
    pub fn default_variant(&self) -> Option<&Variant> {
        self.variants
            .iter()
            .find(|v| v.debuggable)
            .or(self.variants.first())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum State {
    NeverSynced,
    Synced,
    /// A build file changed since the last sync.
    Stale,
    /// The last sync failed; the model (if any) is the last good one, and stale.
    Failed(String),
}

impl State {
    /// Build and Run sync first unless the model is synced.
    pub fn needs_sync(&self) -> bool {
        *self != State::Synced
    }
}

/// What a build file looked like when a sync started: its bytes, not its mtime (something
/// rewrites build files' mtimes by nanoseconds with the same bytes, which Gradle reads the same).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stamp {
    /// Relative to the project root.
    pub path: String,
    pub hash: u64,
}

/// `<root>/.kiln/model.json`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Saved {
    pub model: Option<Model>,
    pub files: Vec<Stamp>,
    pub failed: Option<String>,
}

pub fn load(root: &Path) -> Option<Saved> {
    serde_json::from_slice(&fs::read(root.join(".kiln/model.json")).ok()?).ok()
}

/// The state and the model to use (the last good one after a failure).
pub fn state(root: &Path) -> (State, Option<Model>) {
    let Some(saved) = load(root) else {
        return (State::NeverSynced, None);
    };
    let state = if let Some(e) = saved.failed {
        State::Failed(e)
    } else if saved.model.is_none() {
        State::NeverSynced
    } else if stamps(root) != saved.files {
        State::Stale
    } else {
        State::Synced
    };
    (state, saved.model)
}

/// Every *.gradle(.kts), gradle.properties, local.properties and gradle/libs.versions.toml,
/// sorted. Skips build outputs, sources and dot directories.
pub fn stamps(root: &Path) -> Vec<Stamp> {
    let mut out = Vec::new();
    let mut dirs = vec![root.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        let Ok(rd) = fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let path = e.path();
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_dir() {
                if !name.starts_with('.')
                    && !matches!(name.as_str(), "build" | "src" | "node_modules")
                {
                    dirs.push(path);
                }
                continue;
            }
            let rel = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .into_owned();
            let wanted = name.ends_with(".gradle")
                || name.ends_with(".gradle.kts")
                || name == "gradle.properties"
                || name == "local.properties"
                || rel == "gradle/libs.versions.toml";
            if !wanted {
                continue;
            }
            let hash = fs::read(&path).map_or(0, |b| fnv1a(&b));
            out.push(Stamp { path: rel, hash });
        }
    }
    out.sort_by(|a, b| a.path.cmp(&b.path));
    out
}

/// FNV-1a: stable across Rust versions, unlike DefaultHasher.
pub(crate) fn fnv1a(b: &[u8]) -> u64 {
    b.iter().fold(0xcbf29ce484222325u64, |h, b| {
        (h ^ *b as u64).wrapping_mul(0x100000001b3)
    })
}

#[derive(Clone, Debug)]
pub struct Report {
    pub success: bool,
    pub duration_ms: u64,
    /// The model now in use: the new one, or the last good one after a failure.
    pub model: Option<Model>,
    /// Gradle's "What went wrong" block and tool errors when the sync failed.
    pub problems: Vec<Problem>,
    pub command: String,
    pub log: PathBuf,
    /// Why the default variant's classpath (`.kiln/deps-*.json`, read by the symbol index) was
    /// not recorded after a good sync.
    pub classpath_error: Option<String>,
}

/// Sync when the model is never-synced or stale. A failed sync is not an error here: the
/// caller carries on with the last good model.
pub fn ensure(
    ctx: &Ctx,
    cancel: &AtomicBool,
    on_line: &mut dyn FnMut(&str, &Line),
) -> anyhow::Result<Option<Report>> {
    if state(&ctx.project.root).0.needs_sync() {
        return run(ctx, cancel, on_line).map(Some);
    }
    Ok(None)
}

/// `gradlew --no-configuration-cache --init-script <trace> --init-script <sync> kilnDumpModels`,
/// then read every dump the KILN-MODEL lines name.
pub fn run(
    ctx: &Ctx,
    cancel: &AtomicBool,
    on_line: &mut dyn FnMut(&str, &Line),
) -> anyhow::Result<Report> {
    let root = &ctx.project.root;
    // Taken first: a build file edited during the sync leaves the model stale.
    let files = stamps(root);
    let started = Instant::now();
    let g = gradle(ctx, &["kilnDumpModels".into()], cancel, on_line)?;
    let (attempt, dumps, errors) = (g.attempt, g.dumps, g.errors);

    let mut saved = load(root).unwrap_or_default();
    if cancel.load(Ordering::Relaxed) {
        // A cancelled sync says nothing about the build files: leave the state as it was.
    } else if attempt.success {
        let mut model = assemble(&dumps);
        model.errors.splice(0..0, errors);
        saved.model = Some(model);
        saved.files = files;
        saved.failed = None;
        save(root, &saved)?;
    } else {
        // The last good model and its stamps stay.
        let why = attempt
            .problems
            .first()
            .map_or("the sync failed".to_string(), |p| p.message.clone());
        saved.failed = Some(why);
        save(root, &saved)?;
    }
    // The index's library jars: only `deps` resolves the classpath, so a good sync records the
    // default variant's (a second, short Gradle run; served from the cache while unchanged).
    let classpath_error = (attempt.success && !cancel.load(Ordering::Relaxed))
        .then(|| synced_dependencies(ctx, None, None, cancel, on_line).err().map(|e| format!("{e:#}")))
        .flatten();
    Ok(Report {
        success: attempt.success,
        duration_ms: started.elapsed().as_millis() as u64,
        model: saved.model,
        problems: attempt.problems,
        command: g.command,
        log: g.log,
        classpath_error,
    })
}

/// What one gradlew run with the sync init script printed.
struct Dumped {
    attempt: build::Attempt,
    /// KILN-MODEL lines: (module path, model, dump file).
    dumps: Vec<(String, String, PathBuf)>,
    /// KILN-MODEL-ERROR lines.
    errors: Vec<String>,
    command: String,
    log: PathBuf,
}

/// `gradlew --no-configuration-cache --init-script <trace> --init-script <sync> <args>`.
fn gradle(
    ctx: &Ctx,
    extra: &[String],
    cancel: &AtomicBool,
    on_line: &mut dyn FnMut(&str, &Line),
) -> anyhow::Result<Dumped> {
    let root = &ctx.project.root;
    let gradlew = build::gradlew(ctx)?;
    let trace_init =
        kiln_trace::install_init_script(&cache_dir()).context("writing the Rusty Studio init script")?;
    let sync_init = install(&cache_dir())?;
    let mut args: Vec<String> = vec![
        "--console=plain".into(),
        "--no-configuration-cache".into(),
        format!("-Dorg.gradle.daemon.idletimeout={}", build::DAEMON_IDLE_MS),
        "--init-script".into(),
        trace_init.to_string_lossy().into_owned(),
        "--init-script".into(),
        sync_init.to_string_lossy().into_owned(),
    ];
    if ctx.offline {
        args.push("--offline".into());
    }
    args.extend_from_slice(extra);
    let log = build::log_path(root);
    fs::create_dir_all(log.parent().unwrap())?;
    let mut log_file = std::io::BufWriter::new(fs::File::create(&log)?);
    let started_us = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros() as u64;

    let mut dumps = Vec::new();
    let mut errors = Vec::new();
    let attempt = build::attempt(
        ctx,
        &gradlew,
        &args,
        cancel,
        &mut log_file,
        &mut |raw, line| {
            if let Some(d) = parse_model_line(raw) {
                dumps.push(d);
            } else if let Some(e) = raw.strip_prefix("KILN-MODEL-ERROR ") {
                errors.push(e.to_string());
            }
            on_line(raw, line);
        },
    )?;
    log_file.flush()?;
    build::adopt_gradle_daemon(ctx, attempt.daemon, attempt.daemon_started, started_us);
    build::adopt_kotlin_daemons(ctx, started_us);
    Ok(Dumped {
        attempt,
        dumps,
        errors,
        command: format!("{} {}", gradlew.display(), args.join(" ")),
        log,
    })
}

/// Write the sync init script next to the build one.
fn install(dir: &Path) -> anyhow::Result<PathBuf> {
    Ok(kiln_trace::install_script(dir, "kiln.sync.init.gradle.kts", INIT_SCRIPT)?)
}

fn save(root: &Path, s: &Saved) -> anyhow::Result<()> {
    write_kiln(root, "model.json", &serde_json::to_vec_pretty(s)?)
}

/// Write `<root>/.kiln/<name>` atomically (temp file + rename).
fn write_kiln(root: &Path, name: &str, bytes: &[u8]) -> anyhow::Result<()> {
    let dir = root.join(".kiln");
    fs::create_dir_all(&dir)?;
    let ignore = dir.join(".gitignore");
    if !ignore.exists() {
        fs::write(&ignore, "*\n")?;
    }
    let tmp = dir.join(format!(".{name}.{}", std::process::id()));
    fs::write(&tmp, bytes)?;
    fs::rename(&tmp, dir.join(name))?;
    Ok(())
}

/// `KILN-MODEL <module-path> <model> <abs-path>`; the path may hold spaces.
fn parse_model_line(line: &str) -> Option<(String, String, PathBuf)> {
    let mut it = line.strip_prefix("KILN-MODEL ")?.splitn(3, ' ');
    Some((it.next()?.into(), it.next()?.into(), it.next()?.into()))
}

/// Read each module's dumps, in the order Gradle printed them.
fn assemble(dumps: &[(String, String, PathBuf)]) -> Model {
    let mut by_module: BTreeMap<&str, BTreeMap<&str, &Path>> = BTreeMap::new();
    let mut order: Vec<&str> = Vec::new();
    for (module, model, path) in dumps {
        if !order.contains(&module.as_str()) {
            order.push(module);
        }
        by_module.entry(module).or_default().insert(model, path);
    }
    let mut out = Model::default();
    for module in order {
        let read = |m: &str| -> anyhow::Result<Value> {
            let p = by_module[module]
                .get(m)
                .with_context(|| format!("no {m} dump"))?;
            Ok(serde_json::from_slice(&fs::read(p)?)?)
        };
        let [basic, android, dsl, versions] = MODELS.map(read);
        if let Ok(v) = &versions {
            out.agp = out.agp.take().or(v["agp"].as_str().map(String::from));
        }
        match (basic, android) {
            (Ok(b), Ok(a)) => out.modules.push(parse_module(&b, &a, dsl.as_ref().ok())),
            (Err(e), _) | (_, Err(e)) => out.errors.push(format!("{module} {e:#}")),
        }
    }
    // Gradle prints in task order, which parallel builds shuffle.
    out.modules.sort_by(|a, b| a.path.cmp(&b.path));
    out
}

/// One module from BasicAndroidProject, AndroidProject and (for debuggable) AndroidDsl.
pub fn parse_module(basic: &Value, android: &Value, dsl: Option<&Value>) -> Module {
    let file = |v: &Value| v["absolutePath"].as_str().map(PathBuf::from);
    let files = |v: &Value| -> Vec<PathBuf> {
        v.as_array()
            .into_iter()
            .flatten()
            .filter_map(file)
            .collect()
    };
    let str_ = |v: &Value| v.as_str().map(String::from);
    let source_set = |sp: &Value| -> Option<SourceSet> {
        let mut sources = files(&sp["javaDirectories"]);
        for d in files(&sp["kotlinDirectories"]) {
            if !sources.contains(&d) {
                sources.push(d);
            }
        }
        Some(SourceSet {
            name: str_(&sp["name"])?,
            sources,
            res: files(&sp["resDirectories"]),
            manifest: file(&sp["manifestFile"]),
        })
    };
    let list = |v: &Value| v.as_array().cloned().unwrap_or_default();
    let basic_variants = list(&basic["variants"]);
    let main = source_set(&basic["mainSourceSet"]["sourceProvider"]).unwrap_or_default();
    let mut source_sets = vec![SourceSet {
        name: "main".into(),
        ..main.clone()
    }];
    let declared = list(&basic["buildTypeSourceSets"])
        .into_iter()
        .chain(list(&basic["productFlavorSourceSets"]))
        .map(|c| c["sourceProvider"].clone());
    let per_variant = basic_variants.iter().flat_map(|v| {
        let a = &v["mainArtifact"];
        [
            a["multiFlavorSourceProvider"].clone(),
            a["variantSourceProvider"].clone(),
        ]
    });
    for s in declared.chain(per_variant).filter_map(|sp| source_set(&sp)) {
        if source_sets.iter().all(|x| x.name != s.name) {
            source_sets.push(s);
        }
    }
    let basic_variant = |name: &str| basic_variants.iter().find(|v| v["name"] == name);
    let build_type = |name: &str| basic_variant(name).and_then(|v| str_(&v["buildType"]));
    let variant_sets = |name: &str| -> Vec<String> {
        let Some(v) = basic_variant(name) else {
            return vec!["main".into()];
        };
        let a = &v["mainArtifact"];
        let mut flavors: Vec<String> = list(&v["productFlavors"]).iter().filter_map(str_).collect();
        flavors.reverse();
        let names = std::iter::once("main".to_string())
            .chain(flavors)
            .chain(str_(&a["multiFlavorSourceProvider"]["name"]))
            .chain(str_(&v["buildType"]))
            .chain(str_(&a["variantSourceProvider"]["name"]));
        let mut out: Vec<String> = Vec::new();
        for n in names {
            if !out.contains(&n) && source_sets.iter().any(|s| s.name == n) {
                out.push(n);
            }
        }
        out
    };
    let debuggable = |bt: &str| {
        dsl.and_then(|d| d["buildTypes"].as_array())
            .into_iter()
            .flatten()
            .find(|t| t["name"] == bt)
            .and_then(|t| t["debuggable"].as_bool())
            // AGP's own default when the DSL dump is missing.
            .unwrap_or(bt == "debug")
    };
    let variants = android["variants"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| {
            let name = v["name"].as_str()?.to_string();
            let a = &v["mainArtifact"];
            let bt = build_type(&name);
            Some(Variant {
                debuggable: bt.as_deref().is_some_and(debuggable),
                build_type: bt,
                signed: a["signed"].as_bool().unwrap_or(false),
                application_id: str_(&a["applicationId"]),
                min_sdk: a["minSdkVersion"]["apiLevel"].as_u64().map(|n| n as u32),
                assemble_task: str_(&a["assembleTaskName"])?,
                apk_listing: file(&a["assembleTaskOutputListingFile"]),
                bundle_task: str_(&a["bundleInfo"]["bundleTaskName"]),
                bundle_listing: file(&a["bundleInfo"]["bundleTaskOutputListingFile"]),
                source_sets: variant_sets(&name),
                name,
            })
        })
        .collect();
    Module {
        path: str_(&basic["path"]).unwrap_or_default(),
        kind: str_(&basic["projectType"]).unwrap_or_default(),
        namespace: str_(&android["namespace"]),
        variants,
        sources: main.sources,
        res: main.res,
        manifest: main.manifest,
        source_sets,
    }
}

/// One module and variant's classpaths, from AGP's VariantDependencies model. Fetched only when
/// asked ([`dependencies`]): it resolves the classpaths, so it is slow.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Deps {
    pub module: String,
    pub variant: String,
    pub compile: Vec<Dep>,
    pub runtime: Vec<Dep>,
    /// By coordinates ("group:name:version", ":core").
    pub libraries: BTreeMap<String, Library>,
    /// What Gradle could not resolve (a dependency missing offline): "<name>: <cause>".
    pub unresolved: Vec<String>,
    /// The build files the cache was made from.
    pub files: Vec<Stamp>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Dep {
    /// Resolved: "group:name:version", or the Gradle path (":core") for a project.
    pub coord: String,
    /// What the parent asked for when it differs: "group:name:2.0.21".
    pub requested: Option<String>,
    pub children: Vec<Dep>,
    /// Shown earlier in the same tree; its children are there (Gradle's "(*)").
    pub repeat: bool,
}

impl Dep {
    /// "g:n:2.0.21 -> 2.2.20" for a version conflict, "g:n:1 -> h:m:2" for a substitution.
    pub fn label(&self) -> String {
        let Some(r) = &self.requested else {
            return self.coord.clone();
        };
        let ga = |c: &str| {
            c.rsplit_once(':')
                .map_or(c.to_string(), |(ga, _)| ga.to_string())
        };
        match self.coord.rsplit_once(':') {
            Some((g, v)) if ga(r) == g => format!("{r} -> {v}"),
            _ => format!("{r} -> {}", self.coord),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Library {
    /// PROJECT, ANDROID_LIBRARY, JAVA_LIBRARY, …
    pub kind: String,
    /// The jar or aar; None for a project.
    pub artifact: Option<PathBuf>,
}

/// `<root>/.kiln/deps-<module>-<variant>.json`.
fn deps_cache(root: &Path, module: &str, variant: &str) -> PathBuf {
    let m = module.trim_start_matches(':').replace(':', "-");
    root.join(".kiln").join(format!("deps-{m}-{variant}.json"))
}

/// The dependencies of `module` (default: the app module) for `variant` (default: its first
/// debuggable variant). Syncs first when needed; served from `.kiln/deps-<module>-<variant>.json`
/// while the build files are unchanged and nothing was unresolved, else
/// `<module>:kilnDumpDependencies -Pkiln.variant=<v>`.
pub fn dependencies(
    ctx: &Ctx,
    module: Option<&str>,
    variant: Option<&str>,
    cancel: &AtomicBool,
    on_line: &mut dyn FnMut(&str, &Line),
) -> anyhow::Result<Deps> {
    ensure(ctx, cancel, on_line)?;
    synced_dependencies(ctx, module, variant, cancel, on_line)
}

/// [`dependencies`] of a project already synced (a sync records them without syncing again).
fn synced_dependencies(
    ctx: &Ctx,
    module: Option<&str>,
    variant: Option<&str>,
    cancel: &AtomicBool,
    on_line: &mut dyn FnMut(&str, &Line),
) -> anyhow::Result<Deps> {
    let root = &ctx.project.root;
    let model = state(root).1;
    let (module, variant) = build::module_variant(&ctx.project, model.as_ref(), module, variant)?;
    let cache = deps_cache(root, &module, &variant);
    let files = stamps(root);
    if let Some(d) = fs::read(&cache)
        .ok()
        .and_then(|b| serde_json::from_slice::<Deps>(&b).ok())
        .filter(|d| d.files == files)
    {
        return Ok(d);
    }
    let task = format!("{}:kilnDumpDependencies", module.trim_end_matches(':'));
    // model.only (what Studio's sync passes) makes AGP resolve leniently: a dependency it cannot
    // get lands in unresolvedDependencies instead of failing the whole model.
    let args = [
        task,
        format!("-Pkiln.variant={variant}"),
        "-Pandroid.injected.build.model.only=true".into(),
    ];
    let g = gradle(ctx, &args, cancel, on_line)?;
    if cancel.load(Ordering::Relaxed) {
        anyhow::bail!("cancelled");
    }
    if !g.attempt.success {
        let why = g
            .attempt
            .problems
            .first()
            .map_or("Gradle failed", |p| &p.message);
        anyhow::bail!("{why} (log {})", g.log.display());
    }
    let dump = |name: String| g.dumps.iter().find(|d| d.1 == name).map(|d| &d.2);
    let read =
        |p: &PathBuf| -> anyhow::Result<Value> { Ok(serde_json::from_slice(&fs::read(p)?)?) };
    let Some(path) = dump(format!("VariantDependencies-{variant}")) else {
        anyhow::bail!(
            "no VariantDependencies model for {module} {variant}: {}",
            if g.errors.is_empty() {
                "the task printed none".to_string()
            } else {
                g.errors.join("; ")
            }
        );
    };
    let requested = dump(format!("Requested-{variant}")).and_then(|p| read(p).ok());
    let mut deps = parse_deps(&module, &variant, &read(path)?, requested.as_ref());
    deps.files = files;
    // Not cached with unresolved dependencies: they may resolve next time without a build edit.
    if deps.unresolved.is_empty() {
        write_kiln(
            root,
            cache.file_name().unwrap().to_str().unwrap(),
            &serde_json::to_vec(&deps)?,
        )?;
    }
    Ok(deps)
}

/// The main artifact's compile and runtime trees from a VariantDependencies dump. `requested`
/// is the init script's `{"compile"|"runtime": [{from, requested, selected}]}`: the edges whose
/// requested version Gradle changed.
pub fn parse_deps(module: &str, variant: &str, model: &Value, requested: Option<&Value>) -> Deps {
    let libs = model["libraries"].as_object();
    let coord = |key: &str| -> String {
        let l = libs.and_then(|m| m.get(key)).unwrap_or(&Value::Null);
        if let Some(p) = l["projectInfo"]["projectPath"].as_str() {
            return p.to_string();
        }
        let i = &l["libraryInfo"];
        match (
            i["group"].as_str(),
            i["name"].as_str(),
            i["version"].as_str(),
        ) {
            (Some(g), Some(n), Some(v)) => format!("{g}:{n}:{v}"),
            // The key ends with the capability, "group:name:version".
            _ => key.rsplit('|').next().unwrap_or(key).to_string(),
        }
    };
    let edges = |cp: &str| -> Vec<[String; 3]> {
        let e = requested
            .and_then(|r| r[cp].as_array())
            .into_iter()
            .flatten();
        e.filter_map(|e| {
            let f = |k: &str| e[k].as_str().map(String::from);
            Some([f("from")?, f("requested")?, f("selected")?])
        })
        .collect()
    };
    fn tree(
        items: &Value,
        parent: &str,
        coord: &dyn Fn(&str) -> String,
        edges: &[[String; 3]],
    ) -> Vec<Dep> {
        let items = items.as_array().into_iter().flatten();
        items
            .map(|g| {
                let c = coord(g["key"].as_str().unwrap_or_default());
                let requested = g["requestedCoordinates"]
                    .as_str()
                    .filter(|r| *r != c)
                    .map(String::from)
                    .or_else(|| {
                        edges
                            .iter()
                            .find(|[f, _, s]| f == parent && *s == c)
                            .map(|e| e[1].clone())
                    });
                Dep {
                    children: tree(&g["dependencies"], &c, coord, edges),
                    coord: c,
                    requested,
                    repeat: g["repeat"].as_bool().unwrap_or(false),
                }
            })
            .collect()
    }
    let main = &model["mainArtifact"];
    let mut libraries = BTreeMap::new();
    for (key, l) in libs.into_iter().flatten() {
        let c = coord(key);
        // A module's own entry (":app" for :app) is not one of its dependencies.
        if c != module {
            libraries.insert(
                c,
                Library {
                    kind: l["type"].as_str().unwrap_or_default().to_string(),
                    artifact: l["artifact"]["absolutePath"].as_str().map(PathBuf::from),
                },
            );
        }
    }
    let unresolved = main["unresolvedDependencies"]
        .as_array()
        .into_iter()
        .flatten();
    Deps {
        module: module.to_string(),
        variant: variant.to_string(),
        compile: tree(
            &main["compileDependencies"],
            module,
            &coord,
            &edges("compile"),
        ),
        runtime: tree(
            &main["runtimeDependencies"],
            module,
            &coord,
            &edges("runtime"),
        ),
        libraries,
        unresolved: unresolved
            .filter_map(|u| {
                let name = u["name"].as_str()?;
                Some(match u["cause"].as_str() {
                    Some(c) => format!("{name}: {c}"),
                    None => name.to_string(),
                })
            })
            .collect(),
        files: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn data(module: &str, model: &str) -> Value {
        let p = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/data/model")
            .join(module)
            .join(format!("{model}.json"));
        serde_json::from_slice(&fs::read(p).unwrap()).unwrap()
    }

    #[test]
    fn app_module_from_dumps() {
        let dsl = data("app", "AndroidDsl");
        let m = parse_module(
            &data("app", "BasicAndroidProject"),
            &data("app", "AndroidProject"),
            Some(&dsl),
        );
        assert_eq!((m.path.as_str(), m.kind.as_str()), (":app", "APPLICATION"));
        assert_eq!(m.namespace.as_deref(), Some("dev.kiln.multi"));
        let names: Vec<_> = m.variants.iter().map(|v| v.name.as_str()).collect();
        assert_eq!(
            names,
            ["freeDebug", "paidDebug", "freeRelease", "paidRelease"]
        );
        let v = m.default_variant().unwrap();
        assert_eq!(v.name, "freeDebug");
        assert!(v.debuggable && v.signed);
        assert_eq!(v.application_id.as_deref(), Some("dev.kiln.multi.free"));
        assert_eq!(v.min_sdk, Some(26));
        assert_eq!(v.assemble_task, "assembleFreeDebug");
        assert!(v.apk_listing.as_ref().unwrap().ends_with(
            "app/build/intermediates/apk_ide_redirect_file/freeDebug/createFreeDebugApkListingFileRedirect/redirect.txt"
        ));
        assert_eq!(v.bundle_task.as_deref(), Some("bundleFreeDebug"));
        assert!(
            v.bundle_listing
                .as_ref()
                .unwrap()
                .ends_with("createFreeDebugBundleListingFileRedirect/redirect.txt")
        );
        let r = m.variant("paidRelease").unwrap();
        assert!(!r.debuggable && !r.signed);
        assert_eq!(r.application_id.as_deref(), Some("dev.kiln.multi"));
        assert!(m.sources.iter().any(|s| s.ends_with("app/src/main/java")));
        assert!(m.sources.iter().any(|s| s.ends_with("app/src/main/kotlin")));
        assert!(m.res[0].ends_with("app/src/main/res"));
        assert!(
            m.manifest
                .unwrap()
                .ends_with("app/src/main/AndroidManifest.xml")
        );
    }

    #[test]
    fn variant_source_sets() {
        let m = parse_module(
            &data("app", "BasicAndroidProject"),
            &data("app", "AndroidProject"),
            None,
        );
        let names: Vec<_> = m.source_sets.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "main",
                "debug",
                "release",
                "free",
                "paid",
                "freeDebug",
                "paidDebug",
                "freeRelease",
                "paidRelease"
            ]
        );
        let free_debug = m.variant("freeDebug").unwrap();
        assert_eq!(
            free_debug.source_sets,
            ["main", "free", "debug", "freeDebug"]
        );
        let free = m.source_set("free").unwrap();
        assert!(
            free.sources
                .iter()
                .any(|d| d.ends_with("app/src/free/java"))
        );
        assert!(free.res[0].ends_with("app/src/free/res"));
        assert!(
            free.manifest
                .as_ref()
                .unwrap()
                .ends_with("app/src/free/AndroidManifest.xml")
        );

        let names = |vs: Vec<&Variant>| vs.iter().map(|v| v.name.clone()).collect::<Vec<_>>();
        let f = Path::new("/p/app/src/free/java/dev/kiln/multi/FreeOnly.java");
        assert_eq!(names(m.variants_for(f)), ["freeDebug", "freeRelease"]);
        let k = Path::new("/p/app/src/debug/kotlin/dev/kiln/multi/DebugOnly.kt");
        assert_eq!(names(m.variants_for(k)), ["freeDebug", "paidDebug"]);
        let main = Path::new("/p/app/src/main/java/dev/kiln/multi/MainActivity.kt");
        assert_eq!(m.variants_for(main).len(), 4);
        assert!(
            m.all_sources()
                .any(|d| d.ends_with("app/src/paidRelease/kotlin"))
        );

        // Tolerant of missing fields: an old or partial dump still gives main.
        let sparse = serde_json::json!({"path": ":x", "variants": [{"name": "debug"}]});
        let android = serde_json::json!({"variants": [{"name": "debug", "mainArtifact": {"assembleTaskName": "assembleDebug"}}]});
        let x = parse_module(&sparse, &android, None);
        assert_eq!(x.source_sets.len(), 1);
        assert_eq!(x.variants[0].source_sets, ["main"]);
    }

    #[test]
    fn library_module_has_no_outputs_to_install() {
        let m = parse_module(
            &data("core", "BasicAndroidProject"),
            &data("core", "AndroidProject"),
            None,
        );
        assert_eq!((m.path.as_str(), m.kind.as_str()), (":core", "LIBRARY"));
        let v = m.default_variant().unwrap();
        assert_eq!((v.name.as_str(), v.debuggable), ("debug", true));
        assert_eq!(
            (v.apk_listing.as_ref(), v.bundle_task.as_ref()),
            (None, None)
        );
    }

    #[test]
    fn model_lines() {
        assert_eq!(
            parse_model_line("KILN-MODEL :app AndroidProject /p/a b/AndroidProject.json"),
            Some((
                ":app".into(),
                "AndroidProject".into(),
                "/p/a b/AndroidProject.json".into()
            ))
        );
        assert_eq!(parse_model_line("KILN-MODEL-ERROR :app x"), None);
    }

    #[test]
    fn stale_when_a_build_file_changes() {
        let root = std::env::temp_dir().join(format!("kiln-sync-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("app/build")).unwrap();
        fs::create_dir_all(root.join("gradle")).unwrap();
        fs::write(root.join("settings.gradle.kts"), "include(\":app\")").unwrap();
        fs::write(root.join("app/build.gradle.kts"), "plugins {}").unwrap();
        fs::write(root.join("app/build/x.gradle"), "ignored").unwrap();
        fs::write(root.join("gradle/libs.versions.toml"), "").unwrap();
        let paths: Vec<_> = stamps(&root).into_iter().map(|s| s.path).collect();
        assert_eq!(
            paths,
            [
                "app/build.gradle.kts",
                "gradle/libs.versions.toml",
                "settings.gradle.kts"
            ]
        );

        assert_eq!(state(&root).0, State::NeverSynced);
        let saved = Saved {
            model: Some(Model::default()),
            files: stamps(&root),
            failed: None,
        };
        save(&root, &saved).unwrap();
        assert_eq!(state(&root).0, State::Synced);

        // Same bytes, new mtime (touch, or a rewrite by nanoseconds): still synced.
        let f = fs::File::options()
            .write(true)
            .open(root.join("app/build.gradle.kts"))
            .unwrap();
        f.set_modified(SystemTime::now() + std::time::Duration::from_nanos(29))
            .unwrap();
        assert_eq!(state(&root).0, State::Synced);
        // A saved model from before carries mtimes too; it still loads.
        let old = fs::read_to_string(root.join(".kiln/model.json")).unwrap().replace("\"hash\"", "\"mtime_ns\":1,\"hash\"");
        assert!(old.contains("mtime_ns"));
        fs::write(root.join(".kiln/model.json"), old).unwrap();
        assert_eq!(state(&root).0, State::Synced);
        // New bytes: stale.
        fs::write(root.join("app/build.gradle.kts"), "plugins { }").unwrap();
        assert_eq!(state(&root).0, State::Stale);
        assert!(state(&root).0.needs_sync());

        // A failed sync keeps the last good model, and it still needs a sync.
        let failed = Saved {
            failed: Some("boom".into()),
            files: stamps(&root),
            ..saved.clone()
        };
        save(&root, &failed).unwrap();
        let (s, model) = state(&root);
        assert_eq!(s, State::Failed("boom".into()));
        assert!(s.needs_sync() && model.is_some());
        save(
            &root,
            &Saved {
                files: stamps(&root),
                ..saved
            },
        )
        .unwrap();
        assert_eq!(state(&root).0, State::Synced);
        fs::write(root.join("local.properties"), "sdk.dir=/x").unwrap();
        assert_eq!(state(&root).0, State::Stale);
        let _ = fs::remove_dir_all(&root);
    }
    #[test]
    fn dependency_trees_from_dump() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/deps");
        let read =
            |f: &str| -> Value { serde_json::from_slice(&fs::read(dir.join(f)).unwrap()).unwrap() };
        let req = read("Requested-freeDebug.json");
        let d = parse_deps(
            ":app",
            "freeDebug",
            &read("VariantDependencies-freeDebug.json"),
            Some(&req),
        );
        let flat = |ds: &[Dep]| -> Vec<String> {
            fn go(ds: &[Dep], depth: usize, out: &mut Vec<String>) {
                for d in ds {
                    out.push(format!("{}{}", " ".repeat(depth), d.label()));
                    go(&d.children, depth + 1, out);
                }
            }
            let mut out = Vec::new();
            go(ds, 0, &mut out);
            out
        };
        // :core asks for stdlib 2.0.21 and gets 2.2.20; :app's own stdlib edge is no conflict.
        let want = [
            "org.jetbrains.kotlin:kotlin-stdlib:2.2.20",
            " org.jetbrains:annotations:13.0",
            ":core",
            " org.jetbrains.kotlin:kotlin-stdlib:2.0.21 -> 2.2.20",
            "  org.jetbrains:annotations:13.0",
        ];
        assert_eq!(flat(&d.compile), want);
        assert_eq!(flat(&d.runtime), want);
        assert_eq!(d.libraries[":core"].kind, "PROJECT");
        let stdlib = &d.libraries["org.jetbrains.kotlin:kotlin-stdlib:2.2.20"];
        assert_eq!(stdlib.kind, "JAVA_LIBRARY");
        assert!(
            stdlib
                .artifact
                .as_ref()
                .unwrap()
                .ends_with("kotlin-stdlib-2.2.20.jar")
        );
        assert!(!d.libraries.contains_key(":app") && d.unresolved.is_empty());

        // Tolerant: no requested edges, a filled requestedCoordinates, a key with no library
        // entry, an unresolved dependency, and missing fields.
        let sparse = serde_json::json!({
            "mainArtifact": {
                "compileDependencies": [{"key": "a|b|2|x|a:b:2", "requestedCoordinates": "a:b:1"}, {"key": "a|b|2|x|a:b:2", "repeat": true}],
                "unresolvedDependencies": [{"name": "c:d:3", "cause": "offline"}]
            }
        });
        let d = parse_deps(":lib", "debug", &sparse, None);
        assert_eq!(flat(&d.compile), ["a:b:1 -> 2", "a:b:2"]);
        assert!(!d.compile[0].repeat && d.compile[1].repeat, "the script marks a subtree shown before");
        assert!(d.runtime.is_empty());
        assert_eq!(d.unresolved, ["c:d:3: offline"]);
        let sub = Dep {
            coord: "h:m:2".into(),
            requested: Some("g:n:1".into()),
            children: vec![],
            repeat: false,
        };
        assert_eq!(sub.label(), "g:n:1 -> h:m:2");
        assert_eq!(
            deps_cache(Path::new("/p"), ":feature:login", "debug"),
            Path::new("/p/.kiln/deps-feature-login-debug.json")
        );
    }

    /// Live, offline: syncs a copy of fixtures/convention (an included build-logic build) and
    /// checks each task is reported once. Init scripts run for every build of a composite, so the
    /// trace listener must register only in the root build. Stops the daemon it started.
    #[test]
    #[ignore = "runs Gradle offline; needs the fixtures' versions in the local caches"]
    fn live_composite_reports_each_task_once() {
        let dir = std::env::temp_dir().join(format!("kiln-composite-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/convention");
        assert!(std::process::Command::new("cp").arg("-R").arg(&src).arg(&dir).status().unwrap().success());
        let root = dir.join("convention");
        let sup = std::sync::Arc::new(kiln_proc::Supervisor::open(dir.join("ledger.json")).unwrap());
        let ctx = Ctx { offline: true, ..Ctx::open(&root, sup.clone()).unwrap() };
        let r = run(&ctx, &AtomicBool::new(false), &mut |_, _| {}).unwrap();
        let log = fs::read_to_string(&r.log).unwrap();
        for e in sup.entries() {
            sup.stop(e.pid, kiln_proc::TERM_LADDER);
        }
        let _ = fs::remove_dir_all(&dir);
        assert!(r.success, "{log}");
        let tasks: Vec<&str> = log.lines().filter_map(|l| l.strip_prefix("KILN-TASK ")?.split(' ').next()).collect();
        let mut unique = tasks.clone();
        unique.sort();
        unique.dedup();
        assert!(tasks.iter().any(|t| t.starts_with(":build-logic:")), "{tasks:?}");
        assert_eq!(tasks.len(), unique.len(), "{tasks:?}");
        assert_eq!(log.lines().filter(|l| l.starts_with("KILN-DAEMON ")).count(), 1);
    }
}
