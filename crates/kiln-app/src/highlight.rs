//! Kotlin syntax highlighting with tree-sitter: keywords, strings, types and function names.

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
}

// Earlier patterns win where captures overlap (see `spans`).
const QUERY: &str = r#"
(line_comment) @comment
(block_comment) @comment
(string_literal) @str
(multiline_string_literal) @str
(character_literal) @str
((identifier) @ty (#match? @ty "^[A-Z]"))
(annotation) @ty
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

pub struct Highlighter {
    parser: Parser,
    query: Query,
    kinds: Vec<Kind>,
}

impl Highlighter {
    pub fn new() -> Self {
        let lang: tree_sitter::Language = tree_sitter_kotlin_ng::LANGUAGE.into();
        let mut parser = Parser::new();
        parser.set_language(&lang).expect("kotlin grammar ABI");
        let query = Query::new(&lang, QUERY).expect("highlight query");
        let kinds = query
            .capture_names()
            .iter()
            .map(|n| match *n {
                "kw" => Kind::Kw,
                "str" => Kind::Str,
                "ty" => Kind::Ty,
                "fn" => Kind::Fn,
                _ => Kind::Comment,
            })
            .collect();
        Self { parser, query, kinds }
    }

    // ponytail: full reparse per edit; pass the old tree with InputEdits if big files get slow.
    pub fn parse(&mut self, rope: &Rope) -> Option<Tree> {
        let len = rope.len_bytes();
        self.parser.parse_with_options(
            &mut |byte, _| {
                if byte >= len {
                    return &b""[..];
                }
                let (chunk, start, _, _) = rope.chunk_at_byte(byte);
                &chunk.as_bytes()[byte - start..]
            },
            None,
            None,
        )
    }

    /// Sorted, non-overlapping spans inside `range` (byte offsets into the rope).
    pub fn spans(&self, tree: &Tree, rope: &Rope, range: Range<usize>) -> Vec<(Range<usize>, Kind)> {
        let mut cursor = QueryCursor::new();
        cursor.set_byte_range(range.clone());
        let text = |n: Node| rope.byte_slice(n.byte_range()).chunks().map(str::as_bytes);
        let mut caps = cursor.captures(&self.query, tree.root_node(), text);
        let mut out: Vec<(Range<usize>, Kind, usize)> = Vec::new();
        while let Some((m, ix)) = caps.next() {
            let c = m.captures()[*ix];
            let r = c.node.byte_range();
            let r = r.start.max(range.start)..r.end.min(range.end);
            if r.is_empty() {
                continue;
            }
            out.push((r, self.kinds[c.index as usize], m.pattern_index));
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
            if matches!(node.kind(), "function_declaration" | "class_declaration")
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

    fn kinds_of(src: &str) -> Vec<(String, Kind)> {
        let rope = Rope::from_str(src);
        let mut h = Highlighter::new();
        let tree = h.parse(&rope).unwrap();
        h.spans(&tree, &rope, 0..rope.len_bytes())
            .into_iter()
            .map(|(r, k)| (src[r].to_string(), k))
            .collect()
    }

    #[test]
    fn highlights_fixture() {
        let got = kinds_of(SRC);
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
        let tree = h.parse(&rope).unwrap();
        let spans = h.spans(&tree, &rope, 0..rope.len_bytes());
        assert!(spans.windows(2).all(|w| w[0].0.end <= w[1].0.start));
    }

    #[test]
    fn spans_clip_to_range_and_scope() {
        let rope = Rope::from_str(SRC);
        let mut h = Highlighter::new();
        let tree = h.parse(&rope).unwrap();
        let line = rope.line_to_byte(8)..rope.line_to_byte(9); // Log.i(...)
        let spans = h.spans(&tree, &rope, line.clone());
        assert!(spans.iter().all(|(r, _)| r.start >= line.start && r.end <= line.end));
        assert_eq!(Highlighter::scope_at(&tree, &rope, line.start + 10).as_deref(), Some("onCreate"));
    }
}
