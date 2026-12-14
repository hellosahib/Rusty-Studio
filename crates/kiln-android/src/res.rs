//! Android resources without a JVM: a project resource index (`res/values` entries and
//! file-based resources) and the platform's attribute schema (`attrs.xml`,
//! `attrs_manifest.xml`) for XML completion. Spec: "Android XML and manifest" (schema completion
//! from attrs.xml) and the v2 own resource index.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

/// One tag event from [`tags`]. Text, comments, CDATA and processing instructions are skipped.
#[derive(Debug, PartialEq)]
pub enum Tag<'a> {
    Start {
        name: &'a str,
        attrs: Vec<(&'a str, &'a str)>,
        empty: bool,
        line: usize,
    },
    End {
        name: &'a str,
    },
}

/// A forgiving tag scanner: enough for resource files and attrs.xml, not a validating parser.
/// Attribute values are returned raw (entities are not decoded). `line` is 1-based.
pub fn tags(xml: &str) -> Vec<Tag<'_>> {
    let b = xml.as_bytes();
    let mut out = Vec::new();
    let (mut i, mut line) = (0, 1);
    let skip_to = |from: usize, pat: &str| {
        xml[from..]
            .find(pat)
            .map_or(b.len(), |p| from + p + pat.len())
    };
    while i < b.len() {
        let Some(lt) = xml[i..].find('<').map(|p| i + p) else {
            break;
        };
        line += xml[i..lt].matches('\n').count();
        let end = if xml[lt..].starts_with("<!--") {
            skip_to(lt, "-->")
        } else if xml[lt..].starts_with("<![CDATA[") {
            skip_to(lt, "]]>")
        } else if xml[lt..].starts_with("<?") || xml[lt..].starts_with("<!") {
            skip_to(lt, ">")
        } else {
            let gt = tag_end(xml, lt);
            let inner = &xml[lt + 1..gt.saturating_sub(1).max(lt + 1)];
            if let Some(name) = inner.strip_prefix('/') {
                out.push(Tag::End { name: name.trim() });
            } else {
                let empty = inner.ends_with('/');
                let inner = inner.trim_end_matches('/');
                let name_end = inner
                    .find(|c: char| c.is_whitespace())
                    .unwrap_or(inner.len());
                out.push(Tag::Start {
                    name: &inner[..name_end],
                    attrs: attrs(&inner[name_end..]),
                    empty,
                    line,
                });
            }
            gt
        };
        line += xml[lt..end].matches('\n').count();
        i = end;
    }
    out
}

/// Index just past the `>` that closes the tag at `lt`, ignoring `>` inside quoted values.
fn tag_end(xml: &str, lt: usize) -> usize {
    let mut quote = None;
    for (k, c) in xml[lt..].char_indices() {
        match (quote, c) {
            (None, '"' | '\'') => quote = Some(c),
            (Some(q), c) if c == q => quote = None,
            (None, '>') => return lt + k + 1,
            _ => {}
        }
    }
    xml.len()
}

fn attrs(s: &str) -> Vec<(&str, &str)> {
    let mut out = Vec::new();
    let mut rest = s;
    while let Some(eq) = rest.find('=') {
        let key = rest[..eq].trim();
        let after = rest[eq + 1..].trim_start();
        let Some(q) = after.chars().next().filter(|c| *c == '"' || *c == '\'') else {
            break;
        };
        let Some(close) = after[1..].find(q) else {
            break;
        };
        out.push((key, &after[1..1 + close]));
        rest = &after[close + 2..];
    }
    out
}

fn attr<'a>(attrs: &[(&'a str, &'a str)], key: &str) -> Option<&'a str> {
    attrs.iter().find(|(k, _)| *k == key).map(|(_, v)| *v)
}

/// Where a resource is defined.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Location {
    pub path: PathBuf,
    pub line: usize,
}

/// `(type, name)` → definitions, e.g. `("string", "app_name")` or `("layout", "main")`. One name can
/// have several definitions (qualifiers such as `values-fr`, `layout-land`).
#[derive(Default, Debug)]
pub struct ResIndex {
    pub entries: BTreeMap<(String, String), Vec<Location>>,
}

/// Value types declared inside `<resources>`; `item type="x"` adds `x`.
const VALUE_TAGS: &[&str] = &[
    "string",
    "color",
    "dimen",
    "bool",
    "integer",
    "style",
    "array",
    "string-array",
    "integer-array",
    "plurals",
    "attr",
    "declare-styleable",
    "fraction",
];

impl ResIndex {
    /// Index every `res` directory (from the project model's source sets).
    pub fn scan(res_dirs: &[PathBuf]) -> ResIndex {
        let mut idx = ResIndex::default();
        for res in res_dirs {
            let Ok(dirs) = fs::read_dir(res) else {
                continue;
            };
            for dir in dirs.flatten().map(|d| d.path()).filter(|p| p.is_dir()) {
                let folder = dir
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned();
                let kind = folder.split('-').next().unwrap_or_default().to_string();
                let Ok(files) = fs::read_dir(&dir) else {
                    continue;
                };
                for file in files.flatten().map(|f| f.path()) {
                    if kind == "values" {
                        if let Ok(text) = fs::read_to_string(&file) {
                            idx.add_values(&file, &text);
                        }
                        continue;
                    }
                    let stem = file.file_name().unwrap_or_default().to_string_lossy();
                    let name = stem.split('.').next().unwrap_or_default().to_string();
                    idx.add(&kind, &name, &file, 1);
                    if file.extension().is_some_and(|e| e == "xml")
                        && let Ok(text) = fs::read_to_string(&file)
                    {
                        idx.add_ids(&file, &text);
                    }
                }
            }
        }
        idx
    }

    fn add(&mut self, kind: &str, name: &str, path: &Path, line: usize) {
        let loc = Location {
            path: path.to_path_buf(),
            line,
        };
        self.entries
            .entry((kind.to_string(), name.to_string()))
            .or_default()
            .push(loc);
    }

    fn add_values(&mut self, path: &Path, text: &str) {
        for t in tags(text) {
            if let Tag::Start {
                name, attrs, line, ..
            } = t
                && let Some(res_name) = attr(&attrs, "name")
            {
                let kind = match name {
                    "item" => attr(&attrs, "type").unwrap_or_default(),
                    "string-array" | "integer-array" => "array",
                    "declare-styleable" => "styleable",
                    n if VALUE_TAGS.contains(&n) => n,
                    _ => continue,
                };
                if !kind.is_empty() {
                    // Styles are referenced as R.style.Theme_App for name="Theme.App".
                    self.add(kind, res_name, path, line);
                }
            }
        }
    }

    /// `@+id/foo` in layouts and menus declares `R.id.foo`.
    fn add_ids(&mut self, path: &Path, text: &str) {
        for t in tags(text) {
            if let Tag::Start { attrs, line, .. } = t {
                for (_, v) in attrs {
                    if let Some(id) = v.strip_prefix("@+id/") {
                        self.add("id", id, path, line);
                    }
                }
            }
        }
    }

    /// Where `@type/name` or `R.type.name` is defined (dots and underscores are interchangeable
    /// for styles).
    pub fn lookup(&self, kind: &str, name: &str) -> &[Location] {
        let direct = self.entries.get(&(kind.to_string(), name.to_string()));
        let dotted = || {
            self.entries
                .get(&(kind.to_string(), name.replace('_', ".")))
        };
        direct.or_else(dotted).map_or(&[], Vec::as_slice)
    }

    /// Names of one type starting with `prefix`, for `@string/` completion.
    pub fn names<'a>(
        &'a self,
        kind: &'a str,
        prefix: &'a str,
    ) -> impl Iterator<Item = &'a str> + 'a {
        self.entries
            .keys()
            .filter(move |(k, n)| k == kind && n.starts_with(prefix))
            .map(|(_, n)| n.as_str())
    }
}

/// One attribute from the platform schema.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AttrDef {
    /// e.g. "dimension", "reference|color"; empty when only enum or flag values are allowed.
    pub format: String,
    /// enum or flag value names.
    pub values: Vec<String>,
}

/// The platform's attribute schema: styleable → attributes, attribute → format and values.
#[derive(Default, Debug)]
pub struct Schema {
    pub attrs: BTreeMap<String, AttrDef>,
    pub styleables: BTreeMap<String, Vec<String>>,
}

impl Schema {
    /// `attrs.xml` and `attrs_manifest.xml` from `<sdk>/platforms/<platform>/data/res/values`.
    pub fn load(platform: &Path) -> Schema {
        let mut s = Schema::default();
        for f in ["attrs.xml", "attrs_manifest.xml"] {
            if let Ok(text) = fs::read_to_string(platform.join("data/res/values").join(f)) {
                s.add(&text);
            }
        }
        s
    }

    /// The newest installed platform that has the schema files, or the one named `android-<api>`.
    pub fn platform_dir(sdk: &Path, api: Option<&str>) -> Option<PathBuf> {
        if let Some(api) = api {
            let p = sdk.join("platforms").join(format!("android-{api}"));
            return p.join("data/res/values/attrs.xml").is_file().then_some(p);
        }
        let mut dirs: Vec<(Vec<u32>, PathBuf)> = fs::read_dir(sdk.join("platforms"))
            .ok()?
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.join("data/res/values/attrs.xml").is_file())
            .map(|p| {
                let name = p
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned();
                let ver = name
                    .trim_start_matches("android-")
                    .split('.')
                    .map(|n| n.parse().unwrap_or(0))
                    .collect();
                (ver, p)
            })
            .collect();
        dirs.sort();
        dirs.pop().map(|(_, p)| p)
    }

    fn add(&mut self, xml: &str) {
        let mut styleable: Option<String> = None;
        let mut current: Option<String> = None;
        for t in tags(xml) {
            match t {
                Tag::Start {
                    name: "declare-styleable",
                    attrs,
                    empty: false,
                    ..
                } => {
                    styleable = attr(&attrs, "name").map(str::to_string);
                }
                Tag::End {
                    name: "declare-styleable",
                } => styleable = None,
                Tag::Start {
                    name: "attr",
                    attrs,
                    empty,
                    ..
                } => {
                    let Some(n) = attr(&attrs, "name") else {
                        continue;
                    };
                    let n = n.trim_start_matches("android:").to_string();
                    let def = self.attrs.entry(n.clone()).or_default();
                    if let Some(f) = attr(&attrs, "format") {
                        def.format = f.to_string();
                    }
                    if let Some(s) = &styleable {
                        self.styleables
                            .entry(s.clone())
                            .or_default()
                            .push(n.clone());
                    }
                    current = (!empty).then_some(n);
                }
                Tag::End { name: "attr" } => current = None,
                Tag::Start {
                    name: "enum" | "flag",
                    attrs,
                    ..
                } => {
                    if let (Some(a), Some(v)) = (&current, attr(&attrs, "name")) {
                        let values = &mut self.attrs.entry(a.clone()).or_default().values;
                        if !values.iter().any(|x| x == v) {
                            values.push(v.to_string());
                        }
                    }
                }
                _ => {}
            }
        }
    }

    /// `android:` attributes allowed on an element. Manifest tags map to their
    /// `AndroidManifest<Tag>` styleable (`intent-filter` → `AndroidManifestIntentFilter`); view
    /// tags (`TextView`, `androidx.foo.Bar`) get their own styleable plus View's and the layout
    /// params'.
    // ponytail: no class hierarchy, so a Button gets TextView's attributes only through View's;
    // read the hierarchy from android.jar if completion needs it.
    pub fn attrs_for(&self, element: &str) -> Vec<&str> {
        let manifest = |tag: &str| {
            let camel: String = tag
                .split('-')
                .map(|w| {
                    let mut c = w.chars();
                    c.next()
                        .map(|f| f.to_ascii_uppercase().to_string() + c.as_str())
                        .unwrap_or_default()
                })
                .collect();
            if tag == "manifest" {
                "AndroidManifest".to_string()
            } else {
                format!("AndroidManifest{camel}")
            }
        };
        let simple = element.rsplit('.').next().unwrap_or(element);
        let mut names: Vec<String> = vec![manifest(element)];
        if simple.starts_with(|c: char| c.is_ascii_uppercase()) {
            names = vec![
                simple.to_string(),
                "View".into(),
                "ViewGroup_Layout".into(),
                "ViewGroup_MarginLayout".into(),
            ];
        }
        let mut out: Vec<&str> = names
            .iter()
            .filter_map(|n| self.styleables.get(n))
            .flatten()
            .map(String::as_str)
            .collect();
        out.sort_unstable();
        out.dedup();
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scanner_handles_comments_quotes_and_lines() {
        let xml = "<?xml version=\"1.0\"?>\n<!-- a <b> -->\n<a x=\"1>2\" y='q'>\n  <b/>\n</a>";
        let t = tags(xml);
        assert_eq!(
            t,
            vec![
                Tag::Start {
                    name: "a",
                    attrs: vec![("x", "1>2"), ("y", "q")],
                    empty: false,
                    line: 3
                },
                Tag::Start {
                    name: "b",
                    attrs: vec![],
                    empty: true,
                    line: 4
                },
                Tag::End { name: "a" },
            ]
        );
    }

    #[test]
    fn schema_reads_styleables_enums_and_manifest_names() {
        let mut s = Schema::default();
        s.add(
            r#"<resources>
              <attr name="textSize" format="dimension" />
              <declare-styleable name="View">
                <attr name="id" format="reference" />
                <attr name="visibility">
                  <!-- comment -->
                  <enum name="visible" value="0" />
                  <enum name="gone" value="2" />
                </attr>
              </declare-styleable>
              <declare-styleable name="TextView"><attr name="textSize" /></declare-styleable>
              <declare-styleable name="AndroidManifestIntentFilter"><attr name="priority" format="integer"/></declare-styleable>
            </resources>"#,
        );
        assert_eq!(s.attrs["visibility"].values, vec!["visible", "gone"]);
        assert_eq!(s.attrs["textSize"].format, "dimension");
        assert_eq!(
            s.attrs_for("TextView"),
            vec!["id", "textSize", "visibility"]
        );
        assert_eq!(s.attrs_for("intent-filter"), vec!["priority"]);
    }

    #[test]
    fn index_finds_values_files_and_ids() {
        let dir = std::env::temp_dir().join(format!("kiln-res-{}", std::process::id()));
        let res = dir.join("res");
        fs::create_dir_all(res.join("values")).unwrap();
        fs::create_dir_all(res.join("layout-land")).unwrap();
        fs::write(
            res.join("values/strings.xml"),
            "<resources>\n  <string name=\"app_name\">A</string>\n  <style name=\"Theme.App\"/>\n  <item type=\"id\" name=\"spare\"/>\n</resources>",
        )
        .unwrap();
        fs::write(
            res.join("layout-land/main.xml"),
            "<LinearLayout>\n<Button android:id=\"@+id/greet\"/>\n</LinearLayout>",
        )
        .unwrap();
        let idx = ResIndex::scan(std::slice::from_ref(&res));
        assert_eq!(idx.lookup("string", "app_name")[0].line, 2);
        assert_eq!(idx.lookup("style", "Theme_App").len(), 1);
        assert_eq!(idx.lookup("id", "spare").len(), 1);
        assert_eq!(idx.lookup("layout", "main").len(), 1);
        assert_eq!(idx.lookup("id", "greet")[0].line, 2);
        assert_eq!(
            idx.names("string", "app").collect::<Vec<_>>(),
            vec!["app_name"]
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// Against the installed SDK, when there is one.
    #[test]
    fn real_platform_schema() {
        let Some(sdk) = std::env::var_os("ANDROID_HOME")
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME").map(|h| PathBuf::from(h).join("Library/Android/sdk"))
            })
        else {
            return;
        };
        let Some(p) = Schema::platform_dir(&sdk, None) else {
            return;
        };
        let t = std::time::Instant::now();
        let s = Schema::load(&p);
        eprintln!(
            "{} attrs, {} styleables in {:?}",
            s.attrs.len(),
            s.styleables.len(),
            t.elapsed()
        );
        assert!(s.attrs_for("TextView").contains(&"textSize"));
        assert!(s.attrs_for("activity").contains(&"exported"));
        assert!(s.attrs["visibility"].values.contains(&"gone".to_string()));
    }
}
