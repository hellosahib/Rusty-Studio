//! Android XML completion: `android:` attribute names for the element under the cursor, enum and
//! flag values from the platform schema, and `@type/name` references from the resource index.

use std::path::{Path, PathBuf};

use kiln_android::res::{ResIndex, Schema};

/// The platform schema and the project's resources.
#[derive(Default)]
pub struct Intel {
    pub schema: Schema,
    pub res: ResIndex,
}

impl Intel {
    /// Loads the newest platform's attrs.xml (~600 KB parse) and indexes `res_dirs`.
    pub fn load(sdk: &Path, res_dirs: &[PathBuf]) -> Intel {
        let schema = Schema::platform_dir(sdk, None).map(|p| Schema::load(&p)).unwrap_or_default();
        Intel { schema, res: ResIndex::scan(res_dirs) }
    }
}

/// The model's res dirs, else `<module>/src/main/res` of every module directory with one.
pub fn res_dirs(root: &Path) -> Vec<PathBuf> {
    let model = kiln_android::sync::state(root).1;
    let mut dirs: Vec<PathBuf> = model.iter().flat_map(|m| &m.modules).flat_map(|m| m.res.clone()).collect();
    if dirs.is_empty() {
        let subdirs = std::fs::read_dir(root).into_iter().flatten().flatten().map(|e| e.path());
        dirs = subdirs.map(|d| d.join("src/main/res")).filter(|d| d.is_dir()).collect();
    }
    dirs
}

/// Where the cursor sits in the markup.
#[derive(Debug, PartialEq)]
pub enum Context {
    /// Typing an attribute name inside `<element …`.
    AttrName { element: String, prefix: String },
    /// Inside the quotes of `attr="…"`.
    AttrValue { element: String, attr: String, prefix: String },
}

/// The context at the end of `before` (the text up to the cursor).
pub fn context(before: &str) -> Option<Context> {
    #[derive(PartialEq)]
    enum St {
        Text,
        Comment,
        TagName,
        InTag,
        Value(char),
    }
    let (mut st, mut element, mut tok, mut attr, mut after_eq) = (St::Text, String::new(), String::new(), String::new(), false);
    for (i, c) in before.char_indices() {
        match st {
            St::Text if c == '<' => {
                if before[i..].starts_with("<!--") {
                    st = St::Comment;
                } else {
                    st = St::TagName;
                    element.clear();
                }
            }
            St::Text => {}
            St::Comment => {
                if before[..=i].ends_with("-->") {
                    st = St::Text;
                }
            }
            St::TagName if c == '>' => st = St::Text,
            St::TagName if c.is_whitespace() => {
                st = St::InTag;
                tok.clear();
                after_eq = false;
            }
            St::TagName => element.push(c),
            St::InTag => {
                after_eq = false;
                match c {
                    '>' => st = St::Text,
                    '"' | '\'' => {
                        st = St::Value(c);
                        tok.clear();
                    }
                    '=' => {
                        attr = std::mem::take(&mut tok);
                        after_eq = true;
                    }
                    '/' => tok.clear(),
                    c if c.is_whitespace() => tok.clear(),
                    c => tok.push(c),
                }
            }
            St::Value(q) if c == q => st = St::InTag,
            St::Value(_) => tok.push(c),
        }
    }
    if element.is_empty() || element.starts_with(['/', '?', '!']) {
        return None;
    }
    match st {
        St::InTag if !after_eq => Some(Context::AttrName { element, prefix: tok }),
        St::Value(_) => Some(Context::AttrValue { element, attr, prefix: tok }),
        _ => None,
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Item {
    pub label: String,
    /// Replaces the last `replace` characters before the cursor.
    pub insert: String,
    /// LSP only: the signature or type after the label, and the item's kind marker.
    pub detail: String,
    pub kind: &'static str,
}

/// What to offer: replace this many characters before the cursor with one of `items`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Completion {
    pub replace: usize,
    pub items: Vec<Item>,
}

const MAX_ITEMS: usize = 200;

pub fn complete(ctx: &Context, intel: &Intel) -> Completion {
    let item = |s: String, insert: String| Item { label: s, insert, ..Default::default() };
    match ctx {
        Context::AttrName { element, prefix } => {
            let items = intel
                .schema
                .attrs_for(element)
                .into_iter()
                .map(|a| format!("android:{a}"))
                .filter(|full| full.starts_with(prefix.as_str()) || (!prefix.contains(':') && full[8..].starts_with(prefix.as_str())))
                .map(|full| {
                    let insert = format!("{full}=\"\"");
                    item(full, insert)
                })
                .take(MAX_ITEMS)
                .collect();
            Completion { replace: prefix.chars().count(), items }
        }
        Context::AttrValue { prefix, .. } if prefix.starts_with('@') => {
            let body = prefix.trim_start_matches('@').trim_start_matches('+');
            let items = match body.split_once('/') {
                Some((kind, name)) => intel.res.names(kind, name).map(|n| item(format!("@{kind}/{n}"), format!("@{kind}/{n}"))).take(MAX_ITEMS).collect(),
                None => {
                    let mut kinds: Vec<&str> = intel.res.entries.keys().map(|(k, _)| k.as_str()).filter(|k| k.starts_with(body)).collect();
                    kinds.dedup();
                    kinds.into_iter().map(|k| item(format!("@{k}/"), format!("@{k}/"))).collect()
                }
            };
            Completion { replace: prefix.chars().count(), items }
        }
        Context::AttrValue { attr, prefix, .. } => {
            // Flags combine with `|`: complete only the part after the last one.
            let part = prefix.rsplit('|').next().unwrap_or("");
            let name = attr.strip_prefix("android:").unwrap_or(attr);
            let values = intel.schema.attrs.get(name).map(|d| d.values.as_slice()).unwrap_or_default();
            let items = values.iter().filter(|v| v.starts_with(part)).map(|v| item(v.clone(), v.clone())).collect();
            Completion { replace: part.chars().count(), items }
        }
    }
}

/// The popup to show, if any: nothing when there is nothing to offer, or when the only item is
/// what is already typed.
pub fn at(before: &str, intel: &Intel) -> Option<Completion> {
    let ctx = context(before)?;
    if matches!(&ctx, Context::AttrName { prefix, .. } if prefix.is_empty()) {
        return None;
    }
    let c = complete(&ctx, intel);
    let typed: String = before.chars().rev().take(c.replace).collect::<Vec<_>>().into_iter().rev().collect();
    let done = c.items.len() == 1 && c.items[0].insert == typed;
    (!c.items.is_empty() && !done).then_some(c)
}

#[cfg(test)]
mod tests {
    use super::*;
    use kiln_android::res::AttrDef;

    fn intel() -> Intel {
        let mut s = Schema::default();
        s.styleables.insert("View".into(), vec!["id".into(), "visibility".into(), "layout_gravity".into()]);
        s.styleables.insert("AndroidManifestActivity".into(), vec!["name".into(), "exported".into()]);
        s.attrs.insert("visibility".into(), AttrDef { format: String::new(), values: vec!["visible".into(), "invisible".into(), "gone".into()] });
        s.attrs.insert("layout_gravity".into(), AttrDef { format: String::new(), values: vec!["top".into(), "center".into(), "center_vertical".into()] });
        let dir = std::env::temp_dir().join(format!("kiln-xmlc-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("values")).unwrap();
        std::fs::write(dir.join("values/strings.xml"), "<resources>\n<string name=\"app_name\">A</string>\n<string name=\"greet\">G</string>\n<color name=\"red\">#f00</color>\n</resources>").unwrap();
        let res = ResIndex::scan(std::slice::from_ref(&dir));
        std::fs::remove_dir_all(&dir).unwrap();
        Intel { schema: s, res }
    }

    #[test]
    fn contexts() {
        let name = |e: &str, p: &str| Some(Context::AttrName { element: e.into(), prefix: p.into() });
        let value = |e: &str, a: &str, p: &str| Some(Context::AttrValue { element: e.into(), attr: a.into(), prefix: p.into() });
        assert_eq!(context("<manifest>\n  <activity android:na"), name("activity", "android:na"));
        assert_eq!(context("<TextView\n    android:text=\"hi\"\n    "), name("TextView", ""));
        assert_eq!(context("<TextView android:visibility=\"go"), value("TextView", "android:visibility", "go"));
        assert_eq!(context("<a x='1>2' y='@str"), value("a", "y", "@str"));
        assert_eq!(context("<TextView android:text="), None);
        assert_eq!(context("<a b=\"c\">text"), None);
        assert_eq!(context("<!-- <a b"), None);
        assert_eq!(context("<!-- <a --> <b c"), name("b", "c"));
        assert_eq!(context("</a"), None);
        assert_eq!(context("<?xml version=\"1."), None);
        assert_eq!(context("<a/><b/>"), None);
    }

    #[test]
    fn candidates() {
        let i = intel();
        let labels = |before: &str| at(before, &i).map(|c| (c.replace, c.items.into_iter().map(|x| x.insert).collect::<Vec<_>>()));
        assert_eq!(labels("<TextView android:vis"), Some((11, vec!["android:visibility=\"\"".into()])));
        assert_eq!(labels("<TextView vis"), Some((3, vec!["android:visibility=\"\"".into()])));
        assert_eq!(labels("<activity android:"), Some((8, vec!["android:exported=\"\"".into(), "android:name=\"\"".into()])));
        assert_eq!(labels("<TextView android:visibility=\""), Some((0, vec!["visible".into(), "invisible".into(), "gone".into()])));
        assert_eq!(labels("<View android:layout_gravity=\"top|cen"), Some((3, vec!["center".into(), "center_vertical".into()])));
        assert_eq!(labels("<TextView android:text=\"@s"), Some((2, vec!["@string/".into()])));
        assert_eq!(labels("<TextView android:text=\"@string/g"), Some((9, vec!["@string/greet".into()])));
        // Fully typed: no popup.
        assert_eq!(labels("<TextView android:visibility=\"gone"), None);
        assert_eq!(labels("<TextView "), None);
    }
}
