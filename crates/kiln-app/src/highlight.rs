//! Syntax highlighting with tree-sitter for Kotlin, Java and Android XML: keywords, strings,
//! types and function names (for XML: tags as types, attributes as functions).

use std::ops::Range;

use ropey::Rope;
use tree_sitter::{Node, Parser, Query, QueryCursor, StreamingIterator, Tree};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Kw,
    Str,
    Ty,
    Fn,
    Comment,
    Num,
    Const,
    Var,
}

/// The languages the editor highlights, picked by file extension.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lang {
    Kotlin,
    Java,
    Xml,
}

impl Lang {
    pub fn for_path(path: &std::path::Path) -> Option<Lang> {
        match path.extension()?.to_str()? {
            "kt" | "kts" => Some(Lang::Kotlin),
            "java" => Some(Lang::Java),
            "xml" => Some(Lang::Xml),
            _ => None,
        }
    }
}

// Earlier patterns win where captures overlap (see `spans`).
const KOTLIN: &str = r#"
(line_comment) @comment
(block_comment) @comment
(string_literal) @str
(multiline_string_literal) @str
(character_literal) @str
(number_literal) @num
(float_literal) @num
((identifier) @const (#match? @const "^(true|false|null)$"))
((identifier) @ty (#match? @ty "^[A-Z]"))
(annotation) @ty
(variable_declaration (identifier) @var)
(function_declaration name: (identifier) @fn)
(call_expression (identifier) @fn)
(call_expression (navigation_expression (identifier) @fn .))
[
  "package" "import" "class" "interface" "object" "fun" "val" "var" "typealias"
  "override" "private" "public" "protected" "internal" "open" "abstract" "final"
  "data" "sealed" "enum" "companion" "inner" "lateinit" "const" "suspend" "inline"
  "return" "if" "else" "when" "for" "while" "do" "try" "catch" "finally" "throw"
  "is" "as" "in" "by" "init" "constructor" "where" "super" "this"
] @kw
"#;

const JAVA: &str = r#"
(line_comment) @comment
(block_comment) @comment
(string_literal) @str
(character_literal) @str
[
  (decimal_integer_literal) (hex_integer_literal) (octal_integer_literal) (binary_integer_literal)
  (decimal_floating_point_literal) (hex_floating_point_literal)
] @num
[(true) (false) (null_literal)] @const
(marker_annotation) @ty
(annotation) @ty
(type_identifier) @ty
((identifier) @ty (#match? @ty "^[A-Z]"))
(method_declaration name: (identifier) @fn)
(method_invocation name: (identifier) @fn)
(variable_declarator name: (identifier) @var)
[
  "package" "import" "class" "interface" "enum" "record" "extends" "implements"
  "public" "private" "protected" "static" "final" "abstract" "synchronized" "native"
  "transient" "volatile" "return" "if" "else" "for" "while" "do" "try" "catch" "finally"
  "throw" "throws" "new" "switch" "case" "default" "break" "continue" "instanceof"
] @kw
(void_type) @kw
(this) @kw
(super) @kw
"#;

const XML: &str = r#"
(Comment) @comment
(AttValue) @str
(STag (Name) @ty)
(ETag (Name) @ty)
(EmptyElemTag (Name) @ty)
(Attribute (Name) @fn)
(XMLDecl) @kw
"#;

struct Grammar {
    lang: tree_sitter::Language,
    query: Query,
    kinds: Vec<Kind>,
}

impl Grammar {
    fn new(lang: tree_sitter::Language, src: &str) -> Self {
        let query = Query::new(&lang, src).expect("highlight query");
        let kinds = query
            .capture_names()
            .iter()
            .map(|n| match *n {
                "kw" => Kind::Kw,
                "str" => Kind::Str,
                "ty" => Kind::Ty,
                "fn" => Kind::Fn,
                "num" => Kind::Num,
                "const" => Kind::Const,
                "var" => Kind::Var,
                _ => Kind::Comment,
            })
            .collect();
        Self { lang, query, kinds }
    }
}

pub struct Highlighter {
    parser: Parser,
    // ponytail: all three grammars and queries are built at start-up (a few hundred KB); build
    // each on first use if start-up memory matters.
    grammars: [Grammar; 3],
}

impl Highlighter {
    pub fn new() -> Self {
        Self {
            parser: Parser::new(),
            grammars: [
                Grammar::new(tree_sitter_kotlin_ng::LANGUAGE.into(), KOTLIN),
                Grammar::new(tree_sitter_java::LANGUAGE.into(), JAVA),
                Grammar::new(tree_sitter_xml::LANGUAGE_XML.into(), XML),
            ],
        }
    }

    fn grammar(&self, lang: Lang) -> &Grammar {
        &self.grammars[lang as usize]
    }

    /// Parse `rope`; with `old` (already `Tree::edit`ed to match), only the changed parts are
    /// reparsed.
    // ponytail: runs on the main thread; the spec's background parse (one in flight, old
    // highlights shifted meanwhile) is the upgrade if a big file's reparse misses 5 ms.
    pub fn parse(&mut self, lang: Lang, rope: &Rope, old: Option<&Tree>) -> Option<Tree> {
        let grammar = &self.grammars[lang as usize].lang;
        self.parser.set_language(grammar).expect("grammar ABI");
        let len = rope.len_bytes();
        self.parser.parse_with_options(
            &mut |byte, _| {
                if byte >= len {
                    return &b""[..];
                }
                let (chunk, start, _, _) = rope.chunk_at_byte(byte);
                &chunk.as_bytes()[byte - start..]
            },
            old,
            None,
        )
    }

    /// Sorted, non-overlapping spans inside `range` (byte offsets into the rope).
    pub fn spans(&self, lang: Lang, tree: &Tree, rope: &Rope, range: Range<usize>) -> Vec<(Range<usize>, Kind)> {
        let g = self.grammar(lang);
        let mut cursor = QueryCursor::new();
        cursor.set_byte_range(range.clone());
        let text = |n: Node| rope.byte_slice(n.byte_range()).chunks().map(str::as_bytes);
        let mut caps = cursor.captures(&g.query, tree.root_node(), text);
        let mut out: Vec<(Range<usize>, Kind, usize)> = Vec::new();
        while let Some((m, ix)) = caps.next() {
            let c = m.captures()[*ix];
            let r = c.node.byte_range();
            let r = r.start.max(range.start)..r.end.min(range.end);
            if r.is_empty() {
                continue;
            }
            out.push((r, g.kinds[c.index as usize], m.pattern_index));
        }
        // Same start: lower pattern index wins; then drop anything overlapping a kept span.
        out.sort_by_key(|(r, _, p)| (r.start, *p));
        let mut kept: Vec<(Range<usize>, Kind)> = Vec::with_capacity(out.len());
        for (r, k, _) in out {
            if kept.last().is_some_and(|(last, _)| r.start < last.end) {
                continue;
            }
            kept.push((r, k));
        }
        kept
    }

    /// Name of the innermost function or class around `byte`, for the breadcrumb.
    pub fn scope_at(tree: &Tree, rope: &Rope, byte: usize) -> Option<String> {
        let mut node = tree.root_node().descendant_for_byte_range(byte, byte)?;
        loop {
            if matches!(
                node.kind(),
                "function_declaration" | "class_declaration" | "method_declaration"
            )
                && let Some(name) = node.child_by_field_name("name")
            {
                return Some(rope.byte_slice(name.byte_range()).to_string());
            }
            node = node.parent()?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SRC: &str = include_str!("../../../fixtures/hello/app/src/main/java/dev/kiln/hello/MainActivity.kt");

    fn kinds_of(lang: Lang, src: &str) -> Vec<(String, Kind)> {
        let rope = Rope::from_str(src);
        let mut h = Highlighter::new();
        let tree = h.parse(lang, &rope, None).unwrap();
        h.spans(lang, &tree, &rope, 0..rope.len_bytes())
            .into_iter()
            .map(|(r, k)| (src[r].to_string(), k))
            .collect()
    }

    #[test]
    fn highlights_fixture() {
        let got = kinds_of(Lang::Kotlin, SRC);
        let has = |t: &str, k| got.iter().any(|(s, kk)| s == t && *kk == k);
        assert!(has("package", Kind::Kw), "{got:?}");
        assert!(has("override", Kind::Kw));
        assert!(has("fun", Kind::Kw));
        assert!(has("\"KilnHello\"", Kind::Str));
        assert!(has("Bundle", Kind::Ty));
        assert!(has("Log", Kind::Ty));
        assert!(has("onCreate", Kind::Fn));
        assert!(has("i", Kind::Fn));
        // Sorted and non-overlapping.
        let rope = Rope::from_str(SRC);
        let mut h = Highlighter::new();
        let tree = h.parse(Lang::Kotlin, &rope, None).unwrap();
        let spans = h.spans(Lang::Kotlin, &tree, &rope, 0..rope.len_bytes());
        assert!(spans.windows(2).all(|w| w[0].0.end <= w[1].0.start));
    }

    /// The captures themes colour beyond the original five.
    #[test]
    fn numbers_constants_variables() {
        let kt = kinds_of(Lang::Kotlin, "val count = 42 + 1.5f\nvar ok = true ?: null\n");
        let java = kinds_of(Lang::Java, "class A { int n = 0x1F; boolean b = false; Object o = null; }");
        let has = |got: &[(String, Kind)], t: &str, k| got.iter().any(|(s, kk)| s == t && *kk == k);
        for (t, k) in [("count", Kind::Var), ("42", Kind::Num), ("1.5f", Kind::Num), ("ok", Kind::Var), ("true", Kind::Const), ("null", Kind::Const)] {
            assert!(has(&kt, t, k), "{t}: {kt:?}");
        }
        for (t, k) in [("n", Kind::Var), ("0x1F", Kind::Num), ("false", Kind::Const), ("null", Kind::Const)] {
            assert!(has(&java, t, k), "{t}: {java:?}");
        }
    }

    /// Every edit path (typing at several cursors, undo, redo, Replace All, reload, a selection
    /// replaced) leaves the incrementally reparsed tree equal to a fresh parse.
    #[test]
    fn incremental_reparse_matches_fresh_parse() {
        let mut b = crate::buffer::Buffer::from_str(std::path::Path::new("/tmp/x.kt"), SRC);
        let mut h = Highlighter::new();
        let mut tree = h.parse(Lang::Kotlin, &b.rope, None).unwrap();
        b.take_syntax_edits();
        let steps = [
            "goto 3:1; type val x = \"a\\nb\"\n",
            "goto 1:2; next; next; type Zé😀",
            "undo",
            "redo",
            "replace-all /fun/fn/",
            "undo",
            "select 2:1 5:3; backspace",
            "paste // multi\\nline \"str\" { (",
            "reload fun main() {\\n    println(1)\\n}\\n",
            "goto 2:5; newline; type val y = listOf(1, 2)",
        ];
        for step in steps {
            crate::script::run(&mut b, step).unwrap();
            for e in b.take_syntax_edits() {
                tree.edit(&e);
            }
            // The edited old tree must already line up with the new text, or nothing is reused.
            let fresh = h.parse(Lang::Kotlin, &b.rope, None).unwrap();
            let (old, new) = (tree.root_node(), fresh.root_node());
            assert_eq!((old.end_byte(), old.end_position()), (new.end_byte(), new.end_position()), "edited tree, after {step}");
            tree = h.parse(Lang::Kotlin, &b.rope, Some(&tree)).unwrap();
            assert_eq!(tree.root_node().to_sexp(), fresh.root_node().to_sexp(), "after {step}");
            assert_eq!(tree.root_node().byte_range(), fresh.root_node().byte_range(), "after {step}");
        }
    }

    #[test]
    fn spans_clip_to_range_and_scope() {
        let rope = Rope::from_str(SRC);
        let mut h = Highlighter::new();
        let tree = h.parse(Lang::Kotlin, &rope, None).unwrap();
        let line = rope.line_to_byte(8)..rope.line_to_byte(9); // Log.i(...)
        let spans = h.spans(Lang::Kotlin, &tree, &rope, line.clone());
        assert!(spans.iter().all(|(r, _)| r.start >= line.start && r.end <= line.end));
        assert_eq!(Highlighter::scope_at(&tree, &rope, line.start + 10).as_deref(), Some("onCreate"));
    }

    #[test]
    fn highlights_java_and_xml_fixtures() {
        let java = kinds_of(
            Lang::Java,
            include_str!("../../../fixtures/multi/core/src/main/java/dev/kiln/core/Greeter.java"),
        );
        let has = |got: &[(String, Kind)], t: &str, k| got.iter().any(|(s, kk)| s == t && *kk == k);
        assert!(has(&java, "public", Kind::Kw), "{java:?}");
        assert!(has(&java, "String", Kind::Ty));
        assert!(has(&java, "greet", Kind::Fn));
        assert!(has(&java, "\"Hello, \"", Kind::Str));

        let xml = kinds_of(
            Lang::Xml,
            include_str!("../../../fixtures/hello/app/src/main/AndroidManifest.xml"),
        );
        assert!(has(&xml, "activity", Kind::Ty), "{xml:?}");
        assert!(has(&xml, "android:name", Kind::Fn));
        assert!(has(&xml, "\".MainActivity\"", Kind::Str));
        assert_eq!(Lang::for_path("a/B.java".as_ref()), Some(Lang::Java));
        assert_eq!(Lang::for_path("res/values/strings.xml".as_ref()), Some(Lang::Xml));
        assert_eq!(Lang::for_path("README.md".as_ref()), None);
    }
}
