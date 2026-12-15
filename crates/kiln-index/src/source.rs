//! Declarations of Kotlin and Java source files through tree-sitter. Only declaration nodes and
//! the bodies that hold declarations are walked; function bodies and initializers are skipped,
//! so local classes and functions are not indexed. The tree is dropped after the walk.

use tree_sitter::{Node, Parser};

use crate::table::{Decl, Kind, Vis};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lang {
    Kotlin,
    Java,
}

impl Lang {
    pub fn of(path: &std::path::Path) -> Option<Lang> {
        match path.extension()?.to_str()? {
            "kt" | "kts" => Some(Lang::Kotlin),
            "java" => Some(Lang::Java),
            _ => None,
        }
    }
}

#[derive(Debug, Default, PartialEq)]
pub struct Parsed {
    pub pkg: String,
    pub decls: Vec<Decl>,
}

/// One parser per language, reused across files on one thread.
pub struct Parsers {
    kotlin: Parser,
    java: Parser,
}

impl Parsers {
    pub fn new() -> Parsers {
        let mut kotlin = Parser::new();
        let mut java = Parser::new();
        // Both grammars are compiled in; a version mismatch would fail every test.
        let _ = kotlin.set_language(&tree_sitter_kotlin_ng::LANGUAGE.into());
        let _ = java.set_language(&tree_sitter_java::LANGUAGE.into());
        Parsers { kotlin, java }
    }

    pub fn parse(&mut self, lang: Lang, src: &[u8]) -> Parsed {
        let parser = match lang {
            Lang::Kotlin => &mut self.kotlin,
            Lang::Java => &mut self.java,
        };
        let Some(mut tree) = parser.parse(src, None) else { return Parsed::default() };
        if lang == Lang::Kotlin && tree.root_node().has_error() {
            // ponytail: tree-sitter-kotlin-ng 1.1 wants a newline or `;` before a class body's
            // `}`, so `interface I { fun a() }` is an error (at the end of a file, the whole file
            // is). Retry with " }" as ";}": same length, so every offset holds.
            let mut patched = src.to_vec();
            for i in 1..patched.len() {
                if patched[i] == b'}' && patched[i - 1] == b' ' {
                    patched[i - 1] = b';';
                }
            }
            if let Some(t) = parser.parse(&patched, None)
                && (!t.root_node().has_error() || tree.root_node().kind() == "ERROR")
            {
                tree = t;
            }
        }
        let mut w = Walk { src, out: Parsed::default(), path: Vec::new() };
        match lang {
            Lang::Kotlin => w.kotlin(tree.root_node()),
            Lang::Java => w.java(tree.root_node(), false),
        }
        w.out
    }
}

impl Default for Parsers {
    fn default() -> Self {
        Parsers::new()
    }
}

struct Walk<'a> {
    src: &'a [u8],
    out: Parsed,
    /// Names of the enclosing declarations.
    path: Vec<String>,
}

const SIG_MAX: usize = 200;

impl Walk<'_> {
    fn text(&self, n: Node) -> &str {
        std::str::from_utf8(&self.src[n.byte_range()]).unwrap_or("")
    }

    fn push(&mut self, decl_node: Node, name_node: Node, name: &str, kind: Kind, vis: Vis, sig_end: usize) {
        let pos = name_node.start_position();
        let sig_start = sig_start(decl_node);
        let sig = squash(self.src.get(sig_start..sig_end.max(sig_start)).unwrap_or_default()).trim_end_matches([';', ' ']).to_string();
        self.out.decls.push(Decl {
            name: name.to_string(),
            kind,
            vis,
            container: self.path.join("."),
            sig,
            receiver: String::new(),
            start: decl_node.start_byte() as u32,
            end: decl_node.end_byte() as u32,
            line: pos.row as u32,
            col: pos.column as u32,
        });
    }

    // ---- Kotlin ----

    fn kotlin(&mut self, n: Node) {
        let mut c = n.walk();
        for ch in n.named_children(&mut c) {
            match ch.kind() {
                "package_header" => {
                    if let Some(q) = ch.named_child(0) {
                        self.out.pkg = self.text(q).split_whitespace().collect();
                    }
                }
                "class_declaration" | "object_declaration" | "companion_object" => self.kt_class(ch),
                "function_declaration" => self.kt_fun(ch),
                "property_declaration" => self.kt_property(ch),
                "type_alias" => {
                    if let Some(name) = ch.child_by_field_name("type") {
                        let nm = self.text(name).to_string();
                        self.push(ch, name, &nm, Kind::TypeAlias, kt_vis(self, ch), ch.end_byte());
                    }
                }
                "secondary_constructor" => {
                    let nm = self.path.last().cloned().unwrap_or_default();
                    let end = body_start(ch, &["block"]).unwrap_or(ch.end_byte());
                    self.push(ch, ch, &nm, Kind::Constructor, kt_vis(self, ch), end);
                }
                "enum_entry" => {
                    if let Some(id) = child_of_kind(ch, "identifier") {
                        let nm = self.text(id).to_string();
                        self.push(ch, id, &nm, Kind::EnumEntry, Vis::Public, id.end_byte());
                        // An entry's own body only overrides members; skip it.
                    }
                }
                // Declarations sit directly under these; inside ERROR, what still parsed is kept.
                "class_body" | "enum_class_body" | "ERROR" => self.kotlin(ch),
                _ => {}
            }
        }
    }

    fn kt_class(&mut self, n: Node) {
        let name_node = n.child_by_field_name("name");
        let name = match name_node {
            Some(id) => self.text(id).to_string(),
            None => "Companion".to_string(),
        };
        let kind = match n.kind() {
            "object_declaration" | "companion_object" => Kind::Object,
            _ => {
                let mods = child_of_kind(n, "modifiers").map(|m| self.text(m).to_string()).unwrap_or_default();
                let words: Vec<&str> = mods.split_whitespace().collect();
                if has_token(n, "interface") {
                    Kind::Interface
                } else if words.contains(&"enum") {
                    Kind::Enum
                } else if words.contains(&"annotation") {
                    Kind::Annotation
                } else {
                    Kind::Class
                }
            }
        };
        let end = body_start(n, &["class_body", "enum_class_body"]).unwrap_or(n.end_byte());
        let vis = kt_vis(self, n);
        self.push(n, name_node.unwrap_or(n), &name, kind, vis, end);
        let supers = self.supertypes(n);
        if let Some(d) = self.out.decls.last_mut() {
            d.receiver = supers;
        }
        self.path.push(name);
        // `val`/`var` parameters of the primary constructor are properties.
        if let Some(pc) = child_of_kind(n, "primary_constructor")
            && let Some(params) = child_of_kind(pc, "class_parameters")
        {
            let mut c = params.walk();
            for p in params.named_children(&mut c).filter(|p| p.kind() == "class_parameter") {
                if (has_token(p, "val") || has_token(p, "var"))
                    && let Some(id) = child_of_kind(p, "identifier")
                {
                    let nm = self.text(id).to_string();
                    let end = p.child_by_field_name("default_value").map_or(p.end_byte(), |d| d.start_byte());
                    let end = token_start(p, "=").unwrap_or(end);
                    let vis = kt_vis(self, p);
                    self.push(p, id, &nm, Kind::Property, vis, end);
                }
            }
        }
        let mut c = n.walk();
        for ch in n.named_children(&mut c) {
            if matches!(ch.kind(), "class_body" | "enum_class_body") {
                self.kotlin(ch);
            }
        }
        self.path.pop();
    }

    fn kt_fun(&mut self, n: Node) {
        let Some(name) = n.child_by_field_name("name") else { return };
        let nm = self.text(name).to_string();
        let receiver = self.receiver(n, name.start_byte());
        let end = body_start(n, &["function_body"]).unwrap_or(n.end_byte());
        let vis = kt_vis(self, n);
        self.push(n, name, &nm, Kind::Function, vis, end);
        if let Some(d) = self.out.decls.last_mut() {
            d.receiver = receiver;
        }
    }

    fn kt_property(&mut self, n: Node) {
        let mut ids = Vec::new();
        let mut decl_start = None;
        let mut c = n.walk();
        for ch in n.named_children(&mut c) {
            match ch.kind() {
                "variable_declaration" => {
                    decl_start.get_or_insert(ch.start_byte());
                    ids.extend(child_of_kind(ch, "identifier"));
                }
                "multi_variable_declaration" => {
                    decl_start.get_or_insert(ch.start_byte());
                    let mut c2 = ch.walk();
                    ids.extend(ch.named_children(&mut c2).filter_map(|v| child_of_kind(v, "identifier")));
                }
                _ => {}
            }
        }
        let Some(start) = decl_start else { return };
        let receiver = self.receiver(n, start);
        let end = token_start(n, "=")
            .or_else(|| ["property_delegate", "getter", "setter"].iter().find_map(|k| child_of_kind(n, k).map(|x| x.start_byte())))
            .unwrap_or(n.end_byte());
        let vis = kt_vis(self, n);
        for id in ids {
            let nm = self.text(id).to_string();
            self.push(n, id, &nm, Kind::Property, vis, end);
            if let Some(d) = self.out.decls.last_mut() {
                d.receiver.clone_from(&receiver);
            }
        }
    }

    /// A class's supertypes as written, without type arguments: "Activity,Base.Inner". Classes
    /// keep them in `receiver`, so inherited members can be found.
    fn supertypes(&self, n: Node) -> String {
        let mut out: Vec<String> = Vec::new();
        let mut c = n.walk();
        for ch in n.named_children(&mut c) {
            // Kotlin: delegation_specifiers; Java: superclass, super_interfaces, extends_interfaces.
            if !matches!(ch.kind(), "delegation_specifiers" | "superclass" | "super_interfaces" | "extends_interfaces") {
                continue;
            }
            let mut stack = vec![ch];
            while let Some(x) = stack.pop() {
                if matches!(x.kind(), "user_type" | "type_identifier" | "scoped_type_identifier" | "generic_type") {
                    let t = self.text(x);
                    out.push(t.split('<').next().unwrap_or(t).split_whitespace().collect());
                    continue;
                }
                if matches!(x.kind(), "value_arguments" | "type_arguments") {
                    continue;
                }
                let mut c2 = x.walk();
                let kids: Vec<Node> = x.named_children(&mut c2).collect();
                stack.extend(kids.into_iter().rev());
            }
        }
        out.join(",")
    }

    /// The text between `fun`/`val`/`var` (or the type parameters after it) and the name: the
    /// extension receiver, without its trailing dot.
    fn receiver(&self, n: Node, name_start: usize) -> String {
        let mut from = None;
        let mut c = n.walk();
        for ch in n.children(&mut c) {
            if ch.start_byte() >= name_start {
                break;
            }
            if matches!(ch.kind(), "fun" | "val" | "var" | "type_parameters") {
                from = Some(ch.end_byte());
            }
        }
        let Some(from) = from else { return String::new() };
        let t = std::str::from_utf8(&self.src[from..name_start]).unwrap_or("").trim();
        t.strip_suffix('.').unwrap_or(t).trim().to_string()
    }

    // ---- Java ----

    fn java(&mut self, n: Node, in_interface: bool) {
        let mut c = n.walk();
        for ch in n.named_children(&mut c) {
            let default_vis = if in_interface { Vis::Public } else { Vis::Package };
            match ch.kind() {
                "package_declaration" => {
                    if let Some(q) = ch.named_children(&mut ch.walk()).find(|q| matches!(q.kind(), "scoped_identifier" | "identifier")) {
                        self.out.pkg = self.text(q).split_whitespace().collect();
                    }
                }
                "class_declaration" | "interface_declaration" | "enum_declaration" | "record_declaration" | "annotation_type_declaration" => {
                    let Some(name) = ch.child_by_field_name("name") else { continue };
                    let nm = self.text(name).to_string();
                    let kind = match ch.kind() {
                        "interface_declaration" => Kind::Interface,
                        "enum_declaration" => Kind::Enum,
                        "annotation_type_declaration" => Kind::Annotation,
                        _ => Kind::Class,
                    };
                    let body = ch.child_by_field_name("body");
                    let end = body.map_or(ch.end_byte(), |b| b.start_byte());
                    let vis = java_vis(self, ch, default_vis);
                    self.push(ch, name, &nm, kind, vis, end);
                    let supers = self.supertypes(ch);
                    if let Some(d) = self.out.decls.last_mut() {
                        d.receiver = supers;
                    }
                    if let Some(b) = body {
                        self.path.push(nm);
                        self.java(b, matches!(kind, Kind::Interface | Kind::Annotation));
                        self.path.pop();
                    }
                }
                "method_declaration" | "constructor_declaration" | "compact_constructor_declaration" | "annotation_type_element_declaration" => {
                    let Some(name) = ch.child_by_field_name("name") else { continue };
                    let nm = self.text(name).to_string();
                    let kind = if ch.kind().contains("constructor") { Kind::Constructor } else { Kind::Function };
                    let end = ch.child_by_field_name("body").map_or(ch.end_byte(), |b| b.start_byte());
                    let end = if ch.kind() == "annotation_type_element_declaration" { token_start(ch, "default").unwrap_or(end) } else { end };
                    let vis = java_vis(self, ch, default_vis);
                    self.push(ch, name, &nm, kind, vis, end);
                }
                "field_declaration" | "constant_declaration" => {
                    let vis = java_vis(self, ch, default_vis);
                    let mut c2 = ch.walk();
                    let decls: Vec<Node> = ch.children_by_field_name("declarator", &mut c2).collect();
                    for d in decls {
                        let Some(name) = d.child_by_field_name("name") else { continue };
                        let nm = self.text(name).to_string();
                        // "int a" for `int a = 1, b;`: the type plus this declarator's name.
                        let ty = ch.child_by_field_name("type").map(|t| self.text(t).to_string()).unwrap_or_default();
                        let mut decl = Decl {
                            name: nm.clone(),
                            kind: Kind::Field,
                            vis,
                            container: self.path.join("."),
                            sig: squash(format!("{ty} {nm}").as_bytes()),
                            receiver: String::new(),
                            start: ch.start_byte() as u32,
                            end: ch.end_byte() as u32,
                            line: name.start_position().row as u32,
                            col: name.start_position().column as u32,
                        };
                        if let Some(m) = child_of_kind(ch, "modifiers") {
                            let mods = modifier_words(self, m);
                            if !mods.is_empty() {
                                decl.sig = squash(format!("{mods} {}", decl.sig).as_bytes());
                            }
                        }
                        self.out.decls.push(decl);
                    }
                }
                "enum_constant" => {
                    let Some(name) = ch.child_by_field_name("name") else { continue };
                    let nm = self.text(name).to_string();
                    self.push(ch, name, &nm, Kind::EnumEntry, Vis::Public, name.end_byte());
                }
                "class_body" | "interface_body" | "enum_body" | "enum_body_declarations" | "annotation_type_body" | "ERROR" => self.java(ch, in_interface),
                _ => {}
            }
        }
    }
}

/// A parameter or local variable visible at a position.
#[derive(Debug, PartialEq)]
pub struct Local {
    pub name: String,
    pub line: u32,
    pub col: u32,
    /// The declared type as written ("Bundle?"), or "" when inferred.
    pub ty: String,
}

impl Parsers {
    /// Parameters and local variables in scope at byte `at`, innermost first: those of each
    /// enclosing function, constructor, lambda, block, `for` and `catch`, declared before `at`.
    pub fn locals(&mut self, lang: Lang, src: &[u8], at: usize) -> Vec<Local> {
        let parser = match lang {
            Lang::Kotlin => &mut self.kotlin,
            Lang::Java => &mut self.java,
        };
        let Some(tree) = parser.parse(src, None) else { return Vec::new() };
        let Some(mut node) = tree.root_node().descendant_for_byte_range(at, at) else { return Vec::new() };
        let text = |n: Node| std::str::from_utf8(&src[n.byte_range()]).unwrap_or("").to_string();
        let mut out = Vec::new();
        let mut push = |name: Node, ty: Option<Node>| {
            let p = name.start_position();
            out.push(Local { name: text(name), line: p.row as u32, col: p.column as u32, ty: ty.map(text).unwrap_or_default() });
        };
        // Declaration lists reached from a scope node; nested scopes are not entered.
        let lists = ["function_value_parameters", "class_parameters", "primary_constructor", "lambda_parameters", "formal_parameters", "statements", "multi_variable_declaration", "inferred_parameters", "catch_formal_parameter", "resource_specification"];
        while let Some(parent) = node.parent() {
            let mut stack: Vec<Node> = {
                let mut c = parent.walk();
                parent.named_children(&mut c).collect()
            };
            while let Some(ch) = stack.pop() {
                if ch.start_byte() >= at && !matches!(ch.kind(), "function_value_parameters" | "formal_parameters" | "lambda_parameters") {
                    continue;
                }
                match ch.kind() {
                    // Kotlin
                    "parameter" | "class_parameter" | "variable_declaration" => {
                        if let Some(id) = child_of_kind(ch, "identifier") {
                            let ty = { let mut c = ch.walk(); ch.named_children(&mut c).find(|t| t.kind() != "identifier" && t.kind() != "modifiers" && t.kind() != "parameter_modifiers" && !t.kind().ends_with("literal") && t.end_byte() <= ch.end_byte() && t.start_byte() > id.start_byte()) };
                            push(id, ty.filter(|t| matches!(t.kind(), "user_type" | "nullable_type" | "function_type" | "parenthesized_type")));
                        }
                    }
                    // `val row = TextView(this)`: a constructor call gives the type.
                    "property_declaration"
                        if lang == Lang::Kotlin
                            && let Some(vd) = child_of_kind(ch, "variable_declaration")
                            && let Some(id) = child_of_kind(vd, "identifier")
                            && vd.named_child_count() == 1 =>
                    {
                        let callee = child_of_kind(ch, "call_expression").and_then(|c| c.named_child(0)).filter(|f| f.kind() == "identifier" && text(*f).starts_with(|c: char| c.is_ascii_uppercase()));
                        push(id, callee);
                    }
                    "property_declaration" | "for_statement" | "catch_block" if lang == Lang::Kotlin => {
                        let mut c = ch.walk();
                        stack.extend(ch.named_children(&mut c).filter(|k| matches!(k.kind(), "variable_declaration" | "multi_variable_declaration")));
                        if ch.kind() == "catch_block"
                            && let Some(id) = child_of_kind(ch, "identifier")
                        {
                            push(id, None);
                        }
                    }
                    // Java
                    "formal_parameter" | "catch_formal_parameter" | "enhanced_for_statement" | "spread_parameter" => {
                        if let Some(id) = ch.child_by_field_name("name") {
                            push(id, ch.child_by_field_name("type").or_else(|| child_of_kind(ch, "catch_type")));
                        } else if ch.kind() == "spread_parameter"
                            && let Some(d) = child_of_kind(ch, "variable_declarator")
                            && let Some(id) = d.child_by_field_name("name")
                        {
                            push(id, None);
                        }
                    }
                    "local_variable_declaration" | "resource" => {
                        let ty = ch.child_by_field_name("type");
                        let mut c = ch.walk();
                        let decls: Vec<Node> = ch.children_by_field_name("declarator", &mut c).collect();
                        for d in decls {
                            if let Some(id) = d.child_by_field_name("name") {
                                push(id, ty);
                            }
                        }
                        if let Some(id) = ch.child_by_field_name("name") {
                            push(id, ty);
                        }
                    }
                    "identifier" if parent.kind() == "lambda_expression" && ch.end_byte() <= at => push(ch, None),
                    k if lists.contains(&k) || (k == "catch_clause" && lang == Lang::Java) => {
                        let mut c = ch.walk();
                        stack.extend(ch.named_children(&mut c));
                    }
                    _ => {}
                }
            }
            node = parent;
        }
        out
    }
}

fn child_of_kind<'t>(n: Node<'t>, kind: &str) -> Option<Node<'t>> {
    let mut c = n.walk();
    n.named_children(&mut c).find(|ch| ch.kind() == kind)
}

fn has_token(n: Node, tok: &str) -> bool {
    token_start(n, tok).is_some()
}

fn token_start(n: Node, tok: &str) -> Option<usize> {
    let mut c = n.walk();
    n.children(&mut c).find(|ch| !ch.is_named() && ch.kind() == tok).map(|ch| ch.start_byte())
}

fn body_start(n: Node, kinds: &[&str]) -> Option<usize> {
    let mut c = n.walk();
    n.named_children(&mut c).find(|ch| kinds.contains(&ch.kind())).map(|ch| ch.start_byte())
}

/// Where a declaration's signature starts: after its annotations, so `@Composable fun A()` reads
/// `fun A()` but `override suspend fun` keeps its modifiers.
fn sig_start(n: Node) -> usize {
    let Some(m) = child_of_kind(n, "modifiers").filter(|m| m.start_byte() == n.start_byte()) else { return n.start_byte() };
    let mut c = m.walk();
    let first_plain = m.children(&mut c).find(|ch| !matches!(ch.kind(), "annotation" | "marker_annotation"));
    first_plain.map_or(m.end_byte(), |ch| ch.start_byte())
}

fn kt_vis(w: &Walk, n: Node) -> Vis {
    let Some(m) = child_of_kind(n, "modifiers") else { return Vis::Public };
    let mut c = m.walk();
    let v = m.named_children(&mut c).find(|ch| ch.kind() == "visibility_modifier").map(|v| w.text(v).to_string());
    match v.as_deref() {
        Some("private") => Vis::Private,
        Some("protected") => Vis::Protected,
        Some("internal") => Vis::Internal,
        _ => Vis::Public,
    }
}

fn modifier_words(w: &Walk, m: Node) -> String {
    let mut c = m.walk();
    m.children(&mut c).filter(|ch| !ch.is_named()).map(|ch| w.text(ch)).collect::<Vec<_>>().join(" ")
}

fn java_vis(w: &Walk, n: Node, default: Vis) -> Vis {
    let Some(m) = child_of_kind(n, "modifiers") else { return default };
    let words = modifier_words(w, m);
    let words: Vec<&str> = words.split_whitespace().collect();
    if words.contains(&"public") {
        Vis::Public
    } else if words.contains(&"protected") {
        Vis::Protected
    } else if words.contains(&"private") {
        Vis::Private
    } else {
        default
    }
}

/// Whitespace collapsed to single spaces, cut at [`SIG_MAX`] bytes on a char boundary.
fn squash(b: &[u8]) -> String {
    let s = String::from_utf8_lossy(b);
    let mut out = String::new();
    for w in s.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(w);
        if out.len() > SIG_MAX {
            let mut cut = SIG_MAX;
            while !out.is_char_boundary(cut) {
                cut -= 1;
            }
            out.truncate(cut);
            out.push('…');
            break;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(lang: Lang, src: &str) -> Parsed {
        Parsers::new().parse(lang, src.as_bytes())
    }

    fn row(d: &Decl) -> String {
        let c = if d.container.is_empty() { String::new() } else { format!("{}.", d.container) };
        let r = if d.receiver.is_empty() || d.kind.is_type() { String::new() } else { format!(" recv={}", d.receiver) };
        format!("{} {c}{} [{}]{r} @{}:{}", d.kind.as_str(), d.name, d.sig, d.line, d.col)
    }

    #[test]
    fn kotlin_declarations() {
        let src = r#"package dev.kiln.sample

import android.util.Log

@Suppress("x")
data class User<T : Any>(val id: Int, var name: String = "n", plain: Int) : Base(), Iface {
    private val secret = 1
    fun greet(who: String): String = "hi $who"
    inner class Nested { fun deep() {} }
    companion object { const val TAG = "u" }
    constructor(x: Long) : this(1, "a", 2)
    fun local() { class Hidden; fun hiddenFun() {} }
}

interface Iface { fun act() }
enum class Color(val rgb: Int) { RED(1), GREEN(2) { override fun toString() = "g" }; fun hex() = rgb }
annotation class Marker
object Registry { val all = mutableListOf<User<Int>>() }
sealed interface Shape

fun <T> List<T>.second(): T = this[1]
internal suspend fun String?.orEmpty2(): String = this ?: ""
val Int.squared: Int get() = this * this
typealias Users = List<User<Int>>
private fun helper(a: Int,
                   b: Int) = a + b
"#;
        let p = parse(Lang::Kotlin, src);
        assert_eq!(p.pkg, "dev.kiln.sample");
        let rows: Vec<String> = p.decls.iter().map(row).collect();
        let expect = [
            "class User [data class User<T : Any>(val id: Int, var name: String = \"n\", plain: Int) : Base(), Iface] @5:11",
            "property User.id [val id: Int] @5:29",
            "property User.name [var name: String] @5:42",
            "property User.secret [private val secret] @6:16",
            "function User.greet [fun greet(who: String): String] @7:8",
            "class User.Nested [inner class Nested] @8:16",
            "function User.Nested.deep [fun deep()] @8:29",
            "object User.Companion [companion object] @9:4",
            "property User.Companion.TAG [const val TAG] @9:33",
            "constructor User.User [constructor(x: Long) : this(1, \"a\", 2)] @10:4",
            "function User.local [fun local()] @11:8",
            "interface Iface [interface Iface] @14:10",
            "function Iface.act [fun act()] @14:22",
            "enum Color [enum class Color(val rgb: Int)] @15:11",
            "property Color.rgb [val rgb: Int] @15:21",
            "enum_entry Color.RED [RED] @15:33",
            "enum_entry Color.GREEN [GREEN] @15:41",
            "function Color.hex [fun hex()] @15:89",
            "annotation Marker [annotation class Marker] @16:17",
            "object Registry [object Registry] @17:7",
            "property Registry.all [val all] @17:22",
            "interface Shape [sealed interface Shape] @18:17",
            "function second [fun <T> List<T>.second(): T] recv=List<T> @20:16",
            "function orEmpty2 [internal suspend fun String?.orEmpty2(): String] recv=String? @21:29",
            "property squared [val Int.squared: Int] recv=Int @22:8",
            "typealias Users [typealias Users = List<User<Int>>] @23:10",
            "function helper [private fun helper(a: Int, b: Int)] @24:12",
        ];
        assert_eq!(rows, expect, "\n{}", rows.join("\n"));
        assert_eq!(p.decls.iter().find(|d| d.name == "secret").unwrap().vis, Vis::Private);
        assert_eq!(p.decls.iter().find(|d| d.name == "orEmpty2").unwrap().vis, Vis::Internal);
    }

    #[test]
    fn java_declarations() {
        let src = r#"package dev.kiln.core;

import java.util.List;

public final class Greeter<T extends Comparable<T>> extends Base implements Runnable {
    private static final int A = 1, B;
    protected String name;
    public Greeter() {}
    @Override public void run() { class Local {} }
    static <U> List<U> wrap(U u) throws Exception { return null; }
    public static class Inner { int x; }
    interface Callback { void call(int code); int LIMIT = 3; }
    enum Mode { ON, OFF; Mode flip() { return this; } }
    @interface Tag { String value() default ""; }
    record Point(int x, int y) {}
}
"#;
        let p = parse(Lang::Java, src);
        assert_eq!(p.pkg, "dev.kiln.core");
        let rows: Vec<String> = p.decls.iter().map(row).collect();
        let expect = [
            "class Greeter [public final class Greeter<T extends Comparable<T>> extends Base implements Runnable] @4:19",
            "field Greeter.A [private static final int A] @5:29",
            "field Greeter.B [private static final int B] @5:36",
            "field Greeter.name [protected String name] @6:21",
            "constructor Greeter.Greeter [public Greeter()] @7:11",
            "function Greeter.run [public void run()] @8:26",
            "function Greeter.wrap [static <U> List<U> wrap(U u) throws Exception] @9:23",
            "class Greeter.Inner [public static class Inner] @10:24",
            "field Greeter.Inner.x [int x] @10:36",
            "interface Greeter.Callback [interface Callback] @11:14",
            "function Greeter.Callback.call [void call(int code)] @11:30",
            "field Greeter.Callback.LIMIT [int LIMIT] @11:50",
            "enum Greeter.Mode [enum Mode] @12:9",
            "enum_entry Greeter.Mode.ON [ON] @12:16",
            "enum_entry Greeter.Mode.OFF [OFF] @12:20",
            "function Greeter.Mode.flip [Mode flip()] @12:30",
            "annotation Greeter.Tag [@interface Tag] @13:15",
            "function Greeter.Tag.value [String value()] @13:28",
            "class Greeter.Point [record Point(int x, int y)] @14:11",
        ];
        assert_eq!(rows, expect, "\n{}", rows.join("\n"));
        let vis = |n: &str| p.decls.iter().find(|d| d.name == n).unwrap().vis;
        assert_eq!(vis("A"), Vis::Private);
        assert_eq!(vis("x"), Vis::Package);
        assert_eq!(vis("call"), Vis::Public);
        assert_eq!(vis("LIMIT"), Vis::Public);
    }

    #[test]
    fn locals_in_scope() {
        let src = "class C(val p: Int, q: String) {\n    fun f(a: Bundle?, b: Int) {\n        val x = 1\n        val row = TextView(this)\n        val y: List<Int> = listOf()\n        list.forEach { item -> use(item) }\n        for (i in 0..3) { use(i) }\n        val late = 2\n    }\n}\n";
        let mut ps = Parsers::new();
        let at = |needle: &str| src.find(needle).unwrap();
        let names = |v: Vec<Local>| v.into_iter().map(|l| format!("{}:{}", l.name, l.ty)).collect::<Vec<_>>();
        let got = names(ps.locals(Lang::Kotlin, src.as_bytes(), at("use(item)") + 4));
        for want in ["item:", "x:", "row:TextView", "y:List<Int>", "a:Bundle?", "b:Int", "p:Int", "q:String"] {
            assert!(got.contains(&want.to_string()), "{want} in {got:?}");
        }
        assert!(!got.iter().any(|g| g.starts_with("late") || g.starts_with("i:")), "{got:?}");
        assert!(names(ps.locals(Lang::Kotlin, src.as_bytes(), at("use(i)") + 4)).contains(&"i:".to_string()));
        let j = "class G {\n  void f(String who, int n) {\n    int k = n;\n    for (String s : list) { use(s); }\n    try { } catch (Exception e) { use(e); }\n    run(z -> use(z));\n  }\n}\n";
        let got = names(ps.locals(Lang::Java, j.as_bytes(), j.find("use(s)").unwrap() + 4));
        for want in ["s:String", "k:int", "who:String", "n:int"] {
            assert!(got.contains(&want.to_string()), "{want} in {got:?}");
        }
        assert!(names(ps.locals(Lang::Java, j.as_bytes(), j.find("use(e)").unwrap() + 4)).contains(&"e:Exception".to_string()));
        assert!(names(ps.locals(Lang::Java, j.as_bytes(), j.find("use(z)").unwrap() + 4)).iter().any(|g| g.starts_with("z:")));
    }

    #[test]
    fn supertypes_as_written() {
        let p = parse(Lang::Kotlin, "class A : Base<Int>(1), pkg.Iface, Other by d\n");
        assert_eq!(p.decls[0].receiver, "Base,pkg.Iface,Other");
        let p = parse(Lang::Java, "class A extends Base<T> implements I, x.J {}\ninterface K extends L {}\n");
        assert_eq!(p.decls[0].receiver, "Base,I,x.J");
        assert_eq!(p.decls[1].receiver, "L");
    }

    #[test]
    fn broken_source_still_yields_what_parses() {
        let p = parse(Lang::Kotlin, "package a\nclass Ok\nfun broken( {\nclass After\n");
        assert!(p.decls.iter().any(|d| d.name == "Ok"));
        let p = parse(Lang::Java, "\u{0}\u{1}garbage{{{");
        assert!(p.decls.is_empty());
    }
}
