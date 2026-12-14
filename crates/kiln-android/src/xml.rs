//! Just enough XML for JUnit and lint reports: elements, attributes, text and CDATA. Comments,
//! the prolog and DOCTYPE are skipped; namespaces are kept as part of the name.

#[derive(Debug, PartialEq)]
pub(crate) enum Ev<'a> {
    /// Name, attributes (unescaped), self-closing.
    Open(&'a str, Vec<(&'a str, String)>, bool),
    Close(&'a str),
    /// Unescaped text; whitespace-only runs are dropped.
    Text(String),
}

pub(crate) fn attr<'a>(attrs: &'a [(&str, String)], key: &str) -> Option<&'a str> {
    attrs
        .iter()
        .find(|(k, _)| *k == key)
        .map(|(_, v)| v.as_str())
}

fn skip_past<'a>(s: &'a str, end: &str) -> &'a str {
    s.find(end).map_or("", |i| &s[i + end.len()..])
}

pub(crate) fn parse(mut s: &str) -> Vec<Ev<'_>> {
    let mut out = Vec::new();
    while !s.is_empty() {
        if let Some(r) = s.strip_prefix("<![CDATA[") {
            let end = r.find("]]>").unwrap_or(r.len());
            if !r[..end].trim().is_empty() {
                out.push(Ev::Text(r[..end].to_string()));
            }
            s = skip_past(r, "]]>");
        } else if s.starts_with("<!--") {
            s = skip_past(s, "-->");
        } else if s.starts_with("<?") || s.starts_with("<!") {
            s = skip_past(s, ">");
        } else if let Some(r) = s.strip_prefix("</") {
            let end = r.find('>').unwrap_or(r.len());
            out.push(Ev::Close(r[..end].trim()));
            s = skip_past(r, ">");
        } else if let Some(r) = s.strip_prefix('<') {
            let end = r
                .find(|c: char| c.is_whitespace() || c == '/' || c == '>')
                .unwrap_or(r.len());
            let name = &r[..end];
            let mut r = &r[end..];
            let mut attrs = Vec::new();
            let closed = loop {
                r = r.trim_start();
                if let Some(rest) = r.strip_prefix("/>") {
                    r = rest;
                    break true;
                }
                if let Some(rest) = r.strip_prefix('>') {
                    r = rest;
                    break false;
                }
                let Some((key, rest)) = r.split_once('=') else {
                    r = "";
                    break false;
                };
                let rest = rest.trim_start();
                let Some(q) = rest.chars().next().filter(|c| *c == '"' || *c == '\'') else {
                    r = "";
                    break false;
                };
                let body = &rest[1..];
                let end = body.find(q).unwrap_or(body.len());
                attrs.push((key.trim(), unescape(&body[..end])));
                r = body.get(end + 1..).unwrap_or("");
            };
            out.push(Ev::Open(name, attrs, closed));
            s = r;
        } else {
            let end = s.find('<').unwrap_or(s.len());
            if !s[..end].trim().is_empty() {
                out.push(Ev::Text(unescape(&s[..end])));
            }
            s = &s[end..];
        }
    }
    out
}

fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        let Some(semi) = rest.find(';').filter(|n| *n <= 10) else {
            out.push('&');
            rest = &rest[1..];
            continue;
        };
        let ent = &rest[1..semi];
        let c = match ent {
            "lt" => Some('<'),
            "gt" => Some('>'),
            "amp" => Some('&'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            _ => ent
                .strip_prefix("#x")
                .map(|h| u32::from_str_radix(h, 16))
                .or_else(|| ent.strip_prefix('#').map(str::parse))
                .and_then(Result::ok)
                .and_then(char::from_u32),
        };
        match c {
            Some(c) => {
                out.push(c);
                rest = &rest[semi + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events() {
        let x = "<?xml version=\"1.0\"?>\n<!-- c -->\n<a k=\"1 &lt; 2\" j='x'>\n  <b/>\n  t &amp; &#65;&#x42; &bogus\n<c><![CDATA[raw <x>]]></c></a>";
        assert_eq!(
            parse(x),
            [
                Ev::Open("a", vec![("k", "1 < 2".into()), ("j", "x".into())], false),
                Ev::Open("b", vec![], true),
                Ev::Text("\n  t & AB &bogus\n".into()),
                Ev::Open("c", vec![], false),
                Ev::Text("raw <x>".into()),
                Ev::Close("c"),
                Ev::Close("a"),
            ]
        );
        // Truncated input ends quietly.
        assert_eq!(
            parse("<a k=\"1"),
            [Ev::Open("a", vec![("k", "1".into())], false)]
        );
    }
}
