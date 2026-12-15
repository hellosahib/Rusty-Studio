//! Library declarations from jars and AARs. A zip's central directory is read by hand (stored and
//! deflate entries; an AAR's `classes.jar` and `libs/*.jar` are read the same way from memory),
//! and each class file only for its declarations: the constant pool, access flags, this, super,
//! interfaces, fields and methods with their descriptors, the `Signature` attribute, and the
//! class's `@kotlin.Metadata` (its functions' source signatures, [`crate::kmeta`]). Every other
//! attribute, `Code` (method bodies) included, is skipped by its length and never decoded.
//! Every read is bounds-checked: a malformed jar is an error, never a panic.

use crate::table::{Decl, Kind, Vis};

pub type Res<T> = Result<T, String>;

const CLASS_MAX: usize = 16 << 20;
const NESTED_JAR_MAX: usize = 512 << 20;

fn u16le(b: &[u8], at: usize) -> Res<u16> {
    b.get(at..at + 2).map(|s| u16::from_le_bytes([s[0], s[1]])).ok_or_else(|| "truncated zip".to_string())
}

fn u32le(b: &[u8], at: usize) -> Res<u32> {
    b.get(at..at + 4).map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]])).ok_or_else(|| "truncated zip".to_string())
}

pub struct Entry {
    pub name: String,
    method: u16,
    csize: usize,
    size: usize,
    local: usize,
}

/// The central directory of a zip held in memory.
pub fn entries(z: &[u8]) -> Res<Vec<Entry>> {
    // End of central directory: the last "PK\x05\x06" within the final 64 KB + 22 bytes.
    let lo = z.len().saturating_sub(22 + 65535);
    let eocd = (lo..z.len().saturating_sub(21)).rev().find(|&i| z[i..].starts_with(b"PK\x05\x06")).ok_or("not a zip: no end of central directory")?;
    let n = u16le(z, eocd + 10)? as usize;
    let mut at = u32le(z, eocd + 16)? as usize;
    if n == 0xffff || at == 0xffff_ffff {
        return Err("zip64 is not supported".into());
    }
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        if u32le(z, at)? != 0x0201_4b50 {
            return Err("bad central directory entry".into());
        }
        let flags = u16le(z, at + 8)?;
        let method = u16le(z, at + 10)?;
        let csize = u32le(z, at + 20)? as usize;
        let usize_ = u32le(z, at + 24)? as usize;
        let nlen = u16le(z, at + 28)? as usize;
        let xlen = u16le(z, at + 30)? as usize;
        let clen = u16le(z, at + 32)? as usize;
        let local = u32le(z, at + 42)? as usize;
        let name = z.get(at + 46..at + 46 + nlen).ok_or("truncated zip")?;
        if flags & 1 == 0 {
            out.push(Entry { name: String::from_utf8_lossy(name).into_owned(), method, csize, size: usize_, local });
        }
        at += 46 + nlen + xlen + clen;
    }
    Ok(out)
}

/// A zip's entry names, read from its central directory alone (not the whole file).
pub fn names(path: &std::path::Path) -> Res<Vec<String>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let len = f.metadata().map_err(|e| e.to_string())?.len();
    let tail_at = len.saturating_sub(22 + 65535);
    let mut tail = Vec::new();
    f.seek(SeekFrom::Start(tail_at)).and_then(|_| f.read_to_end(&mut tail)).map_err(|e| e.to_string())?;
    let eocd = (0..tail.len().saturating_sub(21)).rev().find(|&i| tail[i..].starts_with(b"PK\x05\x06")).ok_or("not a zip: no end of central directory")?;
    let (n, size, at) = (u16le(&tail, eocd + 10)? as usize, u32le(&tail, eocd + 12)? as usize, u32le(&tail, eocd + 16)? as u64);
    let mut cd = vec![0; size];
    f.seek(SeekFrom::Start(at)).and_then(|_| f.read_exact(&mut cd)).map_err(|e| e.to_string())?;
    let mut out = Vec::with_capacity(n);
    let mut i = 0;
    for _ in 0..n {
        if u32le(&cd, i)? != 0x0201_4b50 {
            return Err("bad central directory entry".into());
        }
        let (nlen, xlen, clen) = (u16le(&cd, i + 28)? as usize, u16le(&cd, i + 30)? as usize, u16le(&cd, i + 32)? as usize);
        out.push(String::from_utf8_lossy(cd.get(i + 46..i + 46 + nlen).ok_or("truncated zip")?).into_owned());
        i += 46 + nlen + xlen + clen;
    }
    Ok(out)
}

/// One entry's bytes, refusing anything over `max` once inflated.
pub fn read(z: &[u8], e: &Entry, max: usize) -> Res<Vec<u8>> {
    if u32le(z, e.local)? != 0x0403_4b50 {
        return Err(format!("{}: bad local header", e.name));
    }
    let start = e.local + 30 + u16le(z, e.local + 26)? as usize + u16le(z, e.local + 28)? as usize;
    let data = z.get(start..start.checked_add(e.csize).ok_or("bad size")?).ok_or_else(|| format!("{}: truncated", e.name))?;
    if e.size > max {
        return Err(format!("{}: {} bytes is over the {max} limit", e.name, e.size));
    }
    match e.method {
        0 => Ok(data.to_vec()),
        8 => miniz_oxide::inflate::decompress_to_vec_with_limit(data, max).map_err(|err| format!("{}: inflate: {err:?}", e.name)),
        m => Err(format!("{}: compression method {m}", e.name)),
    }
}

/// A class's declarations, grouped by package.
#[derive(Debug, Default, PartialEq)]
pub struct ClassDecls {
    pub pkg: String,
    pub decls: Vec<Decl>,
}

/// Every class in a jar or AAR held in memory, class files parsed on `threads` workers. Entries
/// that fail are reported in `errors` and skipped; an archive that is not a zip is an `Err`.
pub fn archive_par(z: &[u8], errors: &mut Vec<String>, threads: usize) -> Res<Vec<ClassDecls>> {
    let all = entries(z)?;
    let (classes, rest): (Vec<&Entry>, Vec<&Entry>) = all.iter().partition(|e| {
        let n = &e.name;
        n.ends_with(".class") && !n.starts_with("META-INF/") && !n.ends_with("module-info.class") && !n.ends_with("package-info.class")
    });
    let parsed = crate::par_map(&classes, threads, |e| read(z, e, CLASS_MAX).and_then(|b| class(&b)));
    let mut out = Vec::new();
    for (e, r) in classes.iter().zip(parsed) {
        match r {
            Ok(Some(c)) => out.push(c),
            Ok(None) => {}
            Err(err) => errors.push(format!("{}: {err}", e.name)),
        }
    }
    // An AAR: its code is in classes.jar, plus libs/*.jar.
    for e in rest.iter().filter(|e| e.name == "classes.jar" || (e.name.starts_with("libs/") && e.name.ends_with(".jar"))) {
        match read(z, e, NESTED_JAR_MAX).and_then(|b| archive_par(&b, errors, threads)) {
            Ok(mut c) => out.append(&mut c),
            Err(err) => errors.push(format!("{}: {err}", e.name)),
        }
    }
    Ok(out)
}

#[cfg(test)]
fn archive(z: &[u8], errors: &mut Vec<String>) -> Res<Vec<ClassDecls>> {
    archive_par(z, errors, 1)
}

// ---- class files ----

struct Cur<'a> {
    b: &'a [u8],
    i: usize,
}

impl<'a> Cur<'a> {
    fn take(&mut self, n: usize) -> Res<&'a [u8]> {
        let s = self.b.get(self.i..self.i.checked_add(n).ok_or("overflow")?).ok_or("truncated class file")?;
        self.i += n;
        Ok(s)
    }
    fn u8(&mut self) -> Res<u8> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> Res<u16> {
        let s = self.take(2)?;
        Ok(u16::from_be_bytes([s[0], s[1]]))
    }
    fn u32(&mut self) -> Res<u32> {
        let s = self.take(4)?;
        Ok(u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
    }
}

const ACC_PUBLIC: u16 = 0x0001;
const ACC_PRIVATE: u16 = 0x0002;
const ACC_PROTECTED: u16 = 0x0004;
const ACC_STATIC: u16 = 0x0008;
const ACC_FINAL: u16 = 0x0010;
const ACC_BRIDGE: u16 = 0x0040;
const ACC_INTERFACE: u16 = 0x0200;
const ACC_ABSTRACT: u16 = 0x0400;
const ACC_SYNTHETIC: u16 = 0x1000;
const ACC_ANNOTATION: u16 = 0x2000;
const ACC_ENUM: u16 = 0x4000;

struct Member {
    access: u16,
    name: String,
    desc: String,
    signature: Option<String>,
}

/// One class file's declarations; None for classes nobody can name (anonymous, local, synthetic,
/// Kotlin multi-file parts).
pub fn class(b: &[u8]) -> Res<Option<ClassDecls>> {
    let mut c = Cur { b, i: 0 };
    if c.u32()? != 0xCAFE_BABE {
        return Err("bad magic".into());
    }
    c.take(4)?; // minor, major
    let n = c.u16()? as usize;
    // Utf8 constants by index, and Class constants' name index.
    let mut utf8: Vec<Option<&[u8]>> = vec![None; n];
    let mut class_name: Vec<u16> = vec![0; n];
    let mut ints: Vec<Option<i32>> = vec![None; n];
    let mut i = 1;
    while i < n {
        let tag = c.u8()?;
        match tag {
            1 => {
                let len = c.u16()? as usize;
                utf8[i] = Some(c.take(len)?);
            }
            7 => class_name[i] = c.u16()?,
            8 | 16 | 19 | 20 => {
                c.take(2)?;
            }
            15 => {
                c.take(3)?;
            }
            3 => {
                let s = c.take(4)?;
                ints[i] = Some(i32::from_be_bytes([s[0], s[1], s[2], s[3]]));
            }
            4 | 9 | 10 | 11 | 12 | 17 | 18 => {
                c.take(4)?;
            }
            // Long and Double take two slots.
            5 | 6 => {
                c.take(8)?;
                i += 1;
            }
            t => return Err(format!("constant pool tag {t}")),
        }
        i += 1;
    }
    let utf = |idx: u16| -> Res<String> {
        let raw = utf8.get(idx as usize).copied().flatten().ok_or_else(|| format!("constant {idx} is not Utf8"))?;
        // Modified UTF-8 differs from UTF-8 only for NUL and supplementary characters, which no
        // declaration name here uses; lossy keeps it total.
        Ok(String::from_utf8_lossy(raw).into_owned())
    };
    let cls = |idx: u16| -> Res<String> { utf(*class_name.get(idx as usize).filter(|&&x| x != 0).ok_or_else(|| format!("constant {idx} is not a Class"))?) };
    let access = c.u16()?;
    let this = cls(c.u16()?)?;
    let sup = c.u16()?;
    let sup = if sup == 0 { None } else { Some(cls(sup)?) };
    let ni = c.u16()?;
    let mut ifaces = Vec::new();
    for _ in 0..ni {
        ifaces.push(cls(c.u16()?)?);
    }
    let members = |c: &mut Cur| -> Res<Vec<Member>> {
        let n = c.u16()?;
        let mut v = Vec::with_capacity(n as usize);
        for _ in 0..n {
            let access = c.u16()?;
            let name = utf(c.u16()?)?;
            let desc = utf(c.u16()?)?;
            let signature = attributes(c, &utf)?;
            v.push(Member { access, name, desc, signature });
        }
        Ok(v)
    };
    let fields = members(&mut c)?;
    let methods = members(&mut c)?;
    let mut annotations = None;
    let signature = attributes_with(&mut c, &utf, &mut annotations)?;
    // Metadata that doesn't decode leaves the descriptors' signatures: never an error.
    let raw = |i: u16| utf8.get(i as usize).copied().flatten();
    let meta = annotations.and_then(|a| kotlin_metadata(a, &raw, &|i| ints.get(i as usize).copied().flatten()));
    Ok(decls(access, &this, sup.as_deref(), &ifaces, signature.as_deref(), &fields, &methods, meta.as_ref()))
}

/// Skips every attribute by its length, keeping only `Signature`'s value.
fn attributes(c: &mut Cur, utf: &dyn Fn(u16) -> Res<String>) -> Res<Option<String>> {
    attributes_with(c, utf, &mut None)
}

/// [`attributes`], also keeping `RuntimeVisibleAnnotations`' body.
fn attributes_with<'a>(c: &mut Cur<'a>, utf: &dyn Fn(u16) -> Res<String>, annotations: &mut Option<&'a [u8]>) -> Res<Option<String>> {
    let n = c.u16()?;
    let mut sig = None;
    for _ in 0..n {
        let name = c.u16()?;
        let len = c.u32()? as usize;
        let body = c.take(len)?;
        if len == 2 && utf(name).is_ok_and(|n| n == "Signature") {
            sig = Some(utf(u16::from_be_bytes([body[0], body[1]]))?);
        } else if utf(name).is_ok_and(|n| n == "RuntimeVisibleAnnotations") {
            *annotations = Some(body);
        }
    }
    Ok(sig)
}

/// Modified UTF-8 (JVMS 4.4.7) as UTF-16 units: NUL is `C0 80`, which `d1`'s bytes need.
fn mutf8(b: &[u8]) -> Vec<u16> {
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let x = b[i] as u16;
        let at = |k: usize| b.get(i + k).map_or(0, |&y| (y & 0x3f) as u16);
        if x & 0x80 == 0 {
            out.push(x);
            i += 1;
        } else if x & 0xE0 == 0xC0 {
            out.push(((x & 0x1f) << 6) | at(1));
            i += 2;
        } else {
            out.push(((x & 0x0f) << 12) | (at(1) << 6) | at(2));
            i += 3;
        }
    }
    out
}

/// The function signatures of `@kotlin.Metadata(k, d1, d2)` among a class's annotations.
fn kotlin_metadata<'a>(b: &[u8], raw: &dyn Fn(u16) -> Option<&'a [u8]>, int: &dyn Fn(u16) -> Option<i32>) -> Option<crate::kmeta::Sigs> {
    let mut c = Cur { b, i: 0 };
    let n = c.u16().ok()?;
    for _ in 0..n {
        let ty = raw(c.u16().ok()?)?;
        let pairs = c.u16().ok()?;
        let (mut k, mut d1, mut d2) = (None, Vec::new(), Vec::new());
        for _ in 0..pairs {
            let name = raw(c.u16().ok()?)?;
            let tag = c.u8().ok()?;
            match (name, tag) {
                (b"k", b'I') => k = int(c.u16().ok()?),
                (b"d1" | b"d2", b'[') => {
                    let m = c.u16().ok()?;
                    for _ in 0..m {
                        if c.u8().ok()? != b's' {
                            return None;
                        }
                        let s = mutf8(raw(c.u16().ok()?)?);
                        if name == b"d1" { d1.push(s) } else { d2.push(String::from_utf16_lossy(&s)) }
                    }
                }
                _ => skip_element(&mut c, tag)?,
            }
        }
        if ty == b"Lkotlin/Metadata;" {
            return crate::kmeta::sigs(k?, &d1, &d2);
        }
    }
    None
}

/// Past one annotation element_value (JVMS 4.7.16.1) whose tag was read.
fn skip_element(c: &mut Cur, tag: u8) -> Option<()> {
    match tag {
        b'B' | b'C' | b'D' | b'F' | b'I' | b'J' | b'S' | b'Z' | b's' | b'c' => drop(c.take(2).ok()?),
        b'e' => drop(c.take(4).ok()?),
        b'@' => {
            c.take(2).ok()?;
            for _ in 0..c.u16().ok()? {
                c.take(2).ok()?;
                let t = c.u8().ok()?;
                skip_element(c, t)?;
            }
        }
        b'[' => {
            for _ in 0..c.u16().ok()? {
                let t = c.u8().ok()?;
                skip_element(c, t)?;
            }
        }
        _ => return None,
    }
    Some(())
}

fn vis(access: u16) -> Vis {
    if access & ACC_PUBLIC != 0 {
        Vis::Public
    } else if access & ACC_PROTECTED != 0 {
        Vis::Protected
    } else if access & ACC_PRIVATE != 0 {
        Vis::Private
    } else {
        Vis::Package
    }
}

#[allow(clippy::too_many_arguments)]
fn decls(access: u16, this: &str, sup: Option<&str>, ifaces: &[String], sig: Option<&str>, fields: &[Member], methods: &[Member], meta: Option<&crate::kmeta::Sigs>) -> Option<ClassDecls> {
    if access & ACC_SYNTHETIC != 0 {
        return None;
    }
    let (pkg, simple) = this.rsplit_once('/').unwrap_or(("", this));
    let segs: Vec<&str> = simple.split('$').collect();
    // Anonymous and local classes ($1, $1Local), and lambdas.
    if segs.iter().any(|s| s.is_empty() || s.starts_with(|c: char| c.is_ascii_digit())) {
        return None;
    }
    let name = segs[segs.len() - 1].to_string();
    // ponytail: Kotlin metadata is not decoded, so a file facade (and a multi-file part,
    // `CollectionsKt___CollectionsKt`) is recognised by its name: its static members become
    // top-level declarations of the package. @JvmName facades stay classes.
    let facade = segs.len() == 1 && name.ends_with("Kt") && access & ACC_INTERFACE == 0;
    let container = segs[..segs.len() - 1].join(".");
    let member_container = if facade { String::new() } else { segs.join(".") };
    let mk = |name: String, kind, vis, container: String, sig: String| Decl { name, kind, vis, container, sig, receiver: String::new(), start: 0, end: 0, line: 0, col: 0 };
    let mut out = Vec::new();
    if !facade {
        let kind = if access & ACC_ANNOTATION != 0 {
            Kind::Annotation
        } else if access & ACC_INTERFACE != 0 {
            Kind::Interface
        } else if access & ACC_ENUM != 0 {
            Kind::Enum
        } else {
            Kind::Class
        };
        let word = match kind {
            Kind::Annotation => "@interface",
            Kind::Interface => "interface",
            Kind::Enum => "enum",
            _ if access & ACC_ABSTRACT != 0 => "abstract class",
            _ => "class",
        };
        let mut s = format!("{word} {name}");
        let generic = sig.and_then(|g| class_sig(g, &mut s));
        if generic.is_none() {
            if let Some(sup) = sup.filter(|s| *s != "java/lang/Object" && !(kind == Kind::Enum && *s == "java/lang/Enum")) {
                s.push_str(" extends ");
                s.push_str(&simple_name(sup));
            }
            if !ifaces.is_empty() && kind != Kind::Annotation {
                s.push_str(if kind == Kind::Interface { " extends " } else { " implements " });
                s.push_str(&ifaces.iter().map(|i| simple_name(i)).collect::<Vec<_>>().join(", "));
            }
        }
        let mut d = mk(name.clone(), kind, vis(access), container, cap(s));
        // A class keeps its supertypes' names in `receiver`, for inherited members.
        d.receiver = sup.into_iter().chain(ifaces.iter().map(String::as_str)).filter(|s| *s != "java/lang/Object").map(|s| s.replace(['/', '$'], ".")).collect::<Vec<_>>().join(",");
        out.push(d);
    }
    for f in fields {
        if f.access & (ACC_SYNTHETIC | ACC_PRIVATE) != 0 || f.name.contains('$') {
            continue;
        }
        let kind = if f.access & ACC_ENUM != 0 { Kind::EnumEntry } else { Kind::Field };
        let mut ty = String::new();
        let ok = Sig::new(f.signature.as_deref().unwrap_or(&f.desc)).ty(&mut ty).is_some();
        if !ok {
            ty = f.desc.clone();
        }
        let s = format!("{}{ty} {}", mods(f.access), f.name);
        out.push(mk(f.name.clone(), kind, vis(f.access), member_container.clone(), cap(s)));
    }
    for m in methods {
        // A facade's private statics include Kotlin's @InlineOnly functions (`apply`, `let`),
        // callable from Kotlin; they are kept, marked private.
        let private = m.access & ACC_PRIVATE != 0 && !(facade && m.access & ACC_STATIC != 0);
        if private || m.access & (ACC_SYNTHETIC | ACC_BRIDGE) != 0 || m.name == "<clinit>" || m.name.contains('$') {
            continue;
        }
        // Kotlin's JVM names: `Text-Nvy7gAk` is `Text` (an inline-class parameter), `box-impl`
        // is the inline class's own plumbing.
        let src = match m.name.split_once('-') {
            Some((_, tail)) if tail.starts_with("impl") => continue,
            Some((n, _)) => n,
            None => m.name.as_str(),
        };
        let (kind, mname) = if m.name == "<init>" { (Kind::Constructor, name.clone()) } else { (Kind::Function, src.to_string()) };
        // Kotlin's own signature when the metadata names this method (by JVM name and descriptor,
        // else by name when it gave no JVM signature).
        let kotlin = meta.and_then(|k| k.get(&(m.name.clone(), Some(m.desc.clone()))).or_else(|| k.get(&(m.name.clone(), None))));
        let s = match kotlin {
            Some(k) if kind == Kind::Function => k.clone(),
            _ => {
                let s = method_sig(m.signature.as_deref(), &m.desc, &mname, kind == Kind::Constructor).unwrap_or_else(|| format!("{mname}{}", m.desc));
                format!("{}{s}", mods(m.access))
            }
        };
        out.push(mk(mname, kind, vis(m.access), member_container.clone(), cap(s)));
    }
    Some(ClassDecls { pkg: pkg.replace('/', "."), decls: out })
}

fn mods(access: u16) -> &'static str {
    match (access & ACC_STATIC != 0, access & ACC_FINAL != 0) {
        (true, true) => "static final ",
        (true, false) => "static ",
        _ => "",
    }
}

fn cap(mut s: String) -> String {
    if s.len() > 200 {
        let mut cut = 200;
        while !s.is_char_boundary(cut) {
            cut -= 1;
        }
        s.truncate(cut);
        s.push('…');
    }
    s
}

/// Kotlin's built-in classes: they have no class file (the compiler maps them to Java types), so
/// a kotlin-stdlib jar gets them added by name.
pub fn kotlin_builtins() -> Vec<ClassDecls> {
    let class = |pkg: &str, names: &[&str]| ClassDecls {
        pkg: pkg.into(),
        decls: names
            .iter()
            .map(|n| Decl { name: n.to_string(), kind: Kind::Class, vis: Vis::Public, container: String::new(), sig: format!("class {n}"), receiver: String::new(), start: 0, end: 0, line: 0, col: 0 })
            .collect(),
    };
    vec![
        class(
            "kotlin",
            &[
                "Any", "Nothing", "Boolean", "Byte", "Short", "Int", "Long", "Float", "Double", "Char", "String", "CharSequence", "Number", "Comparable",
                "Array", "BooleanArray", "ByteArray", "ShortArray", "IntArray", "LongArray", "FloatArray", "DoubleArray", "CharArray", "Throwable", "Enum",
                "Annotation", "Cloneable",
            ],
        ),
        class(
            "kotlin.collections",
            &[
                "Iterable", "MutableIterable", "Collection", "MutableCollection", "List", "MutableList", "Set", "MutableSet", "Map", "MutableMap",
                "Iterator", "MutableIterator", "ListIterator", "MutableListIterator",
            ],
        ),
    ]
}

/// "java/util/Map$Entry" → "Map.Entry".
fn simple_name(internal: &str) -> String {
    internal.rsplit('/').next().unwrap_or(internal).replace('$', ".")
}

/// A reader over a descriptor or generic signature (JVMS 4.3, 4.7.9.1), rendering Java-like text
/// with simple class names.
struct Sig<'a> {
    s: &'a [u8],
    i: usize,
}

impl<'a> Sig<'a> {
    fn new(s: &'a str) -> Self {
        Sig { s: s.as_bytes(), i: 0 }
    }
    fn peek(&self) -> Option<u8> {
        self.s.get(self.i).copied()
    }
    fn next(&mut self) -> Option<u8> {
        let c = self.peek()?;
        self.i += 1;
        Some(c)
    }
    fn until(&mut self, stops: &[u8]) -> Option<&'a str> {
        let start = self.i;
        while !stops.contains(&self.peek()?) {
            self.i += 1;
        }
        std::str::from_utf8(&self.s[start..self.i]).ok()
    }

    fn ty(&mut self, out: &mut String) -> Option<()> {
        let prim = match self.next()? {
            b'B' => "byte",
            b'C' => "char",
            b'D' => "double",
            b'F' => "float",
            b'I' => "int",
            b'J' => "long",
            b'S' => "short",
            b'Z' => "boolean",
            b'V' => "void",
            b'[' => {
                self.ty(out)?;
                out.push_str("[]");
                return Some(());
            }
            b'T' => {
                out.push_str(self.until(b";")?);
                self.next();
                return Some(());
            }
            b'L' => {
                // Outer<A>.Inner<B>;  each part's simple name, joined by dots.
                loop {
                    let part = self.until(b"<.;")?;
                    out.push_str(&simple_name(part));
                    if self.peek()? == b'<' {
                        self.next();
                        out.push('<');
                        let mut first = true;
                        while self.peek()? != b'>' {
                            if !first {
                                out.push_str(", ");
                            }
                            first = false;
                            match self.peek()? {
                                b'*' => {
                                    self.next();
                                    out.push('?');
                                }
                                b'+' => {
                                    self.next();
                                    out.push_str("? extends ");
                                    self.ty(out)?;
                                }
                                b'-' => {
                                    self.next();
                                    out.push_str("? super ");
                                    self.ty(out)?;
                                }
                                _ => self.ty(out)?,
                            }
                        }
                        self.next();
                        out.push('>');
                    }
                    match self.next()? {
                        b';' => return Some(()),
                        b'.' => out.push('.'),
                        _ => return None,
                    }
                }
            }
            _ => return None,
        };
        out.push_str(prim);
        Some(())
    }

    /// `<T:Ljava/lang/Object;U::Ljava/lang/Comparable<TU;>;>` → "<T, U>" (bounds dropped).
    fn type_params(&mut self, out: &mut String) -> Option<()> {
        if self.peek() != Some(b'<') {
            return Some(());
        }
        self.next();
        out.push('<');
        let mut first = true;
        while self.peek()? != b'>' {
            if !first {
                out.push_str(", ");
            }
            first = false;
            out.push_str(self.until(b":")?);
            // The class bound (may be empty), then any interface bounds, each after a ':'.
            let mut skip = String::new();
            while self.peek()? == b':' {
                self.next();
                if matches!(self.peek()?, b'L' | b'T' | b'[') {
                    self.ty(&mut skip)?;
                }
            }
        }
        self.next();
        out.push('>');
        Some(())
    }
}

fn class_sig(sig: &str, out: &mut String) -> Option<()> {
    let mut s = Sig::new(sig);
    let mut tp = String::new();
    s.type_params(&mut tp)?;
    out.push_str(&tp);
    let mut sup = String::new();
    s.ty(&mut sup)?;
    let mut ifaces = Vec::new();
    while s.peek().is_some() {
        let mut t = String::new();
        s.ty(&mut t)?;
        ifaces.push(t);
    }
    if sup != "Object" {
        out.push_str(" extends ");
        out.push_str(&sup);
    }
    if !ifaces.is_empty() {
        out.push_str(" implements ");
        out.push_str(&ifaces.join(", "));
    }
    Some(())
}

/// "<T> List<T> name(T, int)"; constructors drop the return type.
fn method_sig(sig: Option<&str>, desc: &str, name: &str, ctor: bool) -> Option<String> {
    let render = |src: &str| -> Option<String> {
        let mut s = Sig::new(src);
        let mut tp = String::new();
        s.type_params(&mut tp)?;
        if s.next()? != b'(' {
            return None;
        }
        let mut params = Vec::new();
        while s.peek()? != b')' {
            let mut p = String::new();
            s.ty(&mut p)?;
            params.push(p);
        }
        s.next();
        let mut ret = String::new();
        s.ty(&mut ret)?;
        let tp = if tp.is_empty() { tp } else { tp + " " };
        Some(if ctor { format!("{tp}{name}({})", params.join(", ")) } else { format!("{tp}{ret} {name}({})", params.join(", ")) })
    };
    // A Signature can omit synthetic parameters the descriptor has; either is fine to show.
    sig.and_then(render).or_else(|| render(desc))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A class file written by hand: one public method with a deliberately undecodable Code
    /// attribute, a private method, a field with a generic Signature, and a synthetic method.
    pub fn class_bytes(name: &str, sup: &str, extra_access: u16) -> Vec<u8> {
        let mut pool: Vec<Vec<u8>> = Vec::new();
        let utf = |s: &str, pool: &mut Vec<Vec<u8>>| -> u16 {
            let mut e = vec![1];
            e.extend_from_slice(&(s.len() as u16).to_be_bytes());
            e.extend_from_slice(s.as_bytes());
            pool.push(e);
            pool.len() as u16
        };
        let this_n = utf(name, &mut pool);
        pool.push(vec![7, (this_n >> 8) as u8, this_n as u8]);
        let this = pool.len() as u16;
        let sup_n = utf(sup, &mut pool);
        pool.push(vec![7, (sup_n >> 8) as u8, sup_n as u8]);
        let sup_c = pool.len() as u16;
        // A Long constant takes two slots; the next index must skip one.
        pool.push(vec![5, 0, 0, 0, 0, 0, 0, 0, 42]);
        pool.push(Vec::new());
        let greet = utf("greet", &mut pool);
        let greet_d = utf("(Ljava/lang/String;I)Ljava/lang/String;", &mut pool);
        let hidden = utf("hidden", &mut pool);
        let void_d = utf("()V", &mut pool);
        let code = utf("Code", &mut pool);
        let items = utf("items", &mut pool);
        let list_d = utf("Ljava/util/List;", &mut pool);
        let signature = utf("Signature", &mut pool);
        let list_sig = utf("Ljava/util/List<+Ljava/lang/CharSequence;>;", &mut pool);
        let lambda = utf("lambda$greet$0", &mut pool);
        // Kotlin mangles a function taking an inline class (`Text(color: Color)`), and names an
        // inline class's own statics `-impl`.
        let mangled = utf("shout-Ab12Cd3", &mut pool);
        let boxed = utf("box-impl", &mut pool);
        let init = utf("<init>", &mut pool);

        let mut b = vec![0xCA, 0xFE, 0xBA, 0xBE, 0, 0, 0, 52];
        let count = pool.len() as u16 + 1;
        b.extend_from_slice(&count.to_be_bytes());
        for e in &pool {
            b.extend_from_slice(e);
        }
        let be = |b: &mut Vec<u8>, v: u16| b.extend_from_slice(&v.to_be_bytes());
        be(&mut b, 0x0021 | extra_access); // public super
        be(&mut b, this);
        be(&mut b, sup_c);
        be(&mut b, 0); // interfaces
        // fields: List<? extends CharSequence> items
        be(&mut b, 1);
        be(&mut b, 0x0001);
        be(&mut b, items);
        be(&mut b, list_d);
        be(&mut b, 1);
        be(&mut b, signature);
        b.extend_from_slice(&2u32.to_be_bytes());
        be(&mut b, list_sig);
        // methods
        be(&mut b, 6);
        for (acc, n, d) in [(0x0009u16, greet, greet_d), (0x0002, hidden, void_d), (0x1009, lambda, void_d), (0x0001, init, void_d), (0x0009, mangled, greet_d), (0x0009, boxed, void_d)] {
            be(&mut b, acc);
            be(&mut b, n);
            be(&mut b, d);
            be(&mut b, 1);
            be(&mut b, code);
            // Garbage where bytecode would be: decoding it would fail; skipping by length works.
            let body = [0xFFu8, 0xFE, 0xFD, 0xFC, 0xFB, 0xFA, 0x00, 0x01, 0x02];
            b.extend_from_slice(&(body.len() as u32).to_be_bytes());
            b.extend_from_slice(&body);
        }
        be(&mut b, 0); // class attributes
        b
    }

    /// The central directory alone gives the names, as the whole file does.
    #[test]
    fn names_from_the_directory() {
        let jar = zip(&[("java/util/Map$Entry.class", vec![1; 70_000]), ("java/awt/Frame.class", vec![2; 10])], false);
        let f = std::env::temp_dir().join(format!("kiln-names-{}.jar", std::process::id()));
        std::fs::write(&f, &jar).unwrap();
        let all: Vec<String> = entries(&jar).unwrap().into_iter().map(|e| e.name).collect();
        assert_eq!(names(&f).unwrap(), all);
        assert_eq!(all, ["java/util/Map$Entry.class", "java/awt/Frame.class"]);
        std::fs::remove_file(&f).unwrap();
    }

    /// A stored-only zip of (name, bytes); `deflate` compresses entries with miniz.
    pub fn zip(files: &[(&str, Vec<u8>)], deflate: bool) -> Vec<u8> {
        let mut out = Vec::new();
        let mut central = Vec::new();
        for (name, data) in files {
            let (method, body) = if deflate { (8u16, miniz_oxide::deflate::compress_to_vec(data, 6)) } else { (0, data.clone()) };
            let off = out.len() as u32;
            let le16 = |v: &mut Vec<u8>, x: u16| v.extend_from_slice(&x.to_le_bytes());
            let le32 = |v: &mut Vec<u8>, x: u32| v.extend_from_slice(&x.to_le_bytes());
            le32(&mut out, 0x0403_4b50);
            le16(&mut out, 20);
            le16(&mut out, 0);
            le16(&mut out, method);
            le32(&mut out, 0);
            le32(&mut out, 0); // crc (not checked)
            le32(&mut out, body.len() as u32);
            le32(&mut out, data.len() as u32);
            le16(&mut out, name.len() as u16);
            le16(&mut out, 0);
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(&body);
            le32(&mut central, 0x0201_4b50);
            le16(&mut central, 20);
            le16(&mut central, 20);
            le16(&mut central, 0);
            le16(&mut central, method);
            le32(&mut central, 0);
            le32(&mut central, 0);
            le32(&mut central, body.len() as u32);
            le32(&mut central, data.len() as u32);
            le16(&mut central, name.len() as u16);
            le16(&mut central, 0);
            le16(&mut central, 0);
            le16(&mut central, 0);
            le16(&mut central, 0);
            le32(&mut central, 0);
            le32(&mut central, off);
            central.extend_from_slice(name.as_bytes());
        }
        let cd = out.len() as u32;
        out.extend_from_slice(&central);
        out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        out.extend_from_slice(&[0, 0, 0, 0]);
        out.extend_from_slice(&(files.len() as u16).to_le_bytes());
        out.extend_from_slice(&(files.len() as u16).to_le_bytes());
        out.extend_from_slice(&(central.len() as u32).to_le_bytes());
        out.extend_from_slice(&cd.to_le_bytes());
        out.extend_from_slice(&[0, 0]);
        out
    }

    fn rows(c: &ClassDecls) -> Vec<String> {
        c.decls.iter().map(|d| format!("{} {}|{} [{}] {}", d.kind.as_str(), d.container, d.name, d.sig, d.vis.as_str())).collect()
    }

    #[test]
    fn reads_declarations_and_skips_code() {
        let c = class(&class_bytes("dev/kiln/lib/Outer$Inner", "java/lang/Object", 0)).unwrap().unwrap();
        assert_eq!(c.pkg, "dev.kiln.lib");
        assert_eq!(
            rows(&c),
            [
                "class Outer|Inner [class Inner] public",
                "field Outer.Inner|items [List<? extends CharSequence> items] public",
                "function Outer.Inner|greet [static String greet(String, int)] public",
                "constructor Outer.Inner|Inner [Inner()] public",
                "function Outer.Inner|shout [static String shout(String, int)] public",
            ]
        );
    }

    #[test]
    fn kotlin_facade_members_are_top_level() {
        let c = class(&class_bytes("dev/kiln/lib/StringsKt", "java/lang/Object", 0)).unwrap().unwrap();
        assert_eq!(c.decls[0].name, "items");
        assert!(c.decls.iter().all(|d| d.container.is_empty() && d.kind != Kind::Class));
        let part = class(&class_bytes("kotlin/collections/CollectionsKt___CollectionsKt", "java/lang/Object", 0)).unwrap().unwrap();
        assert!(part.decls.iter().all(|d| d.container.is_empty()));
        // A facade keeps its private statics (Kotlin's @InlineOnly functions), marked private.
        assert!(!c.decls.iter().any(|d| d.name == "hidden"), "an instance private stays out");
        assert!(class(&class_bytes("a/Outer$1", "java/lang/Object", 0)).unwrap().is_none());
        assert!(class(&class_bytes("a/Gen", "java/lang/Object", ACC_SYNTHETIC)).unwrap().is_none());
    }

    #[test]
    fn interface_and_enum_kinds() {
        let i = class(&class_bytes("a/Runner", "java/lang/Object", ACC_INTERFACE | ACC_ABSTRACT)).unwrap().unwrap();
        assert_eq!(i.decls[0].kind, Kind::Interface);
        let e = class(&class_bytes("a/Mode", "java/lang/Enum", ACC_ENUM)).unwrap().unwrap();
        assert_eq!(e.decls[0].kind, Kind::Enum);
        assert_eq!(e.decls[0].sig, "enum Mode");
        let s = class(&class_bytes("a/Sub", "a/Base$Inner", 0)).unwrap().unwrap();
        assert_eq!(s.decls[0].sig, "class Sub extends Base.Inner");
        assert_eq!(s.decls[0].receiver, "a.Base.Inner", "supertypes for inherited members");
    }

    #[test]
    fn signatures_render() {
        let m = |sig: Option<&str>, desc: &str| method_sig(sig, desc, "f", false).unwrap();
        assert_eq!(m(None, "([[ILjava/util/Map$Entry;)V"), "void f(int[][], Map.Entry)");
        assert_eq!(m(Some("<T:Ljava/lang/Object;U::Ljava/lang/Comparable<-TU;>;>(TT;Ljava/util/List<*>;)TU;^Ljava/io/IOException;"), "()V"), "<T, U> U f(T, List<?>)");
        assert_eq!(m(Some("(Lkotlin/jvm/functions/Function1<-Ljava/lang/String;Lkotlin/Unit;>;)V"), "()V"), "void f(Function1<? super String, Unit>)");
        assert_eq!(m(Some("()La/Outer<TT;>.Inner<TT;>;"), "()V"), "Outer<T>.Inner<T> f()");
        // A broken Signature falls back to the descriptor.
        assert_eq!(m(Some("(Lbroken"), "(J)Z"), "boolean f(long)");
        let mut s = String::new();
        class_sig("<E:Ljava/lang/Enum<TE;>;>Ljava/lang/Object;Ljava/lang/Comparable<TE;>;", &mut s).unwrap();
        assert_eq!(s, "<E> implements Comparable<E>");
    }

    #[test]
    fn jar_and_aar() {
        let cls = class_bytes("dev/kiln/Hello", "java/lang/Object", 0);
        for deflate in [false, true] {
            let jar = zip(&[("META-INF/MANIFEST.MF", b"x".to_vec()), ("dev/kiln/Hello.class", cls.clone()), ("dev/kiln/Hello$1.class", class_bytes("dev/kiln/Hello$1", "java/lang/Object", 0))], deflate);
            let mut errs = Vec::new();
            let got = archive(&jar, &mut errs).unwrap();
            assert!(errs.is_empty(), "{errs:?}");
            assert_eq!(got.len(), 1, "Hello$1 is anonymous");
            let aar = zip(&[("AndroidManifest.xml", b"<m/>".to_vec()), ("classes.jar", jar.clone()), ("libs/extra.jar", jar)], deflate);
            assert_eq!(archive(&aar, &mut errs).unwrap().len(), 2);
        }
    }

    #[test]
    fn malformed_input_is_an_error_not_a_panic() {
        let cls = class_bytes("dev/kiln/Hello", "java/lang/Object", 0);
        for cut in 0..cls.len() {
            assert!(class(&cls[..cut]).is_err(), "cut at {cut}");
        }
        // Flip every byte in turn: any answer is fine, a panic is not.
        for i in 0..cls.len() {
            let mut b = cls.clone();
            b[i] ^= 0xA5;
            let _ = class(&b);
        }
        let jar = zip(&[("a/A.class", cls.clone()), ("a/B.class", b"\xCA\xFE\xBA\xBEjunk".to_vec())], true);
        let mut errs = Vec::new();
        assert_eq!(archive(&jar, &mut errs).unwrap().len(), 1);
        assert_eq!(errs.len(), 1, "{errs:?}");
        for cut in 0..jar.len() {
            let _ = archive(&jar[..cut], &mut Vec::new());
        }
        for i in 0..jar.len() {
            let mut b = jar.clone();
            b[i] ^= 0x5A;
            let _ = archive(&b, &mut Vec::new());
        }
        assert!(archive(b"not a zip at all", &mut errs).is_err());
    }
}

#[cfg(test)]
mod kotlin_metadata_tests {
    /// Classes kotlinc compiled from crates/kiln-index/tests/data/kmeta/Meta.kt: the source's own
    /// signatures, not the descriptors' (`Px` is a value class, a `long` on the JVM).
    #[test]
    fn functions_read_as_written() {
        let sigs = |f: &str| -> Vec<String> {
            let b = std::fs::read(format!("{}/tests/data/kmeta/{f}.class", env!("CARGO_MANIFEST_DIR"))).unwrap();
            super::class(&b).unwrap().unwrap().decls.into_iter().filter(|d| d.kind == super::Kind::Function).map(|d| d.sig).collect()
        };
        assert_eq!(
            sigs("MetaKt"),
            [
                "fun paint(text: String, size: Px = ..., tint: Px? = ..., vararg tags: String): Unit",
                "fun <T> List<T>.top(n: Int = ...): Map<String, List<T>>",
                "suspend fun load(block: suspend (Int) -> String?): Pair<Int, *>?",
                // Overloads the metadata names without a descriptor can't be told apart.
                "static final int pick(int)",
                "static final long pick(long)",
            ]
        );
        // A property's getter has no function metadata: its descriptor's signature stays.
        assert_eq!(sigs("Box"), ["T getItem()", "fun <R> map(f: (T) -> R, label: String? = ...): Box<R>"]);
    }
}
