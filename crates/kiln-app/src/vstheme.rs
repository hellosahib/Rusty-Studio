//! Themes: the built-in light and dark palettes, and Kiln themes in
//! `~/Library/Application Support/Kiln/themes/<name>.json` imported from VS Code colour themes
//! (`--import-theme`, Kiln › Import Theme…).
//!
//! A Kiln theme is `{"name", "dark", "colors": {<Palette field>: "#rrggbb[aa]"}}`: the built-in
//! palette for `dark`, with the named colours replaced.

use std::fs;
use std::path::{Path, PathBuf};

use gpui::{Hsla, Rgba};
use serde_json::{Map, Value, json};

use crate::theme::Palette;

/// VS Code workbench keys and the palette fields they set.
const WORKBENCH: &[(&str, &str)] = &[
    ("editor.background", "editor"),
    ("editor.foreground", "text"),
    ("editor.selectionBackground", "sel"),
    ("editor.inactiveSelectionBackground", "sel_inactive"),
    ("editor.lineHighlightBackground", "cur"),
    ("editorLineNumber.foreground", "gutter"),
];

/// Palette fields for tree-sitter captures, each with the TextMate scopes it stands for, most
/// telling first.
const TOKENS: &[(&str, &[&str])] = &[
    ("kw", &["keyword.control", "storage.modifier", "storage.type"]),
    ("str", &["string.quoted.double"]),
    ("comment", &["comment.line.double-slash", "comment.block"]),
    ("num", &["constant.numeric"]),
    ("const", &["constant.language"]),
    ("ty", &["entity.name.type.class", "entity.name.class", "support.type", "support.class"]),
    ("fn", &["entity.name.function", "support.function"]),
    ("var", &["variable.other.readwrite", "variable"]),
];

pub fn themes_dir(support: &Path) -> PathBuf {
    support.join("themes")
}

/// `#rgb`, `#rgba`, `#rrggbb` or `#rrggbbaa`.
pub fn parse_hex(s: &str) -> Option<Hsla> {
    let h = s.strip_prefix('#')?;
    let n = u32::from_str_radix(h, 16).ok()?;
    let (r, g, b, a) = match h.len() {
        3 => (n >> 8 & 0xF, n >> 4 & 0xF, n & 0xF, 0xF),
        4 => (n >> 12 & 0xF, n >> 8 & 0xF, n >> 4 & 0xF, n & 0xF),
        6 => return Some(rgba(n >> 16 & 0xFF, n >> 8 & 0xFF, n & 0xFF, 0xFF)),
        8 => return Some(rgba(n >> 24, n >> 16 & 0xFF, n >> 8 & 0xFF, n & 0xFF)),
        _ => return None,
    };
    Some(rgba(r * 17, g * 17, b * 17, a * 17))
}

fn rgba(r: u32, g: u32, b: u32, a: u32) -> Hsla {
    Rgba { r: r as f32 / 255., g: g as f32 / 255., b: b as f32 / 255., a: a as f32 / 255. }.into()
}

/// Does a TextMate scope selector (one dotted name) cover `scope`?
fn covers(selector: &str, scope: &str) -> bool {
    scope == selector || scope.strip_prefix(selector).is_some_and(|rest| rest.starts_with('.'))
}

/// The foreground the theme's tokenColors give `scope`: the most specific selector wins, and
/// a later rule wins a tie, as in VS Code. Selectors with context (spaces) or exclusions are
/// skipped.
fn token_color(rules: &[Value], scope: &str) -> Option<String> {
    let mut best: Option<(usize, String)> = None;
    for r in rules {
        let Some(fg) = r["settings"]["foreground"].as_str() else { continue };
        let sels: Vec<&str> = match &r["scope"] {
            Value::String(s) => s.split(',').collect(),
            Value::Array(a) => a.iter().filter_map(Value::as_str).collect(),
            _ => continue,
        };
        for sel in sels.iter().map(|s| s.trim()).filter(|s| !s.is_empty() && !s.contains(' ') && !s.starts_with('-')) {
            let depth = sel.split('.').count();
            if covers(sel, scope) && best.as_ref().is_none_or(|(d, _)| depth >= *d) {
                best = Some((depth, fg.to_string()));
            }
        }
    }
    best.map(|(_, c)| c)
}

/// A VS Code theme (JSON with comments) as a Kiln theme. Unknown keys are ignored.
pub fn convert(vscode: &str, fallback_name: &str) -> Result<Value, String> {
    let v = crate::jsonc::parse(vscode)?;
    let colors = v["colors"].as_object().cloned().unwrap_or_default();
    let rules = v["tokenColors"].as_array().cloned().unwrap_or_default();
    let mut out = Map::new();
    for (key, field) in WORKBENCH {
        if let Some(c) = colors.get(*key).and_then(Value::as_str).filter(|c| parse_hex(c).is_some()) {
            out.insert(field.to_string(), c.into());
        }
    }
    for (field, scopes) in TOKENS {
        if let Some(c) = scopes.iter().find_map(|s| token_color(&rules, s)).filter(|c| parse_hex(c).is_some()) {
            out.insert(field.to_string(), c.into());
        }
    }
    if out.is_empty() {
        return Err("no colours Rusty Studio uses (colors or tokenColors)".into());
    }
    // `type` is dark, light, hcDark or hcLight; without it, judge by the editor background.
    let dark = match v["type"].as_str() {
        Some(t) => !t.to_ascii_lowercase().contains("light"),
        None => out.get("editor").and_then(Value::as_str).and_then(parse_hex).is_none_or(|c| c.l < 0.5),
    };
    let name = v["name"].as_str().filter(|n| !n.trim().is_empty()).unwrap_or(fallback_name);
    Ok(json!({ "name": name.trim(), "dark": dark, "colors": out }))
}

/// A file name for a theme: path separators and leading dots go.
fn file_stem(name: &str) -> String {
    name.replace(['/', '\\', ':'], "-").trim_start_matches('.').to_string()
}

/// Convert `file` and save it under `support/themes`; returns the theme's name and path.
pub fn import(file: &Path, support: &Path) -> Result<(String, PathBuf), String> {
    let text = fs::read_to_string(file).map_err(|e| format!("{}: {e}", file.display()))?;
    let stem = file.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "Imported".into());
    let theme = convert(&text, &stem)?;
    let name = file_stem(theme["name"].as_str().expect("set by convert"));
    let dir = themes_dir(support);
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let path = dir.join(format!("{name}.json"));
    let bytes = serde_json::to_vec_pretty(&theme).expect("plain JSON");
    crate::buffer::write_atomic(&path, &bytes).map_err(|e| e.to_string())?;
    Ok((name, path))
}

/// A Kiln theme file's palette.
pub fn load(path: &Path) -> Result<Palette, String> {
    let text = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let v = crate::jsonc::parse(&text)?;
    let mut p = if v["dark"].as_bool().unwrap_or(true) { Palette::dark() } else { Palette::light() };
    for (k, c) in v["colors"].as_object().into_iter().flatten() {
        if let (Some(slot), Some(c)) = (p.slot(k), c.as_str().and_then(parse_hex)) {
            *slot = c;
        }
    }
    Ok(p)
}

/// The palette for the `theme` setting: auto follows the window's appearance; an imported
/// theme that can't be read falls back to auto, with the reason.
pub fn resolve(theme: &str, appearance_dark: bool, support: Option<&Path>) -> (Palette, Option<String>) {
    let auto = if appearance_dark { Palette::dark() } else { Palette::light() };
    match theme {
        "auto" | "" => (auto, None),
        "light" => (Palette::light(), None),
        "dark" => (Palette::dark(), None),
        name => match support.map(|s| load(&themes_dir(s).join(format!("{}.json", file_stem(name))))) {
            Some(Ok(p)) => (p, None),
            Some(Err(e)) => (auto, Some(format!("theme \"{name}\": {e}"))),
            None => (auto, None),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const THEME: &str = r##"{
  // A small VS Code theme with the usual JSONC.
  "name": "Test Night",
  "type": "dark",
  "colors": {
    "editor.background": "#101820",
    "editor.foreground": "#e0e0e0",
    "editor.selectionBackground": "#264f7880",
    "editorLineNumber.foreground": "#5a6",
    "editor.lineHighlightBackground": "#ffffff10",
    "activityBar.background": "#000000", // not used by Rusty Studio
    "editor.findMatchBackground": "not a colour",
  },
  "tokenColors": [
    { "scope": "comment", "settings": { "foreground": "#6A9955", "fontStyle": "italic" } },
    { "scope": ["string", "string.quoted"], "settings": { "foreground": "#CE9178" } },
    { "scope": "keyword, storage.modifier", "settings": { "foreground": "#569CD6" } },
    { "scope": "keyword.control", "settings": { "foreground": "#C586C0" } },
    { "scope": "constant.numeric", "settings": { "foreground": "#B5CEA8" } },
    { "scope": "constant", "settings": { "foreground": "#4FC1FF" } },
    { "scope": "entity.name.type", "settings": { "foreground": "#4EC9B0" } },
    { "scope": "meta.function entity.name.function", "settings": { "foreground": "#000000" } },
    { "scope": "entity.name.function", "settings": { "foreground": "#DCDCAA" } },
    { "scope": "variable", "settings": { "foreground": "#9CDCFE" } },
    { "settings": { "foreground": "#ffffff" } },
  ],
}"##;

    #[test]
    fn jsonc_theme_maps_and_round_trips() {
        let t = convert(THEME, "x").unwrap();
        assert_eq!((t["name"].as_str(), t["dark"].as_bool()), (Some("Test Night"), Some(true)));
        let c = &t["colors"];
        let want = [
            ("editor", "#101820"),
            ("text", "#e0e0e0"),
            ("sel", "#264f7880"),
            ("gutter", "#5a6"),
            ("cur", "#ffffff10"),
            ("comment", "#6A9955"),
            ("str", "#CE9178"),
            // keyword.control is more specific than keyword.
            ("kw", "#C586C0"),
            ("num", "#B5CEA8"),
            // constant.language falls to the plain `constant` rule.
            ("const", "#4FC1FF"),
            ("ty", "#4EC9B0"),
            // The context selector is skipped.
            ("fn", "#DCDCAA"),
            ("var", "#9CDCFE"),
        ];
        for (k, v) in want {
            assert_eq!(c[k].as_str(), Some(v), "{k}: {c}");
        }
        assert_eq!(c.as_object().unwrap().len(), want.len(), "unknown keys ignored: {c}");

        let dir = std::env::temp_dir().join(format!("kiln-theme-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let src = dir.join("night-color-theme.json");
        fs::write(&src, THEME).unwrap();
        let (name, path) = import(&src, &dir).unwrap();
        assert_eq!((name.as_str(), path.clone()), ("Test Night", dir.join("themes/Test Night.json")));
        let (p, err) = resolve("Test Night", false, Some(&dir));
        assert!(err.is_none());
        assert_eq!((p.dark, p.editor, p.sel.a), (true, parse_hex("#101820").unwrap(), 128. / 255.));
        // Untouched fields keep the built-in dark palette.
        assert_eq!(p.accent, Palette::dark().accent);
        let (p, err) = resolve("Missing", false, Some(&dir));
        assert!(!p.dark && err.unwrap().contains("Missing"));
        assert!(convert("{\"colors\": {}}", "x").is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn hex_forms() {
        assert_eq!(parse_hex("#fff"), parse_hex("#ffffff"));
        assert_eq!(parse_hex("#0008").unwrap().a, parse_hex("#00000088").unwrap().a);
        assert!(parse_hex("fff").is_none() && parse_hex("#12345").is_none() && parse_hex("#ggg").is_none());
    }
}
