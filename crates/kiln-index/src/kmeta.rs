//! Kotlin's `@kotlin.Metadata`: the source signatures a class file's descriptors erase. A value
//! class parameter (`color: Color`) is a `long` in the descriptor, a default value and a
//! parameter's name are not there at all. Only functions are read, to label completions.
//!
//! Format (JetBrains/kotlin, core/metadata and core/metadata.jvm, Apache 2.0): `d1` is protobuf
//! bytes, one byte per char after a NUL marker (older compilers: 8-to-7 encoded); it holds a
//! length-delimited `StringTableTypes`, then a `Class` (k = 1) or `Package` (k = 2, 5). Names are
//! indices into `d2` through the string table's records.

use std::collections::HashMap;

/// Kotlin source signatures by the JVM method they describe: (name, descriptor). A function
/// whose metadata names no JVM signature is keyed with the descriptor None.
pub type Sigs = HashMap<(String, Option<String>), String>;

/// JvmNameResolverBase.PREDEFINED_STRINGS.
const PREDEFINED: [&str; 44] = [
    "kotlin/Any", "kotlin/Nothing", "kotlin/Unit", "kotlin/Throwable", "kotlin/Number", "kotlin/Byte", "kotlin/Double",
    "kotlin/Float", "kotlin/Int", "kotlin/Long", "kotlin/Short", "kotlin/Boolean", "kotlin/Char", "kotlin/CharSequence",
    "kotlin/String", "kotlin/Comparable", "kotlin/Enum", "kotlin/Array", "kotlin/ByteArray", "kotlin/DoubleArray",
    "kotlin/FloatArray", "kotlin/IntArray", "kotlin/LongArray", "kotlin/ShortArray", "kotlin/BooleanArray",
    "kotlin/CharArray", "kotlin/Cloneable", "kotlin/Annotation", "kotlin/collections/Iterable",
    "kotlin/collections/MutableIterable", "kotlin/collections/Collection", "kotlin/collections/MutableCollection",
    "kotlin/collections/List", "kotlin/collections/MutableList", "kotlin/collections/Set", "kotlin/collections/MutableSet",
    "kotlin/collections/Map", "kotlin/collections/MutableMap", "kotlin/collections/Map.Entry",
    "kotlin/collections/MutableMap.MutableEntry", "kotlin/collections/Iterator", "kotlin/collections/MutableIterator",
    "kotlin/collections/ListIterator", "kotlin/collections/MutableListIterator",
];

/// The signatures of a class file's Kotlin functions; None when the metadata isn't a class or
/// file (or is malformed: the caller keeps the descriptor's).
pub fn sigs(k: i32, d1: &[Vec<u16>], d2: &[String]) -> Option<Sigs> {
    if !matches!(k, 1 | 2 | 5) {
        return None;
    }
    let bytes = decode(d1)?;
    let mut p = Pb::new(&bytes);
    let len = p.varint()? as usize;
    let names = Names::new(p.take(len)?, d2)?;
    let body = p.rest();
    // Class: function 9, type_parameter 5; Package: function 3. Both: type_table 30.
    let (fun_field, tparam_field) = if k == 1 { (9, Some(5)) } else { (3, None) };
    let mut funs = Vec::new();
    let mut table = Vec::new();
    let mut first_nullable = -1;
    let mut class_tparams = HashMap::new();
    for (f, v) in fields(body)? {
        match (f, v) {
            (f, Val::Bytes(b)) if f == fun_field => funs.push(b),
            (30, Val::Bytes(b)) => (table, first_nullable) = type_table(b)?,
            (f, Val::Bytes(b)) if Some(f) == tparam_field => add_tparam(b, &names, &mut class_tparams),
            _ => {}
        }
    }
    let outer = Ctx { names: &names, table: &table, first_nullable, tparams: &class_tparams };
    let all: Vec<_> = funs.into_iter().filter_map(|f| function(f, &outer)).collect();
    // kotlinc leaves out the descriptor when the Kotlin types give it, so overloads such as
    // `pick(Int)` and `pick(Long)` share a name-only key: those keep the descriptor's signature.
    // ponytail: map Kotlin types to the default descriptor (ClassMapperLite) to label them too.
    let shared = |n: &str| all.iter().filter(|((j, d), _)| j == n && d.is_none()).count() > 1;
    Some(all.iter().filter(|((j, d), _)| d.is_some() || !shared(j)).cloned().collect())
}

/// BitEncoding.decodeBytes.
fn decode(d1: &[Vec<u16>]) -> Option<Vec<u8>> {
    let first = d1.first()?;
    if first.first() == Some(&0) {
        // UTF-8 mode: each char is one byte, after the marker.
        return Some(d1.iter().enumerate().flat_map(|(i, s)| s[if i == 0 { 1 } else { 0 }..].iter().map(|&c| c as u8)).collect());
    }
    let skip = (first.first() == Some(&0xFFFF)) as usize;
    let mut b: Vec<u8> = d1.iter().enumerate().flat_map(|(i, s)| s[if i == 0 { skip } else { 0 }..].iter().map(|&c| c as u8)).collect();
    for x in &mut b {
        *x = x.wrapping_add(0x7f) & 0x7f;
    }
    // decode7to8: each input byte gives 7 bits.
    let n = 7 * b.len() / 8;
    let mut out = Vec::with_capacity(n);
    let (mut at, mut bit) = (0usize, 0u32);
    for _ in 0..n {
        let first = (b[at] as u32) >> bit;
        at += 1;
        let second = ((*b.get(at)? as u32) & ((1 << (bit + 1)) - 1)) << (7 - bit);
        out.push((first + second) as u8);
        if bit == 6 {
            at += 1;
            bit = 0;
        } else {
            bit += 1;
        }
    }
    Some(out)
}

/// The string table: `d2` through StringTableTypes' records (JvmNameResolver).
struct Names {
    strs: Vec<String>,
}

impl Names {
    fn new(types: &[u8], d2: &[String]) -> Option<Self> {
        let mut records = Vec::new();
        for (f, v) in fields(types)? {
            if let (1, Val::Bytes(r)) = (f, v) {
                let mut rec = Record { range: 1, ..Default::default() };
                for (f, v) in fields(r)? {
                    match (f, v) {
                        (1, Val::Int(n)) => rec.range = usize::try_from(n).ok()?,
                        (2, Val::Int(n)) => rec.predefined = Some(n as usize),
                        (3, Val::Int(n)) => rec.op = n,
                        (4, v) => rec.substring.extend(ints(v)?),
                        (5, v) => rec.replace.extend(ints(v)?),
                        (6, Val::Bytes(s)) => rec.string = Some(String::from_utf8_lossy(s).into_owned()),
                        _ => {}
                    }
                }
                if records.len().checked_add(rec.range).is_none_or(|n| n > 65535) {
                    return None;
                }
                for _ in 0..rec.range {
                    records.push(rec.clone());
                }
            }
        }
        let strs = (0..d2.len().max(records.len()))
            .map(|i| {
                let Some(r) = records.get(i) else { return d2.get(i).cloned().unwrap_or_default() };
                let mut s = match (&r.string, r.predefined.and_then(|p| PREDEFINED.get(p))) {
                    (Some(s), _) => s.clone(),
                    (None, Some(p)) => p.to_string(),
                    _ => d2.get(i).cloned().unwrap_or_default(),
                };
                if let [b, e, ..] = r.substring[..]
                    && b <= e
                    && (e as usize) <= s.chars().count()
                {
                    s = s.chars().skip(b as usize).take((e - b) as usize).collect();
                }
                if let [from, to, ..] = r.replace[..]
                    && let (Some(f), Some(t)) = (char::from_u32(from as u32), char::from_u32(to as u32))
                {
                    s = s.replace(f, &t.to_string());
                }
                match r.op {
                    1 => s.replace('$', "."),
                    2 => {
                        let n = s.chars().count();
                        let inner: String = if n >= 2 { s.chars().skip(1).take(n - 2).collect() } else { s };
                        inner.replace('$', ".")
                    }
                    _ => s,
                }
            })
            .collect();
        Some(Names { strs })
    }

    fn get(&self, i: i64) -> &str {
        usize::try_from(i).ok().and_then(|i| self.strs.get(i)).map_or("?", String::as_str)
    }
}

#[derive(Clone, Default)]
struct Record {
    range: usize,
    predefined: Option<usize>,
    op: i64,
    substring: Vec<i64>,
    replace: Vec<i64>,
    string: Option<String>,
}

/// What a type is read against: names, the nearest type table, type parameters by id.
struct Ctx<'a> {
    names: &'a Names,
    table: &'a [&'a [u8]],
    first_nullable: i64,
    tparams: &'a HashMap<i64, String>,
}

fn type_table(b: &[u8]) -> Option<(Vec<&[u8]>, i64)> {
    let (mut types, mut first_nullable) = (Vec::new(), -1);
    for (f, v) in fields(b)? {
        match (f, v) {
            (1, Val::Bytes(t)) => types.push(t),
            (2, Val::Int(n)) => first_nullable = n,
            _ => {}
        }
    }
    Some((types, first_nullable))
}

fn add_tparam(b: &[u8], names: &Names, to: &mut HashMap<i64, String>) {
    let mut id_name = (None, None);
    for (f, v) in fields(b).unwrap_or_default() {
        match (f, v) {
            (1, Val::Int(n)) => id_name.0 = Some(n),
            (2, Val::Int(n)) => id_name.1 = Some(names.get(n).to_string()),
            _ => {}
        }
    }
    if let (Some(id), Some(name)) = id_name {
        to.insert(id, name);
    }
}

/// One Function: its JVM key and `fun <T> R.name(a: A = ..., vararg b: B): C`.
fn function(b: &[u8], outer: &Ctx) -> Option<((String, Option<String>), String)> {
    let (mut name, mut ret, mut ret_id, mut recv, mut recv_id) = (None, None, None, None, None);
    // Function.flags (9), else old_flags (1); both default 6. IS_SUSPEND is bit 13.
    let (mut flags, mut old_flags) = (None, 6);
    let (mut params, mut tparams_raw, mut table, mut jvm) = (Vec::new(), Vec::new(), None, None);
    for (f, v) in fields(b)? {
        match (f, v) {
            (2, Val::Int(n)) => name = Some(n),
            (9, Val::Int(n)) => flags = Some(n),
            (1, Val::Int(n)) => old_flags = n,
            (3, Val::Bytes(t)) => ret = Some(t),
            (7, Val::Int(n)) => ret_id = Some(n),
            (4, Val::Bytes(t)) => tparams_raw.push(t),
            (5, Val::Bytes(t)) => recv = Some(t),
            (8, Val::Int(n)) => recv_id = Some(n),
            (6, Val::Bytes(p)) => params.push(p),
            (30, Val::Bytes(t)) => table = Some(type_table(t)?),
            (100, Val::Bytes(s)) => jvm = Some(s),
            _ => {}
        }
    }
    let name = outer.names.get(name?).to_string();
    let mut tparams = outer.tparams.clone();
    let mut tnames = Vec::new();
    for t in &tparams_raw {
        let mut one = HashMap::new();
        add_tparam(t, outer.names, &mut one);
        tnames.extend(one.values().cloned());
        tparams.extend(one);
    }
    let (tab, first_nullable) = match &table {
        Some((t, n)) => (t.as_slice(), *n),
        None => (outer.table, outer.first_nullable),
    };
    let cx = Ctx { names: outer.names, table: tab, first_nullable, tparams: &tparams };
    let mut ps = Vec::new();
    for p in params {
        let (mut flags, mut pname, mut ty, mut ty_id, mut va, mut va_id) = (0, None, None, None, None, None);
        for (f, v) in fields(p)? {
            match (f, v) {
                (1, Val::Int(n)) => flags = n,
                (2, Val::Int(n)) => pname = Some(n),
                (3, Val::Bytes(t)) => ty = Some(t),
                (5, Val::Int(n)) => ty_id = Some(n),
                (4, Val::Bytes(t)) => va = Some(t),
                (6, Val::Int(n)) => va_id = Some(n),
                _ => {}
            }
        }
        let vararg = va.is_some() || va_id.is_some();
        let t = if vararg { cx.pick(va, va_id) } else { cx.pick(ty, ty_id) };
        let default = if flags & 2 != 0 { " = ..." } else { "" };
        ps.push(format!("{}{}: {t}{default}", if vararg { "vararg " } else { "" }, pname.map_or("?", |n| outer.names.get(n))));
    }
    let generics = if tnames.is_empty() { String::new() } else { format!("<{}> ", tnames.join(", ")) };
    let receiver = if recv.is_some() || recv_id.is_some() { format!("{}.", cx.pick(recv, recv_id)) } else { String::new() };
    let suspend = if flags.unwrap_or(old_flags) & (1 << 13) != 0 { "suspend " } else { "" };
    let sig = format!("{suspend}fun {generics}{receiver}{name}({}): {}", ps.join(", "), cx.pick(ret, ret_id));
    let (mut jname, mut jdesc) = (name.clone(), None);
    if let Some(s) = jvm {
        for (f, v) in fields(s)? {
            match (f, v) {
                (1, Val::Int(n)) => jname = outer.names.get(n).to_string(),
                (2, Val::Int(n)) => jdesc = Some(outer.names.get(n).to_string()),
                _ => {}
            }
        }
    }
    Some(((jname, jdesc), sig))
}

impl Ctx<'_> {
    /// A type given inline or by its id in the type table.
    fn pick(&self, inline: Option<&[u8]>, id: Option<i64>) -> String {
        match (inline, id) {
            (Some(t), _) => self.ty(t, false, 0),
            (None, Some(i)) => match usize::try_from(i).ok().and_then(|i| self.table.get(i)) {
                Some(t) => self.ty(t, self.first_nullable >= 0 && i >= self.first_nullable, 0),
                None => "?".into(),
            },
            _ => "Unit".into(),
        }
    }

    fn ty(&self, b: &[u8], nullable_in_table: bool, depth: u32) -> String {
        if depth > 8 {
            return "…".into();
        }
        let (mut flags, mut nullable, mut class, mut tparam, mut tparam_name, mut alias) = (0, nullable_in_table, None, None, None, None);
        let (mut args, mut abbrev, mut abbrev_id) = (Vec::new(), None, None);
        for (f, v) in fields(b).unwrap_or_default() {
            match (f, v) {
                (1, Val::Int(n)) => flags = n,
                (2, Val::Bytes(a)) => args.push(a),
                (3, Val::Int(n)) => nullable |= n != 0,
                (6, Val::Int(n)) => class = Some(n),
                (7, Val::Int(n)) => tparam = Some(n),
                (9, Val::Int(n)) => tparam_name = Some(n),
                (12, Val::Int(n)) => alias = Some(n),
                (13, Val::Bytes(t)) => abbrev = Some(t),
                (14, Val::Int(n)) => abbrev_id = Some(n),
                _ => {}
            }
        }
        // A type alias as written (`Dp` stays, `TextLayoutResult -> Unit` aliases too).
        if abbrev.is_some() || abbrev_id.is_some() {
            let a = match (abbrev, abbrev_id) {
                (Some(t), _) => self.ty(t, false, depth + 1),
                (None, Some(i)) => usize::try_from(i).ok().and_then(|i| self.table.get(i)).map_or("?".into(), |t| self.ty(t, false, depth + 1)),
                _ => unreachable!(),
            };
            return if nullable && !a.ends_with('?') { format!("{a}?") } else { a };
        }
        let args: Vec<String> = args
            .iter()
            .map(|a| {
                let (mut proj, mut t, mut tid) = (2, None, None);
                for (f, v) in fields(a).unwrap_or_default() {
                    match (f, v) {
                        (1, Val::Int(n)) => proj = n,
                        (2, Val::Bytes(x)) => t = Some(x),
                        (3, Val::Int(n)) => tid = Some(n),
                        _ => {}
                    }
                }
                let inner = match (t, tid) {
                    (Some(x), _) => self.ty(x, false, depth + 1),
                    (None, Some(i)) => usize::try_from(i).ok().and_then(|i| self.table.get(i)).map_or("?".into(), |x| {
                        self.ty(x, self.first_nullable >= 0 && i >= self.first_nullable, depth + 1)
                    }),
                    _ => String::new(),
                };
                match proj {
                    3 => "*".into(),
                    0 => format!("in {inner}"),
                    1 => format!("out {inner}"),
                    _ => inner,
                }
            })
            .collect();
        let q = if nullable { "?" } else { "" };
        let full = class.or(alias).map(|c| self.names.get(c).to_string());
        if let Some(f) = full.as_deref()
            && let Some(n) = f.strip_prefix("kotlin/Function").or_else(|| f.strip_prefix("kotlin/coroutines/SuspendFunction"))
            && n.parse::<u32>().is_ok()
            && let Some((r, ps)) = args.split_last()
        {
            let suspend = flags & 1 != 0 || f.starts_with("kotlin/coroutines/");
            // A suspend function type is stored as it compiles: `(A, Continuation<R>) -> Any?`.
            let (ps, r) = match ps.split_last() {
                Some((c, rest)) if suspend && c.starts_with("Continuation<") && c.ends_with('>') => (rest, c["Continuation<".len()..c.len() - 1].to_string()),
                _ => (ps, r.clone()),
            };
            let fun = format!("{}({}) -> {r}", if suspend { "suspend " } else { "" }, ps.join(", "));
            return if nullable { format!("({fun})?") } else { fun };
        }
        let base = match (full, tparam, tparam_name) {
            (Some(f), _, _) => f.rsplit('/').next().unwrap_or(&f).to_string(),
            (None, Some(id), _) => self.tparams.get(&id).cloned().unwrap_or_else(|| "T".into()),
            (None, None, Some(n)) => self.names.get(n).to_string(),
            _ => "?".into(),
        };
        if args.is_empty() { format!("{base}{q}") } else { format!("{base}<{}>{q}", args.join(", ")) }
    }
}

enum Val<'a> {
    Int(i64),
    Bytes(&'a [u8]),
}

/// A packed or repeated int field's values.
fn ints(v: Val) -> Option<Vec<i64>> {
    match v {
        Val::Int(n) => Some(vec![n]),
        Val::Bytes(b) => {
            let mut p = Pb::new(b);
            let mut out = Vec::new();
            while !p.done() {
                out.push(p.varint()? as i64);
            }
            Some(out)
        }
    }
}

/// Every field of a message, in order; None when malformed.
fn fields(b: &[u8]) -> Option<Vec<(u32, Val<'_>)>> {
    let mut p = Pb::new(b);
    let mut out = Vec::new();
    while !p.done() {
        let key = p.varint()?;
        let (field, wire) = ((key >> 3) as u32, key & 7);
        let v = match wire {
            // int32 values are sign-extended to 64 bits on the wire.
            0 => Val::Int(p.varint()? as i64),
            1 => {
                p.take(8)?;
                continue;
            }
            2 => {
                let n = p.varint()? as usize;
                Val::Bytes(p.take(n)?)
            }
            5 => {
                p.take(4)?;
                continue;
            }
            _ => return None,
        };
        out.push((field, v));
    }
    Some(out)
}

struct Pb<'a> {
    b: &'a [u8],
    i: usize,
}

impl<'a> Pb<'a> {
    fn new(b: &'a [u8]) -> Self {
        Pb { b, i: 0 }
    }

    fn done(&self) -> bool {
        self.i >= self.b.len()
    }

    fn varint(&mut self) -> Option<u64> {
        let mut v = 0u64;
        for shift in (0..64).step_by(7) {
            let byte = *self.b.get(self.i)?;
            self.i += 1;
            v |= ((byte & 0x7f) as u64) << shift;
            if byte & 0x80 == 0 {
                return Some(v);
            }
        }
        None
    }

    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let s = self.b.get(self.i..self.i.checked_add(n)?)?;
        self.i += n;
        Some(s)
    }

    fn rest(&mut self) -> &'a [u8] {
        let s = &self.b[self.i.min(self.b.len())..];
        self.i = self.b.len();
        s
    }
}
