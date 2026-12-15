//! `rusty sdk …`, `rusty avd …` and `rusty signing init`. Anything that changes an SDK or an AVD
//! prints what it would run and does it only with `--yes`; `signing init` shows the diff and
//! asks. SDK licences are always shown and answered by the user in the terminal.

use std::io::{self, BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::OnceLock;

use anyhow::{Context, bail};
use kiln_android::sdk::{self, Op, Tool};
use kiln_android::{avd, env, project, signing, sync};

use crate::{USAGE, take_flag, take_opt};

#[derive(Debug, PartialEq)]
enum Cmd {
    SdkList,
    SdkRun { op: Op, packages: Vec<String> },
    SdkInstallZip { zip: PathBuf, repo: PathBuf, package: String },
    AvdCreate { name: String, image: String, device: Option<String>, rust: bool },
    AvdDelete { name: String },
    SigningInit { module: Option<String>, keystore: PathBuf, alias: String, dname: String },
}

#[derive(Debug, PartialEq)]
struct Args {
    project: Option<PathBuf>,
    sdk_root: Option<PathBuf>,
    yes: bool,
    cmd: Cmd,
}

/// Handles `sdk`, `avd` and `signing`; None for every other command.
pub fn dispatch(raw: &[String]) -> Option<ExitCode> {
    let first = raw.iter().enumerate().find(|(i, a)| !a.starts_with('-') && (*i == 0 || raw[i - 1] != "--project"))?.1;
    if !["sdk", "avd", "signing"].contains(&first.as_str()) || raw.iter().any(|a| a == "-h" || a == "--help") {
        return None;
    }
    let args = match parse(raw.to_vec()) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("rusty: {e}\n{USAGE}");
            return Some(ExitCode::from(2));
        }
    };
    Some(match run(args) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(e) => {
            eprintln!("rusty: {e:#}");
            ExitCode::FAILURE
        }
    })
}

fn parse(mut a: Vec<String>) -> Result<Args, String> {
    let project = take_opt(&mut a, "--project")?.map(PathBuf::from);
    let sdk_root = take_opt(&mut a, "--sdk-root")?.map(PathBuf::from);
    let yes = take_flag(&mut a, "--yes");
    // Accepted like every rusty command; these print the same either way.
    let _ = take_flag(&mut a, "-v") | take_flag(&mut a, "--verbose");
    let rust = take_flag(&mut a, "--rust");
    let opt = |a: &mut Vec<String>, n: &str| take_opt(a, n);
    let (repo, package, image, device) = (opt(&mut a, "--repo")?, opt(&mut a, "--package")?, opt(&mut a, "--image")?, opt(&mut a, "--device")?);
    let (module, keystore, alias, dname) = (opt(&mut a, "--module")?, opt(&mut a, "--keystore")?, opt(&mut a, "--alias")?, opt(&mut a, "--dname")?);
    if let Some(o) = a.iter().find(|x| x.starts_with('-')) {
        return Err(format!("unknown option {o}"));
    }
    let need = |v: Option<String>, n: &str| v.ok_or_else(|| format!("{n} is required"));
    let pos: Vec<&str> = a.iter().map(String::as_str).collect();
    let packages = |p: &[&str]| p.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    let cmd = match pos.as_slice() {
        ["sdk", "list"] => Cmd::SdkList,
        ["sdk", "install", p @ ..] if !p.is_empty() => Cmd::SdkRun { op: Op::Install, packages: packages(p) },
        ["sdk", "uninstall", p @ ..] if !p.is_empty() => Cmd::SdkRun { op: Op::Uninstall, packages: packages(p) },
        ["sdk", "update", p @ ..] => Cmd::SdkRun { op: Op::Update, packages: packages(p) },
        ["sdk", "licenses"] => Cmd::SdkRun { op: Op::Licenses, packages: Vec::new() },
        ["sdk", "install-zip", zip] => {
            Cmd::SdkInstallZip { zip: zip.into(), repo: need(repo.clone(), "--repo")?.into(), package: need(package.clone(), "--package")? }
        }
        ["avd", "create", name] => Cmd::AvdCreate { name: name.to_string(), image: need(image.clone(), "--image")?, device: device.clone(), rust },
        ["avd", "delete", name] => Cmd::AvdDelete { name: name.to_string() },
        ["signing", "init"] => Cmd::SigningInit {
            module: module.clone(),
            keystore: need(keystore.clone(), "--keystore")?.into(),
            alias: need(alias.clone(), "--alias")?,
            dname: dname.clone().unwrap_or_else(|| "CN=Unknown".into()),
        },
        _ => return Err(format!("unknown command `{}`", pos.join(" "))),
    };
    let used = |n: &str, set: bool, ok: bool| if set && !ok { Err(format!("{n} does not apply to `{}`", pos.join(" "))) } else { Ok(()) };
    let is_zip = matches!(cmd, Cmd::SdkInstallZip { .. });
    let is_create = matches!(cmd, Cmd::AvdCreate { .. });
    let is_signing = matches!(cmd, Cmd::SigningInit { .. });
    used("--repo", repo.is_some(), is_zip)?;
    used("--package", package.is_some(), is_zip)?;
    used("--image", image.is_some(), is_create)?;
    used("--device", device.is_some(), is_create)?;
    used("--rust", rust, is_create)?;
    used("--sdk-root", sdk_root.is_some(), !matches!(cmd, Cmd::AvdDelete { .. } | Cmd::SigningInit { .. }))?;
    used("--yes", yes, !matches!(cmd, Cmd::SdkList | Cmd::SigningInit { .. }))?;
    for (n, v) in [("--module", &module), ("--keystore", &keystore), ("--alias", &alias), ("--dname", &dname)] {
        used(n, v.is_some(), is_signing)?;
    }
    Ok(Args { project, sdk_root, yes, cmd })
}

fn run(args: Args) -> anyhow::Result<bool> {
    let root = match &args.project {
        Some(p) => std::path::absolute(p)?,
        None => std::env::current_dir()?,
    };
    // Detecting the JDK reads the login shell; `sdk list --sdk-root` needs none of it.
    let detect = || env::detect(&root);
    let sdk_root = |e: Option<&env::Env>| -> anyhow::Result<PathBuf> {
        match (&args.sdk_root, e) {
            (Some(r), _) => Ok(std::path::absolute(r)?),
            (None, Some(e)) => Ok(e.sdk.clone()),
            (None, None) => Ok(detect()?.sdk),
        }
    };
    match args.cmd {
        Cmd::SdkList => {
            let sdk_root = sdk_root(None)?;
            let pkgs = sdk::installed(&sdk_root);
            let w = pkgs.iter().map(|p| p.path.len()).max().unwrap_or(4);
            println!("{:<w$}  {:<10}  Description", "Path", "Version");
            for p in &pkgs {
                let obsolete = if p.obsolete { " (obsolete)" } else { "" };
                println!("{:<w$}  {:<10}  {}{obsolete}", p.path, p.version, p.display_name);
            }
            match sdk::cmdline_tools(&sdk_root) {
                Some(t) => {
                    if let Some(w) = sdk::outdated(&t, &pkgs) {
                        println!("warning: {w}");
                    }
                }
                None => println!("note: no cmdline-tools in {}; install cmdline-tools;latest to manage packages", sdk_root.display()),
            }
            Ok(true)
        }
        Cmd::SdkRun { op, packages } => {
            let e = detect()?;
            let sdk_root = sdk_root(Some(&e))?;
            // A root without cmdline-tools (a new or test SDK) is driven by the detected SDK's.
            let tools = sdk::cmdline_tools(&sdk_root).or_else(|| sdk::cmdline_tools(&e.sdk));
            let path_var = e.vars.iter().find(|(k, _)| k == "PATH").map(|(_, v)| v.clone()).unwrap_or_default();
            let cli = sdk::android_cli(path_var.as_ref());
            let tool = sdk::tool_for(op, tools.as_ref(), cli.as_deref())
                .with_context(|| format!("no sdkmanager in {}/cmdline-tools and no Android CLI on PATH", sdk_root.display()))?;
            let (program, a) = sdk::command_line(&tool, &sdk_root, op, &packages);
            println!("{}", shell_line(&program, &a));
            if !args.yes {
                println!("dry run: nothing changed. Add --yes to run it.");
                return Ok(true);
            }
            let mut cmd = e.command(&program);
            cmd.args(&a);
            forward_user_home(&mut cmd);
            // sdkmanager exits 0 when a declined licence kept a package out; say it failed.
            let mut declined = false;
            let status = match tool {
                Tool::SdkManager(_) => {
                    let mut accept = |id: &str, text: &str| {
                        let yes = accept_in_terminal(id, text);
                        declined |= !yes;
                        yes
                    };
                    sdk::run_with_licences(cmd, &mut accept, &mut |l| println!("{l}"))?
                }
                Tool::AndroidCli(_) => {
                    if matches!(op, Op::Install | Op::Update)
                        && !confirm("There is no sdkmanager. The Android CLI may accept package licences without showing them (unverified). Continue? [y/N] ")?
                    {
                        return Ok(false);
                    }
                    cmd.status()?
                }
            };
            Ok(status.success() && !(declined && matches!(op, Op::Install | Op::Update)))
        }
        Cmd::SdkInstallZip { zip, repo, package } => {
            let sdk_root = sdk_root(None)?;
            let dest = sdk_root.join(sdk::install_dir(&package)?);
            println!("install {} as {package} into {}", zip.display(), dest.display());
            if !args.yes {
                println!("dry run: nothing changed. Add --yes to run it.");
                return Ok(true);
            }
            let xml = std::fs::read_to_string(&repo).with_context(|| format!("read {}", repo.display()))?;
            sdk::install_zip(&sdk_root, &zip, &xml, &package, &mut accept_in_terminal)?;
            println!("installed {package} in {}", dest.display());
            Ok(true)
        }
        Cmd::AvdCreate { name, image, device, rust } => {
            avd::check_name(&name)?;
            let home = avd::avd_home();
            let e = detect()?;
            let sdk_root = sdk_root(Some(&e))?;
            let tools = sdk::cmdline_tools(&sdk_root).or_else(|| sdk::cmdline_tools(&e.sdk));
            match (&tools, rust) {
                (Some(t), false) => {
                    let a = avd::avdmanager_args(&home, &name, &image, device.as_deref());
                    println!("ANDROID_AVD_HOME={} {}", home.display(), shell_line(&t.avdmanager, &a));
                }
                _ => {
                    if device.is_some() {
                        bail!("--device needs avdmanager; the Rust writer takes a medium phone's hardware");
                    }
                    println!("write {}/{name}.ini and {name}.avd/config.ini for {image}", home.display());
                }
            }
            if !args.yes {
                println!("dry run: nothing changed. Add --yes to run it.");
                return Ok(true);
            }
            match tools {
                Some(t) if !rust => {
                    let mut cmd = e.command(&t.avdmanager);
                    forward_user_home(&mut cmd);
                    let out = avd::create_with_avdmanager(cmd, &sdk_root, &home, &name, &image, device.as_deref())?;
                    print!("{out}");
                }
                _ => {
                    avd::write_avd(&home, &sdk_root, &name, &image, &avd::Hardware::default())?;
                }
            }
            println!("created AVD {name} in {}", home.display());
            Ok(true)
        }
        Cmd::AvdDelete { name } => {
            avd::check_name(&name)?;
            let home = avd::avd_home();
            println!("delete {0}/{name}.ini and {0}/{name}.avd", home.display());
            if !args.yes {
                println!("dry run: nothing changed. Add --yes to run it.");
                return Ok(true);
            }
            avd::delete(&home, &name)?;
            println!("deleted AVD {name}");
            Ok(true)
        }
        Cmd::SigningInit { module, keystore, alias, dname } => signing_init(&root, module.as_deref(), &keystore, &alias, &dname),
    }
}

fn signing_init(root: &Path, module: Option<&str>, keystore: &Path, alias: &str, dname: &str) -> anyhow::Result<bool> {
    let p = project::open(root)?;
    // Default: the app module of the last sync, else the build files' hint. No sync here: name
    // the module or run `rusty sync` when neither knows it.
    let module = match module {
        Some(m) => m.to_string(),
        None => sync::require_app_module(&p, sync::load(root).and_then(|s| s.model).as_ref()).map_err(|e| anyhow::anyhow!("{e}, or pass --module"))?,
    };
    let dir = p.module_dir(&module);
    let (file, kotlin) = match dir.join("build.gradle.kts") {
        f if f.is_file() => (f, true),
        _ => (dir.join("build.gradle"), false),
    };
    let old = std::fs::read_to_string(&file).with_context(|| format!("read {}", file.display()))?;
    let keystore = std::path::absolute(keystore)?;
    let store_file = signing::store_file_path(&p.root, &dir, &keystore);
    let new = signing::patch_build_file(&old, kotlin, &store_file, alias)?;
    let rel = file.strip_prefix(&p.root).unwrap_or(&file).display().to_string();
    print_diff(&rel, &old, &new)?;
    let password = if io::stdin().is_terminal() {
        let a = read_password("Keystore password (also the key's): ")?;
        if a != read_password("Again: ")? {
            bail!("the passwords differ");
        }
        a
    } else {
        // Scripted: the same variable the build reads.
        std::env::var(signing::PASSWORD_VAR).with_context(|| format!("stdin is not a terminal; set {}", signing::PASSWORD_VAR))?
    };
    if !confirm(&format!("Create {} and write {rel}? [y/N] ", keystore.display()))? {
        println!("nothing changed");
        return Ok(false);
    }
    let e = env::detect(root)?;
    signing::generate_keystore(&e.java_home, &keystore, alias, dname, &password)?;
    let tmp = file.with_extension("kiln-tmp");
    std::fs::write(&tmp, &new)?;
    std::fs::rename(&tmp, &file)?;
    println!("created {} and updated {rel}", keystore.display());
    println!(
        "Release builds read the password from the {0} Gradle property or environment variable \
         (for example in ~/.gradle/gradle.properties). Keep the keystore and its password out of version control.",
        signing::PASSWORD_VAR
    );
    if keystore.starts_with(&p.root) {
        println!("The keystore is inside the project: add it to .gitignore.");
    }
    Ok(true)
}

/// `diff -u` of the old and new text, labelled with the file's project path.
fn print_diff(rel: &str, old: &str, new: &str) -> anyhow::Result<()> {
    let dir = std::env::temp_dir().join(format!("kiln-diff-{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    let (a, b) = (dir.join("a"), dir.join("b"));
    std::fs::write(&a, old)?;
    std::fs::write(&b, new)?;
    let o = std::process::Command::new("/usr/bin/diff")
        .args(["-u", "--label", &format!("a/{rel}"), "--label", &format!("b/{rel}")])
        .arg(&a)
        .arg(&b)
        .output();
    let _ = std::fs::remove_dir_all(&dir);
    print!("{}", String::from_utf8_lossy(&o?.stdout));
    Ok(())
}

/// Children get the login shell's environment; a user home set for this one command (as tests
/// and scripts do) must win, so an SDK tool never writes to the real ~/.android by mistake.
fn forward_user_home(cmd: &mut std::process::Command) {
    for k in ["ANDROID_USER_HOME", "ANDROID_AVD_HOME"] {
        if let Some(v) = std::env::var_os(k) {
            cmd.env(k, v);
        }
    }
}

fn shell_line(program: &Path, args: &[String]) -> String {
    std::iter::once(program.display().to_string())
        .chain(args.iter().cloned())
        .map(|a| if a.contains(|c: char| " ;'\"$&|<>()*?".contains(c)) { format!("'{}'", a.replace('\'', "'\\''")) } else { a })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Show a licence and ask; only an explicit y or yes accepts.
fn accept_in_terminal(id: &str, text: &str) -> bool {
    println!("\nLicence {id}:\n{text}\n");
    confirm(&format!("Accept licence {id}? [y/N] ")).unwrap_or(false)
}

fn confirm(prompt: &str) -> io::Result<bool> {
    print!("{prompt}");
    io::stdout().flush()?;
    let mut line = String::new();
    io::stdin().lock().read_line(&mut line)?;
    Ok(matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes"))
}

static SAVED_TERMIOS: OnceLock<libc::termios> = OnceLock::new();

extern "C" fn restore_and_exit(_: libc::c_int) {
    if let Some(t) = SAVED_TERMIOS.get() {
        unsafe { libc::tcsetattr(0, libc::TCSANOW, t) };
    }
    unsafe { libc::_exit(130) };
}

/// Read a line from the terminal with echo off. Echo comes back on every path, Ctrl-C included.
fn read_password(prompt: &str) -> io::Result<String> {
    eprint!("{prompt}");
    let mut t: libc::termios = unsafe { std::mem::zeroed() };
    if unsafe { libc::tcgetattr(0, &mut t) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let saved = *SAVED_TERMIOS.get_or_init(|| t);
    let handler = restore_and_exit as extern "C" fn(libc::c_int) as libc::sighandler_t;
    let prev = unsafe { libc::signal(libc::SIGINT, handler) };
    t.c_lflag &= !libc::ECHO;
    unsafe { libc::tcsetattr(0, libc::TCSANOW, &t) };
    let mut s = String::new();
    let r = io::stdin().lock().read_line(&mut s);
    unsafe {
        libc::tcsetattr(0, libc::TCSANOW, &saved);
        libc::signal(libc::SIGINT, prev);
    }
    eprintln!();
    r?;
    Ok(s.trim_end_matches(['\n', '\r']).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> Result<Args, String> {
        parse(s.split_whitespace().map(String::from).collect())
    }

    #[test]
    fn parses() {
        let a = p("sdk install platforms;android-35 build-tools;36.0.0 --sdk-root /t --yes").unwrap();
        assert_eq!(a.cmd, Cmd::SdkRun { op: Op::Install, packages: vec!["platforms;android-35".into(), "build-tools;36.0.0".into()] });
        assert_eq!((a.sdk_root, a.yes), (Some(PathBuf::from("/t")), true));
        assert_eq!(p("sdk update").unwrap().cmd, Cmd::SdkRun { op: Op::Update, packages: vec![] });
        assert!(!p("sdk uninstall x").unwrap().yes);
        assert_eq!(p("-v sdk list").unwrap().cmd, Cmd::SdkList);
        assert_eq!(
            p("avd create T --image system-images;android-35;default;arm64-v8a --device pixel_6").unwrap().cmd,
            Cmd::AvdCreate { name: "T".into(), image: "system-images;android-35;default;arm64-v8a".into(), device: Some("pixel_6".into()), rust: false }
        );
        assert_eq!(
            p("--project /p signing init --keystore k.jks --alias upload").unwrap().cmd,
            Cmd::SigningInit { module: None, keystore: "k.jks".into(), alias: "upload".into(), dname: "CN=Unknown".into() }
        );
        assert_eq!(
            p("sdk install-zip a.zip --repo r.xml --package x;1").unwrap().cmd,
            Cmd::SdkInstallZip { zip: "a.zip".into(), repo: "r.xml".into(), package: "x;1".into() }
        );
    }

    #[test]
    fn rejects() {
        for bad in [
            "sdk",
            "sdk install",
            "sdk uninstall",
            "sdk list --yes",
            "avd create T",
            "avd delete T --image x",
            "avd delete T --sdk-root /t",
            "signing init --alias a",
            "signing init --keystore k --alias a --yes",
            "sdk install x --bogus",
            "sdk install-zip a.zip --repo r.xml",
        ] {
            assert!(p(bad).is_err(), "{bad}");
        }
        let raw = |s: &str| s.split_whitespace().map(String::from).collect::<Vec<_>>();
        assert!(dispatch(&raw("build")).is_none());
        assert!(dispatch(&raw("--project sdk build")).is_none());
        assert!(dispatch(&raw("sdk --help")).is_none());
    }

    #[test]
    fn quotes_for_the_shell() {
        let a = ["--sdk_root=/t".to_string(), "platforms;android-35".into(), "it's".into()];
        assert_eq!(shell_line(Path::new("/s/sdkmanager"), &a), "/s/sdkmanager --sdk_root=/t 'platforms;android-35' 'it'\\''s'");
    }
}
