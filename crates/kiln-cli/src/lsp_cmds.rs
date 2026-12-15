//! `rusty lsp …`: language-server status, installs (dry run unless --yes), a fake-server check
//! of the whole client lifecycle, and a latency bench against a real server.

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use kiln_android::env;
use kiln_lsp::servers::{self, Server, Status};
use kiln_lsp::{Change, Client, Event, Pos, ServerSpec, download, fake};
use kiln_proc::Supervisor;

use crate::{USAGE, take_flag, take_opt};

#[derive(Debug, PartialEq)]
enum Cmd {
    Status,
    CheckFake,
    Install { name: String, yes: bool },
    Bench { server: String, file: PathBuf, at: Option<(u32, usize)>, heap: Option<u32>, shrink: bool },
    FakeServer(Vec<String>),
}

/// Handles `lsp …`; None for every other command.
pub fn dispatch(raw: &[String]) -> Option<ExitCode> {
    let first = raw.iter().enumerate().find(|(i, a)| !a.starts_with('-') && (*i == 0 || raw[i - 1] != "--project"))?.1;
    if first != "lsp" || raw.iter().any(|a| a == "-h" || a == "--help") {
        return None;
    }
    let mut a = raw.to_vec();
    let project = match take_opt(&mut a, "--project") {
        Ok(p) => p.map(PathBuf::from),
        Err(e) => return Some(usage(&e)),
    };
    let cmd = match parse(a) {
        Ok(c) => c,
        Err(e) => return Some(usage(&e)),
    };
    if let Cmd::FakeServer(args) = cmd {
        return Some(ExitCode::from(fake::main(args.into_iter()).clamp(0, 255) as u8));
    }
    let root = match project.map_or_else(std::env::current_dir, std::path::absolute) {
        Ok(r) => r.canonicalize().unwrap_or(r),
        Err(e) => return Some(usage(&format!("project path: {e}"))),
    };
    Some(match run(cmd, &root) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(e) => {
            eprintln!("rusty: {e:#}");
            ExitCode::FAILURE
        }
    })
}

fn usage(e: &str) -> ExitCode {
    eprintln!("rusty: {e}\n{USAGE}");
    ExitCode::from(2)
}

fn parse(mut a: Vec<String>) -> Result<Cmd, String> {
    a.retain(|x| x != "lsp");
    if a.first().is_some_and(|c| c == "fake-server") {
        return Ok(Cmd::FakeServer(a.split_off(1)));
    }
    let yes = take_flag(&mut a, "--yes");
    let is_fake = take_flag(&mut a, "--fake");
    let shrink = take_flag(&mut a, "--shrink-heap");
    let at = match take_opt(&mut a, "--at")? {
        None => None,
        Some(s) => {
            let parsed = s.split_once(':').and_then(|(l, c)| Some((l.parse().ok()?, c.parse().ok()?)));
            match parsed {
                Some((l, c)) if l >= 1 && c >= 1 => Some((l, c)),
                _ => return Err(format!("--at wants LINE:COL (1-based), got `{s}`")),
            }
        }
    };
    let heap = match take_opt(&mut a, "--heap")? {
        None => None,
        Some(s) => Some(s.parse::<u32>().map_err(|_| format!("--heap wants megabytes (0: the server's own default), got `{s}`"))?),
    };
    if let Some(opt) = a.iter().find(|x| x.starts_with('-')) {
        return Err(format!("unknown option {opt}"));
    }
    let pos: Vec<&str> = a.iter().map(String::as_str).collect();
    let cmd = match pos.as_slice() {
        ["status"] => Cmd::Status,
        ["check"] if is_fake => Cmd::CheckFake,
        ["check"] => return Err("only `lsp check --fake` exists so far".into()),
        ["install", name] => Cmd::Install { name: name.to_string(), yes },
        ["bench", server, file] => Cmd::Bench { server: server.to_string(), file: file.into(), at, heap, shrink },
        _ => return Err(format!("unknown command `lsp {}`", pos.join(" "))),
    };
    if yes && !matches!(cmd, Cmd::Install { .. }) {
        return Err("--yes only applies to `lsp install`".into());
    }
    if (at.is_some() || heap.is_some() || shrink) && !matches!(cmd, Cmd::Bench { .. }) {
        return Err("--at, --heap and --shrink-heap only apply to `lsp bench`".into());
    }
    Ok(cmd)
}

/// ponytail: a ledger of its own, because Kiln binaries built before Kind::LanguageServer set a
/// shared ledger holding one aside as corrupt. Switch to Supervisor::default_ledger_path() once
/// every binary has been rebuilt.
fn lsp_ledger() -> PathBuf {
    std::env::temp_dir().join("kiln-lsp/ledger.json")
}

fn run(cmd: Cmd, root: &Path) -> anyhow::Result<bool> {
    match cmd {
        Cmd::Status => status(root),
        Cmd::CheckFake => check_fake(),
        Cmd::Install { name, yes } => install(&name, yes),
        Cmd::Bench { server, file, at, heap, shrink } => bench(&server, &file, at, heap, shrink, root),
        Cmd::FakeServer(_) => unreachable!("handled in dispatch"),
    }
}

fn mb(bytes: u64) -> String {
    format!("{:.0} MB", bytes as f64 / 1e6)
}

fn project_jdk(root: &Path) -> Option<(PathBuf, u32)> {
    env::detect(root).ok().map(|e| (e.java_home, e.java_version))
}

fn status(root: &Path) -> anyhow::Result<bool> {
    let dir = servers::servers_dir();
    let jdk = env::detect(root);
    match &jdk {
        Ok(e) => println!("project JDK  {}  {}  ({})", e.java_version, e.java_home.display(), e.java_source),
        Err(e) => println!("project JDK  none ({e})"),
    }
    match servers::jdk25(&dir) {
        Some(h) => println!("server JDK   25  {}", h.display()),
        None => println!("server JDK   none: no JDK 25 (java_home -v 25, or {})", dir.display()),
    }
    let project = jdk.as_ref().ok().map(|e| (e.java_home.as_path(), e.java_version));
    for s in Server::ALL {
        let line = match servers::status(s, &dir, project) {
            Status::Installed { path, version } => format!("installed {version}  {}", path.display()),
            Status::NeedsDownload { what, size_hint } => format!(
                "needs download: {what} ({}); `rusty lsp install <name>`",
                size_hint.map_or("size not published".into(), |b| format!("~{}", mb(b)))
            ),
            Status::NoJdk { need } => format!("needs a project JDK {need}"),
        };
        println!("{:<11}  {line}", s.name());
    }
    Ok(true)
}

fn install(name: &str, yes: bool) -> anyhow::Result<bool> {
    let a = match name {
        "jdk" | "jdk25" => &servers::JDK25,
        n => Server::from_name(n).with_context(|| format!("unknown server `{n}` (jdtls, kotlin-lsp, jdk)"))?.artifact(),
    };
    let dir = servers::servers_dir();
    println!("{}", a.dir_name());
    println!("  url     {}", a.url);
    println!("  sha256  {}", a.sha256);
    println!("  from    {}", a.sha256_source);
    println!("  size    {}", a.size.map_or("not published".into(), mb));
    println!("  into    {}", dir.join(a.dir_name()).display());
    if !yes {
        println!("dry run: add --yes to download");
        return Ok(true);
    }
    let t = Instant::now();
    let path = download::install(a, &dir, true)?;
    println!("installed in {:.1} s: {}", t.elapsed().as_secs_f64(), path.display());
    Ok(true)
}

/// The next event `f` accepts within `timeout`.
fn wait_for<T>(rx: &Receiver<Event>, timeout: Duration, mut f: impl FnMut(&Event) -> Option<T>) -> anyhow::Result<T> {
    let deadline = Instant::now() + timeout;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let e = rx.recv_timeout(left).map_err(|_| anyhow::anyhow!("no such event within {} s", timeout.as_secs()))?;
        if e == Event::Exited {
            bail!("the server exited");
        }
        if let Some(t) = f(&e) {
            return Ok(t);
        }
    }
}

fn ms(t: Instant) -> String {
    format!("{:.1} ms", t.elapsed().as_secs_f64() * 1000.0)
}

/// The fake server through start, sync, every request kind, a timeout, and shutdown.
fn check_fake() -> anyhow::Result<bool> {
    let dir = std::env::temp_dir().join(format!("kiln-lsp-check-{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    let script = dir.join("script.json");
    std::fs::write(&script, fake::demo_script().to_string())?;
    let spec = ServerSpec {
        name: "fake".into(),
        program: std::env::current_exe()?,
        args: vec!["lsp".into(), "fake-server".into(), script.to_string_lossy().into_owned()],
        ..Default::default()
    };
    let sup = Arc::new(Supervisor::open(lsp_ledger())?);
    let r = (|| {
        let t = Instant::now();
        let mut c = Client::start(spec, &dir, sup.clone())?;
        let pid = c.pid();
        println!("initialize      {}  pid {pid}", ms(t));
        let rx = c.take_events().context("events")?;
        let uri = "file:///fake/Main.kt";
        let t = Instant::now();
        c.did_open(uri, "kotlin", 1, "val greet = 1\n");
        let n = wait_for(&rx, Duration::from_secs(5), |e| match e {
            Event::Diagnostics { diagnostics, .. } => Some(diagnostics.len()),
            _ => None,
        })?;
        println!("diagnostics     {}  {n} item(s)", ms(t));
        c.did_change(uri, 2, &[Change::new(Pos { line: 0, character: 4 }, Pos { line: 0, character: 9 }, "hello")]);
        let pos = Pos { line: 0, character: 5 };
        let timeout = Duration::from_secs(5);
        // The script answers hover only after completion: replies arrive out of order.
        let t = Instant::now();
        let params = serde_json::json!({"textDocument": {"uri": uri}, "position": {"line": 0, "character": 5}});
        let hover = c.request("textDocument/hover", params.clone());
        let completion = c.request("textDocument/completion", params).wait(timeout)?;
        println!("completion      {}  {}", ms(t), completion["items"][0]["label"]);
        let h = hover.wait(timeout)?;
        println!("hover           {}  {}  (after completion)", ms(t), h["contents"]["value"].as_str().unwrap_or("").lines().nth(1).unwrap_or(""));
        let t = Instant::now();
        let defs = c.definition(uri, pos, timeout)?;
        println!("definition      {}  {}", ms(t), defs.first().map_or("none", |d| d.uri.as_str()));
        let t = Instant::now();
        let stalled = c.definition(uri, pos, Duration::from_millis(200));
        anyhow::ensure!(stalled.is_err(), "the stalled request should time out");
        println!("timeout+cancel  {}", ms(t));
        c.did_save(uri, None);
        c.did_close(uri);
        let t = Instant::now();
        let gone = c.shutdown();
        println!("shutdown        {}  process {}", ms(t), if gone { "gone" } else { "STILL RUNNING" });
        Ok(gone && kiln_proc::start_time(pid).is_none())
    })();
    sup.shutdown(Duration::from_secs(5));
    let _ = std::fs::remove_dir_all(&dir);
    r
}

/// The 1-based `at`, or the name after the first `class ` / `object `, as an LSP position.
fn bench_pos(text: &str, at: Option<(u32, usize)>) -> Option<Pos> {
    let (line, col) = match at {
        Some((l, c)) => ((l - 1) as usize, c - 1),
        None => text.lines().enumerate().find_map(|(i, l)| {
            let k = ["class ", "object "].iter().find_map(|k| l.find(k).map(|at| at + k.len()))?;
            Some((i, l[..k].chars().count()))
        })?,
    };
    let l = text.lines().nth(line)?;
    Some(Pos { line: line as u32, character: kiln_lsp::utf16_col_from_chars(l, col) })
}

/// Cold start to first diagnostics, 3 hovers, 3 completions, settled memory, then shutdown.
fn bench(name: &str, file: &Path, at: Option<(u32, usize)>, heap: Option<u32>, shrink_heap: bool, root: &Path) -> anyhow::Result<bool> {
    let server = Server::from_name(name).with_context(|| format!("unknown server `{name}` (jdtls, kotlin-lsp)"))?;
    let file = file.canonicalize().with_context(|| format!("{}", file.display()))?;
    let text = std::fs::read_to_string(&file)?;
    let pos = bench_pos(&text, at).context("no position: pass --at LINE:COL")?;
    let (jdk, major) = project_jdk(root).context("no project JDK (rusty env)")?;
    let java = (server == Server::Jdtls).then(|| servers::java_project(&java_modules(root)));
    if let Some(j) = &java {
        println!("model feed: {} source root(s), {} jar(s)", j.source_paths.len(), j.libraries.len());
    }
    let launch = servers::Launch { heap_mb: heap, java, trigger: Some(file.clone()), shrink_heap };
    let spec = servers::spec_with(server, root, &servers::servers_dir(), (&jdk, major), &launch)?;
    let heap_arg = spec.args.iter().chain(spec.env.iter().map(|(_, v)| v)).find(|a| a.contains("-Xmx")).cloned();
    println!("{} on {}  at {}:{}  heap {}", name, file.display(), pos.line + 1, pos.character + 1, heap_arg.as_deref().unwrap_or("server default"));
    let sup = Arc::new(Supervisor::open(lsp_ledger())?);
    let r = (|| {
        let t0 = Instant::now();
        let mut c = Client::start(spec, root, sup.clone())?;
        let pid = c.pid();
        println!("initialize            {}  pid {pid}", ms(t0));
        let rx = c.take_events().context("events")?;
        let uri = kiln_lsp::file_uri(&file);
        c.did_open(&uri, server.language_id(), 1, &text);
        let d = wait_for(&rx, Duration::from_secs(600), |e| match e {
            Event::Diagnostics { uri: u, diagnostics, .. } if *u == uri => Some(diagnostics.clone()),
            _ => None,
        })
        .with_context(|| format!("waiting for diagnostics; stderr: {}", c.stderr_tail().join("\n")))?;
        println!("first diagnostics     {}  from spawn, {} item(s)", ms(t0), d.len());
        for x in d.iter().take(3) {
            println!("  {}:{} {}", x.range.start.line + 1, x.range.start.character + 1, x.message.lines().next().unwrap_or(""));
        }
        let timeout = Duration::from_secs(60);
        for i in 1..=3 {
            let t = Instant::now();
            let h = c.hover(&uri, pos, timeout)?;
            let first = h.as_deref().and_then(|h| h.lines().find(|l| !l.trim().is_empty() && !l.starts_with("```")));
            println!("hover {i}               {}  {}", ms(t), first.unwrap_or("(none)"));
        }
        for i in 1..=3 {
            let t = Instant::now();
            let items = c.completion(&uri, pos, timeout)?;
            println!("completion {i}          {}  {} item(s)", ms(t), items.len());
        }
        std::thread::sleep(Duration::from_secs(10));
        let last = rx.try_iter().filter_map(|e| match e {
            Event::Diagnostics { uri: u, diagnostics, .. } if u == uri => Some(diagnostics),
            _ => None,
        });
        if let Some(d) = last.last() {
            println!("latest diagnostics    {} item(s)", d.len());
            for x in d.iter().take(5) {
                println!("  {}:{} {}", x.range.start.line + 1, x.range.start.character + 1, x.message.lines().next().unwrap_or(""));
            }
        }
        // ponytail: the server pid only; a launcher script that forks its JVM would need
        // descendants summed.
        let (rss, fp) = (kiln_proc::rss(pid).unwrap_or(0), kiln_proc::footprint(pid).unwrap_or(0));
        println!("settled (10 s idle)   RSS {}  footprint {}", mb(rss), mb(fp));
        let t = Instant::now();
        let gone = c.shutdown();
        println!("shutdown              {}  process {}", ms(t), if gone { "gone" } else { "STILL RUNNING" });
        Ok(gone)
    })();
    sup.shutdown(Duration::from_secs(5));
    r
}

/// Each synced module's default variant and its source roots, for jdtls (kiln-app does the same).
fn java_modules(root: &Path) -> Vec<servers::JavaModule> {
    let Some(model) = kiln_android::sync::state(root).1 else { return Vec::new() };
    model
        .modules
        .iter()
        .filter_map(|m| {
            let v = m.default_variant()?;
            // AGP's default layout: <module>/src/main/AndroidManifest.xml.
            let dir = m.manifest.as_deref().and_then(|p| p.ancestors().nth(3)).map(Path::to_path_buf)?;
            Some(servers::JavaModule { dir, variant: v.name.clone(), sources: m.variant_sources(v).into_iter().map(Path::to_path_buf).collect() })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> Result<Cmd, String> {
        parse(s.split_whitespace().map(String::from).collect())
    }

    #[test]
    fn parses() {
        assert_eq!(p("lsp status"), Ok(Cmd::Status));
        assert_eq!(p("lsp check --fake"), Ok(Cmd::CheckFake));
        assert!(p("lsp check").is_err());
        assert_eq!(p("lsp install jdtls"), Ok(Cmd::Install { name: "jdtls".into(), yes: false }));
        assert_eq!(p("lsp install jdk --yes"), Ok(Cmd::Install { name: "jdk".into(), yes: true }));
        assert!(p("lsp status --yes").is_err());
        assert_eq!(
            p("lsp bench jdtls A.java --at 3:7"),
            Ok(Cmd::Bench { server: "jdtls".into(), file: "A.java".into(), at: Some((3, 7)), heap: None, shrink: false })
        );
        assert!(p("lsp bench jdtls A.java --at 0:1").is_err());
        assert!(matches!(p("lsp bench kotlin-lsp A.kt --heap 0"), Ok(Cmd::Bench { heap: Some(0), .. })));
        assert!(p("lsp bench kotlin-lsp A.kt --heap 1g").is_err());
        assert!(p("lsp status --heap 1").is_err());
        assert!(matches!(p("lsp bench kotlin-lsp A.kt --shrink-heap"), Ok(Cmd::Bench { shrink: true, .. })));
        assert_eq!(p("lsp fake-server s.json"), Ok(Cmd::FakeServer(vec!["s.json".into()])));
    }

    #[test]
    fn bench_positions() {
        let src = "package a\n\nclass Main€ : X\n";
        assert_eq!(bench_pos(src, None), Some(Pos { line: 2, character: 6 }));
        assert_eq!(bench_pos("a😀b\n", Some((1, 3))), Some(Pos { line: 0, character: 3 }));
        assert_eq!(bench_pos("x\n", None), None);
    }
}
