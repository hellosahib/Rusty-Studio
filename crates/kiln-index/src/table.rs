//! One unit's symbols (a jar, or the project's sources): interned strings in one arena, fixed-size
//! symbol records, and two sorted orders (lowercase name, camel-hump initials) for prefix search.
//! Files that change are tombstoned and their new symbols go to an unsorted tail until the next
//! [`Table::rebuild`].

use std::collections::HashMap;
use std::hash::{Hash, Hasher};

/// What a declaration is. The order is the on-disk value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Class,
    Interface,
    Enum,
    Object,
    Annotation,
    TypeAlias,
    Function,
    Constructor,
    Property,
    Field,
    EnumEntry,
}

const KINDS: [Kind; 11] = [
    Kind::Class,
    Kind::Interface,
    Kind::Enum,
    Kind::Object,
    Kind::Annotation,
    Kind::TypeAlias,
    Kind::Function,
    Kind::Constructor,
    Kind::Property,
    Kind::Field,
    Kind::EnumEntry,
];

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Class => "class",
            Kind::Interface => "interface",
            Kind::Enum => "enum",
            Kind::Object => "object",
            Kind::Annotation => "annotation",
            Kind::TypeAlias => "typealias",
            Kind::Function => "function",
            Kind::Constructor => "constructor",
            Kind::Property => "property",
            Kind::Field => "field",
            Kind::EnumEntry => "enum_entry",
        }
    }
    pub fn is_type(self) -> bool {
        matches!(self, Kind::Class | Kind::Interface | Kind::Enum | Kind::Object | Kind::Annotation | Kind::TypeAlias)
    }
    fn from_u8(v: u8) -> Option<Kind> {
        KINDS.get(v as usize).copied()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Vis {
    Public,
    Protected,
    Internal,
    Package,
    Private,
}

const VIS: [Vis; 5] = [Vis::Public, Vis::Protected, Vis::Internal, Vis::Package, Vis::Private];

impl Vis {
    pub fn as_str(self) -> &'static str {
        match self {
            Vis::Public => "public",
            Vis::Protected => "protected",
            Vis::Internal => "internal",
            Vis::Package => "package",
            Vis::Private => "private",
        }
    }
}

/// One declaration, as the parsers hand it over (owned strings, before interning).
#[derive(Clone, Debug, PartialEq)]
pub struct Decl {
    pub name: String,
    pub kind: Kind,
    pub vis: Vis,
    /// Enclosing declarations inside the package: "Outer.Inner", "" at top level.
    pub container: String,
    pub sig: String,
    /// The receiver type of an extension function or property: "List<T>".
    pub receiver: String,
    /// The whole declaration's byte range, and the name's 0-based line and byte column.
    pub start: u32,
    pub end: u32,
    pub line: u32,
    pub col: u32,
}

/// Interned strings: id 0 is "". `ends[i]` is where string i ends in `bytes`.
pub(crate) struct Strs {
    bytes: Vec<u8>,
    ends: Vec<u32>,
    /// Hash → id; built on the first intern after a load (jar tables never need it). A hash
    /// collision just stores the string twice.
    map: HashMap<u64, u32>,
}

fn hash(s: &[u8]) -> u64 {
    let mut h = std::hash::DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}

impl Default for Strs {
    fn default() -> Strs {
        Strs { bytes: Vec::new(), ends: vec![0], map: HashMap::from([(hash(b""), 0)]) }
    }
}

impl Strs {
    pub fn bytes(&self, id: u32) -> &[u8] {
        let i = id as usize;
        let start = if i == 0 { 0 } else { self.ends[i - 1] as usize };
        &self.bytes[start..self.ends[i] as usize]
    }
    pub fn get(&self, id: u32) -> &str {
        // Valid UTF-8: interned from &str, or checked on load.
        std::str::from_utf8(self.bytes(id)).unwrap_or("")
    }
    pub fn intern(&mut self, s: &str) -> u32 {
        if self.map.is_empty() {
            for id in 0..self.ends.len() as u32 {
                self.map.entry(hash(self.bytes(id))).or_insert(id);
            }
        }
        let h = hash(s.as_bytes());
        if let Some(&id) = self.map.get(&h)
            && self.bytes(id) == s.as_bytes()
        {
            return id;
        }
        let id = self.ends.len() as u32;
        self.bytes.extend_from_slice(s.as_bytes());
        self.ends.push(self.bytes.len() as u32);
        self.map.entry(h).or_insert(id);
        id
    }
    pub fn byte_len(&self) -> usize {
        self.bytes.len()
    }
    fn heap_bytes(&self) -> usize {
        self.bytes.capacity() + self.ends.capacity() * 4 + self.map.capacity() * 16
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Sym {
    pub name: u32,
    pub pkg: u32,
    pub container: u32,
    pub sig: u32,
    pub receiver: u32,
    pub file: u32,
    pub start: u32,
    pub end: u32,
    pub line: u32,
    pub col: u32,
    pub kind: Kind,
    pub vis: Vis,
}

/// A source file, or for a jar the jar itself. Its symbols are `first..first + count`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct FileRec {
    pub path: u32,
    pub mtime: u64,
    pub size: u64,
    pub first: u32,
    pub count: u32,
    pub alive: bool,
}

#[derive(Default)]
pub(crate) struct Table {
    pub strs: Strs,
    pub syms: Vec<Sym>,
    pub files: Vec<FileRec>,
    /// Symbol indices by the first 8 lowercase bytes of the name, and by the first 8 lowercase
    /// camel-hump initials.
    pub by_name: Vec<u32>,
    pub by_hump: Vec<u32>,
    /// Symbols added since the last sort, scanned linearly.
    pub tail: Vec<u32>,
    pub dead: usize,
}

/// The first 8 bytes of `s`, ASCII-lowercased, as a big-endian key (so u64 order = byte order).
pub(crate) fn key8(s: impl IntoIterator<Item = u8>) -> (u64, usize) {
    let mut k = 0u64;
    let mut n = 0;
    for b in s.into_iter().take(8) {
        k |= (b.to_ascii_lowercase() as u64) << (56 - 8 * n);
        n += 1;
    }
    (k, n)
}

/// The key range of everything starting with the `n`-byte key `k`.
pub(crate) fn key_range(k: u64, n: usize) -> (u64, Option<u64>) {
    if n == 0 {
        return (0, None);
    }
    (k, k.checked_add(1u64 << (64 - 8 * n)))
}

/// Byte offsets where a camel hump starts: the first character, an upper-case letter after a
/// lower-case one or a digit, the last capital of a run before a lower-case letter ("URLConnection"
/// → U, C), and a letter after `_` or `$`.
pub fn humps(name: &[u8]) -> impl Iterator<Item = usize> + '_ {
    (0..name.len()).filter(move |&i| {
        let c = name[i];
        if i == 0 {
            return c != b'_' && c != b'$';
        }
        let p = name[i - 1];
        if !c.is_ascii_alphanumeric() {
            return false;
        }
        if p == b'_' || p == b'$' {
            return true;
        }
        if c.is_ascii_uppercase() {
            let next_lower = name.get(i + 1).is_some_and(|n| n.is_ascii_lowercase());
            return p.is_ascii_lowercase() || p.is_ascii_digit() || (p.is_ascii_uppercase() && next_lower);
        }
        false
    })
}

pub(crate) fn initials(name: &[u8]) -> impl Iterator<Item = u8> + '_ {
    humps(name).map(|i| name[i].to_ascii_lowercase())
}

impl Table {
    pub fn new() -> Table {
        Table::default()
    }

    /// Append one file's declarations (to the tail; [`Table::rebuild`] sorts them in).
    pub fn add_file(&mut self, path: &str, mtime: u64, size: u64, pkg: &str, decls: &[Decl]) -> u32 {
        let file = self.files.len() as u32;
        let path = self.strs.intern(path);
        let pkg = self.strs.intern(pkg);
        let first = self.syms.len() as u32;
        for d in decls {
            let s = Sym {
                name: self.strs.intern(&d.name),
                pkg,
                container: self.strs.intern(&d.container),
                sig: self.strs.intern(&d.sig),
                receiver: self.strs.intern(&d.receiver),
                file,
                start: d.start,
                end: d.end,
                line: d.line,
                col: d.col,
                kind: d.kind,
                vis: d.vis,
            };
            self.tail.push(self.syms.len() as u32);
            self.syms.push(s);
        }
        self.files.push(FileRec { path, mtime, size, first, count: decls.len() as u32, alive: true });
        file
    }

    /// A jar's classes each carry their own package, so they are added symbol by symbol.
    pub fn add_sym(&mut self, file: u32, pkg: &str, d: &Decl) {
        let s = Sym {
            name: self.strs.intern(&d.name),
            pkg: self.strs.intern(pkg),
            container: self.strs.intern(&d.container),
            sig: self.strs.intern(&d.sig),
            receiver: self.strs.intern(&d.receiver),
            file,
            start: d.start,
            end: d.end,
            line: d.line,
            col: d.col,
            kind: d.kind,
            vis: d.vis,
        };
        self.tail.push(self.syms.len() as u32);
        self.syms.push(s);
        if let Some(f) = self.files.get_mut(file as usize) {
            f.count += 1;
        }
    }

    pub fn kill_file(&mut self, file: u32) {
        if let Some(f) = self.files.get_mut(file as usize)
            && f.alive
        {
            f.alive = false;
            self.dead += f.count as usize;
        }
    }

    pub fn alive(&self, sym: u32) -> bool {
        let s = &self.syms[sym as usize];
        self.files.get(s.file as usize).is_some_and(|f| f.alive)
    }

    /// Rebuild when the tail or the tombstones grow past what a linear scan should cost.
    /// ponytail: a full re-sort (about 0.2 s per million symbols); per-file runs merged in place
    /// if sources ever get that big.
    pub fn maybe_rebuild(&mut self) {
        if self.tail.len() > 4096 || self.dead > self.syms.len() / 4 {
            self.rebuild();
        }
    }

    /// Drop dead files and their strings, and sort everything.
    pub fn rebuild(&mut self) {
        if self.dead > 0 {
            let old = std::mem::replace(self, Table::new());
            for f in old.files.iter().filter(|f| f.alive) {
                let file = self.files.len() as u32;
                let path = self.strs.intern(old.strs.get(f.path));
                let first = self.syms.len() as u32;
                for s in &old.syms[f.first as usize..(f.first + f.count) as usize] {
                    let mut t = *s;
                    for id in [&mut t.name, &mut t.pkg, &mut t.container, &mut t.sig, &mut t.receiver] {
                        *id = self.strs.intern(old.strs.get(*id));
                    }
                    t.file = file;
                    self.syms.push(t);
                }
                self.files.push(FileRec { path, first, ..*f });
            }
        }
        // The interner's map is only for building; drop it, it comes back on the next intern.
        self.strs.map = HashMap::new();
        let n = self.syms.len() as u32;
        let strs = &self.strs;
        let syms = &self.syms;
        self.by_name = (0..n).collect();
        self.by_name.sort_by_cached_key(|&i| (key8(strs.bytes(syms[i as usize].name).iter().copied()).0, i));
        self.by_hump = (0..n).collect();
        self.by_hump.sort_by_cached_key(|&i| (key8(initials(strs.bytes(syms[i as usize].name))).0, i));
        self.tail.clear();
        self.dead = 0;
    }

    /// Candidate symbols whose lowercase name starts with `prefix` (first 8 bytes compared;
    /// callers check the rest), then the tail.
    pub fn name_range(&self, prefix: &[u8]) -> &[u32] {
        let (k, n) = key8(prefix.iter().copied());
        let key = |i: &u32| key8(self.strs.bytes(self.syms[*i as usize].name).iter().copied()).0;
        range(&self.by_name, k, n, key)
    }

    pub fn hump_range(&self, initials_lc: &[u8]) -> &[u32] {
        let (k, n) = key8(initials_lc.iter().copied());
        let key = |i: &u32| key8(initials(self.strs.bytes(self.syms[*i as usize].name))).0;
        range(&self.by_hump, k, n, key)
    }

    pub fn heap_bytes(&self) -> usize {
        self.strs.heap_bytes()
            + self.syms.capacity() * std::mem::size_of::<Sym>()
            + self.files.capacity() * std::mem::size_of::<FileRec>()
            + (self.by_name.capacity() + self.by_hump.capacity() + self.tail.capacity()) * 4
    }

    /// Release growth slack after a build (a Vec doubles, so up to half can be spare).
    pub fn shrink(&mut self) {
        self.strs.bytes.shrink_to_fit();
        self.strs.ends.shrink_to_fit();
        self.syms.shrink_to_fit();
        self.files.shrink_to_fit();
        self.by_name.shrink_to_fit();
        self.by_hump.shrink_to_fit();
    }
}

fn range(sorted: &[u32], k: u64, n: usize, key: impl Fn(&u32) -> u64) -> &[u32] {
    let (lo, hi) = key_range(k, n);
    let a = sorted.partition_point(|i| key(i) < lo);
    let b = match hi {
        Some(hi) => sorted.partition_point(|i| key(i) < hi),
        None => sorted.len(),
    };
    &sorted[a..b.max(a)]
}

// ---- on-disk form ----

const MAGIC: &[u8; 8] = b"KILNIDX\0";
// 2: classes keep their supertypes; facade parts, facade private statics and Kotlin built-ins.
// 3: Kotlin-mangled method names (`Text-Nvy7gAk`) stored as source names; `-impl` left out.
// 4: Kotlin functions carry their source signature from `@kotlin.Metadata`.
// 5: overloads that metadata names without a descriptor keep the descriptor's signature.
const VERSION: u32 = 5;

impl Table {
    /// The table as bytes. Call after [`Table::rebuild`] so there is no tail or tombstone.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut o = Vec::with_capacity(self.heap_bytes());
        o.extend_from_slice(MAGIC);
        let u32s = |o: &mut Vec<u8>, v: &[u32]| {
            o.extend_from_slice(&(v.len() as u32).to_le_bytes());
            for x in v {
                o.extend_from_slice(&x.to_le_bytes());
            }
        };
        o.extend_from_slice(&VERSION.to_le_bytes());
        u32s(&mut o, &self.strs.ends);
        o.extend_from_slice(&(self.strs.bytes.len() as u32).to_le_bytes());
        o.extend_from_slice(&self.strs.bytes);
        o.extend_from_slice(&(self.syms.len() as u32).to_le_bytes());
        for s in &self.syms {
            for v in [s.name, s.pkg, s.container, s.sig, s.receiver, s.file, s.start, s.end, s.line, s.col] {
                o.extend_from_slice(&v.to_le_bytes());
            }
            o.push(s.kind as u8);
            o.push(s.vis as u8);
        }
        o.extend_from_slice(&(self.files.len() as u32).to_le_bytes());
        for f in &self.files {
            o.extend_from_slice(&f.path.to_le_bytes());
            o.extend_from_slice(&f.mtime.to_le_bytes());
            o.extend_from_slice(&f.size.to_le_bytes());
            o.extend_from_slice(&f.first.to_le_bytes());
            o.extend_from_slice(&f.count.to_le_bytes());
            o.push(f.alive as u8);
        }
        u32s(&mut o, &self.by_name);
        u32s(&mut o, &self.by_hump);
        o
    }

    /// None for anything that is not a well-formed table of this version: a corrupt cache is
    /// treated as absent, never trusted.
    pub fn from_bytes(b: &[u8]) -> Option<Table> {
        let mut r = Rd { b, i: 0 };
        if r.take(8)? != MAGIC || r.u32()? != VERSION {
            return None;
        }
        let ends = r.u32s()?;
        let blen = r.u32()? as usize;
        let bytes = r.take(blen)?.to_vec();
        // Ends must rise within the arena, start at "", and every string must be UTF-8.
        if ends.first() != Some(&0) || ends.windows(2).any(|w| w[0] > w[1]) || *ends.last()? as usize != blen {
            return None;
        }
        let mut start = 0;
        for &e in &ends {
            std::str::from_utf8(&bytes[start..e as usize]).ok()?;
            start = e as usize;
        }
        let nstr = ends.len() as u32;
        let n = r.u32()? as usize;
        let mut syms = Vec::with_capacity(n.min(b.len() / 42));
        for _ in 0..n {
            let mut v = [0u32; 10];
            for x in &mut v {
                *x = r.u32()?;
            }
            let kind = Kind::from_u8(r.u8()?)?;
            let vis = *VIS.get(r.u8()? as usize)?;
            if v[..5].iter().any(|&id| id >= nstr) {
                return None;
            }
            let [name, pkg, container, sig, receiver, file, start, end, line, col] = v;
            syms.push(Sym { name, pkg, container, sig, receiver, file, start, end, line, col, kind, vis });
        }
        let nf = r.u32()? as usize;
        let mut files = Vec::with_capacity(nf.min(b.len() / 29));
        for _ in 0..nf {
            let f = FileRec { path: r.u32()?, mtime: r.u64()?, size: r.u64()?, first: r.u32()?, count: r.u32()?, alive: r.u8()? != 0 };
            if f.path >= nstr || (f.first as u64 + f.count as u64) > n as u64 {
                return None;
            }
            files.push(f);
        }
        if syms.iter().any(|s| s.file as usize >= nf) {
            return None;
        }
        let by_name = r.u32s()?;
        let by_hump = r.u32s()?;
        if by_name.len() != n || by_hump.len() != n || by_name.iter().chain(&by_hump).any(|&i| i as usize >= n) || r.i != b.len() {
            return None;
        }
        Some(Table { strs: Strs { bytes, ends, map: HashMap::new() }, syms, files, by_name, by_hump, tail: Vec::new(), dead: 0 })
    }
}

struct Rd<'a> {
    b: &'a [u8],
    i: usize,
}

impl<'a> Rd<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let s = self.b.get(self.i..self.i.checked_add(n)?)?;
        self.i += n;
        Some(s)
    }
    fn u8(&mut self) -> Option<u8> {
        Some(self.take(1)?[0])
    }
    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }
    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }
    fn u32s(&mut self) -> Option<Vec<u32>> {
        let n = self.u32()? as usize;
        let raw = self.take(n.checked_mul(4)?)?;
        Some(raw.as_chunks::<4>().0.iter().map(|c| u32::from_le_bytes(*c)).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decl(name: &str, kind: Kind) -> Decl {
        Decl { name: name.into(), kind, vis: Vis::Public, container: String::new(), sig: String::new(), receiver: String::new(), start: 0, end: 1, line: 0, col: 0 }
    }

    #[test]
    fn hump_starts() {
        let h = |s: &str| initials(s.as_bytes()).map(|b| b as char).collect::<String>();
        assert_eq!(h("MainActivity"), "ma");
        assert_eq!(h("URLConnection"), "uc");
        assert_eq!(h("MAX_VALUE"), "mv");
        assert_eq!(h("getHTTP2Client"), "ghc");
        assert_eq!(h("_private"), "p");
        assert_eq!(h("x"), "x");
    }

    #[test]
    fn keys_order_like_bytes() {
        let (a, _) = key8(*b"abc");
        let (b, _) = key8(*b"abd");
        let (lo, hi) = key_range(key8(*b"ab").0, 2);
        assert!(lo <= a && a < b && b < hi.unwrap());
        assert_eq!(key_range(u64::MAX, 8).1, None);
    }

    #[test]
    fn roundtrip_and_reject_garbage() {
        let mut t = Table::new();
        t.add_file("/p/A.kt", 7, 9, "a.b", &[decl("Alpha", Kind::Class), decl("beta", Kind::Function)]);
        let f = t.add_file("/p/B.kt", 1, 2, "a.b", &[decl("Gamma", Kind::Class)]);
        t.kill_file(f);
        t.rebuild();
        assert_eq!(t.syms.len(), 2);
        let bytes = t.to_bytes();
        let u = Table::from_bytes(&bytes).unwrap();
        assert_eq!(u.syms, t.syms);
        assert_eq!(u.files, t.files);
        assert_eq!(u.by_name, t.by_name);
        assert_eq!(u.strs.get(u.syms[0].name), "Alpha");
        for cut in 0..bytes.len() {
            assert!(Table::from_bytes(&bytes[..cut]).is_none());
        }
        let mut bad = bytes.clone();
        let at = bad.len() - 5;
        bad[at] = 0xff; // a by_hump index out of range
        assert!(Table::from_bytes(&bad).is_none());
    }

    #[test]
    fn ranges() {
        let mut t = Table::new();
        let ds: Vec<Decl> = ["MainActivity", "MainScope", "Matrix", "mapOf", "MyAdapter", "Zed"].iter().map(|n| decl(n, Kind::Class)).collect();
        t.add_file("/A.kt", 0, 0, "", &ds);
        t.rebuild();
        let names = |r: &[u32]| r.iter().map(|&i| t.strs.get(t.syms[i as usize].name).to_string()).collect::<Vec<_>>();
        let mut m = names(t.name_range(b"ma"));
        m.sort();
        assert_eq!(m, ["MainActivity", "MainScope", "Matrix", "mapOf"]);
        let mut h = names(t.hump_range(b"ma"));
        h.sort();
        assert_eq!(h, ["MainActivity", "MyAdapter"]);
        assert_eq!(t.name_range(b"").len(), 6);
    }
}
