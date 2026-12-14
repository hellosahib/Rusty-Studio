//! The SDK manager without a JVM where it can be: installed packages come from each
//! `package.xml`; installs, uninstalls and updates run Google's `sdkmanager`, whose licence
//! prompts Kiln answers one by one from a callback. [`install_zip`] is the v2 Rust installer for
//! a package zip that is already on disk. Spec: "SDK manager" and the panel decision "SDK and AVDs".

use std::ffi::OsStr;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};

use anyhow::{Context, bail};

use crate::property;

#[derive(Clone, Debug, PartialEq)]
pub struct Package {
    /// `build-tools;36.0.0`
    pub path: String,
    /// `36.0.0`: major[.minor[.micro]] as the XML gives it, plus ` rcN` for previews.
    pub version: String,
    pub display_name: String,
    pub obsolete: bool,
    /// Directory relative to the SDK root.
    pub location: PathBuf,
    /// Schema module and version of the package's `type-details`, e.g. `("repository2", 4)`.
    pub schema: Option<(String, u32)>,
}

/// Every installed package, sorted by path. Reads only `package.xml` files; directories that
/// hold one are not descended into (an NDK is thousands of files).
pub fn installed(sdk: &Path) -> Vec<Package> {
    let mut out = Vec::new();
    walk(sdk, sdk, 0, &mut out);
    out.sort_by(|a, b| a.path.cmp(&b.path));
    out
}

fn walk(sdk: &Path, dir: &Path, depth: u32, out: &mut Vec<Package>) {
    if let Ok(xml) = fs::read_to_string(dir.join("package.xml")) {
        if let Some(mut p) = parse_package(&xml) {
            p.location = dir.strip_prefix(sdk).unwrap_or(dir).to_path_buf();
            out.push(p);
        }
        return;
    }
    // The deepest package is four levels down: system-images;android-35;default;arm64-v8a.
    if depth >= 5 {
        return;
    }
    let Ok(rd) = fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        // .temp and .downloadIntermediates hold unfinished installs; a symlink could loop.
        let hidden = e.file_name().to_string_lossy().starts_with('.');
        if !hidden && e.file_type().is_ok_and(|t| t.is_dir()) {
            walk(sdk, &e.path(), depth + 1, out);
        }
    }
}

/// One `package.xml`: its `<localPackage>`.
pub fn parse_package(xml: &str) -> Option<Package> {
    let (open, inner) = element(xml, "localPackage")?;
    let schema = element(inner, "type-details")
        .and_then(|(o, _)| attr(o, "xsi:type"))
        .and_then(|t| attr(xml, &format!("xmlns:{}", t.split_once(':')?.0)))
        .and_then(|uri| {
            let (rest, v) = uri.rsplit_once('/')?;
            Some((rest.rsplit('/').next()?.to_string(), v.parse().ok()?))
        });
    Some(Package {
        path: attr(open, "path")?.to_string(),
        // The first <revision>; <min-revision> under <dependencies> is a different tag.
        version: element(inner, "revision").map_or_else(String::new, |(_, r)| revision(r)),
        display_name: element(inner, "display-name")
            .map_or_else(String::new, |(_, t)| unescape(t.trim())),
        obsolete: attr(open, "obsolete") == Some("true"),
        location: PathBuf::new(),
        schema,
    })
}

fn revision(r: &str) -> String {
    let mut v: Vec<&str> = Vec::new();
    for part in ["major", "minor", "micro"] {
        match element(r, part) {
            Some((_, n)) => v.push(n.trim()),
            None => break,
        }
    }
    let mut v = v.join(".");
    if let Some((_, rc)) = element(r, "preview") {
        v += &format!(" rc{}", rc.trim());
    }
    v
}

/// The cmdline-tools Kiln drives: `cmdline-tools/latest`, else the highest version directory.
#[derive(Clone, Debug)]
pub struct CmdlineTools {
    pub sdkmanager: PathBuf,
    pub avdmanager: PathBuf,
    /// `Pkg.Revision` from its source.properties, e.g. `19.0`.
    pub revision: String,
}

pub fn cmdline_tools(sdk: &Path) -> Option<CmdlineTools> {
    let base = sdk.join("cmdline-tools");
    let dir = if base.join("latest/bin/sdkmanager").is_file() {
        base.join("latest")
    } else {
        fs::read_dir(&base)
            .ok()?
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.join("bin/sdkmanager").is_file())
            .max_by_key(|p| version_key(&p.file_name().unwrap_or_default().to_string_lossy()))?
    };
    let props = fs::read_to_string(dir.join("source.properties")).unwrap_or_default();
    Some(CmdlineTools {
        sdkmanager: dir.join("bin/sdkmanager"),
        avdmanager: dir.join("bin/avdmanager"),
        revision: property(&props, "Pkg.Revision").unwrap_or_default(),
    })
}

fn version_key(s: &str) -> Vec<u32> {
    s.split(['.', '-'])
        .map(|x| x.parse().unwrap_or(0))
        .collect()
}

/// Spec gotcha: cmdline-tools 19.0 warns "This version only understands SDK XML versions up to
/// 3 but an SDK XML file of version 4 was encountered". Observed on cmdline-tools 19.0: a
/// platform typed by `repository2/04` triggers it, a system image typed by `sys-img2/04` does
/// not. Returns the warning to show, naming the package that needs the newer tools.
pub fn outdated(tools: &CmdlineTools, packages: &[Package]) -> Option<String> {
    // ponytail: limits from one observation of 19.0 (addon2 assumed like repository2); tools
    // after 19 are assumed to read this SDK. Extend the table when a newer tools release warns.
    let major: u32 = tools.revision.split('.').next()?.parse().ok()?;
    if major > 19 {
        return None;
    }
    let too_new = |m: &str, v: u32| match m {
        "repository2" | "addon2" => v > 3,
        "sys-img2" => v > 4,
        _ => false,
    };
    let p = packages
        .iter()
        .find(|p| p.schema.as_ref().is_some_and(|(m, v)| too_new(m, *v)))?;
    let (m, v) = p.schema.as_ref()?;
    Some(format!(
        "cmdline-tools {} is older than this SDK: {} uses SDK XML {m}/{v:02}, so sdkmanager \
         and avdmanager print warnings and may misread it. Update cmdline-tools;latest.",
        tools.revision, p.path
    ))
}

/// The Android CLI (`android`) on `path` (a PATH-style list).
pub fn android_cli(path: &OsStr) -> Option<PathBuf> {
    std::env::split_paths(path)
        .map(|d| d.join("android"))
        .find(|p| p.is_file())
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Op {
    Install,
    Uninstall,
    /// With no packages: every installed package.
    Update,
    /// Review and accept licences (sdkmanager only).
    Licenses,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Tool {
    SdkManager(PathBuf),
    /// Always run with `--no-metrics`.
    AndroidCli(PathBuf),
}

/// Which tool runs `op`. Install, update and licences go through sdkmanager, because it shows
/// each licence and waits for an answer that Kiln gives only from the user. The Android CLI
/// (1.1) has no per-licence prompt (its jar carries a `write-licenses` step instead), so it is
/// used for them only when there is no sdkmanager, and the caller must get the user's consent
/// first. Uninstall involves no licence, so it prefers the Android CLI.
pub fn tool_for(op: Op, tools: Option<&CmdlineTools>, cli: Option<&Path>) -> Option<Tool> {
    let sdkm = tools.map(|t| Tool::SdkManager(t.sdkmanager.clone()));
    let cli = cli.map(|p| Tool::AndroidCli(p.to_path_buf()));
    match op {
        Op::Uninstall => cli.or(sdkm),
        Op::Licenses => sdkm,
        Op::Install | Op::Update => sdkm.or(cli),
    }
}

/// Program and arguments for `op` on `packages` in `sdk_root`.
pub fn command_line(
    tool: &Tool,
    sdk_root: &Path,
    op: Op,
    packages: &[String],
) -> (PathBuf, Vec<String>) {
    let root = sdk_root.display();
    let pkgs = packages.iter().cloned();
    match tool {
        Tool::SdkManager(p) => {
            let mut a = vec![format!("--sdk_root={root}")];
            match op {
                Op::Install => {}
                Op::Uninstall => a.push("--uninstall".into()),
                // sdkmanager updates one package by installing its newest revision.
                Op::Update if packages.is_empty() => a.push("--update".into()),
                Op::Update => {}
                Op::Licenses => a.push("--licenses".into()),
            }
            a.extend(pkgs);
            (p.clone(), a)
        }
        Tool::AndroidCli(p) => {
            let verb = match op {
                Op::Install => "install",
                Op::Uninstall => "remove",
                Op::Update => "update",
                Op::Licenses => "licenses", // not a command of the Android CLI; tool_for never picks it
            };
            let mut a = vec![
                "--no-metrics".into(),
                format!("--sdk={root}"),
                "sdk".into(),
                verb.into(),
            ];
            a.extend(pkgs);
            (p.clone(), a)
        }
    }
}

/// What [`LicenceParser`] found in sdkmanager's output.
#[derive(Debug, PartialEq)]
pub enum Event {
    Line(String),
    /// "N of M SDK package licenses not accepted.", which sdkmanager follows with "Review
    /// licenses that have not been accepted (y/N)?": answering y only shows them.
    Review,
    /// A licence's full text: sdkmanager now waits on "Accept? (y/N): ".
    Licence {
        id: String,
        text: String,
    },
}

/// The prompts sdkmanager prints without a newline; they are dropped from the output.
const PROMPTS: [&str; 2] = [
    "Accept? (y/N): ",
    "Review licenses that have not been accepted (y/N)? ",
];

/// Splits sdkmanager's output into lines and licence prompts. Observed on cmdline-tools 19.0,
/// every prompt answered n: each licence is
///
/// ```text
/// 1/8: License android-sdk-license:
/// ---------------------------------------
/// <text>
/// ---------------------------------------
/// Accept? (y/N):
/// ```
///
/// With `--licenses` the header carries the `1/8: ` counter. During an install it has none and
/// follows a progress bar after a `\r`, and "Accept? (y/N): " is not flushed until sdkmanager
/// has read the answer. So the licence is complete, and answerable, at its closing dashes.
#[derive(Default)]
pub struct LicenceParser {
    tail: String,
    id: String,
    text: Option<Vec<String>>,
}

impl LicenceParser {
    pub fn feed(&mut self, chunk: &str) -> Vec<Event> {
        self.tail.push_str(chunk);
        let mut ev = Vec::new();
        while let Some(nl) = self.tail.find('\n') {
            let line: String = self.tail.drain(..=nl).collect();
            self.line(&line, &mut ev);
        }
        ev
    }

    /// Output left without a newline at the end.
    pub fn finish(&mut self) -> Option<String> {
        let t = std::mem::take(&mut self.tail);
        Some(visible(&t).to_string()).filter(|t| !t.is_empty())
    }

    fn line(&mut self, line: &str, ev: &mut Vec<Event>) {
        let line = visible(line.trim_end_matches(['\n', '\r']));
        let dashes = line.len() >= 10 && line.bytes().all(|b| b == b'-');
        match &mut self.text {
            Some(text) if dashes => {
                let text = text.join("\n");
                self.text = None;
                ev.push(Event::Licence {
                    id: std::mem::take(&mut self.id),
                    text,
                });
            }
            Some(text) => text.push(line.to_string()),
            None if dashes && !self.id.is_empty() => self.text = Some(Vec::new()),
            None => match licence_header(line) {
                Some(id) => self.id = id.to_string(),
                None if line.is_empty() => {}
                None => {
                    ev.push(Event::Line(line.to_string()));
                    if line.starts_with(|c: char| c.is_ascii_digit())
                        && line.contains(" SDK package licens")
                        && line.ends_with("not accepted.")
                    {
                        ev.push(Event::Review);
                    }
                }
            },
        }
    }
}

/// What a terminal would show of a line: the part after the last `\r` (progress bars redraw
/// with it), without the prompts printed ahead of it.
fn visible(line: &str) -> &str {
    let mut l = line.rsplit('\r').next().unwrap_or(line);
    while let Some(rest) = PROMPTS.iter().find_map(|p| l.strip_prefix(p)) {
        l = rest;
    }
    l
}

/// `License <id>:`, optionally after a `3/8: ` counter.
fn licence_header(line: &str) -> Option<&str> {
    let line = match line.split_once(": ") {
        Some((n, rest))
            if n.split('/')
                .all(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit())) =>
        {
            rest
        }
        _ => line,
    };
    let id = line.strip_prefix("License ")?.strip_suffix(':')?;
    (!id.is_empty() && !id.contains(char::is_whitespace)).then_some(id)
}

/// Run `cmd` (sdkmanager), passing its output to `out` line by line. Every licence goes to
/// `accept(id, text)`, and Kiln writes `y` only when it returns true; nothing is ever accepted
/// on the user's behalf. The review question gets `y`, which only shows the licences. A prompt
/// this does not recognise is not answered, so the tool waits until it is stopped.
pub fn run_with_licences(
    mut cmd: Command,
    accept: &mut dyn FnMut(&str, &str) -> bool,
    out: &mut dyn FnMut(&str),
) -> io::Result<ExitStatus> {
    let (mut r, w) = io::pipe()?;
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(w.try_clone()?)
        .stderr(w)
        .spawn()?;
    // `cmd` holds the pipe's write ends; drop them so the read sees EOF when the child exits.
    drop(cmd);
    let mut stdin = child.stdin.take().expect("piped");
    let mut parser = LicenceParser::default();
    let (mut buf, mut pending) = ([0u8; 8192], Vec::new());
    loop {
        let n = r.read(&mut buf)?;
        if n == 0 {
            break;
        }
        pending.extend_from_slice(&buf[..n]);
        // Keep a UTF-8 sequence split across reads for the next chunk.
        let cut = match std::str::from_utf8(&pending) {
            Err(e) if e.error_len().is_none() => e.valid_up_to(),
            _ => pending.len(),
        };
        let chunk = String::from_utf8_lossy(&pending[..cut]).into_owned();
        pending.drain(..cut);
        for e in parser.feed(&chunk) {
            // A write fails only when the child has gone; its exit status tells the rest.
            let _ = match e {
                Event::Line(l) => {
                    out(&l);
                    Ok(())
                }
                Event::Review => stdin.write_all(b"y\n"),
                Event::Licence { id, text } => {
                    let answer: &[u8] = if accept(&id, &text) { b"y\n" } else { b"n\n" };
                    stdin.write_all(answer)
                }
            };
        }
    }
    if let Some(t) = parser.finish() {
        out(&t);
    }
    drop(stdin);
    child.wait()
}

// ---- v2: install a package zip that is already on disk (C7) ----

/// `build-tools;36.0.0` → `build-tools/36.0.0`, refusing anything that could leave the SDK.
pub fn install_dir(path: &str) -> anyhow::Result<PathBuf> {
    let ok = |s: &str| {
        !s.is_empty()
            && s != "."
            && s != ".."
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    };
    if !path.split(';').all(ok) {
        bail!("`{path}` is not an SDK package path");
    }
    Ok(path.split(';').collect())
}

/// Install `zip` as package `path` into `sdk`, the way sdkmanager lays it out: the archive's
/// single top directory becomes `<sdk>/<path with ; as />`, and `package.xml` is written from the
/// matching `<remotePackage>` of `repo_xml` (a repository manifest such as repository2-3.xml).
/// The entry is the one with this path whose archive checksum equals the zip's, which also
/// proves the zip is the archive the manifest describes. A licence not yet accepted in
/// `<sdk>/licenses/<id>` goes to `accept(id, text)` first; on yes its hash is recorded there,
/// as sdkmanager does, and on no nothing is written.
///
/// Downloading is out of scope: there are no network installs here.
pub fn install_zip(
    sdk: &Path,
    zip: &Path,
    repo_xml: &str,
    path: &str,
    accept: &mut dyn FnMut(&str, &str) -> bool,
) -> anyhow::Result<PathBuf> {
    let dest = sdk.join(install_dir(path)?);
    if dest.exists() {
        bail!("{} already exists; uninstall {path} first", dest.display());
    }
    let sums = [shasum("1", zip)?, shasum("256", zip)?];
    let mut from = 0;
    let (open, inner) = loop {
        let Some((_, open, inner, end)) = element_at(repo_xml, "remotePackage", from) else {
            bail!("no <remotePackage path=\"{path}\"> in the manifest has this zip's checksum");
        };
        from = end;
        let matches = |inner: &str| {
            let mut f = 0;
            std::iter::from_fn(|| {
                let (_, _, sum, end) = element_at(inner, "checksum", f)?;
                f = end;
                Some(sum.trim().to_ascii_lowercase())
            })
            .any(|s| sums.contains(&s))
        };
        if attr(open, "path") == Some(path) && matches(inner) {
            break (open, inner);
        }
    };

    let licence = element(inner, "uses-license")
        .and_then(|(o, _)| attr(o, "ref"))
        .map(|id| {
            licence_element(repo_xml, id)
                .with_context(|| format!("the manifest has no licence {id}"))
        })
        .transpose()?;
    if let Some((id, raw)) = licence {
        let text = licence_text(raw);
        let hash = sha1_text(&text)?;
        let file = sdk.join("licenses").join(id);
        let known = fs::read_to_string(&file).unwrap_or_default();
        if !known.lines().any(|l| l.trim() == hash) {
            if !accept(id, &text) {
                bail!("licence {id} declined; nothing installed");
            }
            fs::create_dir_all(sdk.join("licenses"))?;
            let mut f = fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&file)?;
            write!(f, "\n{hash}")?;
        }
    }

    let tmp = sdk
        .join(".temp")
        .join(format!("kiln-unzip-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp)?;
    let result = (|| {
        // unzip keeps exec bits and symlinks, and drops `../` components from entry names.
        let o = Command::new("/usr/bin/unzip")
            .arg("-q")
            .arg(zip)
            .arg("-d")
            .arg(&tmp)
            .output()?;
        if !o.status.success() {
            bail!(
                "unzip failed: {}",
                String::from_utf8_lossy(&o.stderr).trim()
            );
        }
        let entries: Vec<_> = fs::read_dir(&tmp)?.flatten().collect();
        let top = match entries.as_slice() {
            [e] if e.file_type()?.is_dir() => e.path(),
            _ => tmp.clone(),
        };
        fs::create_dir_all(dest.parent().context("package path")?)?;
        fs::rename(&top, &dest)?;
        fs::write(
            dest.join("package.xml"),
            local_package_xml(repo_xml, open, inner, licence)?,
        )?;
        Ok(())
    })();
    let _ = fs::remove_dir_all(&tmp);
    result.map(|()| dest)
}

/// A local `package.xml` from a `<remotePackage>`: the same element renamed `localPackage`,
/// without `<channelRef>` and `<archives>`, under a `repository` root that declares the
/// manifest's namespaces, with the licence text the package refers to.
fn local_package_xml(
    repo_xml: &str,
    open: &str,
    inner: &str,
    licence: Option<(&str, &str)>,
) -> anyhow::Result<String> {
    let root = root_open(repo_xml).context("the manifest has no root element")?;
    // A default namespace would pull the unprefixed children into it; skip it.
    let decls: Vec<&str> = root
        .split_whitespace()
        .filter(|a| a.starts_with("xmlns:"))
        .collect();
    let mut body = inner.to_string();
    for tag in ["archives", "channelRef"] {
        while let Some((start, _, _, end)) = element_at(&body, tag, 0) {
            body.replace_range(start..end, "");
        }
    }
    let path = attr(open, "path").context("remotePackage without a path")?;
    let obsolete = attr(open, "obsolete").unwrap_or("false");
    let licence = licence.map_or_else(String::new, |(id, raw)| {
        let text = licence_text(raw)
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;");
        format!("\n    <license id=\"{id}\" type=\"text\">{text}</license>")
    });
    Ok(format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n\
         <kiln:repository xmlns:kiln=\"http://schemas.android.com/repository/android/common/02\" {}>{licence}\n    \
         <localPackage path=\"{path}\" obsolete=\"{obsolete}\">{}</localPackage>\n</kiln:repository>\n",
        decls.join(" "),
        body.trim_end()
    ))
}

/// `(id, raw text)` of `<license id="…">` in a manifest.
fn licence_element<'a>(xml: &'a str, id: &str) -> Option<(&'a str, &'a str)> {
    let mut from = 0;
    loop {
        let (_, open, text, end) = element_at(xml, "license", from)?;
        if let Some(found) = attr(open, "id").filter(|i| *i == id) {
            return Some((found, text));
        }
        from = end;
    }
}

/// Lower-case hex digest of a file with `/usr/bin/shasum -a <algo>`.
fn shasum(algo: &str, file: &Path) -> anyhow::Result<String> {
    let o = Command::new("/usr/bin/shasum")
        .args(["-a", algo])
        .arg(file)
        .output()?;
    if !o.status.success() {
        bail!(
            "shasum {}: {}",
            file.display(),
            String::from_utf8_lossy(&o.stderr).trim()
        );
    }
    let s = String::from_utf8_lossy(&o.stdout);
    Ok(s.split_whitespace()
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase())
}

/// A licence as sdklib reads it, the text it hashes and writes to package.xml: entities
/// decoded, then `TrimStringAdapter.unmarshal` from AOSP `platform/tools/base` (Apache-2.0,
/// `repository/src/main/java/com/android/repository/impl/meta/TrimStringAdapter.java`):
/// `replaceAll("(?<=\\s)[ \\t]*", "")`, `replaceAll("(?<!\\n)\\n(?!\\n)", " ")`,
/// `replaceAll(" +", " ")`, `trim()`. That is: drop spaces and tabs that follow whitespace, turn
/// a lone newline into a space, collapse runs of spaces, trim. `License.getLicenseHash` hashes
/// it as SHA-1 of its UTF-8 bytes. Test `licence_hashes_match_the_real_sdk` checks the result
/// against the hashes an SDK's `licenses/` folder already holds.
pub fn licence_text(raw: &str) -> String {
    let t = unescape(raw);
    // Java's \s.
    let ws = |c: char| matches!(c, ' ' | '\t' | '\n' | '\x0B' | '\x0C' | '\r');
    let mut a: Vec<char> = Vec::with_capacity(t.len());
    let mut prev = None;
    for c in t.chars() {
        if !(matches!(c, ' ' | '\t') && prev.is_some_and(ws)) {
            a.push(c);
        }
        prev = Some(c);
    }
    let mut out = String::with_capacity(a.len());
    for (i, &c) in a.iter().enumerate() {
        let lone = c == '\n' && (i == 0 || a[i - 1] != '\n') && a.get(i + 1) != Some(&'\n');
        let c = if lone { ' ' } else { c };
        if !(c == ' ' && out.ends_with(' ')) {
            out.push(c);
        }
    }
    out.trim_matches(|c: char| c <= ' ').to_string()
}

/// The licence hash sdkmanager records in `licenses/<id>`: SHA-1 of [`licence_text`].
pub fn sha1_text(text: &str) -> anyhow::Result<String> {
    let mut child = Command::new("/usr/bin/shasum")
        .args(["-a", "1"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .expect("piped")
        .write_all(text.as_bytes())?;
    let o = child.wait_with_output()?;
    Ok(String::from_utf8_lossy(&o.stdout)
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .to_string())
}

// ---- a minimal reader for the SDK's own XML files (no validation, no nesting of a tag in itself) ----

/// `(open-tag attributes, inner text)` of the first `<tag …>…</tag>` or `<tag …/>`.
fn element<'a>(xml: &'a str, tag: &str) -> Option<(&'a str, &'a str)> {
    element_at(xml, tag, 0).map(|(_, o, i, _)| (o, i))
}

/// Like [`element`], from byte `from`, also returning the element's start and end offsets.
fn element_at<'a>(
    xml: &'a str,
    tag: &str,
    from: usize,
) -> Option<(usize, &'a str, &'a str, usize)> {
    let open_pat = format!("<{tag}");
    let mut from = from;
    loop {
        let start = from + xml.get(from..)?.find(&open_pat)?;
        let after = start + open_pat.len();
        if !xml[after..].starts_with(|c: char| c.is_whitespace() || c == '>' || c == '/') {
            from = after;
            continue;
        }
        let gt = after + xml[after..].find('>')?;
        let open = &xml[after..gt];
        if let Some(open) = open.strip_suffix('/') {
            return Some((start, open, "", gt + 1));
        }
        let close = format!("</{tag}>");
        let end = gt + 1 + xml[gt + 1..].find(&close)?;
        return Some((start, open, &xml[gt + 1..end], end + close.len()));
    }
}

/// The value of attribute `name` in an open tag (or anywhere in `s`), raw.
fn attr<'a>(s: &'a str, name: &str) -> Option<&'a str> {
    let pat = format!("{name}=\"");
    let mut from = 0;
    while let Some(i) = s[from..].find(&pat) {
        let at = from + i;
        if at == 0 || s[..at].ends_with(char::is_whitespace) {
            let v = &s[at + pat.len()..];
            return v.find('"').map(|e| &v[..e]);
        }
        from = at + 1;
    }
    None
}

/// The root element's open tag, past the prolog and comments.
fn root_open(xml: &str) -> Option<&str> {
    let mut i = 0;
    loop {
        i += xml[i..].find('<')?;
        let rest = &xml[i..];
        if rest.starts_with("<!--") {
            i += rest.find("-->")? + 3;
        } else if rest.starts_with("<?") || rest.starts_with("<!") {
            i += rest.find('>')? + 1;
        } else {
            return Some(&rest[1..rest.find('>')?]);
        }
    }
}

/// Decode the five XML entities and numeric references.
pub(crate) fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        let decoded = rest.find(';').and_then(|semi| {
            let c = match &rest[1..semi] {
                "lt" => '<',
                "gt" => '>',
                "amp" => '&',
                "quot" => '"',
                "apos" => '\'',
                e => {
                    let n = match e.strip_prefix("#x") {
                        Some(h) => u32::from_str_radix(h, 16).ok(),
                        None => e.strip_prefix('#')?.parse().ok(),
                    };
                    char::from_u32(n?)?
                }
            };
            Some((c, semi + 1))
        });
        match decoded {
            Some((c, len)) => {
                out.push(c);
                rest = &rest[len..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEADER: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<ns2:repository xmlns:ns2="http://schemas.android.com/repository/android/common/02" xmlns:ns5="http://schemas.android.com/repository/android/generic/02" xmlns:ns6="http://schemas.android.com/sdk/android/repo/repository2/04" xmlns:ns12="http://schemas.android.com/sdk/android/repo/sys-img2/04">"#;

    fn pkg_xml(path: &str, ty: &str, revision: &str, name: &str) -> String {
        format!(
            "{HEADER}<license id=\"l\" type=\"text\">a &lt;b&gt; &amp; c</license>\
             <localPackage path=\"{path}\" obsolete=\"false\">\
             <type-details xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\" xsi:type=\"{ty}\"/>\
             <revision>{revision}</revision><display-name>{name}</display-name>\
             <dependencies><dependency path=\"emulator\"><min-revision><major>29</major></min-revision></dependency></dependencies>\
             </localPackage></ns2:repository>"
        )
    }

    fn tempdir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("kiln-sdk-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn parses_package_xml() {
        let x = pkg_xml(
            "build-tools;36.0.0",
            "ns5:genericDetailsType",
            "<major>36</major><minor>0</minor><micro>0</micro>",
            "Build-Tools &amp; more",
        );
        let p = parse_package(&x).unwrap();
        assert_eq!(p.path, "build-tools;36.0.0");
        assert_eq!(p.version, "36.0.0");
        assert_eq!(p.display_name, "Build-Tools & more");
        assert!(!p.obsolete);
        assert_eq!(p.schema, Some(("generic".into(), 2)));
        let x = pkg_xml(
            "platforms;android-36.1",
            "ns6:platformDetailsType",
            "<major>1</major>",
            "P",
        );
        let p = parse_package(&x).unwrap();
        assert_eq!(
            (p.version.as_str(), p.schema),
            ("1", Some(("repository2".into(), 4)))
        );
        let x = pkg_xml(
            "x",
            "ns5:g",
            "<major>35</major><minor>0</minor><micro>0</micro><preview>4</preview>",
            "X",
        );
        assert_eq!(parse_package(&x).unwrap().version, "35.0.0 rc4");
    }

    #[test]
    fn lists_a_tree_and_flags_outdated_tools() {
        let sdk = tempdir("list");
        let put = |dir: &str, xml: String| {
            fs::create_dir_all(sdk.join(dir)).unwrap();
            fs::write(sdk.join(dir).join("package.xml"), xml).unwrap();
        };
        put(
            "build-tools/36.0.0",
            pkg_xml("build-tools;36.0.0", "ns5:g", "<major>36</major>", "BT"),
        );
        put(
            "system-images/android-35/default/arm64-v8a",
            pkg_xml(
                "system-images;android-35;default;arm64-v8a",
                "ns12:sysImgDetailsType",
                "<major>2</major>",
                "SI",
            ),
        );
        put(
            "cmdline-tools/latest",
            pkg_xml(
                "cmdline-tools;latest",
                "ns5:g",
                "<major>19</major><minor>0</minor>",
                "CT",
            ),
        );
        // Inside a package: never read.
        put(
            "build-tools/36.0.0/nested",
            pkg_xml("nested", "ns5:g", "<major>1</major>", "N"),
        );
        put(
            ".temp/half",
            pkg_xml("half", "ns5:g", "<major>1</major>", "H"),
        );
        let pkgs = installed(&sdk);
        let paths: Vec<&str> = pkgs.iter().map(|p| p.path.as_str()).collect();
        assert_eq!(
            paths,
            [
                "build-tools;36.0.0",
                "cmdline-tools;latest",
                "system-images;android-35;default;arm64-v8a"
            ]
        );
        assert_eq!(
            pkgs[2].location,
            Path::new("system-images/android-35/default/arm64-v8a")
        );

        fs::create_dir_all(sdk.join("cmdline-tools/latest/bin")).unwrap();
        fs::write(sdk.join("cmdline-tools/latest/bin/sdkmanager"), "").unwrap();
        fs::write(
            sdk.join("cmdline-tools/latest/source.properties"),
            "Pkg.Revision=19.0\n",
        )
        .unwrap();
        let tools = cmdline_tools(&sdk).unwrap();
        assert_eq!(tools.revision, "19.0");
        // A sys-img2/04 image alone: 19.0 reads it without a warning (observed).
        assert_eq!(outdated(&tools, &pkgs), None);
        put(
            "platforms/android-36.1",
            pkg_xml(
                "platforms;android-36.1",
                "ns6:platformDetailsType",
                "<major>1</major>",
                "P",
            ),
        );
        let pkgs = installed(&sdk);
        assert!(
            outdated(&tools, &pkgs)
                .unwrap()
                .contains("platforms;android-36.1 uses SDK XML repository2/04")
        );
        let newer = CmdlineTools {
            revision: "20.0".into(),
            ..tools
        };
        assert_eq!(outdated(&newer, &pkgs), None);
        fs::remove_dir_all(&sdk).unwrap();
    }

    #[test]
    fn command_lines() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let sdkm = Tool::SdkManager("/s/sdkmanager".into());
        let root = Path::new("/tmp/sdk");
        let p = s(&["platforms;android-35"]);
        assert_eq!(
            command_line(&sdkm, root, Op::Install, &p).1,
            s(&["--sdk_root=/tmp/sdk", "platforms;android-35"])
        );
        assert_eq!(
            command_line(&sdkm, root, Op::Uninstall, &p).1,
            s(&["--sdk_root=/tmp/sdk", "--uninstall", "platforms;android-35"])
        );
        assert_eq!(
            command_line(&sdkm, root, Op::Update, &[]).1,
            s(&["--sdk_root=/tmp/sdk", "--update"])
        );
        assert_eq!(
            command_line(&sdkm, root, Op::Licenses, &[]).1,
            s(&["--sdk_root=/tmp/sdk", "--licenses"])
        );
        let cli = Tool::AndroidCli("/b/android".into());
        assert_eq!(
            command_line(&cli, root, Op::Uninstall, &p).1,
            s(&[
                "--no-metrics",
                "--sdk=/tmp/sdk",
                "sdk",
                "remove",
                "platforms;android-35"
            ])
        );
        let tools = CmdlineTools {
            sdkmanager: "/s/sdkmanager".into(),
            avdmanager: "/s/avdmanager".into(),
            revision: "19.0".into(),
        };
        let c = Path::new("/b/android");
        assert_eq!(
            tool_for(Op::Install, Some(&tools), Some(c)),
            Some(sdkm.clone())
        );
        assert_eq!(
            tool_for(Op::Uninstall, Some(&tools), Some(c)),
            Some(cli.clone())
        );
        assert_eq!(tool_for(Op::Install, None, Some(c)), Some(cli));
        assert_eq!(tool_for(Op::Licenses, None, Some(c)), None);
    }

    #[test]
    fn licence_parser_handles_both_framings() {
        // `--licenses` framing, then install framing: header after a progress bar's \r, and no
        // "Accept?" until the answer has been read.
        let out = "2 of 2 SDK package licenses not accepted.\nReview licenses that have not been accepted (y/N)? \
                   \n1/2: License lic-a:\n---------------------------------------\nText A\n\nline 3\n\
                   ---------------------------------------\nAccept? (y/N): \n[==   ] 10% Computing updates...  \rLicense lic-b:\n\
                   ---------------------------------------\nB\n---------------------------------------\n";
        // One byte at a time: nothing may depend on how reads split the output.
        let mut p = LicenceParser::default();
        let mut ev: Vec<Event> = out.chars().flat_map(|c| p.feed(&c.to_string())).collect();
        ev.extend(p.feed("Accept? (y/N): done\n"));
        assert_eq!(
            ev,
            [
                Event::Line("2 of 2 SDK package licenses not accepted.".into()),
                Event::Review,
                Event::Licence {
                    id: "lic-a".into(),
                    text: "Text A\n\nline 3".into()
                },
                Event::Licence {
                    id: "lic-b".into(),
                    text: "B".into()
                },
                Event::Line("done".into()),
            ]
        );
        assert_eq!(p.feed("Accept? (y/N): "), []);
        assert_eq!(p.finish(), None);
        assert_eq!(licence_header("License Agreement text:"), None);
    }

    /// A fake sdkmanager that prints the observed framings with `printf` (no newline after the
    /// prompts; the install prompt only after its read) and records each answer it reads.
    #[test]
    fn licence_driver_answers_only_what_the_callback_accepts() {
        let dir = tempdir("lic");
        let script = dir.join("fake-sdkmanager");
        let answers = dir.join("answers");
        fs::write(
            &script,
            r#"#!/bin/sh
dashes=---------------------------------------
printf '2 of 2 SDK package licenses not accepted.\nReview licenses that have not been accepted (y/N)? '
read a; echo "review=$a" >> "$1"
printf '\n1/2: License lic-a:\n%s\nText A\n%s\nAccept? (y/N): ' $dashes $dashes
read a; echo "lic-a=$a" >> "$1"
# Install framing: progress bar, \r, header; the prompt is printed only after the read.
printf '\n[==  ] 10%% Computing updates...  \rLicense lic-b:\n%s\nText B\n%s\n' $dashes $dashes
read a; printf 'Accept? (y/N): '; echo "lic-b=$a" >> "$1"
echo "1 license not accepted" >&2
"#,
        )
        .unwrap();
        let mut cmd = Command::new("/bin/sh");
        cmd.arg(&script).arg(&answers);
        let mut seen = Vec::new();
        let mut lines = Vec::new();
        let status = run_with_licences(
            cmd,
            &mut |id, text| {
                seen.push((id.to_string(), text.to_string()));
                id == "lic-a"
            },
            &mut |l| lines.push(l.to_string()),
        )
        .unwrap();
        assert!(status.success());
        assert_eq!(
            seen,
            [
                ("lic-a".into(), "Text A".into()),
                ("lic-b".into(), "Text B".into())
            ]
        );
        assert_eq!(
            fs::read_to_string(&answers).unwrap(),
            "review=y\nlic-a=y\nlic-b=n\n"
        );
        assert!(
            lines.iter().any(|l| l == "1 license not accepted"),
            "{lines:?}"
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn install_dir_rejects_escapes() {
        assert_eq!(
            install_dir("system-images;android-35;default;arm64-v8a").unwrap(),
            Path::new("system-images/android-35/default/arm64-v8a")
        );
        for bad in ["..;x", "a;;b", "a/b", "", "a;.", "a b"] {
            assert!(install_dir(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn normalises_licences_like_sdklib() {
        // Expected values from sdklib's own regexes, run in another engine.
        assert_eq!(
            licence_text("\n  a\n(b)  c &amp;\n\nd\n \n\ne\n"),
            "a (b) c &\n\nd\n\n\ne"
        );
        assert_eq!(licence_text("x \t y\n\n\nz \n w"), "x y\n\n\nz w");
    }

    /// Read-only evidence check against a real SDK: every licence text in an installed
    /// package.xml whose id has a `licenses/<id>` file must hash to one of its lines.
    /// `cargo test -p kiln-android licence_hashes_match_the_real_sdk -- --ignored --nocapture`
    #[test]
    #[ignore = "reads the SDK at $ANDROID_HOME or ~/Library/Android/sdk"]
    fn licence_hashes_match_the_real_sdk() {
        let sdk = std::env::var_os("ANDROID_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| crate::home().join("Library/Android/sdk"));
        let (mut matched, mut missed) = (std::collections::BTreeSet::new(), Vec::new());
        for p in installed(&sdk) {
            let Ok(xml) = fs::read_to_string(sdk.join(&p.location).join("package.xml")) else { continue };
            let mut from = 0;
            while let Some((_, open, raw, end)) = element_at(&xml, "license", from) {
                from = end;
                let Some(id) = attr(open, "id") else { continue };
                let Ok(recorded) = fs::read_to_string(sdk.join("licenses").join(id)) else { continue };
                let hash = sha1_text(&licence_text(raw)).unwrap();
                if recorded.lines().any(|l| l.trim() == hash) {
                    matched.insert(id.to_string());
                } else {
                    missed.push(format!("{} ({id})", p.path));
                }
            }
        }
        println!("licences matched: {matched:?}");
        assert!(missed.is_empty(), "hash not in licenses/: {missed:?}");
        assert!(!matched.is_empty(), "no accepted licence found in {}", sdk.display());
    }

    #[test]
    fn unescapes_entities() {
        assert_eq!(
            unescape("a &lt;b&gt; &amp;&quot;&apos; &#8217;&#x41; &bogus; &"),
            "a <b> &\"' \u{2019}A &bogus; &"
        );
    }

    /// Install a synthetic package from a zip into a temp SDK, then list it.
    #[test]
    fn installs_a_zip_and_lists_it() {
        let dir = tempdir("zip");
        let sdk = dir.join("sdk");
        fs::create_dir_all(dir.join("src/tool-dir/bin")).unwrap();
        fs::write(dir.join("src/tool-dir/bin/tool"), "#!/bin/sh\n").unwrap();
        let st = Command::new("/usr/bin/zip")
            .current_dir(dir.join("src"))
            .args(["-q", "-r", "../pkg.zip", "tool-dir"])
            .status()
            .unwrap();
        assert!(st.success());
        let zip = dir.join("pkg.zip");
        let sum = shasum("1", &zip).unwrap();
        let repo = |sum: &str| {
            format!(
                r#"<?xml version='1.0' encoding='utf-8'?>
<!-- a <comment> first -->
<sdk:sdk-repository xmlns:sdk="http://schemas.android.com/sdk/android/repo/repository2/03" xmlns:common="http://schemas.android.com/repository/android/common/02" xmlns:generic="http://schemas.android.com/repository/android/generic/02" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance">
  <license id="test-license" type="text">Say
    &quot;yes&quot; &lt;now&gt;
  </license>
  <channel id="channel-0">stable</channel>
  <remotePackage path="test-tools;1.0">
    <type-details xsi:type="generic:genericDetailsType"/>
    <revision><major>1</major><minor>0</minor></revision>
    <display-name>Older</display-name>
    <uses-license ref="test-license"/>
    <channelRef ref="channel-0"/>
    <archives><archive><complete><size>1</size><checksum type="sha1">0000</checksum><url>x.zip</url></complete></archive></archives>
  </remotePackage>
  <remotePackage path="test-tools;1.0">
    <type-details xsi:type="generic:genericDetailsType"/>
    <revision><major>1</major><minor>0</minor><micro>2</micro></revision>
    <display-name>Test Tools</display-name>
    <uses-license ref="test-license"/>
    <channelRef ref="channel-0"/>
    <archives><archive><complete><size>1</size><checksum type="sha1">{sum}</checksum><url>pkg.zip</url></complete></archive></archives>
  </remotePackage>
</sdk:sdk-repository>"#
            )
        };
        // Declined: nothing written.
        let e =
            install_zip(&sdk, &zip, &repo(&sum), "test-tools;1.0", &mut |_, _| false).unwrap_err();
        assert!(e.to_string().contains("declined"), "{e}");
        assert!(!sdk.join("test-tools").exists() && !sdk.join("licenses").exists());
        // A checksum mismatch never installs.
        assert!(
            install_zip(&sdk, &zip, &repo("ffff"), "test-tools;1.0", &mut |_, _| {
                true
            })
            .is_err()
        );

        let mut asked = Vec::new();
        let dest = install_zip(
            &sdk,
            &zip,
            &repo(&sum),
            "test-tools;1.0",
            &mut |id, text| {
                asked.push(format!("{id}: {text}"));
                true
            },
        )
        .unwrap();
        assert_eq!(asked, ["test-license: Say \"yes\" <now>"]);
        assert!(dest.join("bin/tool").is_file());
        let pkgs = installed(&sdk);
        assert_eq!(pkgs.len(), 1);
        assert_eq!(
            (
                pkgs[0].path.as_str(),
                pkgs[0].version.as_str(),
                pkgs[0].display_name.as_str()
            ),
            ("test-tools;1.0", "1.0.2", "Test Tools")
        );
        let xml = fs::read_to_string(dest.join("package.xml")).unwrap();
        assert!(xml.contains(">Say \"yes\" &lt;now&gt;</license>"), "{xml}");
        assert!(
            !xml.contains("archives") && !xml.contains("channelRef"),
            "{xml}"
        );
        let hash = sha1_text("Say \"yes\" <now>").unwrap();
        assert_eq!(
            fs::read_to_string(sdk.join("licenses/test-license")).unwrap(),
            format!("\n{hash}")
        );
        assert!(!sdk.join(".temp").read_dir().unwrap().any(|_| true));

        // Already installed: refused. A licence already accepted is not asked again.
        assert!(install_zip(&sdk, &zip, &repo(&sum), "test-tools;1.0", &mut |_, _| true).is_err());
        fs::remove_dir_all(&dest).unwrap();
        install_zip(&sdk, &zip, &repo(&sum), "test-tools;1.0", &mut |_, _| {
            panic!("asked twice")
        })
        .unwrap();
        fs::remove_dir_all(&dir).unwrap();
    }
}
