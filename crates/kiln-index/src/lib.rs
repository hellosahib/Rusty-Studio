//! Kiln's Kotlin and Java symbol index (spec "Rust Kotlin and Java index", gate G5).
//!
//! Sources are parsed with tree-sitter for their declarations; jars and AARs are read for their
//! class files' declarations only ([`classfile`]). Each jar is one [`table::Table`] cached on disk
//! by path, size and mtime under `<cache>/jars/`, so projects share it; the project's sources are
//! one table cached under `<cache>/<hash of roots>/`, reused per file while its mtime and size
//! are unchanged. Answers carry `source: "index"`: they are name-based, not type-checked.
//!
//! The index runs as its own child process (`rusty index serve`, [`serve`]), so a jar that breaks
//! the reader takes down only the indexer.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Instant, UNIX_EPOCH};

use serde::Serialize;

pub mod classfile;
mod kmeta;
pub mod project;
pub mod serve;
mod source;
mod table;

pub use source::Lang;
pub use table::{Kind, Vis};
use table::{Decl, Table};

/// What to index.
#[derive(Clone, Debug, Default)]
pub struct Options {
    /// Source folders, walked for .kt, .kts and .java files.
    pub roots: Vec<PathBuf>,
    /// Jars and AARs.
    pub jars: Vec<PathBuf>,
    /// None: [`default_cache_dir`]. Tests and benches pass their own.
    pub cache_dir: Option<PathBuf>,
    /// Worker threads for parsing; 0 means cores − 2 (at least 1).
    pub threads: usize,
    /// Skip the on-disk cache entirely (cold measurements).
    pub no_cache: bool,
}

/// `~/Library/Caches/kiln/index`.
/// A package completion leaves out: the JDK's own (`jdk.*`, `sun.*`, `com.sun.*`, which a
/// server running on a full JDK offers beside Android's) and an `internal` package of Android,
/// AndroidX or Kotlin libraries. A project's own `…internal` package is not one of these.
pub fn hidden_package(pkg: &str) -> bool {
    let under = |p: &str| pkg == p || pkg.strip_prefix(p).is_some_and(|r| r.starts_with('.'));
    under("jdk") || under("sun") || under("com.sun") || (pkg.split('.').any(|s| s == "internal") && ["androidx", "android", "com.android", "kotlin", "kotlinx"].iter().any(|p| under(p)))
}

pub fn default_cache_dir() -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join("Library/Caches/kiln/index")
}

/// What opening did, for the caller's log and for the G5 numbers.
#[derive(Clone, Debug, Default, Serialize)]
pub struct OpenReport {
    pub files: usize,
    pub parsed: usize,
    pub reused: usize,
    pub jars: usize,
    pub jars_cached: usize,
    pub sources_ms: u64,
    pub jars_ms: u64,
    /// Jars that could not be read (skipped), and per-jar counts of class files that could not.
    pub errors: Vec<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Stats {
    pub units: usize,
    pub files: usize,
    pub symbols: usize,
    pub source_symbols: usize,
    pub string_bytes: usize,
    /// The tables' own heap, from their capacities.
    pub heap_bytes: usize,
    /// This process: phys_footprint and resident size.
    pub footprint_bytes: u64,
    pub rss_bytes: u64,
}

/// One answer. `path` is the source file or the jar; jar answers have no line.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Hit {
    pub name: String,
    pub kind: &'static str,
    pub fqn: String,
    pub pkg: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub container: String,
    pub sig: String,
    /// An extension's receiver type as written (`List<T>`), for functions and properties.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub receiver: String,
    /// A class's direct supertypes, comma-separated: as written in source (`Activity`), fully
    /// qualified from a jar (`android.os.BaseBundle`).
    #[serde(skip_serializing_if = "String::is_empty")]
    pub supers: String,
    /// public, protected, internal, package, private; `local` for a local variable or parameter.
    pub vis: &'static str,
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub col: Option<u32>,
    pub library: bool,
    /// How a definition was found: local, import, file, inherited, package, star-import,
    /// default-import, member, fqn or name (the last is a guess by name alone).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub via: Option<&'static str>,
    pub source: &'static str,
}

struct Unit {
    lib: bool,
    table: Table,
}

pub struct Index {
    /// `units[0]` is the project's sources; the rest are jars.
    units: Vec<Unit>,
    sources_cache: Option<PathBuf>,
    dirty: bool,
    pub report: OpenReport,
}

fn fnv(parts: &[&[u8]]) -> u64 {
    let mut h = std::hash::DefaultHasher::new();
    parts.hash(&mut h);
    h.finish()
}

fn stat(p: &Path) -> Option<(u64, u64)> {
    let m = fs::metadata(p).ok()?;
    let mtime = m.modified().ok()?.duration_since(UNIX_EPOCH).ok()?.as_nanos() as u64;
    Some((mtime, m.len()))
}

/// Write by temp file and rename, so a crash leaves the old cache or the new one.
fn write_atomic(path: &Path, bytes: &[u8]) {
    if let Some(dir) = path.parent() {
        let _ = fs::create_dir_all(dir);
    }
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    if fs::write(&tmp, bytes).is_ok() && fs::rename(&tmp, path).is_err() {
        let _ = fs::remove_file(&tmp);
    }
}

/// `f` over `items` on `threads` workers, results in input order.
pub(crate) fn par_map<T: Sync, R: Send>(items: &[T], threads: usize, f: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let threads = threads.clamp(1, items.len().max(1));
    if threads == 1 {
        return items.iter().map(f).collect();
    }
    let next = AtomicUsize::new(0);
    let mut parts: Vec<Vec<(usize, R)>> = std::thread::scope(|s| {
        let hs: Vec<_> = (0..threads)
            .map(|_| {
                s.spawn(|| {
                    let mut v = Vec::new();
                    loop {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        let Some(t) = items.get(i) else { break };
                        v.push((i, f(t)));
                    }
                    v
                })
            })
            .collect();
        hs.into_iter().filter_map(|h| h.join().ok()).collect()
    });
    let mut all: Vec<(usize, R)> = parts.iter_mut().flat_map(std::mem::take).collect();
    all.sort_by_key(|x| x.0);
    all.into_iter().map(|x| x.1).collect()
}

fn default_threads() -> usize {
    std::thread::available_parallelism().map_or(2, |n| n.get()).saturating_sub(2).max(1)
}

/// Every .kt, .kts and .java file under `roots`, skipping build outputs and dot folders.
fn walk(roots: &[PathBuf]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut dirs: Vec<PathBuf> = roots.to_vec();
    while let Some(d) = dirs.pop() {
        let Ok(rd) = fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let p = e.path();
            let Ok(ft) = e.file_type() else { continue };
            let name = e.file_name();
            let name = name.to_string_lossy();
            if ft.is_dir() {
                if !name.starts_with('.') && !matches!(name.as_ref(), "build" | "node_modules") {
                    dirs.push(p);
                }
            } else if Lang::of(&p).is_some() && seen.insert(p.clone()) {
                out.push(p);
            }
        }
    }
    out.sort();
    out
}

impl Index {
    /// Index `opts`, reusing the cache where files are unchanged. Never fails: unreadable jars
    /// and files are skipped and listed in `report.errors`.
    pub fn open(opts: &Options) -> Index {
        let threads = if opts.threads == 0 { default_threads() } else { opts.threads };
        let cache_root = (!opts.no_cache).then(|| opts.cache_dir.clone().unwrap_or_else(default_cache_dir));
        let mut roots: Vec<String> = opts.roots.iter().map(|r| r.to_string_lossy().into_owned()).collect();
        roots.sort();
        let key = fnv(&roots.iter().map(|r| r.as_bytes()).collect::<Vec<_>>());
        let sources_cache = cache_root.as_ref().map(|c| c.join(format!("{key:016x}")).join("sources.bin"));
        let mut ix = Index { units: Vec::new(), sources_cache, dirty: false, report: OpenReport::default() };

        let t = Instant::now();
        let cached = ix.sources_cache.as_ref().and_then(|p| fs::read(p).ok()).and_then(|b| Table::from_bytes(&b));
        ix.dirty = cached.is_none();
        let mut table = cached.unwrap_or_default();
        let files = walk(&opts.roots);
        ix.report.files = files.len();
        let known: HashMap<String, u32> =
            table.files.iter().enumerate().filter(|(_, f)| f.alive).map(|(i, f)| (table.strs.get(f.path).to_string(), i as u32)).collect();
        let mut seen = HashSet::new();
        let mut todo = Vec::new();
        for p in &files {
            let ps = p.to_string_lossy().into_owned();
            let st = stat(p);
            match known.get(&ps) {
                Some(&id) if st.is_some_and(|(m, s)| table.files[id as usize].mtime == m && table.files[id as usize].size == s) => {
                    seen.insert(id);
                    ix.report.reused += 1;
                }
                _ => todo.push((p.clone(), st)),
            }
        }
        for (_, &id) in known.iter().filter(|(_, id)| !seen.contains(id)) {
            table.kill_file(id);
            ix.dirty = true;
        }
        let parsed = par_map(&todo, threads, |(p, st)| {
            let text = fs::read(p).ok()?;
            let lang = Lang::of(p)?;
            Some((with_parsers(|ps| ps.parse(lang, &text)), st.unwrap_or_default()))
        });
        for ((p, _), parsed) in todo.iter().zip(parsed) {
            let ps = p.to_string_lossy();
            if let Some(&id) = known.get(ps.as_ref()) {
                table.kill_file(id);
            }
            if let Some((parsed, (mtime, size))) = parsed {
                table.add_file(&ps, mtime, size, &parsed.pkg, &parsed.decls);
                ix.report.parsed += 1;
            }
            ix.dirty = true;
        }
        if ix.dirty {
            table.rebuild();
        }
        table.shrink();
        ix.units.push(Unit { lib: false, table });
        ix.save();
        ix.report.sources_ms = t.elapsed().as_millis() as u64;

        let t = Instant::now();
        for jar in &opts.jars {
            match load_jar(jar, cache_root.as_deref(), threads) {
                Ok((table, cached, errs)) => {
                    ix.report.jars += 1;
                    ix.report.jars_cached += cached as usize;
                    if errs > 0 {
                        ix.report.errors.push(format!("{}: {errs} class file(s) skipped", jar.display()));
                    }
                    ix.units.push(Unit { lib: true, table });
                }
                Err(e) => ix.report.errors.push(format!("{}: {e} (skipped)", jar.display())),
            }
        }
        ix.report.jars_ms = t.elapsed().as_millis() as u64;
        ix
    }

    /// Write the sources table if it changed since the last save.
    pub fn save(&mut self) {
        if !self.dirty {
            return;
        }
        let t = &mut self.units[0].table;
        t.rebuild();
        if let Some(p) = &self.sources_cache {
            write_atomic(p, &t.to_bytes());
        }
        self.dirty = false;
    }

    fn source_file(&self, path: &Path) -> Option<u32> {
        let t = &self.units.first()?.table;
        let p = path.to_string_lossy();
        t.files.iter().rposition(|f| f.alive && t.strs.get(f.path) == p).map(|i| i as u32)
    }

    /// Re-read one source file (created or changed).
    pub fn file_changed(&mut self, path: &Path) -> bool {
        let Some(lang) = Lang::of(path) else { return false };
        let Ok(text) = fs::read(path) else { return self.file_deleted(path) };
        let st = stat(path).unwrap_or_default();
        let parsed = with_parsers(|p| p.parse(lang, &text));
        if let Some(id) = self.source_file(path) {
            self.units[0].table.kill_file(id);
        }
        let t = &mut self.units[0].table;
        t.add_file(&path.to_string_lossy(), st.0, st.1, &parsed.pkg, &parsed.decls);
        t.maybe_rebuild();
        self.dirty = true;
        true
    }

    pub fn file_deleted(&mut self, path: &Path) -> bool {
        let Some(id) = self.source_file(path) else { return false };
        let t = &mut self.units[0].table;
        t.kill_file(id);
        t.maybe_rebuild();
        self.dirty = true;
        true
    }

    pub fn stats(&self) -> Stats {
        let pid = std::process::id();
        let alive = |t: &Table| t.files.iter().filter(|f| f.alive).map(|f| f.count as usize).sum::<usize>();
        Stats {
            units: self.units.len(),
            files: self.units.first().map_or(0, |u| u.table.files.iter().filter(|f| f.alive).count()),
            symbols: self.units.iter().map(|u| alive(&u.table)).sum(),
            source_symbols: self.units.first().map_or(0, |u| alive(&u.table)),
            string_bytes: self.units.iter().map(|u| u.table.strs.byte_len()).sum(),
            heap_bytes: self.units.iter().map(|u| u.table.heap_bytes()).sum(),
            footprint_bytes: kiln_proc::footprint(pid).unwrap_or(0),
            rss_bytes: kiln_proc::rss(pid).unwrap_or(0),
        }
    }

    fn hit(&self, unit: usize, sym: u32, via: Option<&'static str>) -> Hit {
        let u = &self.units[unit];
        let t = &u.table;
        let s = &t.syms[sym as usize];
        let g = |id: u32| t.strs.get(id).to_string();
        let (name, pkg, container) = (g(s.name), g(s.pkg), g(s.container));
        Hit {
            fqn: [pkg.as_str(), container.as_str(), name.as_str()].iter().filter(|x| !x.is_empty()).copied().collect::<Vec<_>>().join("."),
            name,
            kind: s.kind.as_str(),
            pkg,
            container,
            sig: g(s.sig),
            receiver: if s.kind.is_type() { String::new() } else { g(s.receiver) },
            supers: if s.kind.is_type() { g(s.receiver) } else { String::new() },
            vis: s.vis.as_str(),
            path: t.files.get(s.file as usize).map(|f| g(f.path)).unwrap_or_default(),
            line: (!u.lib).then_some(s.line),
            col: (!u.lib).then_some(s.col),
            library: u.lib,
            via,
            source: "index",
        }
    }

    /// Name completion: case-insensitive prefix, plus camel humps when the query has an upper-case
    /// letter after its first character (`MAc` → `MainActivity`). Ranked: exact, prefix with the
    /// query's case, hump, then prefix ignoring case; within each, project before libraries,
    /// types before members, shorter names first. Overloads collapse to one answer; constructors
    /// are left out (the class is the same name).
    pub fn complete(&self, q: &str, limit: usize, project_only: bool) -> Vec<Hit> {
        self.complete_in(q, limit, project_only, &[])
    }

    /// [`Index::complete`] in a file with these `imports` (`a.b.C`, `a.b.*`): within a tier, what
    /// the file imports comes first (Compose's `Text` before `org.w3c.dom.Text`).
    pub fn complete_in(&self, q: &str, limit: usize, project_only: bool, imports: &[String]) -> Vec<Hit> {
        let mut cands = self.candidates(q, project_only, imports);
        let keep = (limit * 8).max(64);
        if cands.len() > keep {
            cands.select_nth_unstable_by_key(keep, |c| c.0);
            cands.truncate(keep);
        }
        cands.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| self.name(a.1, a.2).cmp(self.name(b.1, b.2))));
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for (_, u, i) in cands {
            let s = &self.units[u].table.syms[i as usize];
            if seen.insert((u, s.pkg, s.container, s.name, s.kind as u8)) {
                out.push(self.hit(u, i, None));
                if out.len() == limit {
                    break;
                }
            }
        }
        out
    }

    fn name(&self, u: usize, i: u32) -> &[u8] {
        let t = &self.units[u].table;
        t.strs.bytes(t.syms[i as usize].name)
    }

    /// (rank, unit, symbol) for every match of `q`.
    fn candidates(&self, q: &str, project_only: bool, imports: &[String]) -> Vec<(u64, usize, u32)> {
        let qb = q.as_bytes();
        if qb.is_empty() {
            return Vec::new();
        }
        let q_lc: Vec<u8> = qb.iter().map(u8::to_ascii_lowercase).collect();
        let segs = hump_segments(qb);
        let q_init: Vec<u8> = segs.iter().map(|s| s[0].to_ascii_lowercase()).collect();
        let humpy = segs.len() > 1;
        let mut out = Vec::new();
        for (u, unit) in self.units.iter().enumerate() {
            if project_only && unit.lib {
                continue;
            }
            let t = &unit.table;
            let consider = |i: u32, out: &mut Vec<(u64, usize, u32)>| {
                if !t.alive(i) {
                    return;
                }
                let s = &t.syms[i as usize];
                // A constructor is its class's name again.
                if s.kind == Kind::Constructor || (unit.lib && hidden_package(t.strs.get(s.pkg))) {
                    return;
                }
                let name = t.strs.bytes(s.name);
                // With humps in the query (`MAc`), its case is intent: a hump match outranks a
                // prefix that only matches when case is ignored (`Mac`).
                let ci_prefix = name.len() >= qb.len() && name[..qb.len()].eq_ignore_ascii_case(qb);
                let tier = if name == qb {
                    0
                } else if name.starts_with(qb) {
                    1
                } else if humpy && hump_match(name, &segs) {
                    2
                } else if name.eq_ignore_ascii_case(qb) {
                    3
                } else if ci_prefix {
                    4
                } else {
                    return;
                };
                let kind = match s.kind {
                    k if k.is_type() => 0,
                    Kind::Function | Kind::Property => 1,
                    _ => 2,
                };
                let private = (s.vis == Vis::Private) as u64;
                let foreign = !imports.is_empty() && !{
                    let (pkg, container) = (t.strs.get(s.pkg), t.strs.get(s.container));
                    let parent = if container.is_empty() { pkg.to_string() } else { format!("{pkg}.{container}") };
                    let name = t.strs.get(s.name);
                    imports.iter().any(|i| i.strip_suffix(name).is_some_and(|p| p.strip_suffix('.') == Some(&parent)) || i.strip_suffix(".*") == Some(&parent))
                };
                let rank = (tier as u64) << 60 | (foreign as u64) << 59 | (unit.lib as u64) << 58 | private << 57 | (name.len().min(0xffff) as u64) << 32 | kind << 24;
                out.push((rank, u, i));
            };
            for &i in t.name_range(&q_lc) {
                consider(i, &mut out);
            }
            if humpy {
                for &i in t.hump_range(&q_init) {
                    // Already counted when it also matches as a prefix.
                    let name = t.strs.bytes(t.syms[i as usize].name);
                    if !(name.len() >= qb.len() && name[..qb.len()].eq_ignore_ascii_case(qb)) {
                        consider(i, &mut out);
                    }
                }
            }
            for &i in &t.tail {
                consider(i, &mut out);
            }
        }
        out
    }

    /// Workspace symbols: project declarations by prefix and hump, then by substring.
    pub fn symbols(&self, q: &str, limit: usize) -> Vec<Hit> {
        let mut out = self.complete(q, limit, true);
        if out.len() < limit && !q.is_empty() {
            let t = &self.units[0].table;
            let ql = q.to_ascii_lowercase();
            let have: HashSet<String> = out.iter().map(|h| format!("{}:{}:{}", h.path, h.line.unwrap_or(0), h.name)).collect();
            for i in 0..t.syms.len() as u32 {
                if !t.alive(i) {
                    continue;
                }
                let name = t.strs.get(t.syms[i as usize].name);
                if name.to_ascii_lowercase().contains(&ql) {
                    let h = self.hit(0, i, None);
                    if !have.contains(&format!("{}:{}:{}", h.path, h.line.unwrap_or(0), h.name)) {
                        out.push(h);
                        if out.len() == limit {
                            break;
                        }
                    }
                }
            }
        }
        out
    }

    /// The declarations of one source file, in source order.
    pub fn outline(&self, file: &Path) -> Vec<Hit> {
        let Some(id) = self.source_file(file) else { return Vec::new() };
        let f = self.units[0].table.files[id as usize];
        let mut v: Vec<u32> = (f.first..f.first + f.count).collect();
        v.sort_by_key(|&i| self.units[0].table.syms[i as usize].start);
        v.into_iter().map(|i| self.hit(0, i, None)).collect()
    }

    /// Every live symbol named exactly `name`.
    fn named(&self, name: &str) -> Vec<(usize, u32)> {
        let nb = name.as_bytes();
        let lc: Vec<u8> = nb.iter().map(u8::to_ascii_lowercase).collect();
        let mut out = Vec::new();
        for (u, unit) in self.units.iter().enumerate() {
            let t = &unit.table;
            for &i in t.name_range(&lc).iter().chain(&t.tail) {
                if t.strs.bytes(t.syms[i as usize].name) == nb && t.alive(i) {
                    out.push((u, i));
                }
            }
        }
        out
    }

    fn fqn_of(&self, u: usize, i: u32) -> String {
        let t = &self.units[u].table;
        let s = &t.syms[i as usize];
        [s.pkg, s.container, s.name].iter().map(|&id| t.strs.get(id)).filter(|x| !x.is_empty()).collect::<Vec<_>>().join(".")
    }

    fn by_fqn(&self, fqn: &str) -> Vec<(usize, u32)> {
        let name = fqn.rsplit('.').next().unwrap_or(fqn);
        self.named(name).into_iter().filter(|&(u, i)| self.fqn_of(u, i) == fqn).collect()
    }

    /// `name`'s declarations as seen from `file`: imports, the file itself, its package, star
    /// imports, the default imports, and last any declaration of that name. A dotted name
    /// (`Greeter.greet`, `android.util.Log`) resolves its head the same way, then members
    /// (inherited ones too). `text` is the file's unsaved text, if any.
    pub fn definition(&self, name: &str, file: &Path, text: Option<&str>) -> Vec<Hit> {
        let text = match text {
            Some(t) => t.to_string(),
            None => fs::read_to_string(file).unwrap_or_default(),
        };
        let ctx = FileCtx::parse(&text, Lang::of(file).unwrap_or(Lang::Kotlin));
        let segs: Vec<&str> = name.split('.').filter(|s| !s.is_empty()).collect();
        self.resolve(&segs, file, &ctx, None, false)
    }

    /// The identifier at a 0-based line and byte column of `file`, with its dotted qualifier.
    /// Over [`Index::definition`] it also knows the position: parameters and local variables in
    /// scope (and a qualifier that is one, through its declared type), members inherited by the
    /// enclosing class, and `super.`.
    pub fn definition_at(&self, file: &Path, text: Option<&str>, line: u32, col: u32) -> Vec<Hit> {
        let owned;
        let text = match text {
            Some(t) => t,
            None => {
                owned = fs::read_to_string(file).unwrap_or_default();
                &owned
            }
        };
        let Some(l) = text.split_inclusive('\n').nth(line as usize) else { return Vec::new() };
        let Some((name, sup)) = name_at(l, col as usize) else { return Vec::new() };
        let at = text.split_inclusive('\n').take(line as usize).map(str::len).sum::<usize>() + col as usize;
        let lang = Lang::of(file).unwrap_or(Lang::Kotlin);
        let ctx = FileCtx::parse(text, lang);
        let segs: Vec<&str> = name.split('.').filter(|s| !s.is_empty()).collect();
        let Some(&head) = segs.first() else { return Vec::new() };
        if !sup {
            let locals = with_parsers(|p| p.locals(lang, text.as_bytes(), at));
            if let Some(local) = locals.iter().find(|l| l.name == head) {
                if segs.len() == 1 {
                    let path = file.to_string_lossy().into_owned();
                    return vec![Hit {
                        name: local.name.clone(),
                        kind: "local",
                        fqn: local.name.clone(),
                        pkg: String::new(),
                        container: String::new(),
                        sig: local.ty.clone(),
                        receiver: String::new(),
                        supers: String::new(),
                        vis: "local",
                        path,
                        line: Some(local.line),
                        col: Some(local.col),
                        library: false,
                        via: Some("local"),
                        source: "index",
                    }];
                }
                // `bundle.getString`: the local's declared type, then its members.
                let ty: String = local.ty.trim_end_matches('?').split('<').next().unwrap_or("").to_string();
                if !ty.is_empty() {
                    let tsegs: Vec<&str> = ty.split('.').collect();
                    let types: Vec<_> = self.resolve_ids(&tsegs, file, &ctx, None, false).0.into_iter().filter(|&(u, i)| self.sym(u, i).kind.is_type()).collect();
                    let found = self.members(types, &segs[1..]);
                    if !found.is_empty() {
                        return found.into_iter().map(|(u, i)| self.hit(u, i, Some("member"))).collect();
                    }
                }
            }
        }
        let enclosing = self.source_file(file).and_then(|fid| {
            let t = &self.units[0].table;
            let f = t.files[fid as usize];
            (f.first..f.first + f.count)
                .filter(|&i| {
                    let s = &t.syms[i as usize];
                    s.kind.is_type() && (s.start as usize) <= at && at < s.end as usize
                })
                .max_by_key(|&i| t.syms[i as usize].start)
                .map(|i| (0, i))
        });
        self.resolve(&segs, file, &ctx, enclosing, sup)
    }

    fn sym(&self, u: usize, i: u32) -> &table::Sym {
        &self.units[u].table.syms[i as usize]
    }

    fn resolve(&self, segs: &[&str], file: &Path, ctx: &FileCtx, enclosing: Option<(usize, u32)>, sup: bool) -> Vec<Hit> {
        let (ids, via) = self.resolve_ids(segs, file, ctx, enclosing, sup);
        ids.into_iter().map(|(u, i)| self.hit(u, i, Some(via))).collect()
    }

    fn resolve_ids(&self, segs: &[&str], file: &Path, ctx: &FileCtx, enclosing: Option<(usize, u32)>, sup: bool) -> (Vec<(usize, u32)>, &'static str) {
        let Some(&head) = segs.first() else { return (Vec::new(), "name") };
        if segs.len() > 1 && !sup {
            for k in (1..=segs.len()).rev() {
                let found = self.by_fqn(&segs[..k].join("."));
                if !found.is_empty() {
                    let found = self.members(found, &segs[k..]);
                    if !found.is_empty() {
                        return (found, if k == segs.len() { "fqn" } else { "member" });
                    }
                }
            }
        }
        let (found, via) = self.resolve_simple(head, file, ctx, enclosing, sup);
        if segs.len() == 1 {
            return (found, via);
        }
        let found = self.members(found, &segs[1..]);
        if !found.is_empty() {
            return (found, "member");
        }
        // The qualifier is a variable or call we cannot type: fall back to the last name.
        self.resolve_simple(segs[segs.len() - 1], file, ctx, None, false)
    }

    /// Members named `rest[0]`, `rest[1]`, … of `heads` (or of their supertypes), also through a
    /// companion object.
    fn members(&self, mut cur: Vec<(usize, u32)>, rest: &[&str]) -> Vec<(usize, u32)> {
        for seg in rest {
            let find = |name: &str| {
                let direct = self.own_members(&cur, name);
                if direct.is_empty() { self.inherited(&cur, name) } else { direct }
            };
            let mut found = find(seg);
            // Kotlin reads a Java getter as a property: `view.visibility` is `getVisibility()`.
            if found.is_empty() && seg.starts_with(|c: char| c.is_ascii_lowercase()) {
                let cap = format!("{}{}", seg[..1].to_ascii_uppercase(), &seg[1..]);
                found = ["get", "is", "set"].iter().map(|p| find(&format!("{p}{cap}"))).find(|v| !v.is_empty()).unwrap_or_default();
            }
            cur = found;
            if cur.is_empty() {
                break;
            }
        }
        cur
    }

    fn own_members(&self, owners: &[(usize, u32)], name: &str) -> Vec<(usize, u32)> {
        let owners: HashSet<String> = owners.iter().map(|&(u, i)| self.fqn_of(u, i)).collect();
        self.named(name)
            .into_iter()
            .filter(|&(u, i)| {
                let t = &self.units[u].table;
                let s = &t.syms[i as usize];
                let (pkg, cont) = (t.strs.get(s.pkg), t.strs.get(s.container));
                let owner = if pkg.is_empty() { cont.to_string() } else { format!("{pkg}.{cont}") };
                owners.contains(&owner) || owner.strip_suffix(".Companion").is_some_and(|o| owners.contains(o))
            })
            .collect()
    }

    /// A class's direct supertypes: from a jar, the names its class file gives; from source, the
    /// names as written, resolved from the declaring file. Plus the implicit root
    /// (`java.lang.Object`, or `kotlin.Any` for Kotlin source).
    fn supertypes(&self, u: usize, i: u32) -> Vec<(usize, u32)> {
        let t = &self.units[u].table;
        let s = &t.syms[i as usize];
        let names: Vec<&str> = t.strs.get(s.receiver).split(',').filter(|n| !n.is_empty()).collect();
        let types = |v: Vec<(usize, u32)>| v.into_iter().filter(|&(u, i)| self.sym(u, i).kind.is_type()).collect::<Vec<_>>();
        let mut out = Vec::new();
        let root = if self.units[u].lib {
            "java.lang.Object"
        } else {
            let path = PathBuf::from(t.files.get(s.file as usize).map_or("", |f| t.strs.get(f.path)));
            let lang = Lang::of(&path).unwrap_or(Lang::Kotlin);
            let ctx = FileCtx::parse(&fs::read_to_string(&path).unwrap_or_default(), lang);
            for n in &names {
                let segs: Vec<&str> = n.split('.').collect();
                out.extend(types(self.resolve_ids(&segs, &path, &ctx, None, false).0));
            }
            if lang == Lang::Kotlin { "kotlin.Any" } else { "java.lang.Object" }
        };
        if self.units[u].lib {
            for n in &names {
                out.extend(types(self.by_fqn(n)));
            }
        }
        if self.fqn_of(u, i) != root {
            out.extend(types(self.by_fqn(root)));
        }
        out
    }

    /// Members named `name` of the nearest supertypes of `classes` that declare one.
    fn inherited(&self, classes: &[(usize, u32)], name: &str) -> Vec<(usize, u32)> {
        let mut seen: HashSet<(usize, u32)> = classes.iter().copied().collect();
        let mut level: Vec<(usize, u32)> = classes.iter().flat_map(|&(u, i)| self.supertypes(u, i)).filter(|c| seen.insert(*c)).collect();
        // ponytail: 64 classes at most; Android's deepest chains are about 10 levels.
        while !level.is_empty() && seen.len() < 64 {
            let found = self.own_members(&level, name);
            if !found.is_empty() {
                return found;
            }
            level = level.iter().flat_map(|&(u, i)| self.supertypes(u, i)).filter(|c| seen.insert(*c)).collect();
        }
        Vec::new()
    }

    fn resolve_simple(&self, name: &str, file: &Path, ctx: &FileCtx, enclosing: Option<(usize, u32)>, sup: bool) -> (Vec<(usize, u32)>, &'static str) {
        if let (Some(c), true) = (enclosing, sup) {
            return (self.inherited(&[c], name), "inherited");
        }
        for imp in ctx.imports.iter().filter(|i| !i.star) {
            let last = imp.path.rsplit('.').next().unwrap_or(&imp.path);
            if imp.alias.as_deref() == Some(name) || (imp.alias.is_none() && last == name) {
                let hits = self.by_fqn(&imp.path);
                if !hits.is_empty() {
                    return (self.prefer_types(hits), "import");
                }
            }
        }
        let all = self.named(name);
        let sym = |u: usize, i: u32| self.sym(u, i);
        let s = |u: usize, id: u32| self.units[u].table.strs.get(id);
        if let Some(fid) = self.source_file(file) {
            let here: Vec<_> = all.iter().copied().filter(|&(u, i)| u == 0 && sym(u, i).file == fid).collect();
            if !here.is_empty() {
                return (self.prefer_types(here), "file");
            }
        }
        if let Some(c) = enclosing {
            let up = self.inherited(&[c], name);
            if !up.is_empty() {
                return (up, "inherited");
            }
        }
        if all.is_empty() {
            return (all, "name");
        }
        let top_in = |pkgs: &[&str]| -> Vec<(usize, u32)> {
            all.iter().copied().filter(|&(u, i)| s(u, sym(u, i).container).is_empty() && pkgs.contains(&s(u, sym(u, i).pkg))).collect()
        };
        let same = top_in(&[ctx.pkg.as_str()]);
        if !same.is_empty() {
            return (self.prefer_types(same), "package");
        }
        let stars: Vec<&str> = ctx.imports.iter().filter(|i| i.star).map(|i| i.path.as_str()).collect();
        let mut star: Vec<_> = top_in(&stars);
        // `import a.b.Outer.*` brings Outer's members and nested classes.
        star.extend(all.iter().copied().filter(|&(u, i)| {
            let c = s(u, sym(u, i).container);
            !c.is_empty() && stars.iter().any(|p| *p == format!("{}.{c}", s(u, sym(u, i).pkg)))
        }));
        if !star.is_empty() {
            return (self.prefer_types(star), "star-import");
        }
        // In order: Kotlin's `kotlin.String` comes before `java.lang.String`.
        for pkg in ctx.lang.default_imports() {
            let found = top_in(&[pkg]);
            if !found.is_empty() {
                return (self.prefer_types(found), "default-import");
            }
        }
        let mut all = self.prefer_types(all);
        all.sort_by_key(|&(u, _)| self.units[u].lib);
        all.truncate(20);
        (all, "name")
    }

    /// `Counter()` names both the class and its constructors; the class is the answer.
    fn prefer_types(&self, mut v: Vec<(usize, u32)>) -> Vec<(usize, u32)> {
        let kind = |&(u, i): &(usize, u32)| self.units[u].table.syms[i as usize].kind;
        if v.iter().any(|x| kind(x).is_type()) {
            v.retain(|x| kind(x) != Kind::Constructor);
        }
        v
    }

    /// A library unit of `n` generated symbols, for the completion bench at the spec's 1M.
    pub fn synthetic(n: usize, seed: u64) -> Index {
        const WORDS: [&str; 64] = [
            "Main", "Activity", "View", "Model", "Adapter", "Holder", "List", "Item", "Fragment", "Service", "Manager", "Factory", "Builder", "Helper",
            "Util", "Data", "Repository", "Source", "Remote", "Local", "Cache", "Network", "Client", "Request", "Response", "Event", "State", "Action",
            "Screen", "Card", "Button", "Text", "Image", "Layout", "Content", "Provider", "Receiver", "Worker", "Task", "Job", "Session", "User",
            "Account", "Profile", "Settings", "Config", "Theme", "Color", "Shape", "Path", "Node", "Tree", "Graph", "Map", "Set", "Queue", "Stack",
            "Buffer", "Stream", "Reader", "Writer", "Parser", "Token", "Index",
        ];
        let mut x = seed | 1;
        let mut rnd = move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        let mut t = Table::new();
        t.add_file("synthetic.jar", 0, 0, "", &[]);
        for k in 0..n {
            let r = rnd();
            let words = 1 + (r % 3) as usize;
            let mut name = String::new();
            for _ in 0..words {
                name.push_str(WORDS[(rnd() % 64) as usize]);
            }
            let kind = match r >> 8 & 3 {
                0 => Kind::Class,
                1 => Kind::Field,
                _ => Kind::Function,
            };
            if kind != Kind::Class {
                let mut c = name.chars();
                let first = c.next().map(|f| f.to_ascii_lowercase()).unwrap_or('x');
                name = format!("{first}{}{}", c.as_str(), k % 97);
            }
            let pkg = format!("dev.synthetic.p{}", (r >> 16) % 500);
            let d = Decl { name, kind, vis: Vis::Public, container: String::new(), sig: String::new(), receiver: String::new(), start: 0, end: 0, line: 0, col: 0 };
            t.add_sym(0, &pkg, &d);
        }
        t.rebuild();
        t.shrink();
        let mut units = vec![Unit { lib: false, table: Table::new() }];
        units[0].table.rebuild();
        units.push(Unit { lib: true, table: t });
        Index { units, sources_cache: None, dirty: false, report: OpenReport::default() }
    }

    /// `n` live symbols picked by a seeded generator (project symbols only, or any), for benches.
    pub fn sample(&self, n: usize, project_only: bool, seed: u64) -> Vec<Hit> {
        let pool: Vec<(usize, u32)> = self
            .units
            .iter()
            .enumerate()
            .filter(|(_, u)| !(project_only && u.lib))
            .flat_map(|(ui, u)| (0..u.table.syms.len() as u32).filter(|&i| u.table.alive(i)).map(move |i| (ui, i)))
            .collect();
        let mut x = seed | 1;
        (0..n.min(pool.len()))
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                let (u, i) = pool[(x % pool.len() as u64) as usize];
                self.hit(u, i, None)
            })
            .collect()
    }

    /// Re-sort every table, for the bench's rebuild figure.
    pub fn rebuild_all(&mut self) {
        for u in &mut self.units {
            u.table.rebuild();
        }
    }
}

/// Query split where a hump starts: "MAc" → ["M", "Ac"].
fn hump_segments(q: &[u8]) -> Vec<&[u8]> {
    let mut out = Vec::new();
    let mut start = 0;
    for i in 1..q.len() {
        if q[i].is_ascii_uppercase() {
            out.push(&q[start..i]);
            start = i;
        }
    }
    if !q.is_empty() {
        out.push(&q[start..]);
    }
    out
}

/// Each segment is a case-insensitive prefix of the name's hump of the same index.
fn hump_match(name: &[u8], segs: &[&[u8]]) -> bool {
    let starts: Vec<usize> = table::humps(name).collect();
    if starts.len() < segs.len() {
        return false;
    }
    segs.iter().enumerate().all(|(k, seg)| {
        let from = starts[k];
        let to = starts.get(k + 1).copied().unwrap_or(name.len());
        to - from >= seg.len() && name[from..from + seg.len()].eq_ignore_ascii_case(seg)
    })
}

/// The identifier around byte `col` of `line`, with any `a.b.` qualifier before it, and whether
/// that qualifier was `super.` (`this.` and `super.` are dropped). None when the column is not on
/// an identifier.
fn name_at(line: &str, col: usize) -> Option<(String, bool)> {
    let b = line.as_bytes();
    let id = |c: u8| c.is_ascii_alphanumeric() || c == b'_' || c >= 0x80;
    if !b.get(col).is_some_and(|&c| id(c)) {
        return None;
    }
    let mut s = col;
    while s > 0 && (id(b[s - 1]) || (b[s - 1] == b'.' && s >= 2 && id(b[s - 2]))) {
        s -= 1;
    }
    let mut e = col;
    while e < b.len() && id(b[e]) {
        e += 1;
    }
    let mut name = line.get(s..e)?.trim_start_matches('.');
    let sup = name.starts_with("super.");
    for p in ["this.", "super."] {
        name = name.strip_prefix(p).unwrap_or(name);
    }
    (!name.is_empty() && !name.starts_with(|c: char| c.is_ascii_digit())).then(|| (name.to_string(), sup))
}

fn with_parsers<R>(f: impl FnOnce(&mut source::Parsers) -> R) -> R {
    thread_local! {
        static PARSERS: std::cell::RefCell<source::Parsers> = std::cell::RefCell::new(source::Parsers::new());
    }
    PARSERS.with(|p| f(&mut p.borrow_mut()))
}

impl Lang {
    fn default_imports(self) -> &'static [&'static str] {
        match self {
            // Kotlin's default imports on the JVM (kotlinlang.org "Packages and imports").
            Lang::Kotlin => &[
                "kotlin",
                "kotlin.annotation",
                "kotlin.collections",
                "kotlin.comparisons",
                "kotlin.io",
                "kotlin.ranges",
                "kotlin.sequences",
                "kotlin.text",
                "java.lang",
                "kotlin.jvm",
            ],
            Lang::Java => &["java.lang"],
        }
    }
}

#[derive(Debug, PartialEq)]
struct Import {
    path: String,
    alias: Option<String>,
    star: bool,
}

/// A file's package and imports, read line by line (no parse needed for these).
#[derive(Debug)]
struct FileCtx {
    lang: Lang,
    pkg: String,
    imports: Vec<Import>,
}

impl FileCtx {
    fn parse(text: &str, lang: Lang) -> FileCtx {
        let mut c = FileCtx { lang, pkg: String::new(), imports: Vec::new() };
        for line in text.lines() {
            let l = line.trim().trim_end_matches(';').trim();
            if let Some(p) = l.strip_prefix("package ") {
                c.pkg = p.split_whitespace().collect();
            } else if let Some(rest) = l.strip_prefix("import ") {
                let rest = rest.strip_prefix("static ").unwrap_or(rest).trim();
                let (path, alias) = match rest.split_once(" as ") {
                    Some((p, a)) => (p.trim(), Some(a.trim().to_string())),
                    None => (rest, None),
                };
                let path: String = path.split_whitespace().collect();
                match path.strip_suffix(".*") {
                    Some(p) => c.imports.push(Import { path: p.to_string(), alias: None, star: true }),
                    None => c.imports.push(Import { path, alias, star: false }),
                }
            } else if l.starts_with("class ") || l.contains(" class ") || l.starts_with("fun ") || l.starts_with("public ") || l.starts_with("object ") {
                // Imports come before the first declaration.
                break;
            }
        }
        c
    }
}

/// A jar's table from the cache, or read now. Returns (table, from cache, class files skipped).
fn load_jar(jar: &Path, cache_root: Option<&Path>, threads: usize) -> Result<(Table, bool, usize), String> {
    let (mtime, size) = stat(jar).ok_or("not found")?;
    let ps = jar.to_string_lossy().into_owned();
    let cache = cache_root.map(|c| c.join("jars").join(format!("{:016x}.bin", fnv(&[ps.as_bytes(), &size.to_le_bytes(), &mtime.to_le_bytes()]))));
    if let Some(t) = cache.as_ref().and_then(|p| fs::read(p).ok()).and_then(|b| Table::from_bytes(&b))
        && t.files.first().is_some_and(|f| t.strs.get(f.path) == ps && f.mtime == mtime && f.size == size)
    {
        return Ok((t, true, 0));
    }
    let bytes = fs::read(jar).map_err(|e| e.to_string())?;
    let mut errors = Vec::new();
    let classes = classfile::archive_par(&bytes, &mut errors, threads)?;
    let mut t = Table::new();
    t.add_file(&ps, mtime, size, "", &[]);
    let builtins = jar.file_name().is_some_and(|n| n.to_string_lossy().starts_with("kotlin-stdlib")).then(classfile::kotlin_builtins);
    for c in classes.iter().chain(builtins.iter().flatten()) {
        for d in &c.decls {
            t.add_sym(0, &c.pkg, d);
        }
    }
    t.rebuild();
    t.shrink();
    if let Some(p) = cache {
        write_atomic(&p, &t.to_bytes());
    }
    Ok((t, false, errors.len()))
}

#[cfg(test)]
mod tests;
