//! `rusty index …`: the symbol index (kiln-index) on a project: build, stats, completion,
//! definition, the child's stdio protocol (`serve`), and the G5 bench.

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use kiln_index::{Index, Options, project, serve};
use kiln_proc::Supervisor;
use serde_json::json;

use crate::{USAGE, take_flag, take_opt};

#[derive(Debug, PartialEq)]
enum Cmd {
    Build { no_cache: bool },
    Stats,
    Query { prefix: String, limit: usize, project_only: bool },
    Def { name: Option<String>, file: PathBuf, at: Option<(u32, u32)> },
    Serve,
    Bench { synthetic: Option<usize> },
    Agree { log: Option<PathBuf> },
}

/// Handles `index …`; None for every other command.
pub fn dispatch(raw: &[String]) -> Option<ExitCode> {
    let first = raw.iter().enumerate().find(|(i, a)| !a.starts_with('-') && (*i == 0 || raw[i - 1] != "--project"))?.1;
    if first != "index" || raw.iter().any(|a| a == "-h" || a == "--help") {
        return None;
    }
    let mut a = raw.to_vec();
    let (project, cmd) = match take_opt(&mut a, "--project").and_then(|p| Ok((p, parse(a)?))) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("rusty: {e}\n{USAGE}");
            return Some(ExitCode::from(2));
        }
    };
    if cmd == Cmd::Serve {
        let stdin = std::io::stdin().lock();
        return Some(match serve::serve(stdin, std::io::stdout().lock()) {
            Ok(()) => ExitCode::SUCCESS,
            Err(_) => ExitCode::FAILURE,
        });
    }
    let root = match project.map_or_else(std::env::current_dir, |p| std::path::absolute(PathBuf::from(p))) {
        Ok(r) => r.canonicalize().unwrap_or(r),
        Err(e) => {
            eprintln!("rusty: project path: {e}");
            return Some(ExitCode::from(2));
        }
    };
    Some(match run(cmd, &root) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("rusty: {e:#}");
            ExitCode::FAILURE
        }
    })
}

fn parse(mut a: Vec<String>) -> Result<Cmd, String> {
    let at = a.iter().position(|x| x == "index").ok_or("index: no subcommand")?;
    a.remove(at);
    let no_cache = take_flag(&mut a, "--no-cache");
    let project_only = take_flag(&mut a, "--project-only");
    let limit = match take_opt(&mut a, "--limit")? {
        Some(s) => s.parse().map_err(|_| format!("--limit wants a number, got `{s}`"))?,
        None => 20,
    };
    let file = take_opt(&mut a, "--file")?;
    let pos_at = match take_opt(&mut a, "--at")? {
        None => None,
        Some(s) => match s.split_once(':').and_then(|(l, c)| Some((l.parse::<u32>().ok()?, c.parse::<u32>().ok()?))) {
            Some((l, c)) if l >= 1 && c >= 1 => Some((l - 1, c - 1)),
            _ => return Err(format!("--at wants LINE:COL (1-based), got `{s}`")),
        },
    };
    let synthetic = match take_opt(&mut a, "--synthetic")? {
        Some(s) => Some(s.parse().map_err(|_| format!("--synthetic wants a symbol count, got `{s}`"))?),
        None => None,
    };
    if let Some(opt) = a.iter().find(|x| x.starts_with('-')) {
        return Err(format!("unknown option {opt}"));
    }
    let pos: Vec<&str> = a.iter().map(String::as_str).collect();
    Ok(match pos.as_slice() {
        ["build"] => Cmd::Build { no_cache },
        ["stats"] => Cmd::Stats,
        ["query", prefix] => Cmd::Query { prefix: prefix.to_string(), limit, project_only },
        ["def", rest @ ..] if rest.len() <= 1 => {
            let file = file.ok_or("index def needs --file <f>")?.into();
            let name = rest.first().map(|n| n.to_string());
            if name.is_none() && pos_at.is_none() {
                return Err("index def needs a name or --at LINE:COL".into());
            }
            Cmd::Def { name, file, at: pos_at }
        }
        ["serve"] => Cmd::Serve,
        ["bench"] => Cmd::Bench { synthetic },
        ["agree"] => Cmd::Agree { log: file.map(PathBuf::from) },
        _ => return Err(format!("unknown command `index {}`", pos.join(" "))),
    })
}

fn mb(b: u64) -> String {
    format!("{:.1} MB", b as f64 / 1e6)
}

fn open(root: &Path, no_cache: bool) -> Index {
    let (mut opts, notes) = project::options(root);
    opts.no_cache = no_cache;
    for n in notes {
        eprintln!("note: {n}");
    }
    eprintln!("{} source root(s), {} jar(s)", opts.roots.len(), opts.jars.len());
    Index::open(&opts)
}

fn print_hits(hits: &[kiln_index::Hit]) {
    for h in hits {
        let at = match h.line {
            Some(l) => format!("{}:{}:{}", h.path, l + 1, h.col.unwrap_or(0) + 1),
            None => h.path.clone(),
        };
        let via = h.via.map(|v| format!(" [{v}]")).unwrap_or_default();
        println!("{:<11} {}{via}  {}  {at}", h.kind, h.fqn, h.sig);
    }
}

fn run(cmd: Cmd, root: &Path) -> anyhow::Result<()> {
    match cmd {
        Cmd::Build { no_cache } => {
            let t = Instant::now();
            let ix = open(root, no_cache);
            println!("{}", serde_json::to_string_pretty(&json!({ "report": ix.report, "stats": ix.stats(), "ms": t.elapsed().as_millis() as u64 }))?);
        }
        Cmd::Stats => println!("{}", serde_json::to_string_pretty(&open(root, false).stats())?),
        Cmd::Query { prefix, limit, project_only } => {
            let ix = open(root, false);
            let t = Instant::now();
            let hits = ix.complete(&prefix, limit, project_only);
            eprintln!("{} answer(s) in {:.2} ms", hits.len(), t.elapsed().as_secs_f64() * 1e3);
            print_hits(&hits);
        }
        Cmd::Def { name, file, at } => {
            let ix = open(root, false);
            let file = std::path::absolute(&file)?.canonicalize()?;
            let t = Instant::now();
            let hits = match (name, at) {
                (Some(n), _) => ix.definition(&n, &file, None),
                (None, Some((l, c))) => ix.definition_at(&file, None, l, c),
                (None, None) => unreachable!("parse refuses it"),
            };
            eprintln!("{} answer(s) in {:.2} ms", hits.len(), t.elapsed().as_secs_f64() * 1e3);
            print_hits(&hits);
        }
        Cmd::Serve => unreachable!("handled in dispatch"),
        Cmd::Bench { synthetic: Some(n) } => bench_synthetic(n),
        Cmd::Bench { synthetic: None } => bench_project(root)?,
        Cmd::Agree { log } => agree(root, log.as_deref())?,
    }
    Ok(())
}

fn pct(mut v: Vec<f64>) -> String {
    if v.is_empty() {
        return "n=0".into();
    }
    v.sort_by(f64::total_cmp);
    let at = |p: f64| v[((v.len() - 1) as f64 * p).round() as usize];
    format!("p50 {:.3} ms  p99 {:.3} ms  max {:.3} ms  (n={})", at(0.5), at(0.99), v[v.len() - 1], v.len())
}

fn time_ms(f: impl FnOnce()) -> f64 {
    let t = Instant::now();
    f();
    t.elapsed().as_secs_f64() * 1e3
}

/// Completion queries made from names: 1, 2 and 3-character prefixes and a two-hump query
/// ("MAc" from MainActivity) for each.
fn queries(names: &[String]) -> Vec<String> {
    let mut q = Vec::new();
    for n in names {
        let c: Vec<char> = n.chars().collect();
        for k in 1..=3.min(c.len()) {
            q.push(c[..k].iter().collect());
        }
        if let Some(h) = (1..c.len()).find(|&i| c[i].is_ascii_uppercase())
            && h + 1 < c.len()
        {
            q.push(format!("{}{}{}", c[0].to_ascii_uppercase(), c[h], c[h + 1]));
        }
    }
    q
}

fn completion_bench(ix: &Index, names: &[String]) -> (String, String) {
    let qs = queries(names);
    let mut one = Vec::new();
    let mut all = Vec::new();
    for q in &qs {
        let ms = time_ms(|| {
            std::hint::black_box(ix.complete(q, 50, false));
        });
        if q.len() == 1 {
            one.push(ms);
        }
        all.push(ms);
    }
    (pct(all), pct(one))
}

fn bench_synthetic(n: usize) {
    let pid = std::process::id();
    let before = kiln_proc::footprint(pid).unwrap_or(0);
    let t = Instant::now();
    let mut ix = Index::synthetic(n, 0x5eed);
    let build = t.elapsed();
    let s = ix.stats();
    println!("synthetic table      {} symbols, built and sorted in {:.0} ms", s.symbols, build.as_secs_f64() * 1e3);
    println!("tables' heap         {}  (process footprint +{})", mb(s.heap_bytes as u64), mb(s.footprint_bytes.saturating_sub(before)));
    let names: Vec<String> = ix.sample(500, false, 42).into_iter().map(|h| h.name).collect();
    let (all, one) = completion_bench(&ix, &names);
    println!("completion, limit 50 {all}");
    println!("  1-char prefixes    {one}");
    let rebuild = time_ms(|| ix.rebuild_all());
    println!("full re-sort         {rebuild:.0} ms");
}

fn bench_project(root: &Path) -> anyhow::Result<()> {
    let (opts, notes) = project::options(root);
    for n in &notes {
        println!("note: {n}");
    }
    println!("inputs               {} source root(s), {} jar(s)", opts.roots.len(), opts.jars.len());
    let pid = std::process::id();
    let before = kiln_proc::footprint(pid).unwrap_or(0);
    let t = Instant::now();
    let ix = Index::open(&Options { no_cache: true, ..opts.clone() });
    let cold = t.elapsed();
    let s = ix.stats();
    let r = &ix.report;
    println!(
        "cold (no cache)      {:.0} ms: {} files parsed in {} ms, {} jar(s) read in {} ms",
        cold.as_secs_f64() * 1e3,
        r.parsed,
        r.sources_ms,
        r.jars,
        r.jars_ms
    );
    for e in &r.errors {
        println!("  skipped: {e}");
    }
    println!("symbols              {} ({} in sources), {} file(s)", s.symbols, s.source_symbols, s.files);
    println!("tables' heap         {}  (this process's footprint +{})", mb(s.heap_bytes as u64), mb(s.footprint_bytes.saturating_sub(before)));
    let names: Vec<String> = ix.sample(300, false, 7).into_iter().map(|h| h.name).collect();
    let (all, one) = completion_bench(&ix, &names);
    println!("completion, limit 50 {all}");
    println!("  1-char prefixes    {one}");
    let defs = ix.sample(300, true, 11);
    let mut dt = Vec::new();
    let mut found = 0;
    for h in &defs {
        dt.push(time_ms(|| found += ix.definition(&h.name, Path::new(&h.path), None).iter().any(|d| d.fqn == h.fqn) as usize));
    }
    println!("definition by name   {}  ({found}/{} found their own declaration)", pct(dt), defs.len());
    drop(ix);

    // Warm start: fill a scratch cache, then open again.
    let cache = std::env::temp_dir().join(format!("kiln-index-bench-{pid}"));
    let warm_opts = Options { cache_dir: Some(cache.clone()), ..opts.clone() };
    drop(Index::open(&warm_opts));
    let t = Instant::now();
    let warm = Index::open(&warm_opts);
    println!(
        "warm start           {:.0} ms: {} files unchanged, {} of {} jar(s) from cache",
        t.elapsed().as_secs_f64() * 1e3,
        warm.report.reused,
        warm.report.jars_cached,
        warm.report.jars
    );
    drop(warm);

    // The child as Kiln runs it, recorded in a scratch ledger (not the shared one).
    let ledger = cache.join("ledger.json");
    let sup = Supervisor::open(ledger)?;
    let mut c = serve::Client::spawn(&sup, &std::env::current_exe()?)?;
    let child_pid = c.pid();
    let in_ledger = sup.entries().iter().any(|e| e.pid == child_pid && e.kind == kiln_proc::Kind::Indexer);
    let idle = kiln_proc::footprint(child_pid).unwrap_or(0);
    println!("child                pid {child_pid}, in the ledger as Indexer: {in_ledger}; footprint before open {}", mb(idle));
    // Cold (no cache) first: the footprint after the first index of a project; then warm.
    for cold in [true, false] {
        let t = Instant::now();
        let opened = c.call("project", json!({ "root": root, "cache_dir": cache, "no_cache": cold }))?;
        let open_ms = t.elapsed().as_secs_f64() * 1e3;
        let cs = c.call("stats", json!({}))?;
        println!(
            "child {}           open {open_ms:.0} ms, {} symbols; footprint {} (RSS {})",
            if cold { "cold" } else { "warm" },
            opened["stats"]["symbols"],
            mb(cs["footprint_bytes"].as_u64().unwrap_or(0)),
            mb(cs["rss_bytes"].as_u64().unwrap_or(0))
        );
    }
    let mut ct = Vec::new();
    for q in queries(&names).iter().take(200) {
        let t = Instant::now();
        c.call("complete", json!({ "prefix": q, "limit": 50 }))?;
        ct.push(t.elapsed().as_secs_f64() * 1e3);
    }
    println!("child completion     {} (round trip, JSON included)", pct(ct));
    c.shutdown(&sup);
    sup.shutdown(Duration::from_secs(5));
    let _ = std::fs::remove_dir_all(&cache);
    Ok(())
}

const KEYWORDS: &[&str] = &[
    // Kotlin, hard and soft keywords and modifiers.
    "as", "break", "class", "continue", "do", "else", "false", "for", "fun", "if", "in", "interface", "is", "null", "object", "package", "return",
    "super", "this", "throw", "true", "try", "typealias", "typeof", "val", "var", "when", "while", "by", "catch", "constructor", "finally", "get",
    "import", "init", "set", "where", "abstract", "annotation", "companion", "const", "data", "enum", "final", "infix", "inline", "inner",
    "internal", "lateinit", "open", "operator", "out", "override", "private", "protected", "public", "sealed", "suspend", "vararg", "it",
    // Java.
    "assert", "boolean", "byte", "case", "char", "default", "double", "extends", "float", "goto", "implements", "instanceof", "int", "long",
    "native", "new", "short", "static", "switch", "synchronized", "throws", "transient", "void", "volatile", "record", "yield",
];

/// Identifier references in `text`, as (0-based line, byte column, name): outside comments,
/// strings, package and import lines, keywords and `it`, and not at a declaration's name
/// (`decls`, plus a name after val/var/fun/class/object/interface, a Kotlin `name:` and a Java
/// name after its type).
fn references(text: &str, java: bool, decls: &std::collections::HashSet<(u32, u32)>) -> Vec<(u32, u32, String)> {
    let mut out = Vec::new();
    let mut block = false;
    let mut raw = false;
    for (ln, line) in text.lines().enumerate() {
        let t = line.trim_start();
        if t.starts_with("package ") || t.starts_with("import ") {
            continue;
        }
        let b = line.as_bytes();
        let mut i = 0;
        let mut prev = String::new();
        while i < b.len() {
            if block {
                if b[i..].starts_with(b"*/") {
                    block = false;
                    i += 2;
                } else {
                    i += 1;
                }
                continue;
            }
            if raw {
                if b[i..].starts_with(b"\"\"\"") {
                    raw = false;
                    i += 3;
                } else {
                    i += 1;
                }
                continue;
            }
            let c = b[i];
            if b[i..].starts_with(b"//") {
                break;
            } else if b[i..].starts_with(b"/*") {
                block = true;
                i += 2;
            } else if b[i..].starts_with(b"\"\"\"") {
                raw = true;
                i += 3;
            } else if c == b'"' || c == b'\'' {
                i += 1;
                while i < b.len() && b[i] != c {
                    i += if b[i] == b'\\' { 2 } else { 1 };
                }
                i += 1;
                prev.clear();
            } else if c.is_ascii_digit() {
                // A number with its suffix: `0L`, `0x1F`, `1.5f`.
                while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_' || (b[i] == b'.' && b.get(i + 1).is_some_and(u8::is_ascii_digit))) {
                    i += 1;
                }
                prev.clear();
            } else if c.is_ascii_alphabetic() || c == b'_' {
                let s = i;
                while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                    i += 1;
                }
                let w = &line[s..i];
                let next = line[i..].trim_start();
                let decl_kw = matches!(prev.as_str(), "val" | "var" | "fun" | "class" | "object" | "interface" | "typealias" | "enum");
                let kt_param = !java && next.starts_with(':') && !next.starts_with("::");
                let java_decl = java && !prev.is_empty() && !KEYWORDS.contains(&prev.as_str()) && (prev.as_bytes()[0].is_ascii_alphabetic() || prev == ">" || prev == "]");
                if !KEYWORDS.contains(&w) && !decl_kw && !kt_param && !java_decl && !decls.contains(&(ln as u32, s as u32)) {
                    out.push((ln as u32, s as u32, w.to_string()));
                }
                prev = w.to_string();
            } else {
                if !c.is_ascii_whitespace() {
                    prev = (c as char).to_string();
                }
                i += 1;
            }
        }
    }
    out
}

/// The class and member a definition answer names: "android.util.Log.i" from a kotlin-lsp
/// library location (a path inside a jar or a decompiled copy), with the member taken from the
/// reference's own name when the location is a class file. A built-in (`Int`) is answered with
/// its package's `.kotlin_builtins` file: that is the package plus the name.
fn lsp_target(uri: &str, name: &str) -> String {
    let path = uri.split_once("!/").map_or(uri, |x| x.1);
    if path.ends_with(".kotlin_builtins") {
        let pkg = path.rsplit_once('/').map_or("", |x| x.0);
        return format!("{}.{name}", pkg.trim_start_matches('/').replace('/', "."));
    }
    let path = path.trim_end_matches(".class").trim_end_matches(".java").trim_end_matches(".kt");
    path.trim_start_matches('/').replace(['/', '$'], ".")
}

/// G5 accuracy: every reference in the project's Kotlin and Java files, kotlin-lsp's definition
/// against the index's. kotlin-lsp must be installed (`rusty lsp install kotlin-lsp`); its Gradle
/// import may start a Gradle daemon (its pid is printed, not stopped).
fn agree(root: &Path, log: Option<&Path>) -> anyhow::Result<()> {
    use kiln_lsp::servers::{self, Server};
    use std::collections::HashSet;
    use std::io::Write;
    let (opts, notes) = project::options(root);
    for n in &notes {
        println!("note: {n}");
    }
    let ix = Index::open(&Options { no_cache: true, ..opts.clone() });
    println!("index: {} symbols, {} jar(s), errors {:?}", ix.stats().symbols, ix.report.jars, ix.report.errors);
    let mut files: Vec<PathBuf> = Vec::new();
    let mut dirs = opts.roots.clone();
    while let Some(d) = dirs.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() {
                dirs.push(p);
            } else if p.extension().is_some_and(|x| x == "kt" || x == "java") {
                files.push(p);
            }
        }
    }
    files.sort();
    let mut refs = Vec::new();
    for f in &files {
        let text = std::fs::read_to_string(f)?;
        let decls: HashSet<(u32, u32)> = ix.outline(f).iter().filter_map(|h| Some((h.line?, h.col?))).collect();
        let java = f.extension().is_some_and(|x| x == "java");
        for (l, c, w) in references(&text, java, &decls) {
            refs.push((f.clone(), text.clone(), l, c, w));
        }
    }
    println!("{} file(s), {} reference(s)", files.len(), refs.len());

    let daemons = || -> HashSet<u32> {
        let out = std::process::Command::new("pgrep").args(["-f", "GradleDaemon"]).output().map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default();
        out.lines().filter_map(|l| l.trim().parse().ok()).collect()
    };
    let before = daemons();
    let jdk = kiln_android::env::detect(root).map(|e| (e.java_home, e.java_version))?;
    let spec = servers::spec(Server::KotlinLsp, root, &servers::servers_dir(), (&jdk.0, jdk.1))?;
    let sup = std::sync::Arc::new(Supervisor::open(std::env::temp_dir().join("kiln-index-agree/ledger.json"))?);
    let r = (|| -> anyhow::Result<()> {
        let t0 = Instant::now();
        let mut c = kiln_lsp::Client::start(spec, root, sup.clone())?;
        let rx = c.take_events().ok_or_else(|| anyhow::anyhow!("no events"))?;
        for f in &files {
            let lang = if f.extension().is_some_and(|x| x == "java") { "java" } else { "kotlin" };
            c.did_open(&kiln_lsp::file_uri(f), lang, 1, &std::fs::read_to_string(f)?);
        }
        // Ready: first diagnostics, then 15 s without progress (the import's tail).
        let mut diag = false;
        let mut quiet = Instant::now();
        while t0.elapsed() < Duration::from_secs(900) && !(diag && quiet.elapsed() > Duration::from_secs(15)) {
            match rx.recv_timeout(Duration::from_secs(1)) {
                Ok(kiln_lsp::Event::Diagnostics { .. }) => diag = true,
                Ok(kiln_lsp::Event::Progress { .. }) => quiet = Instant::now(),
                Ok(kiln_lsp::Event::Exited) => anyhow::bail!("kotlin-lsp exited"),
                _ => {}
            }
        }
        println!("kotlin-lsp ready after {:.1} s (pid {})", t0.elapsed().as_secs_f64(), c.pid());
        let mut out: Box<dyn Write> = match log {
            Some(p) => Box::new(std::fs::File::create(p)?),
            None => Box::new(std::io::sink()),
        };
        let (mut top, mut any, mut miss, mut wrong, mut lsp_none, mut both_none) = (0, 0, 0, 0, 0, 0);
        let mut index_ms = Vec::new();
        for (f, text, l, col, w) in &refs {
            let line = text.lines().nth(*l as usize).unwrap_or("");
            let pos = kiln_lsp::Pos { line: *l, character: kiln_lsp::utf16_col(line, *col as usize) };
            let lsp = c.definition(&kiln_lsp::file_uri(f), pos, Duration::from_secs(30)).unwrap_or_default();
            let t = Instant::now();
            let hits = ix.definition_at(f, Some(text), *l, *col);
            index_ms.push(t.elapsed().as_secs_f64() * 1e3);
            let lsp_key = lsp.first().map(|loc| match kiln_lsp::uri_path(&loc.uri).filter(|p| p.starts_with(root) || files.contains(p)) {
                Some(p) => format!("{}:{}", p.display(), loc.range.start.line),
                None => lsp_target(&loc.uri, w),
            });
            let key = |h: &kiln_index::Hit| match h.line {
                Some(line) => format!("{}:{line}", h.path),
                None => h.fqn.clone(),
            };
            // A library class location names the class; the reference's name picks the member. A
            // top-level library function lives in its file facade (`kotlin.StandardKt`).
            let same = |h: &kiln_index::Hit, k: &str| {
                let hk = key(h);
                // Kotlin's `view.text` is the getter `getText` in the same class file.
                let accessor = ["get", "is", "set"].iter().any(|p| h.name.strip_prefix(p).is_some_and(|r| r.len() == w.len() && r[..1].eq_ignore_ascii_case(&w[..1]) && r[1..] == w[1..]));
                let facade = h.container.is_empty() && h.name == *w && k.strip_prefix(&format!("{}.", h.pkg)).is_some_and(|c| c.ends_with("Kt") && !c.contains('.'));
                hk == k || (h.library && (hk == format!("{k}.{w}") || h.fqn.strip_suffix(&format!(".{}", h.name)) == Some(k) && (h.name == *w || accessor) || k.ends_with(&format!(".{}", h.fqn)) || facade))
            };
            let verdict = match (&lsp_key, hits.is_empty()) {
                (None, true) => {
                    both_none += 1;
                    "both-none"
                }
                (None, false) => {
                    lsp_none += 1;
                    "lsp-none"
                }
                (Some(_), true) => {
                    miss += 1;
                    "index-none"
                }
                (Some(k), false) if same(&hits[0], k) => {
                    top += 1;
                    any += 1;
                    "agree"
                }
                (Some(k), false) if hits.iter().any(|h| same(h, k)) => {
                    any += 1;
                    "agree-not-first"
                }
                _ => {
                    wrong += 1;
                    "disagree"
                }
            };
            writeln!(
                out,
                "{verdict}\t{}:{}:{}\t{w}\tlsp={}\tindex={}",
                f.file_name().unwrap_or_default().to_string_lossy(),
                l + 1,
                col + 1,
                lsp.first().map(|l| l.uri.clone()).unwrap_or_default() + &lsp_key.clone().map(|k| format!(" ({k})")).unwrap_or_default(),
                hits.iter().take(3).map(|h| format!("{} [{}]", h.fqn, h.via.unwrap_or(""))).collect::<Vec<_>>().join(", ")
            )?;
        }
        let comparable = top + (any - top) + miss + wrong;
        let pctf = |n: usize| if comparable == 0 { 0.0 } else { n as f64 * 100.0 / comparable as f64 };
        println!(
            "references {}: comparable {comparable} (kotlin-lsp answered); index first answer agrees {top} ({:.0}%), any answer {any} ({:.0}%), index none {miss}, disagree {wrong}; kotlin-lsp none {lsp_none} (index answered), both none {both_none}",
            refs.len(),
            pctf(top),
            pctf(any)
        );
        println!("index definition at a position: {}", pct(index_ms));
        let gone = c.shutdown();
        println!("kotlin-lsp shut down: {}", if gone { "gone" } else { "STILL RUNNING" });
        Ok(())
    })();
    sup.shutdown(Duration::from_secs(5));
    let new: Vec<u32> = daemons().difference(&before).copied().collect();
    if !new.is_empty() {
        println!("Gradle daemon(s) started meanwhile (not stopped): {new:?}");
    }
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> Result<Cmd, String> {
        parse(s.split_whitespace().map(String::from).collect())
    }

    #[test]
    fn parses() {
        assert_eq!(p("index build"), Ok(Cmd::Build { no_cache: false }));
        assert_eq!(p("index build --no-cache"), Ok(Cmd::Build { no_cache: true }));
        assert_eq!(p("index query MAc --limit 5"), Ok(Cmd::Query { prefix: "MAc".into(), limit: 5, project_only: false }));
        assert_eq!(p("index def Greeter --file A.kt"), Ok(Cmd::Def { name: Some("Greeter".into()), file: "A.kt".into(), at: None }));
        assert_eq!(p("index def --file A.kt --at 3:7"), Ok(Cmd::Def { name: None, file: "A.kt".into(), at: Some((2, 6)) }));
        assert!(p("index def Greeter").is_err());
        assert!(p("index def --file A.kt").is_err());
        assert_eq!(p("index bench --synthetic 1000000"), Ok(Cmd::Bench { synthetic: Some(1_000_000) }));
        assert_eq!(p("index serve"), Ok(Cmd::Serve));
        assert!(p("index").is_err());
        assert!(p("index build --what").is_err());
    }

    #[test]
    fn finds_references() {
        let src = "package a\nimport b.C\nclass X(val p: Int) : Base() {\n    fun go(who: String) = Log.i(\"t\", who) // Log here\n    /* Gone */ val n = it.size\n}\n";
        let decls = [(2u32, 6u32)].into_iter().collect();
        let got: Vec<String> = references(src, false, &decls).into_iter().map(|r| format!("{}:{} {}", r.0, r.1, r.2)).collect();
        assert_eq!(got, ["2:15 Int", "2:22 Base", "3:16 String", "3:26 Log", "3:30 i", "3:37 who", "4:26 size"]);
        let j = "class G { static String greet(String who) { return who; } }\n";
        let got: Vec<String> = references(j, true, &Default::default()).into_iter().map(|r| r.2).collect();
        assert_eq!(got, ["String", "String", "who"]);
        let got: Vec<String> = references("val t = 0L + 0x1F + 1.5f + a1\n", false, &Default::default()).into_iter().map(|r| r.2).collect();
        assert_eq!(got, ["a1"]);
        assert_eq!(lsp_target("jar:///sdk/android.jar!/android/util/Log.class", "i"), "android.util.Log");
        assert_eq!(lsp_target("jar:///k/kotlin-stdlib.jar!/kotlin/kotlin.kotlin_builtins", "Int"), "kotlin.Int");
    }

    #[test]
    fn bench_queries() {
        assert_eq!(queries(&["MainActivity".into()]), ["M", "Ma", "Mai", "MAc"]);
        assert_eq!(queries(&["x".into()]), ["x"]);
    }
}
