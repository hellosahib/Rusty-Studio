//! Icons from reference/design/gen.py `ICONS`, served from memory. gpui draws an SVG as a mask
//! and tints it with the element's text color, so the stroke color here does not matter.

use std::borrow::Cow;

use gpui::{AssetSource, SharedString};

const ICONS: &[(&str, f32, &str)] = &[
    ("files", 1.6, r#"<path d="M14 3H7a2 2 0 0 0-2 2v14a2 2 0 0 0 2 2h10a2 2 0 0 0 2-2V8z"/><path d="M14 3v5h5"/>"#),
    ("search", 1.6, r#"<circle cx="11" cy="11" r="6.5"/><path d="M20 20l-4.2-4.2"/>"#),
    ("branch", 1.6, r#"<circle cx="6" cy="5" r="2"/><circle cx="6" cy="19" r="2"/><circle cx="18" cy="7" r="2"/><path d="M6 7v10"/><path d="M18 9a6 6 0 0 1-6 6H8"/>"#),
    ("phone", 1.6, r#"<rect x="7" y="3" width="10" height="18" rx="2.5"/><path d="M11 18h2"/>"#),
    ("sparkle", 1.6, r#"<path d="M12 4l1.8 4.6 4.7 1.9-4.7 1.9L12 17l-1.8-4.6-4.7-1.9 4.7-1.9z"/>"#),
    ("play", 1.6, r##"<path d="M8 5.5v13l10.5-6.5z" fill="#000" stroke="none"/>"##),
    ("pause", 1.6, r##"<rect x="7" y="5.5" width="3.5" height="13" rx="1" fill="#000" stroke="none"/><rect x="13.5" y="5.5" width="3.5" height="13" rx="1" fill="#000" stroke="none"/>"##),
    ("stop", 1.6, r##"<rect x="6.5" y="6.5" width="11" height="11" rx="2" fill="#000" stroke="none"/>"##),
    ("sidebar", 1.6, r#"<rect x="3.5" y="5" width="17" height="14" rx="2.5"/><path d="M9.5 5v14"/>"#),
    ("inspector", 1.6, r#"<rect x="3.5" y="5" width="17" height="14" rx="2.5"/><path d="M14.5 5v14"/>"#),
    ("down", 2.0, r#"<path d="M7 10l5 5 5-5"/>"#),
    ("right", 2.0, r#"<path d="M10 7l5 5-5 5"/>"#),
    ("layers", 1.6, r#"<path d="M12 4l8 4.5-8 4.5-8-4.5z"/><path d="M4 13l8 4.5 8-4.5"/>"#),
    ("layers-bold", 1.8, r#"<path d="M12 4l8 4.5-8 4.5-8-4.5z"/><path d="M4 13l8 4.5 8-4.5"/>"#),
    ("check", 1.6, r#"<path d="M6 12.5l4 4 8-9"/>"#),
    ("check-bold", 2.2, r#"<path d="M6 12.5l4 4 8-9"/>"#),
    ("folder", 1.6, r#"<path d="M3.5 7a2 2 0 0 1 2-2h4l2 2h7a2 2 0 0 1 2 2v8a2 2 0 0 1-2 2h-13a2 2 0 0 1-2-2z"/>"#),
    ("x", 1.6, r#"<path d="M7 7l10 10M17 7L7 17"/>"#),
    ("spin", 2.2, r#"<path d="M12 4a8 8 0 1 0 8 8"/>"#),
    ("xcircle", 1.8, r#"<circle cx="12" cy="12" r="8.5"/><path d="M9 9l6 6M15 9l-6 6"/>"#),
    ("warn", 1.8, r#"<path d="M12 4l9 16H3z"/><path d="M12 10v4M12 17h.01"/>"#),
    ("plus", 1.6, r#"<path d="M12 5v14M5 12h14"/>"#),
    ("display", 1.6, r#"<rect x="3.5" y="4.5" width="17" height="12" rx="2"/><path d="M9 20h6M12 16.5V20"/>"#),
    ("download", 1.6, r#"<path d="M12 4v11M7 10l5 5 5-5M5 20h14"/>"#),
];

pub struct Icons;

impl AssetSource for Icons {
    fn load(&self, path: &str) -> anyhow::Result<Option<Cow<'static, [u8]>>> {
        let name = path.strip_prefix("icons/").and_then(|p| p.strip_suffix(".svg"));
        Ok(ICONS.iter().find(|(n, _, _)| Some(*n) == name).map(|(_, sw, body)| {
            Cow::Owned(
                format!(
                    r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="{sw}" stroke-linecap="round" stroke-linejoin="round">{body}</svg>"##
                )
                .into_bytes(),
            )
        }))
    }

    fn list(&self, _path: &str) -> anyhow::Result<Vec<SharedString>> {
        Ok(ICONS.iter().map(|(n, _, _)| format!("icons/{n}.svg").into()).collect())
    }
}

/// `svg()` element for an icon, sized and tinted.
pub fn icon(name: &'static str, size: f32, color: gpui::Hsla) -> gpui::Svg {
    use gpui::{Styled, px};
    gpui::svg().path(format!("icons/{name}.svg")).size(px(size)).flex_none().text_color(color)
}

#[cfg(test)]
mod tests {
    #[test]
    fn icons_load() {
        use gpui::AssetSource;
        let svg = super::Icons.load("icons/check-bold.svg").unwrap().unwrap();
        assert!(std::str::from_utf8(&svg).unwrap().contains(r#"stroke-width="2.2""#));
        assert!(super::Icons.load("icons/nope.svg").unwrap().is_none());
    }
}
