//! Backend of the v2 signing wizard (C5): a release keystore from the JDK's `keytool`, and a
//! `signingConfigs` block for a module's build file. The password never appears in a command
//! line (`ps` shows those) or in the build file: keytool reads it from its own environment, and
//! Gradle reads it from a Gradle property or an environment variable named [`PASSWORD_VAR`].

use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::{Context, bail};

/// The Gradle property or environment variable the generated block reads the password from.
pub const PASSWORD_VAR: &str = "RELEASE_STORE_PASSWORD";

/// Letters, digits, `.`, `_` and `-`, so the alias needs no quoting in a build file.
pub fn check_alias(alias: &str) -> anyhow::Result<()> {
    if alias.is_empty()
        || !alias
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    {
        bail!("key alias `{alias}`: use letters, digits, '.', '_' and '-'");
    }
    Ok(())
}

/// `keytool -genkeypair` for a PKCS12 keystore with one RSA 2048 key valid for 10,000 days.
/// keytool gets the password through `-storepass:env`, so it exists only in the child's
/// environment. PKCS12 has one password for the store and its key (keytool ignores a different
/// `-keypass`), so one password is asked for. Never overwrites a keystore.
pub fn generate_keystore(
    java_home: &Path,
    keystore: &Path,
    alias: &str,
    dname: &str,
    password: &str,
) -> anyhow::Result<()> {
    check_alias(alias)?;
    if keystore.exists() {
        bail!(
            "{} already exists; Rusty Studio never overwrites a keystore",
            keystore.display()
        );
    }
    if password.chars().count() < 6 {
        bail!("keytool needs a password of at least 6 characters");
    }
    if let Some(dir) = keystore.parent() {
        std::fs::create_dir_all(dir)?;
    }
    const VAR: &str = "KILN_KEYTOOL_PASSWORD";
    let o = Command::new(java_home.join("bin/keytool"))
        .arg("-genkeypair")
        .arg("-keystore")
        .arg(keystore)
        .args(["-storetype", "PKCS12", "-alias", alias, "-keyalg", "RSA"])
        .args(["-keysize", "2048", "-validity", "10000", "-dname", dname])
        .args(["-storepass:env", VAR, "-keypass:env", VAR, "-noprompt"])
        .env(VAR, password)
        .stdin(Stdio::null())
        .output()
        .context("keytool")?;
    if !o.status.success() {
        bail!(
            "keytool failed: {}",
            String::from_utf8_lossy(&o.stderr).trim()
        );
    }
    Ok(())
}

/// How the build file refers to the keystore: relative to the module when the keystore is
/// inside the project, else absolute.
pub fn store_file_path(project_root: &Path, module_dir: &Path, keystore: &Path) -> String {
    if !keystore.starts_with(project_root) {
        return keystore.display().to_string();
    }
    let m: Vec<_> = module_dir.components().collect();
    let k: Vec<_> = keystore.components().collect();
    let common = m.iter().zip(&k).take_while(|(a, b)| a == b).count();
    let mut p = std::path::PathBuf::new();
    for _ in common..m.len() {
        p.push("..");
    }
    p.extend(&k[common..]);
    p.display().to_string()
}

/// The build file with a release `signingConfigs` entry and `buildTypes.release.signingConfig`
/// added at the end of its top-level `android { }` block. Returns the new text for the caller
/// to show as a diff and write after confirmation. Refuses a file that already mentions
/// `signingConfig`, rather than guess how to merge with it.
pub fn patch_build_file(
    text: &str,
    kotlin: bool,
    store_file: &str,
    alias: &str,
) -> anyhow::Result<String> {
    check_alias(alias)?;
    if text.contains("signingConfig") {
        bail!("the build file already configures signing; edit it by hand");
    }
    let (open, close) = android_block(text).context("no top-level `android {` block")?;
    let line_start = text[..open].rfind('\n').map_or(0, |i| i + 1);
    let indent: String = text[line_start..]
        .chars()
        .take_while(|c| *c == ' ' || *c == '\t')
        .collect();
    let v = PASSWORD_VAR;
    let block = if kotlin {
        let path = store_file
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('$', "\\$");
        format!(
            r#"signingConfigs {{
    create("release") {{
        storeFile = file("{path}")
        // From -P{v}, ~/.gradle/gradle.properties or the environment; never from this file.
        storePassword = providers.gradleProperty("{v}")
            .orElse(providers.environmentVariable("{v}")).orNull
        keyAlias = "{alias}"
        // A PKCS12 keystore has one password for the store and the key.
        keyPassword = storePassword
    }}
}}
buildTypes {{
    getByName("release") {{
        signingConfig = signingConfigs.getByName("release")
    }}
}}
"#
        )
    } else {
        let path = store_file.replace('\\', "\\\\").replace('\'', "\\'");
        format!(
            r#"signingConfigs {{
    release {{
        storeFile file('{path}')
        // From -P{v}, ~/.gradle/gradle.properties or the environment; never from this file.
        storePassword providers.gradleProperty('{v}').orElse(providers.environmentVariable('{v}')).getOrNull()
        keyAlias '{alias}'
        // A PKCS12 keystore has one password for the store and the key.
        keyPassword storePassword
    }}
}}
buildTypes {{
    release {{
        signingConfig signingConfigs.release
    }}
}}
"#
        )
    };
    let before = text[..close].trim_end_matches([' ', '\t']);
    let mut out = String::with_capacity(text.len() + block.len() + 64);
    out.push_str(before);
    if !before.ends_with('\n') {
        out.push('\n');
    }
    for l in block.lines() {
        out.push_str(&indent);
        out.push_str("    ");
        out.push_str(l);
        out.push('\n');
    }
    out.push_str(&indent);
    out.push_str(&text[close..]);
    Ok(out)
}

/// Byte offsets of the `{` and matching `}` of the top-level `android` block.
fn android_block(t: &str) -> Option<(usize, usize)> {
    let b = t.as_bytes();
    let code = code_mask(t);
    let ident = |c: u8| c.is_ascii_alphanumeric() || c == b'_' || c == b'.';
    let mut depth = 0i32;
    for i in 0..b.len() {
        if !code[i] {
            continue;
        }
        match b[i] {
            b'{' => depth += 1,
            b'}' => depth -= 1,
            b'a' if depth == 0 && t[i..].starts_with("android") && (i == 0 || !ident(b[i - 1])) => {
                let j = i + 7 + t[i + 7..].len() - t[i + 7..].trim_start().len();
                if b.get(j) == Some(&b'{') && code[j] {
                    let mut d = 0;
                    for (k, c) in b.iter().enumerate().skip(j) {
                        match (code[k], c) {
                            (true, b'{') => d += 1,
                            (true, b'}') => {
                                d -= 1;
                                if d == 0 {
                                    return Some((j, k));
                                }
                            }
                            _ => {}
                        }
                    }
                    return None;
                }
            }
            _ => {}
        }
    }
    None
}

/// Which bytes of a Kotlin or Groovy build file are code: not in a comment or string.
// ponytail: `${ "}" }` inside a Kotlin template is read as the string's end; no build file
// seen yet needs it.
fn code_mask(t: &str) -> Vec<bool> {
    let b = t.as_bytes();
    let mut code = vec![false; b.len()];
    let find = |pat: &[u8], from: usize| {
        b[from.min(b.len())..]
            .windows(pat.len())
            .position(|w| w == pat)
            .map_or(b.len(), |p| from + p + pat.len())
    };
    let mut i = 0;
    while i < b.len() {
        let rest = &b[i..];
        if rest.starts_with(b"//") {
            i = find(b"\n", i) - 1; // keep the newline itself as code
            code[i] = b[i] == b'\n';
            i += 1;
        } else if rest.starts_with(b"/*") {
            i = find(b"*/", i + 2);
        } else if rest.starts_with(b"\"\"\"") || rest.starts_with(b"'''") {
            i = find(&rest[..3], i + 3);
        } else if b[i] == b'"' || b[i] == b'\'' {
            let q = b[i];
            i += 1;
            while i < b.len() && b[i] != q && b[i] != b'\n' {
                i += if b[i] == b'\\' { 2 } else { 1 };
            }
            i += 1;
        } else {
            code[i] = true;
            i += 1;
        }
    }
    code
}

#[cfg(test)]
mod tests {
    use super::*;

    const KTS: &str = r#"plugins { id("com.android.application") }
// android { in a comment }
val s = "android { in a string }"
android {
    namespace = "dev.example" // a } in a comment
    defaultConfig { applicationId = "dev.example"; versionName = "{1}" }
    productFlavors {
        create("paid") { dimension = "tier" }
    }
}
kotlin { jvmToolchain(17) }
"#;

    #[test]
    fn patches_kotlin_inside_android() {
        let out = patch_build_file(KTS, true, "../release.jks", "upload").unwrap();
        let expected_tail = r#"    productFlavors {
        create("paid") { dimension = "tier" }
    }
    signingConfigs {
        create("release") {
            storeFile = file("../release.jks")
            // From -PRELEASE_STORE_PASSWORD, ~/.gradle/gradle.properties or the environment; never from this file.
            storePassword = providers.gradleProperty("RELEASE_STORE_PASSWORD")
                .orElse(providers.environmentVariable("RELEASE_STORE_PASSWORD")).orNull
            keyAlias = "upload"
            // A PKCS12 keystore has one password for the store and the key.
            keyPassword = storePassword
        }
    }
    buildTypes {
        getByName("release") {
            signingConfig = signingConfigs.getByName("release")
        }
    }
}
kotlin { jvmToolchain(17) }
"#;
        assert!(out.ends_with(expected_tail), "{out}");
        assert!(out.starts_with(&KTS[..KTS.find("    productFlavors").unwrap()]));
        // Patching twice is refused.
        assert!(patch_build_file(&out, true, "x.jks", "upload").is_err());
    }

    #[test]
    fn patches_groovy_and_one_line_blocks() {
        let groovy = "android { namespace 'a' }\n";
        let out = patch_build_file(groovy, false, "C:\\k's.jks", "key0").unwrap();
        assert!(
            out.starts_with("android { namespace 'a'\n    signingConfigs {\n        release {\n"),
            "{out}"
        );
        assert!(out.contains("storeFile file('C:\\\\k\\'s.jks')"), "{out}");
        assert!(out.contains("signingConfig signingConfigs.release"));
        assert!(out.ends_with("    }\n}\n"), "{out}");
        // A nested android block (Kotlin Multiplatform's `kotlin { android { } }`) is not it.
        assert!(patch_build_file("kotlin { android { } }\n", true, "k", "a").is_err());
        assert!(patch_build_file(KTS, true, "k", "bad alias").is_err());
    }

    #[test]
    fn kotlin_paths_are_escaped() {
        let out = patch_build_file("android {\n}\n", true, "/k/$HOME/\"q\".jks", "a").unwrap();
        assert!(out.contains(r#"file("/k/\$HOME/\"q\".jks")"#), "{out}");
    }

    #[test]
    fn store_paths() {
        let root = Path::new("/p");
        assert_eq!(
            store_file_path(root, Path::new("/p/app"), Path::new("/p/release.jks")),
            "../release.jks"
        );
        assert_eq!(
            store_file_path(root, Path::new("/p/app"), Path::new("/p/app/k/r.jks")),
            "k/r.jks"
        );
        assert_eq!(
            store_file_path(root, Path::new("/p/a/b"), Path::new("/p/keys/r.jks")),
            "../../keys/r.jks"
        );
        assert_eq!(
            store_file_path(root, Path::new("/p/app"), Path::new("/keys/r.jks")),
            "/keys/r.jks"
        );
    }

    /// keytool gets the password only through its environment: a fake keytool records its argv
    /// and the variable `-storepass:env` names.
    #[test]
    fn password_never_on_the_command_line() {
        let dir = std::env::temp_dir().join(format!("kiln-keytool-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        let log = dir.join("log");
        std::fs::write(
            dir.join("bin/keytool"),
            format!("#!/bin/sh\necho \"argv: $*\" > '{0}'\necho \"env: $KILN_KEYTOOL_PASSWORD\" >> '{0}'\n", log.display()),
        )
        .unwrap();
        let st = Command::new("/bin/chmod")
            .arg("+x")
            .arg(dir.join("bin/keytool"))
            .status()
            .unwrap();
        assert!(st.success());
        generate_keystore(&dir, &dir.join("k.jks"), "upload", "CN=T", "s3cret-pass").unwrap();
        let got = std::fs::read_to_string(&log).unwrap();
        let (argv, env) = got.split_once('\n').unwrap();
        assert!(!argv.contains("s3cret-pass"), "{argv}");
        assert!(
            argv.contains(
                "-storepass:env KILN_KEYTOOL_PASSWORD -keypass:env KILN_KEYTOOL_PASSWORD"
            )
        );
        assert_eq!(env.trim(), "env: s3cret-pass");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A keystore from the real keytool, in a temp dir, when a JDK is found through JAVA_HOME.
    #[test]
    fn generates_a_keystore() {
        let Some(java) = std::env::var_os("JAVA_HOME").map(std::path::PathBuf::from) else {
            eprintln!("JAVA_HOME unset; skipped");
            return;
        };
        if !java.join("bin/keytool").is_file() {
            eprintln!("no keytool; skipped");
            return;
        }
        let dir = std::env::temp_dir().join(format!("kiln-signing-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let ks = dir.join("release.jks");
        assert!(generate_keystore(&java, &ks, "upload", "CN=Test", "short").is_err());
        generate_keystore(&java, &ks, "upload", "CN=Test", "test-password").unwrap();
        assert!(ks.is_file());
        assert!(generate_keystore(&java, &ks, "upload", "CN=Test", "test-password").is_err());
        let o = Command::new(java.join("bin/keytool"))
            .args(["-list", "-keystore"])
            .arg(&ks)
            .args(["-storepass:env", "P"])
            .env("P", "test-password")
            .output()
            .unwrap();
        assert!(
            String::from_utf8_lossy(&o.stdout).contains("upload,"),
            "{o:?}"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
