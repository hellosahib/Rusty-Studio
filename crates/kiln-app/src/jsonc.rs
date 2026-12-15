//! JSON with comments and trailing commas (VS Code themes, settings.json): strip both, keeping
//! byte offsets' lines intact so serde_json's error line numbers still point at the file.

pub fn parse(text: &str) -> Result<serde_json::Value, String> {
    serde_json::from_str(&strip(text)).map_err(|e| e.to_string())
}

/// Drop `//` and `/* */` comments (outside strings) and commas before `}` or `]`. Comment
/// text becomes spaces, but newlines stay.
pub fn strip(text: &str) -> String {
    let b = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    // Where the last comma written outside a string sits in `out`, while only blanks follow it.
    let mut comma: Option<usize> = None;
    while i < b.len() {
        let c = b[i];
        if c == b'"' {
            let start = i;
            i += 1;
            while i < b.len() && b[i] != b'"' {
                i += if b[i] == b'\\' { 2 } else { 1 };
            }
            i = (i + 1).min(b.len());
            out.push_str(&text[start..i]);
            comma = None;
        } else if text[i..].starts_with("//") {
            while i < b.len() && b[i] != b'\n' {
                out.push(' ');
                i += 1;
            }
        } else if text[i..].starts_with("/*") {
            let end = text[i + 2..].find("*/").map_or(b.len(), |e| i + 2 + e + 2);
            for ch in text[i..end].chars() {
                out.push(if ch == '\n' { '\n' } else { ' ' });
            }
            i = end;
        } else {
            let ch = text[i..].chars().next().expect("in bounds");
            if (ch == '}' || ch == ']')
                && let Some(at) = comma.take()
            {
                out.replace_range(at..at + 1, " ");
            }
            if ch == ',' {
                comma = Some(out.len());
            } else if !ch.is_whitespace() {
                comma = None;
            }
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn comments_and_trailing_commas() {
        let src = "{\n  // a comment, with \"quotes\"\n  \"url\": \"http://x/*y*/\", /* block\n spans */\n  \"esc\": \"a\\\"//b\",\n  \"list\": [1, 2,],\n}\n";
        let v = parse(src).unwrap();
        assert_eq!(v["url"], "http://x/*y*/");
        assert_eq!(v["esc"], "a\"//b");
        assert_eq!(v["list"], serde_json::json!([1, 2]));
        // Lines survive, so errors point at the right one.
        assert_eq!(strip(src).lines().count(), src.lines().count());
        let err = parse("{\n\n  \"a\": oops,\n}").unwrap_err();
        assert!(err.contains("line 3"), "{err}");
    }
}
