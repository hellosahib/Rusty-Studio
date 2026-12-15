//! New project from an embedded template (Kotlin, Kotlin DSL, a version catalog). The app's
//! sheet, `rusty new` and MCP `create_project` all go through [`create`].
//!
//! Versions are the ones fixtures/multi builds with, and the libraries are versions already in
//! the local Gradle cache, so a new project syncs and builds without downloads.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};

pub const AGP: &str = "8.13.0";
pub const GRADLE: &str = "9.0.0";
pub const KOTLIN: &str = "2.2.20";
/// What the pinned AGP and the AndroidX versions below compile against (core 1.17 needs 36).
pub const COMPILE_SDK: u32 = 36;
/// AndroidX's floor: Compose UI 1.10, activity 1.12 and lifecycle 2.10 need 23.
pub const MIN_SDK_FLOOR: u32 = 23;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Template {
    /// Empty Activity (Compose).
    Compose,
    /// Empty Views Activity.
    Views,
    NoActivity,
}

impl Template {
    pub const ALL: [Template; 3] = [Template::Compose, Template::Views, Template::NoActivity];

    /// The CLI and MCP name.
    pub fn id(self) -> &'static str {
        match self {
            Template::Compose => "compose",
            Template::Views => "views",
            Template::NoActivity => "none",
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Template::Compose => "Empty Activity",
            Template::Views => "Empty Views Activity",
            Template::NoActivity => "No Activity",
        }
    }

    pub fn detail(self) -> &'static str {
        match self {
            Template::Compose => "One screen in Jetpack Compose with Material 3.",
            Template::Views => "One AppCompat activity with an XML layout.",
            Template::NoActivity => "An app module with no activity, to start from scratch.",
        }
    }

    pub fn parse(s: &str) -> Option<Template> {
        Template::ALL.into_iter().find(|t| t.id() == s)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Spec {
    pub template: Template,
    pub name: String,
    pub package: String,
    pub min_sdk: u32,
    pub dir: PathBuf,
}

/// `com.example.<name, lowercased, letters and digits only>`.
pub fn package_from_name(name: &str) -> String {
    let mut s: String = name.chars().filter(char::is_ascii_alphanumeric).collect::<String>().to_ascii_lowercase();
    if !s.starts_with(|c: char| c.is_ascii_lowercase()) {
        s.insert_str(0, "app");
    }
    format!("com.example.{s}")
}

const KEYWORDS: &[&str] = &[
    // Java
    "abstract", "assert", "boolean", "break", "byte", "case", "catch", "char", "class", "const", "continue", "default",
    "do", "double", "else", "enum", "extends", "final", "finally", "float", "for", "goto", "if", "implements", "import",
    "instanceof", "int", "interface", "long", "native", "new", "package", "private", "protected", "public", "return",
    "short", "static", "strictfp", "super", "switch", "synchronized", "this", "throw", "throws", "transient", "try",
    "void", "volatile", "while", "true", "false", "null",
    // Kotlin hard keywords not in Java's list
    "as", "fun", "in", "is", "object", "typealias", "typeof", "val", "var", "when",
];

/// A Java package Kotlin also accepts and `applicationId` allows: two or more segments, each an
/// ASCII letter then letters, digits or `_`, none a keyword.
pub fn check_package(p: &str) -> Result<(), String> {
    let segments: Vec<&str> = p.split('.').collect();
    if segments.len() < 2 {
        return Err("Package needs at least two parts, e.g. com.example.app".into());
    }
    for s in segments {
        if !s.starts_with(|c: char| c.is_ascii_alphabetic()) {
            return Err(format!("Each part of the package must start with a letter (`{s}`)"));
        }
        if !s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            return Err(format!("`{s}`: package parts hold only letters, digits and _"));
        }
        if KEYWORDS.contains(&s) {
            return Err(format!("`{s}` is a Java or Kotlin keyword"));
        }
    }
    Ok(())
}

/// The name lands in settings.gradle.kts and strings.xml, so only characters neither needs
/// escaped: letters, digits, space, `-`, `_`, `.`.
pub fn check_name(name: &str) -> Result<(), String> {
    if name.trim().is_empty() {
        return Err("Name is empty".into());
    }
    if let Some(c) = name.chars().find(|c| !(c.is_alphanumeric() || " -_.".contains(*c))) {
        return Err(format!("Name can't contain `{c}`: use letters, digits, spaces, - _ ."));
    }
    let t = name.trim();
    if t.starts_with('.') || t.ends_with('.') {
        return Err("Name can't start or end with `.`".into());
    }
    Ok(())
}

/// Err when `dir` exists and is not an empty folder: Kiln never writes over files.
pub fn check_dir(dir: &Path) -> Result<(), String> {
    match fs::read_dir(dir).map(|mut rd| rd.next().is_none()) {
        Ok(true) => Ok(()),
        Ok(false) => Err(format!("{} already exists and isn't empty", dir.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) if dir.exists() => Err(format!("{} exists and isn't a folder", dir.display())),
        Err(e) => Err(format!("{}: {e}", dir.display())),
    }
}

/// Everything but the folder's contents: safe to run before a caller is allowed to look at disk.
pub fn check_fields(spec: &Spec) -> Result<(), String> {
    check_name(&spec.name)?;
    check_package(&spec.package)?;
    if !(MIN_SDK_FLOOR..=COMPILE_SDK).contains(&spec.min_sdk) {
        return Err(format!("Minimum SDK must be {MIN_SDK_FLOOR} to {COMPILE_SDK}"));
    }
    if !spec.dir.is_absolute() {
        return Err(format!("{} is not an absolute path", spec.dir.display()));
    }
    Ok(())
}

pub fn check(spec: &Spec) -> Result<(), String> {
    check_fields(spec)?;
    check_dir(&spec.dir)
}

/// API levels of the installed `platforms;android-<n>` (integer levels only), ascending.
pub fn installed_platforms(sdk: &Path) -> Vec<u32> {
    let mut v: Vec<u32> =
        crate::sdk::installed(sdk).iter().filter_map(|p| p.path.strip_prefix("platforms;android-")?.parse().ok()).collect();
    v.sort_unstable();
    v.dedup();
    v
}

/// Validate, then write the project into `spec.dir` (created if missing). `sdk` must have
/// platforms;android-[`COMPILE_SDK`]. Returns the files written, relative to the project.
pub fn create(spec: &Spec, sdk: &Path) -> anyhow::Result<Vec<String>> {
    check(spec).map_err(anyhow::Error::msg)?;
    if !installed_platforms(sdk).contains(&COMPILE_SDK) {
        bail!("platforms;android-{COMPILE_SDK} is not installed in {}: install it in the SDK Manager", sdk.display());
    }
    let existed = spec.dir.exists();
    let files = files(spec);
    let mut written = Vec::new();
    if let Err(e) = write_all(&spec.dir, &files, &mut written) {
        undo(&spec.dir, &written, existed);
        return Err(e);
    }
    Ok(files.into_iter().map(|(p, _)| p).collect())
}

/// Remove only what a failed create wrote: a file that appeared meanwhile stays, and so do the
/// folders holding it (remove_dir fails on a non-empty one).
fn undo(dir: &Path, written: &[String], existed: bool) {
    for rel in written {
        let _ = fs::remove_file(dir.join(rel));
    }
    let mut dirs: Vec<&Path> = written.iter().flat_map(|r| Path::new(r).ancestors().skip(1)).filter(|d| !d.as_os_str().is_empty()).collect();
    dirs.sort_by_key(|d| std::cmp::Reverse(d.components().count()));
    for d in dirs {
        let _ = fs::remove_dir(dir.join(d));
    }
    if !existed {
        let _ = fs::remove_dir(dir);
    }
}

fn write_all(dir: &Path, files: &[(String, Vec<u8>)], written: &mut Vec<String>) -> anyhow::Result<()> {
    for (rel, bytes) in files {
        let path = dir.join(rel);
        fs::create_dir_all(path.parent().unwrap_or(dir))?;
        // create_new: never replace a file, even one that appeared after the check.
        let mut f = fs::OpenOptions::new().write(true).create_new(true).open(&path).with_context(|| path.display().to_string())?;
        written.push(rel.clone());
        f.write_all(bytes)?;
        if rel == "gradlew" {
            use std::os::unix::fs::PermissionsExt;
            f.set_permissions(fs::Permissions::from_mode(0o755))?;
        }
    }
    Ok(())
}

/// Every file of the project, path relative to its root.
pub fn files(spec: &Spec) -> Vec<(String, Vec<u8>)> {
    let t = spec.template;
    let compose = t == Template::Compose;
    let fill = |s: &str| {
        s.replace("{NAME}", spec.name.trim())
            .replace("{PACKAGE}", &spec.package)
            .replace("{MIN_SDK}", &spec.min_sdk.to_string())
            .replace("{COMPILE_SDK}", &COMPILE_SDK.to_string())
    };
    let src = format!("app/src/main/java/{}", spec.package.replace('.', "/"));
    let mut out: Vec<(String, String)> = vec![
        (".gitignore".into(), GITIGNORE.into()),
        ("settings.gradle.kts".into(), fill(SETTINGS)),
        ("build.gradle.kts".into(), root_build(compose)),
        ("gradle.properties".into(), GRADLE_PROPERTIES.into()),
        ("gradle/libs.versions.toml".into(), catalog(t)),
        ("gradle/wrapper/gradle-wrapper.properties".into(), WRAPPER_PROPERTIES.replace("{GRADLE}", GRADLE)),
        ("app/build.gradle.kts".into(), fill(&app_build(t))),
        ("app/src/main/AndroidManifest.xml".into(), manifest(t)),
        ("app/src/main/res/values/strings.xml".into(), fill(STRINGS)),
        ("app/src/main/res/values/themes.xml".into(), themes(t)),
    ];
    match t {
        Template::Compose => out.push((format!("{src}/MainActivity.kt"), fill(COMPOSE_ACTIVITY))),
        Template::Views => {
            out.push((format!("{src}/MainActivity.kt"), fill(VIEWS_ACTIVITY)));
            out.push(("app/src/main/res/layout/activity_main.xml".into(), VIEWS_LAYOUT.into()));
        }
        Template::NoActivity => {}
    }
    let mut out: Vec<(String, Vec<u8>)> = out.into_iter().map(|(p, s)| (p, s.into_bytes())).collect();
    out.push(("gradlew".into(), include_bytes!("../wrapper/gradlew").to_vec()));
    out.push(("gradlew.bat".into(), include_bytes!("../wrapper/gradlew.bat").to_vec()));
    out.push(("gradle/wrapper/gradle-wrapper.jar".into(), include_bytes!("../wrapper/gradle-wrapper.jar").to_vec()));
    out
}

/// (alias, group:artifact, version or "" for the Compose BOM's, debug only)
type Lib = (&'static str, &'static str, &'static str, bool);

fn libraries(t: Template) -> Vec<Lib> {
    let core = ("androidx-core-ktx", "androidx.core:core-ktx", "1.17.0", false);
    match t {
        Template::Compose => vec![
            core,
            ("androidx-lifecycle-runtime-ktx", "androidx.lifecycle:lifecycle-runtime-ktx", "2.10.0", false),
            ("androidx-activity-compose", "androidx.activity:activity-compose", "1.12.0", false),
            ("androidx-compose-bom", "androidx.compose:compose-bom", "2026.02.01", false),
            ("androidx-compose-ui", "androidx.compose.ui:ui", "", false),
            ("androidx-compose-ui-graphics", "androidx.compose.ui:ui-graphics", "", false),
            ("androidx-compose-ui-tooling-preview", "androidx.compose.ui:ui-tooling-preview", "", false),
            ("androidx-compose-material3", "androidx.compose.material3:material3", "", false),
            ("androidx-compose-ui-tooling", "androidx.compose.ui:ui-tooling", "", true),
        ],
        Template::Views => vec![
            core,
            ("androidx-appcompat", "androidx.appcompat:appcompat", "1.7.1", false),
            ("material", "com.google.android.material:material", "1.13.0", false),
            ("androidx-constraintlayout", "androidx.constraintlayout:constraintlayout", "2.2.1", false),
        ],
        Template::NoActivity => vec![
            core,
            ("androidx-appcompat", "androidx.appcompat:appcompat", "1.7.1", false),
            ("material", "com.google.android.material:material", "1.13.0", false),
        ],
    }
}

fn catalog(t: Template) -> String {
    let libs = libraries(t);
    let mut s = format!("[versions]\nagp = \"{AGP}\"\nkotlin = \"{KOTLIN}\"\n");
    for (alias, _, v, _) in &libs {
        if !v.is_empty() {
            s += &format!("{} = \"{v}\"\n", key(alias));
        }
    }
    s += "\n[libraries]\n";
    for (alias, coord, v, _) in &libs {
        let (group, name) = coord.split_once(':').unwrap_or_default();
        let version = if v.is_empty() { String::new() } else { format!(", version.ref = \"{}\"", key(alias)) };
        s += &format!("{alias} = {{ group = \"{group}\", name = \"{name}\"{version} }}\n");
    }
    s += "\n[plugins]\nandroid-application = { id = \"com.android.application\", version.ref = \"agp\" }\n";
    s += "kotlin-android = { id = \"org.jetbrains.kotlin.android\", version.ref = \"kotlin\" }\n";
    if t == Template::Compose {
        s += "kotlin-compose = { id = \"org.jetbrains.kotlin.plugin.compose\", version.ref = \"kotlin\" }\n";
    }
    s
}

/// `androidx-core-ktx` -> `coreKtx`, as Studio names catalog versions.
fn key(alias: &str) -> String {
    let mut out = String::new();
    for (i, part) in alias.strip_prefix("androidx-").unwrap_or(alias).split('-').enumerate() {
        let mut c = part.chars();
        if i > 0 {
            out.extend(c.next().map(|c| c.to_ascii_uppercase()));
        }
        out.extend(c);
    }
    out
}

/// `androidx-core-ktx` -> `libs.androidx.core.ktx`.
fn accessor(alias: &str) -> String {
    format!("libs.{}", alias.replace('-', "."))
}

fn root_build(compose: bool) -> String {
    let mut s = String::from(
        "// Top-level build file: plugins are declared here and applied in each module.\nplugins {\n    alias(libs.plugins.android.application) apply false\n    alias(libs.plugins.kotlin.android) apply false\n",
    );
    if compose {
        s += "    alias(libs.plugins.kotlin.compose) apply false\n";
    }
    s + "}\n"
}

fn app_build(t: Template) -> String {
    let compose = t == Template::Compose;
    let mut s = String::from(
        "import org.jetbrains.kotlin.gradle.dsl.JvmTarget\n\nplugins {\n    alias(libs.plugins.android.application)\n    alias(libs.plugins.kotlin.android)\n",
    );
    if compose {
        s += "    alias(libs.plugins.kotlin.compose)\n";
    }
    s += r#"}

android {
    namespace = "{PACKAGE}"
    compileSdk = {COMPILE_SDK}

    defaultConfig {
        applicationId = "{PACKAGE}"
        minSdk = {MIN_SDK}
        targetSdk = {COMPILE_SDK}
        versionCode = 1
        versionName = "1.0"
    }

    buildTypes {
        release {
            isMinifyEnabled = false
        }
    }
    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_11
        targetCompatibility = JavaVersion.VERSION_11
    }
"#;
    if compose {
        s += "    buildFeatures {\n        compose = true\n    }\n";
    }
    s += "}\n\nkotlin {\n    compilerOptions {\n        jvmTarget = JvmTarget.JVM_11\n    }\n}\n\ndependencies {\n";
    for (alias, _, _, debug) in libraries(t) {
        let conf = if debug { "debugImplementation" } else { "implementation" };
        let lib = if alias.ends_with("-bom") { format!("platform({})", accessor(alias)) } else { accessor(alias) };
        s += &format!("    {conf}({lib})\n");
    }
    s + "}\n"
}

fn manifest(t: Template) -> String {
    let activity = if t == Template::NoActivity {
        ""
    } else {
        r#"
        <activity
            android:name=".MainActivity"
            android:exported="true">
            <intent-filter>
                <action android:name="android.intent.action.MAIN" />
                <category android:name="android.intent.category.LAUNCHER" />
            </intent-filter>
        </activity>
    "#
    };
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<manifest xmlns:android="http://schemas.android.com/apk/res/android">

    <application
        android:allowBackup="true"
        android:label="@string/app_name"
        android:supportsRtl="true"
        android:theme="@style/Theme.App">{activity}</application>

</manifest>
"#
    )
}

fn themes(t: Template) -> String {
    // Compose draws its own Material 3 theme; the window theme only needs no action bar.
    let parent = if t == Template::Compose { "android:Theme.Material.Light.NoActionBar" } else { "Theme.Material3.DayNight.NoActionBar" };
    format!("<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<resources>\n    <style name=\"Theme.App\" parent=\"{parent}\" />\n</resources>\n")
}

const GITIGNORE: &str = "*.iml\n.gradle/\nbuild/\n/local.properties\n/.idea/\n.DS_Store\n/captures\n.externalNativeBuild\n.cxx\n";

const SETTINGS: &str = r#"pluginManagement {
    repositories {
        google {
            content {
                includeGroupByRegex("com\\.android.*")
                includeGroupByRegex("com\\.google.*")
                includeGroupByRegex("androidx.*")
            }
        }
        mavenCentral()
        gradlePluginPortal()
    }
}
dependencyResolutionManagement {
    repositoriesMode.set(RepositoriesMode.FAIL_ON_PROJECT_REPOS)
    repositories {
        google()
        mavenCentral()
    }
}

rootProject.name = "{NAME}"
include(":app")
"#;

const GRADLE_PROPERTIES: &str = "# Gradle settings for this project. A ~/.gradle/gradle.properties overrides them.
org.gradle.jvmargs=-Xmx2048m -Dfile.encoding=UTF-8
android.useAndroidX=true
kotlin.code.style=official
android.nonTransitiveRClass=true
";

const WRAPPER_PROPERTIES: &str = "distributionBase=GRADLE_USER_HOME
distributionPath=wrapper/dists
distributionUrl=https\\://services.gradle.org/distributions/gradle-{GRADLE}-bin.zip
networkTimeout=10000
validateDistributionUrl=true
zipStoreBase=GRADLE_USER_HOME
zipStorePath=wrapper/dists
";

const STRINGS: &str = "<resources>\n    <string name=\"app_name\">{NAME}</string>\n</resources>\n";

const COMPOSE_ACTIVITY: &str = r#"package {PACKAGE}

import android.os.Bundle
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.padding
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.ui.Modifier
import androidx.compose.ui.tooling.preview.Preview

class MainActivity : ComponentActivity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        enableEdgeToEdge()
        setContent {
            MaterialTheme {
                Scaffold(modifier = Modifier.fillMaxSize()) { innerPadding ->
                    Greeting(name = "Android", modifier = Modifier.padding(innerPadding))
                }
            }
        }
    }
}

@Composable
fun Greeting(name: String, modifier: Modifier = Modifier) {
    Text(text = "Hello $name!", modifier = modifier)
}

@Preview(showBackground = true)
@Composable
fun GreetingPreview() {
    MaterialTheme {
        Greeting("Android")
    }
}
"#;

const VIEWS_ACTIVITY: &str = r#"package {PACKAGE}

import android.os.Bundle
import androidx.appcompat.app.AppCompatActivity

class MainActivity : AppCompatActivity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        setContentView(R.layout.activity_main)
    }
}
"#;

const VIEWS_LAYOUT: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<androidx.constraintlayout.widget.ConstraintLayout xmlns:android="http://schemas.android.com/apk/res/android"
    xmlns:app="http://schemas.android.com/apk/res-auto"
    android:layout_width="match_parent"
    android:layout_height="match_parent">

    <TextView
        android:layout_width="wrap_content"
        android:layout_height="wrap_content"
        android:text="Hello World!"
        app:layout_constraintBottom_toBottomOf="parent"
        app:layout_constraintEnd_toEndOf="parent"
        app:layout_constraintStart_toStartOf="parent"
        app:layout_constraintTop_toTopOf="parent" />

</androidx.constraintlayout.widget.ConstraintLayout>
"#;

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("kiln-new-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        d
    }

    /// A fake SDK with platforms;android-36.
    fn sdk(root: &Path) -> PathBuf {
        let sdk = root.join("sdk");
        let dir = sdk.join("platforms/android-36");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("package.xml"),
            r#"<?xml version="1.0"?><ns2:repository xmlns:ns2="x"><localPackage path="platforms;android-36" obsolete="false"><revision><major>2</major></revision><display-name>Android SDK Platform 36</display-name></localPackage></ns2:repository>"#,
        )
        .unwrap();
        sdk
    }

    fn spec(t: Template, dir: PathBuf) -> Spec {
        Spec { template: t, name: "My App".into(), package: "dev.kiln.newtest".into(), min_sdk: 26, dir }
    }

    #[test]
    fn packages() {
        assert_eq!(package_from_name("My Application"), "com.example.myapplication");
        assert_eq!(package_from_name("2048!"), "com.example.app2048");
        assert_eq!(package_from_name(""), "com.example.app");
        assert!(check_package(&package_from_name("My Application")).is_ok());
        assert!(check_package("com.example.my_app2").is_ok());
        for bad in ["app", "com..x", "com.1x", "com.example.in", "com.example.class", "com.ex-ample.x", "com.example.", ".com.x", "com.é.x"] {
            assert!(check_package(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn names() {
        assert!(check_name("My App 2.0").is_ok());
        for bad in ["", "  ", "a\"b", "a$b", "a<b", "a\\b", "a'b", "a\nb", ".", "..", ".app", "app.", " app. "] {
            assert!(check_name(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn file_lists() {
        let names = |t| files(&spec(t, "/p".into())).into_iter().map(|(p, _)| p).collect::<Vec<_>>();
        let compose = names(Template::Compose);
        for f in ["settings.gradle.kts", "build.gradle.kts", "gradle/libs.versions.toml", "gradlew", "gradle/wrapper/gradle-wrapper.jar",
            "gradle/wrapper/gradle-wrapper.properties", "app/build.gradle.kts", "app/src/main/AndroidManifest.xml",
            "app/src/main/java/dev/kiln/newtest/MainActivity.kt"]
        {
            assert!(compose.iter().any(|p| p == f), "{f}");
        }
        assert!(names(Template::Views).iter().any(|p| p == "app/src/main/res/layout/activity_main.xml"));
        assert!(!names(Template::NoActivity).iter().any(|p| p.ends_with(".kt")));

        let text = |t, f: &str| {
            String::from_utf8(files(&spec(t, "/p".into())).into_iter().find(|(p, _)| p == f).unwrap().1).unwrap()
        };
        let toml = text(Template::Compose, "gradle/libs.versions.toml");
        assert!(toml.contains("agp = \"8.13.0\"") && toml.contains("kotlin = \"2.2.20\"") && toml.contains("coreKtx = \"1.17.0\""), "{toml}");
        assert!(toml.contains("androidx-compose-material3 = { group = \"androidx.compose.material3\", name = \"material3\" }"), "{toml}");
        let app = text(Template::Compose, "app/build.gradle.kts");
        assert!(app.contains("minSdk = 26") && app.contains("compileSdk = 36") && app.contains("applicationId = \"dev.kiln.newtest\""));
        assert!(app.contains("implementation(platform(libs.androidx.compose.bom))") && app.contains("debugImplementation(libs.androidx.compose.ui.tooling)"));
        assert!(!text(Template::Views, "app/build.gradle.kts").contains("compose"));
        assert!(text(Template::Compose, "settings.gradle.kts").contains("rootProject.name = \"My App\""));
        assert!(text(Template::Compose, "gradle/wrapper/gradle-wrapper.properties").contains("gradle-9.0.0-bin.zip"));
        assert!(!text(Template::NoActivity, "app/src/main/AndroidManifest.xml").contains("activity"));
        // The opened project's static view finds the app module and id.
        let root = tmp("open");
        write_all(&root, &files(&spec(Template::Views, root.clone())), &mut Vec::new()).unwrap();
        let p = crate::project::open(&root).unwrap();
        assert_eq!((p.name.as_str(), p.app_module.as_deref(), p.application_id.as_deref()), ("My App", Some(":app"), Some("dev.kiln.newtest")));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn creates_and_never_overwrites() {
        let root = tmp("create");
        let sdk = sdk(&root);
        assert_eq!(installed_platforms(&sdk), [36]);
        let dir = root.join("proj");
        let written = create(&spec(Template::Compose, dir.clone()), &sdk).unwrap();
        assert!(written.len() > 10);
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(fs::metadata(dir.join("gradlew")).unwrap().permissions().mode() & 0o777, 0o755);
        // A second create into the same, now full, folder is refused and changes nothing.
        let before = fs::read(dir.join("app/build.gradle.kts")).unwrap();
        let e = create(&spec(Template::Views, dir.clone()), &sdk).unwrap_err().to_string();
        assert!(e.contains("isn't empty"), "{e}");
        assert_eq!(fs::read(dir.join("app/build.gradle.kts")).unwrap(), before);
        // An empty existing folder is fine; a file is not.
        let empty = root.join("empty");
        fs::create_dir(&empty).unwrap();
        create(&spec(Template::NoActivity, empty.clone()), &sdk).unwrap();
        fs::write(root.join("file"), "x").unwrap();
        assert!(create(&spec(Template::Views, root.join("file")), &sdk).is_err());
        // Bad input and a missing platform.
        assert!(create(&Spec { min_sdk: 21, ..spec(Template::Views, root.join("a")) }, &sdk).unwrap_err().to_string().contains("Minimum SDK"));
        assert!(create(&spec(Template::Views, "rel".into()), &sdk).is_err());
        assert!(create(&spec(Template::Views, root.join("b")), &root.join("nosdk")).unwrap_err().to_string().contains("android-36"));
        assert!(!root.join("a").exists() && !root.join("b").exists());
        // A write that fails part way (a file appeared after the check) removes only its own.
        let racy = root.join("racy");
        let mut written = Vec::new();
        fs::create_dir_all(racy.join("app")).unwrap();
        fs::write(racy.join("app/build.gradle.kts"), "theirs").unwrap();
        let files = files(&spec(Template::Views, racy.clone()));
        assert!(write_all(&racy, &files, &mut written).is_err());
        assert!(written.iter().any(|w| w == "settings.gradle.kts") && !written.iter().any(|w| w == "app/build.gradle.kts"));
        undo(&racy, &written, false);
        assert_eq!(fs::read_to_string(racy.join("app/build.gradle.kts")).unwrap(), "theirs");
        let left: Vec<_> = fs::read_dir(&racy).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(left, ["app"]);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn catalog_keys() {
        assert_eq!(key("androidx-core-ktx"), "coreKtx");
        assert_eq!(key("material"), "material");
        assert_eq!(accessor("androidx-compose-bom"), "libs.androidx.compose.bom");
    }
}
