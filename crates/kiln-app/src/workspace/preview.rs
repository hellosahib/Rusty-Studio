//! The right panel's Preview tab (D13): the active Kotlin file's `@Preview`, rendered to a PNG by
//! the Android CLI out of process. Only the preview on screen renders, one render at a time per
//! window (latest request wins). Switching files shows the last image at once (memory, else the
//! PNG on disk) under an "Updating preview" banner while it re-renders.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use gpui::{Context, FontWeight, ImageSource, RenderImage, Window, div, img, prelude::*, px};

use super::{Workspace, pill};
use crate::theme::Palette;

/// The in-memory cache's cap, counted as decoded bytes (width × height × 4).
pub const CACHE_BYTES: usize = 10 << 20;
/// Previews are scaled down to this width before they are cached: the panel's 314 px view at 2×.
pub const PREVIEW_WIDTH: u32 = 628;
/// Renders keep the renderer (`--daemon`, about 440 MB) so the next edit renders in about 1.7 s
/// instead of 4; this long after the last render the window lets it go, and the last window to
/// do so stops it by pid. The owner: keeping it while the image is only being looked at "is waste
/// of memory".
/// Where a preview's dark image is cached, beside its light one.
fn dark_key((file, fqn): &Key) -> Key {
    (file.clone(), format!("{fqn} (dark)"))
}

pub const RENDERER_IDLE: std::time::Duration = std::time::Duration::from_secs(60);

/// (Kotlin file, preview FQN).
pub type Key = (PathBuf, String);

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum RightTab {
    #[default]
    Devices,
    Preview,
}

/// Decoded previews, least recently used first. Past [`CACHE_BYTES`] the oldest go, never the
/// newest (the one on screen), even when it alone is over the cap.
#[derive(Default)]
pub struct Cache {
    items: Vec<(Key, Arc<RenderImage>)>,
    bytes: usize,
}

fn bytes(i: &RenderImage) -> usize {
    i.as_bytes(0).map_or(0, <[u8]>::len)
}

impl Cache {
    pub fn peek(&self, k: &Key) -> Option<&Arc<RenderImage>> {
        self.items.iter().find(|(key, _)| key == k).map(|(_, i)| i)
    }

    /// Drop `k`; returns its image to release.
    pub fn remove(&mut self, k: &Key) -> Option<Arc<RenderImage>> {
        let ix = self.items.iter().position(|(key, _)| key == k)?;
        let (_, old) = self.items.remove(ix);
        self.bytes -= bytes(&old);
        Some(old)
    }

    /// Mark `k` most recently used.
    pub fn touch(&mut self, k: &Key) -> bool {
        let Some(ix) = self.items.iter().position(|(key, _)| key == k) else { return false };
        let it = self.items.remove(ix);
        self.items.push(it);
        true
    }

    /// Insert or replace `k` as the most recently used; returns the images to release
    /// (`window.drop_image`): the one replaced and the ones evicted.
    pub fn put(&mut self, k: Key, image: Arc<RenderImage>) -> Vec<Arc<RenderImage>> {
        let mut out = Vec::new();
        if let Some(ix) = self.items.iter().position(|(key, _)| *key == k) {
            let (_, old) = self.items.remove(ix);
            self.bytes -= bytes(&old);
            out.push(old);
        }
        self.bytes += bytes(&image);
        self.items.push((k, image));
        while self.bytes > CACHE_BYTES && self.items.len() > 1 {
            let (_, old) = self.items.remove(0);
            self.bytes -= bytes(&old);
            out.push(old);
        }
        out
    }

    #[cfg(test)]
    pub fn bytes(&self) -> usize {
        self.bytes
    }

    #[cfg(test)]
    pub fn keys(&self) -> impl Iterator<Item = &Key> {
        self.items.iter().map(|(k, _)| k)
    }

    pub fn clear(&mut self) -> Vec<Arc<RenderImage>> {
        self.bytes = 0;
        self.items.drain(..).map(|(_, i)| i).collect()
    }
}

/// The `@Preview` functions of a Kotlin file, as the Android CLI names them: the package, then
/// `<File>Kt` (or the `@file:JvmName`) for a top-level function, the class or object for a member
/// (`Outer.Inner` when nested). Annotations named `Preview…` count (`@PreviewLightDark` and the
/// like). A scan of the text with comments and strings blanked: tree-sitter-kotlin-ng 1.1 reads
/// `@Preview @Composable private fun A() {}` followed by another annotated function as an
/// expression.
/// ponytail: companion-object previews are skipped; nested classes are unchecked against the CLI.
pub fn previews(path: &Path, src: &str) -> Vec<String> {
    let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let facade = regex::Regex::new(r#"@file\s*:\s*JvmName\s*\(\s*"([^"]+)""#)
        .ok()
        .and_then(|r| Some(r.captures(src)?[1].to_string()))
        .unwrap_or_else(|| format!("{}Kt", upper_first(&stem)));
    let code = blank(src);
    let toks = tokens(&code);
    let ident = |t: &str| t.starts_with(|c: char| c.is_alphabetic() || c == '_');
    let (mut out, mut pkg) = (Vec::new(), String::new());
    // One entry per open `{`: the class or object it is the body of, else None.
    let mut scopes: Vec<Option<&str>> = Vec::new();
    let (mut class, mut preview, mut i) = (None::<Option<&str>>, false, 0);
    while i < toks.len() {
        match toks[i] {
            "package" if scopes.is_empty() => {
                let mut j = i + 1;
                while toks.get(j).is_some_and(|t| ident(t)) {
                    pkg.push_str(toks[j]);
                    pkg.push('.');
                    j += 1;
                    if toks.get(j) != Some(&".") {
                        break;
                    }
                    j += 1;
                }
                i = j;
                continue;
            }
            "@" => {
                // `@a.b.Name` and its arguments.
                let mut j = i + 1;
                let mut name = "";
                while toks.get(j).is_some_and(|t| ident(t)) {
                    name = toks[j];
                    j += 1;
                    if toks.get(j) != Some(&".") {
                        break;
                    }
                    j += 1;
                }
                preview |= name.starts_with("Preview");
                if toks.get(j) == Some(&"(") {
                    let mut depth = 0;
                    while j < toks.len() {
                        depth += (toks[j] == "(") as i32 - (toks[j] == ")") as i32;
                        j += 1;
                        if depth == 0 {
                            break;
                        }
                    }
                }
                i = j;
                continue;
            }
            "class" | "object" | "interface" => {
                class = Some(toks.get(i + 1).copied().filter(|t| ident(t)));
                preview = false;
            }
            "fun" => {
                // The name is the identifier right before the parameters (after `<T>`, `Receiver.`).
                let name = (i + 1..toks.len()).find(|&j| toks[j] == "(").map(|j| toks[j - 1]).filter(|n| ident(n));
                if preview
                    && let Some(name) = name
                    && scopes.iter().all(Option::is_some)
                {
                    let owner = if scopes.is_empty() { facade.clone() } else { scopes.iter().flatten().copied().collect::<Vec<_>>().join(".") };
                    out.push(format!("{pkg}{owner}.{name}"));
                }
                (preview, class) = (false, None);
            }
            "{" => scopes.push(class.take().flatten()),
            "}" => {
                scopes.pop();
                preview = false;
            }
            "val" | "var" | "typealias" => preview = false,
            _ => {}
        }
        i += 1;
    }
    out
}

/// `src` with comments removed and string and char literals emptied, so braces in them don't count.
fn blank(src: &str) -> String {
    let b = src.as_bytes();
    let (mut out, mut i) = (Vec::with_capacity(b.len()), 0);
    while i < b.len() {
        let rest = &b[i..];
        if rest.starts_with(b"//") {
            i += rest.iter().position(|&c| c == b'\n').unwrap_or(rest.len());
        } else if rest.starts_with(b"/*") {
            i += rest.windows(2).position(|w| w == b"*/").map_or(rest.len(), |p| p + 2);
            out.push(b' ');
        } else if rest.starts_with(b"\"\"\"") {
            i += 3 + rest[3..].windows(3).position(|w| w == b"\"\"\"").map_or(rest.len() - 3, |p| p + 3);
            out.extend_from_slice(b"\"\"");
        } else if b[i] == b'"' || b[i] == b'\'' {
            let q = b[i];
            i += 1;
            while i < b.len() && b[i] != q && b[i] != b'\n' {
                i += if b[i] == b'\\' { 2 } else { 1 };
            }
            i += 1;
            out.extend_from_slice(&[q, q]);
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Identifiers (and keywords) and single punctuation characters.
fn tokens(code: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = None;
    for (i, c) in code.char_indices() {
        let word = c.is_alphanumeric() || c == '_';
        if !word && let Some(s) = start.take() {
            out.push(&code[s..i]);
        }
        if word {
            start.get_or_insert(i);
        } else if !c.is_whitespace() {
            out.push(&code[i..i + c.len_utf8()]);
        }
    }
    out.extend(start.map(|s| &code[s..]));
    out
}

fn is_kotlin(p: &Path) -> bool {
    p.extension().is_some_and(|e| e == "kt")
}

fn upper_first(s: &str) -> String {
    let mut c = s.chars();
    c.next().map(|f| f.to_uppercase().chain(c).collect()).unwrap_or_default()
}

/// The Preview tab's state.
#[derive(Default)]
pub struct PreviewUi {
    pub tab: RightTab,
    /// Show the Dark image of previews that declare both themes.
    pub dark: bool,
    /// The Kotlin file shown and its previews.
    pub file: Option<PathBuf>,
    pub fqns: Vec<String>,
    /// The preview picked per file, for the window's life.
    pub picked: HashMap<PathBuf, String>,
    pub cache: Cache,
    pub running: Option<Key>,
    pub queued: Option<Key>,
    /// The last render of a preview failed: its first compiler error line. Its image is stale.
    pub errors: HashMap<Key, String>,
    /// Why nothing renders (no Android CLI, still opening), shown instead of the image.
    pub blocked: Option<String>,
    /// The CLI's renderer is downloaded (None: not looked yet). Without it the tab asks first.
    pub renderer: Option<bool>,
    /// The running render's pid (0: none), so the window's close stops it.
    pub pid: Arc<AtomicU32>,
    /// Bumped by every save that can change a preview (Kotlin, Gradle Kotlin script, `res/`).
    pub generation: u64,
    /// The generation each preview was last rendered at (success or compile error); one rendered
    /// at the current generation is up to date and does not render again.
    pub rendered: HashMap<Key, u64>,
    /// The generation the running render started at.
    running_at: u64,
    /// This window holds the renderer its renders keep (`Services::preview_hold`).
    pub warm: bool,
    /// Counts renders started, so a release timer knows whether one came after it.
    renders: u64,
}

impl PreviewUi {
    /// The preview on screen.
    pub fn key(&self) -> Option<Key> {
        let file = self.file.clone()?;
        let fqn = self.picked.get(&file).filter(|f| self.fqns.contains(f)).or(self.fqns.first())?.clone();
        Some((file, fqn))
    }

    pub fn updating(&self) -> bool {
        let k = self.key();
        k.is_some() && (self.running == k || self.queued == k)
    }
}

impl Workspace {
    pub(super) fn preview_visible(&self) -> bool {
        self.right_open && self.preview.tab == RightTab::Preview
    }

    /// Running Devices or Preview: frames flow only under the first, renders only under the second.
    pub(super) fn set_right_tab(&mut self, tab: RightTab, window: &mut Window, cx: &mut Context<Self>) {
        self.preview.tab = tab;
        if tab == RightTab::Devices && self.right_open {
            self.start_frames();
        } else {
            self.stop_frames(window);
        }
        if self.preview_visible() {
            self.preview_refresh(cx);
        } else {
            self.preview.queued = None;
            self.preview_release();
        }
        cx.notify();
    }

    /// The editor changed: a new active file re-renders (only while the tab shows).
    pub(super) fn preview_editor_changed(&mut self, cx: &mut Context<Self>) {
        let active = self.editor.as_ref().and_then(|e| e.read(cx).active_path().map(Path::to_path_buf));
        if self.preview_visible() && active != self.preview.file {
            self.preview_refresh(cx);
        }
    }

    /// A file of the project was saved. One that can change a preview (Kotlin, a Gradle Kotlin
    /// script, a resource) makes every image out of date; the shown one re-renders.
    pub(super) fn preview_saved(&mut self, path: &Path, cx: &mut Context<Self>) {
        let affects = is_kotlin(path) || path.extension().is_some_and(|e| e == "kts") || path.components().any(|c| c.as_os_str() == "res");
        if affects {
            self.preview.generation += 1;
            if self.preview_visible() {
                self.preview_refresh(cx);
            }
        }
    }

    /// Show the active Kotlin file's picked preview: its last image at once, then a render.
    pub(super) fn preview_refresh(&mut self, cx: &mut Context<Self>) {
        let file = self.editor.as_ref().and_then(|e| e.read(cx).active_path().map(Path::to_path_buf));
        self.preview.fqns = file.as_ref().filter(|f| is_kotlin(f)).map(|f| previews(f, &std::fs::read_to_string(f).unwrap_or_default())).unwrap_or_default();
        self.preview.file = file;
        let Some(key) = self.preview.key() else {
            self.preview.queued = None;
            return cx.notify();
        };
        if !self.preview.cache.touch(&key)
            && let Some(root) = &self.root
        {
            self.services.preview_from_disk(key.clone(), kiln_android::preview::latest_png(&kiln_android::preview::out_dir(root), &key.1));
        }
        if self.preview.rendered.get(&key) == Some(&self.preview.generation) {
            // Nothing that can change it was saved since its last render.
            self.preview.queued = None;
            return cx.notify();
        }
        self.preview_request(key, cx);
    }

    /// One render at a time: a request during one replaces any queued one.
    fn preview_request(&mut self, key: Key, cx: &mut Context<Self>) {
        if !self.preview_visible() {
            return;
        }
        if self.preview.running.is_some() {
            self.preview.queued = Some(key);
        } else {
            self.preview_start(key, cx);
        }
        cx.notify();
    }

    fn preview_start(&mut self, key: Key, cx: &mut Context<Self>) {
        self.preview.queued = None;
        // The CLI first: without it there is nothing to download a renderer for.
        match self.services.preview_ready() {
            Ok(present) => {
                self.preview.blocked = None;
                // A click on Download counts as present: the render downloads it.
                self.preview.renderer = Some(self.preview.renderer == Some(true) || present);
            }
            Err(why) => {
                self.preview.blocked = Some(why);
                return cx.notify();
            }
        }
        if self.preview.renderer == Some(false) {
            return cx.notify(); // the tab asks before the first (300 MB) download
        }
        let (module, variant) = self.preview_target(&key.0);
        // Hold the renderer before the render can start it, so no other window's let-go stops it
        // in between. A render that fails to start keeps the hold until the idle timer or close.
        if !self.preview.warm {
            self.preview.warm = true;
            self.services.preview_hold();
        }
        match self.services.preview(key.clone(), module, variant, self.preview.pid.clone()) {
            Ok(line) => {
                // The command goes to the app log, not the panel (owner: the panel shows the image).
                eprintln!("kiln-app: preview {}: {line}", key.1);
                self.preview.blocked = None;
                self.preview.running = Some(key);
                self.preview.running_at = self.preview.generation;
                self.preview.renders += 1;
            }
            Err(why) => self.preview.blocked = Some(why),
        }
        cx.notify();
    }

    /// The module whose sources hold `file`, and the variant to render: the selected one when it
    /// compiles the file, else the module's first debuggable one. Without a model, the run
    /// configuration's module and variant.
    fn preview_target(&self, file: &Path) -> (String, Option<String>) {
        let found = self.model.as_ref().and_then(|m| m.modules.iter().find(|m| m.all_sources().any(|d| file.starts_with(d))));
        let Some(m) = found else {
            let module = if self.module.is_empty() { ":app".to_string() } else { self.module.clone() };
            return (module, self.variant.clone());
        };
        let vs = m.variants_for(file);
        let picked = self.variant.as_deref().filter(|_| m.path == self.module).and_then(|v| vs.iter().find(|x| x.name == v));
        let v = picked.or(vs.iter().find(|v| v.debuggable)).or(vs.first()).map(|v| v.name.clone());
        (m.path.clone(), v)
    }

    /// A render ended (or a PNG from disk was decoded, `done` false).
    pub(super) fn on_preview(&mut self, key: Key, res: Result<Arc<RenderImage>, String>, dark: Option<Arc<RenderImage>>, done: bool, window: &mut Window, cx: &mut Context<Self>) {
        if done && self.preview.running.as_ref() == Some(&key) {
            self.preview.running = None;
            if !matches!(&res, Err(e) if e == "stopped") {
                self.preview.rendered.insert(key.clone(), self.preview.running_at);
            }
        }
        match res {
            // A render's image wins over the disk's, which may arrive after it.
            Ok(image) if done || self.preview.cache.peek(&key).is_none() => {
                let mut old = Vec::new();
                if done {
                    self.preview.errors.remove(&key);
                    self.preview.renderer = Some(true);
                    // A render says whether the preview still declares both themes.
                    match dark {
                        Some(d) => old.extend(self.preview.cache.put(dark_key(&key), d)),
                        None => old.extend(self.preview.cache.remove(&dark_key(&key))),
                    }
                }
                old.extend(self.preview.cache.put(key, image));
                for i in old {
                    let _ = window.drop_image(i);
                }
                // The shown one (both themes) stays most recently used, so an eviction never takes it.
                if let Some(k) = self.preview.key() {
                    self.preview.cache.touch(&dark_key(&k));
                    self.preview.cache.touch(&k);
                }
            }
            Ok(_) => {}
            Err(e) if done && e != "stopped" => {
                eprintln!("kiln-app: preview {} failed: {e}", key.1);
                self.preview.errors.insert(key, e);
            }
            Err(_) => {}
        }
        if done
            && self.preview.running.is_none()
            && let Some(next) = self.preview.queued.take()
        {
            self.preview_start(next, cx);
        }
        if done && self.preview.running.is_none() && self.preview.warm {
            let renders = self.preview.renders;
            cx.spawn(async move |w, cx| {
                cx.background_executor().timer(RENDERER_IDLE).await;
                let _ = w.update(cx, |w, _| {
                    if w.preview.renders == renders {
                        w.preview_release();
                    }
                });
            })
            .detach();
        }
        cx.notify();
        window.refresh();
    }

    /// Let go of the renderer, unless this window is rendering now.
    pub(super) fn preview_release(&mut self) {
        if self.preview.warm && self.preview.running.is_none() {
            self.preview.warm = false;
            self.services.preview_release();
        }
    }

    /// The window closes or switches project: stop the render by pid, off the UI thread, and
    /// release the images.
    pub(super) fn preview_stop(&mut self, window: Option<&mut Window>) {
        if self.preview.warm {
            self.preview.warm = false;
            self.services.preview_release();
        }
        let pid = self.preview.pid.swap(0, Ordering::Relaxed);
        if pid != 0
            && let Some(ctx) = self.services.ctx.clone()
        {
            std::thread::spawn(move || ctx.sup.stop(pid, kiln_proc::TERM_LADDER));
        }
        let images = self.preview.cache.clear();
        if let Some(window) = window {
            for i in images {
                let _ = window.drop_image(i);
            }
        }
        let tab = self.preview.tab;
        let dark = self.preview.dark;
        self.preview = PreviewUi { tab, dark, ..Default::default() };
    }

    pub(super) fn preview_panel(&self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = |t: String| div().p(px(8.)).text_size(px(13.)).text_color(p.muted).child(t);
        let ui = &self.preview;
        if !ui.file.as_deref().is_some_and(is_kotlin) {
            return muted("Open a Kotlin file to preview it".into()).into_any_element();
        }
        let Some(key) = ui.key() else {
            return muted("No previews in this file".into()).into_any_element();
        };
        if let Some(why) = &ui.blocked {
            return muted(why.clone()).into_any_element();
        }
        if ui.renderer == Some(false) {
            return div()
                .flex()
                .flex_col()
                .gap(px(8.))
                .p(px(8.))
                .text_size(px(12.))
                .text_color(p.muted)
                .child("The Android CLI downloads its preview renderer the first time it renders.")
                .child(pill("preview-download", p).text_size(px(12.)).text_color(p.text).child("Download renderer (about 300 MB)").on_click(cx.listener(
                    |w, _, _, cx| {
                        w.preview.renderer = Some(true);
                        w.preview_refresh(cx);
                    },
                )))
                .into_any_element();
        }
        let picker = (ui.fqns.len() > 1).then(|| {
            div().flex().flex_wrap().gap(px(4.)).children(ui.fqns.iter().enumerate().map(|(ix, fqn)| {
                let on = *fqn == key.1;
                let (file, f) = (key.0.clone(), fqn.clone());
                div()
                    .id(("preview-pick", ix))
                    .px(px(8.))
                    .py(px(2.))
                    .rounded(px(6.))
                    .text_size(px(11.))
                    .bg(if on { p.accent } else { p.ctl })
                    .text_color(if on { p.on_accent } else { p.text })
                    .child(fqn.rsplit('.').next().unwrap_or(fqn).to_string())
                    .on_click(cx.listener(move |w, _, _, cx| {
                        w.preview.picked.insert(file.clone(), f.clone());
                        w.preview_refresh(cx);
                    }))
            }))
        });
        let error = ui.errors.get(&key);
        let dark = ui.cache.peek(&dark_key(&key)).is_some();
        // Light and Dark, only for a preview that declares both (owner: "Only declared ones").
        let themes = dark.then(|| {
            div().flex().gap(px(4.)).children([("Light", false), ("Dark", true)].map(|(label, d)| {
                let on = ui.dark == d;
                div()
                    .id(label)
                    .debug_selector(move || format!("preview-{}", label.to_lowercase()))
                    .px(px(8.))
                    .py(px(2.))
                    .rounded(px(6.))
                    .text_size(px(11.))
                    .bg(if on { p.accent } else { p.ctl })
                    .text_color(if on { p.on_accent } else { p.text })
                    .child(label)
                    .on_click(cx.listener(move |w, _, _, cx| {
                        w.preview.dark = d;
                        cx.notify();
                    }))
            }))
        });
        let shown = if dark && ui.dark { dark_key(&key) } else { key.clone() };
        let image = ui.cache.peek(&shown).map(|i| {
            let s = i.size(0);
            let (w, h) = (s.width.0 as f32, s.height.0 as f32);
            // Drawn at 2× (PREVIEW_WIDTH is the view at 2×), never wider than the view.
            let view_w = (w / 2.).min(314.);
            div()
                .debug_selector(|| "preview-image".into())
                .w(px(view_w))
                .h(px(view_w * h / w.max(1.)))
                .when(error.is_some(), |d| d.opacity(0.5))
                .child(img(ImageSource::Render(i.clone())).size_full())
        });
        let banner = ui.updating().then(|| {
            div()
                .debug_selector(|| "preview-updating".into())
                .py(px(4.))
                .rounded(px(6.))
                .flex()
                .justify_center()
                .bg(p.glass)
                .text_size(px(11.))
                .font_weight(FontWeight::SEMIBOLD)
                .child("Updating preview")
        });
        div()
            .flex()
            .flex_col()
            .gap(px(8.))
            .text_size(px(12.))
            .children(picker)
            .children(themes)
            // Above the image, never over it: a short preview would vanish under it.
            .children(banner)
            .child(
                div()
                    .min_h(px(40.))
                    .flex()
                    .justify_center()
                    .children(image)
                    .when(ui.cache.peek(&key).is_none() && !ui.updating(), |d| d.child(div().text_color(p.muted).child("No image yet"))),
            )
            .children(error.map(|e| div().debug_selector(|| "preview-error".into()).text_color(p.err).child(e.clone())))
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fqns_from_source() {
        let src = "package com.example.app\n\nimport androidx.compose.ui.tooling.preview.Preview\n\n@Preview(showBackground = true)\n@Composable\nfun GreetingPreview() {\n    Text(\"{ not a brace }\")\n}\n\n@Composable\nfun NotAPreview() {}\n\n@androidx.compose.ui.tooling.preview.Preview\n@Composable\nprivate fun Second() {}\n\n@PreviewLightDark\n@Composable\nfun Third() {}\n\nobject Samples {\n    @Preview(name = \"o\")\n    @Composable\n    fun InObject() {}\n}\n\nclass Holder {\n    @Preview\n    @Composable\n    fun Member() {}\n}\n";
        assert_eq!(
            previews(Path::new("/p/MainActivity.kt"), src),
            [
                "com.example.app.MainActivityKt.GreetingPreview",
                "com.example.app.MainActivityKt.Second",
                "com.example.app.MainActivityKt.Third",
                "com.example.app.Samples.InObject",
                "com.example.app.Holder.Member",
            ]
        );
        // Lowercase file names are capitalised (`utils.kt` → `UtilsKt`), as the CLI lists them.
        assert_eq!(previews(Path::new("/p/utils.kt"), "package a.b\n@Preview\n@Composable\nfun P() {}\n"), ["a.b.UtilsKt.P"]);
        assert!(previews(Path::new("/p/A.kt"), "package a\nfun f() {}\n").is_empty());
    }

    /// The shapes tree-sitter-kotlin-ng misreads, and braces in strings and comments.
    #[test]
    fn private_previews_and_braces() {
        let src = "package a\n\n@Preview\n@Composable\nprivate fun First() {\n    Text(\"}\") // }\n    /* { */ Text(\"\"\"{\"\"\")\n}\n\n@PreviewLightDark\n@Composable\ninternal fun Second() = Text('}')\n\n@Composable\nfun Host() {\n    @Preview @Composable fun Local() {}\n}\n\n@Preview\n@Composable\nfun <T> Third() {}\n";
        assert_eq!(previews(Path::new("/p/A.kt"), src), ["a.AKt.First", "a.AKt.Second", "a.AKt.Third"]);
    }

    #[test]
    fn file_jvm_name() {
        let src = "@file:JvmName(\"CardPreviews\")\n\npackage com.example\n\n@Preview\n@Composable\nfun CardPreview() {}\n";
        assert_eq!(previews(Path::new("/p/Cards.kt"), src), ["com.example.CardPreviews.CardPreview"]);
    }

    fn image(w: u32, h: u32) -> Arc<RenderImage> {
        Arc::new(RenderImage::new(vec![image::Frame::new(image::RgbaImage::new(w, h))]))
    }

    fn key(n: &str) -> Key {
        (PathBuf::from(format!("/p/{n}.kt")), format!("p.{n}Kt.P"))
    }

    #[test]
    fn cache_evicts_least_recently_used_past_10_mb() {
        let mut c = Cache::default();
        // 1000 × 1000 × 4 = 4 MB each.
        assert!(c.put(key("a"), image(1000, 1000)).is_empty());
        assert!(c.put(key("b"), image(1000, 1000)).is_empty());
        assert_eq!(c.bytes(), 8_000_000);
        assert!(c.touch(&key("a")));
        let gone = c.put(key("c"), image(1000, 1000));
        assert_eq!(gone.len(), 1, "12 MB is over 10 MB: one goes");
        assert_eq!(c.keys().cloned().collect::<Vec<_>>(), [key("a"), key("c")], "b was the least recently used");
        assert_eq!(c.bytes(), 8_000_000);
        // Replacing an entry releases the old image and counts the new one.
        let gone = c.put(key("a"), image(500, 500));
        assert_eq!(gone.len(), 1);
        assert_eq!(c.bytes(), 5_000_000);
        // One image over the cap alone stays (it is on screen); the rest go.
        let gone = c.put(key("d"), image(2000, 1500));
        assert_eq!(gone.len(), 2);
        assert_eq!(c.keys().cloned().collect::<Vec<_>>(), [key("d")]);
        assert_eq!(c.bytes(), 12_000_000);
        assert_eq!(c.clear().len(), 1);
        assert_eq!(c.bytes(), 0);
    }

    /// Switching to a file with a cached image shows it at once under the banner, then the
    /// rendered one without it; a failed render keeps the image and shows the error; requests
    /// during a render collapse to one, the latest.
    #[gpui::test]
    fn cached_image_banner_error_and_queue(cx: &mut gpui::TestAppContext) {
        use crate::services::Mock;
        use crate::theme::Theme;
        use crate::workspace::Auto;
        let root = std::env::temp_dir().join(format!("kiln-app-preview-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("settings.gradle.kts"), "rootProject.name = \"r\"\n").unwrap();
        let file = |n: &str| {
            let f = root.join(format!("{n}.kt"));
            std::fs::write(&f, format!("package p\n\n@Preview\n@Composable\nfun {n}Preview() {{}}\n")).unwrap();
            (f.clone(), (f, format!("p.{n}Kt.{n}Preview")))
        };
        let ((a, ka), (b, kb), (c, kc)) = (file("A"), file("B"), file("C"));
        cx.update(|cx| cx.set_global(Theme(Palette::light())));
        let (w, vcx) = cx.add_window_view(|window, cx| Workspace::new(Some(root.clone()), Auto::default(), Some(Mock::Ok), None, window, cx));
        vcx.run_until_parked();
        let ed = w.read_with(vcx, |w, _| w.editor.clone().unwrap());
        let open = |f: &PathBuf, vcx: &mut gpui::VisualTestContext| {
            ed.update_in(vcx, |ed, window, cx| ed.open(f, None, window, cx));
            vcx.run_until_parked();
        };
        let requested = |vcx: &mut gpui::VisualTestContext| w.read_with(vcx, |w, _| w.services.previews.lock().unwrap().clone());
        let shown = |vcx: &mut gpui::VisualTestContext, k: &Key| w.read_with(vcx, |w, _| w.preview.cache.peek(k).cloned());
        let (old, new) = (image(20, 10), image(40, 20));

        // A has an image from earlier; the Preview tab opens on it.
        open(&a, vcx);
        w.update_in(vcx, |w, window, cx| {
            let _ = w.preview.cache.put(ka.clone(), old.clone());
            w.right_open = true;
            w.set_right_tab(RightTab::Preview, window, cx);
        });
        vcx.run_until_parked();
        assert_eq!(requested(vcx), std::slice::from_ref(&ka), "one render, of the preview shown");
        assert!(shown(vcx, &ka).is_some_and(|i| Arc::ptr_eq(&i, &old)));
        assert!(vcx.debug_bounds("preview-image").is_some(), "the cached image shows at once");
        assert!(vcx.debug_bounds("preview-updating").is_some(), "with the banner");
        let (img_b, ban_b) = (vcx.debug_bounds("preview-image").unwrap(), vcx.debug_bounds("preview-updating").unwrap());
        assert!(ban_b.bottom() <= img_b.top(), "the banner sits above the image, not over it: {ban_b:?} {img_b:?}");

        // The render ends: its image replaces the old one, and the banner goes.
        w.update_in(vcx, |w, window, cx| w.on_preview(ka.clone(), Ok(new.clone()), None, true, window, cx));
        vcx.run_until_parked();
        assert!(shown(vcx, &ka).is_some_and(|i| Arc::ptr_eq(&i, &new)));
        assert!(vcx.debug_bounds("preview-updating").is_none());
        assert!(vcx.debug_bounds("preview-error").is_none());

        // A save re-renders; a failure keeps the image and shows the compiler's line.
        w.update(vcx, |w, cx| w.preview_saved(&a, cx));
        let err = "e: file:///p/A.kt:5:1 Unresolved reference 'nope'.";
        w.update_in(vcx, |w, window, cx| w.on_preview(ka.clone(), Err(err.into()), None, true, window, cx));
        vcx.run_until_parked();
        assert_eq!(requested(vcx).len(), 2);
        assert!(shown(vcx, &ka).is_some_and(|i| Arc::ptr_eq(&i, &new)), "the last image stays");
        assert!(vcx.debug_bounds("preview-image").is_some() && vcx.debug_bounds("preview-error").is_some());
        assert_eq!(w.read_with(vcx, |w, _| w.preview.errors.get(&ka).cloned()), Some(err.to_string()));

        // During a render, switching to B then C queues only C, which runs when A's ends.
        w.update(vcx, |w, cx| w.preview_saved(&a, cx));
        open(&b, vcx);
        open(&c, vcx);
        assert_eq!(requested(vcx), [ka.clone(), ka.clone(), ka.clone()], "nothing starts during a render");
        w.update_in(vcx, |w, window, cx| w.on_preview(ka.clone(), Ok(image(40, 20)), None, true, window, cx));
        vcx.run_until_parked();
        assert_eq!(requested(vcx), [ka.clone(), ka.clone(), ka.clone(), kc.clone()], "B never renders");
        assert!(!requested(vcx).contains(&kb));
        assert!(w.read_with(vcx, |w, _| w.preview.running == Some(kc.clone()) && w.preview.queued.is_none()));

        // Back to A with nothing saved since its last render: its image, no render.
        w.update_in(vcx, |w, window, cx| w.on_preview(kc.clone(), Ok(image(40, 20)), None, true, window, cx));
        open(&a, vcx);
        assert_eq!(requested(vcx).len(), 4, "an unchanged file does not re-render");
        assert!(vcx.debug_bounds("preview-image").is_some() && vcx.debug_bounds("preview-updating").is_none());
        // A save anywhere in the project (B) can change A's preview: it renders again.
        w.update(vcx, |w, cx| w.preview_saved(&b, cx));
        assert_eq!(requested(vcx).last(), Some(&ka));

        // @PreviewLightDark: a Light/Dark toggle, Light first; a plain @Preview has none.
        let theme = |vcx: &mut gpui::VisualTestContext| vcx.debug_bounds("preview-image").unwrap().size.height;
        assert!(vcx.debug_bounds("preview-dark").is_none());
        w.update(vcx, |w, cx| w.preview_saved(&a, cx));
        w.update_in(vcx, |w, window, cx| w.on_preview(ka.clone(), Ok(image(40, 20)), Some(image(40, 40)), true, window, cx));
        let light = theme(vcx);
        let toggle = vcx.debug_bounds("preview-dark").expect("the toggle").center();
        vcx.simulate_click(toggle, gpui::Modifiers::none());
        assert_eq!(theme(vcx), light * 2., "the dark image");
        open(&c, vcx);
        assert!(vcx.debug_bounds("preview-dark").is_none(), "no toggle for a plain @Preview");
        open(&a, vcx);
        assert_eq!(theme(vcx), light * 2., "the choice stays");
        w.update(vcx, |w, cx| w.preview_saved(&a, cx));
        w.update_in(vcx, |w, window, cx| w.on_preview(ka.clone(), Ok(image(40, 20)), None, true, window, cx));
        assert!(vcx.debug_bounds("preview-dark").is_none(), "gone once the preview no longer declares both");
        assert_eq!(theme(vcx), light);

        // The renderer stays while renders keep coming, and is released RENDERER_IDLE after the
        // last one; hiding the tab releases it at once.
        let released = |vcx: &mut gpui::VisualTestContext| w.read_with(vcx, |w, _| w.services.preview_releases.load(Ordering::Relaxed));
        let wait = |vcx: &mut gpui::VisualTestContext, d: std::time::Duration| {
            vcx.executor().advance_clock(d);
            vcx.run_until_parked();
        };
        let secs = std::time::Duration::from_secs;
        w.update_in(vcx, |w, window, cx| w.on_preview(ka.clone(), Ok(image(40, 20)), None, true, window, cx));
        wait(vcx, RENDERER_IDLE / 2);
        assert_eq!(released(vcx), 0);
        w.update(vcx, |w, cx| w.preview_saved(&a, cx));
        wait(vcx, RENDERER_IDLE / 2);
        assert_eq!(released(vcx), 0, "not during a render, nor timed from the render before it");
        w.update_in(vcx, |w, window, cx| w.on_preview(ka.clone(), Ok(image(40, 20)), None, true, window, cx));
        wait(vcx, RENDERER_IDLE - secs(1));
        assert_eq!(released(vcx), 0);
        wait(vcx, secs(1));
        assert_eq!(released(vcx), 1, "released once renders stop");
        wait(vcx, RENDERER_IDLE * 2);
        assert_eq!(released(vcx), 1, "once");
        w.update(vcx, |w, cx| w.preview_saved(&a, cx));
        w.update_in(vcx, |w, window, cx| w.on_preview(ka.clone(), Ok(image(40, 20)), None, true, window, cx));
        w.update_in(vcx, |w, window, cx| w.set_right_tab(RightTab::Devices, window, cx));
        assert_eq!(released(vcx), 2, "hiding the tab releases it");
        assert_eq!(w.read_with(vcx, |w, _| w.services.preview_holds.load(Ordering::Relaxed)), 2, "one hold per let-go, not one per render");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Live, through the app's render path (`Services::preview`: the CLI through the ledger, then
    /// the decode): `KILN_LIVE_PROJECT=<a rusty new --template compose project> cargo test -p
    /// kiln-app live_preview -- --ignored --nocapture`. Renders GreetingPreview, then after an edit,
    /// then with a compile error, restores the file, and stops by pid every daemon a render
    /// started (temp ledger). Prints each time and the CLI tree's peak footprint and RSS.
    #[test]
    #[ignore]
    fn live_preview() {
        use crate::services::{Ev, Services};
        use std::sync::atomic::AtomicBool;
        use std::time::{Duration, Instant};
        let root = PathBuf::from(std::env::var("KILN_LIVE_PROJECT").expect("KILN_LIVE_PROJECT")).canonicalize().unwrap();
        let dir = std::env::temp_dir().join(format!("kiln-live-app-preview-{}", std::process::id()));
        let sup = Arc::new(kiln_proc::Supervisor::open(dir.join("ledger.json")).unwrap());
        let (tx, rx) = std::sync::mpsc::channel();
        let mut services = Services::new(None, tx);
        services.ctx = Some(Arc::new(kiln_android::Ctx::open(&root, sup.clone()).unwrap()));
        assert_eq!(services.preview_ready(), Ok(true), "no CLI, or the renderer is not downloaded (a render would download it)");
        let file = root.join("app/src/main/java/com/example/previewprobe/MainActivity.kt");
        let original = std::fs::read_to_string(&file).unwrap();
        let fqns = previews(&file, &original);
        assert_eq!(fqns, ["com.example.previewprobe.MainActivityKt.GreetingPreview"]);
        let key: Key = (file.clone(), fqns[0].clone());
        let pid = Arc::new(AtomicU32::new(0));
        let edits = [("as generated", original.clone()), ("after an edit", original.replace("Hello $name!", "Hi $name, edited")), ("with a compile error", original.replace("Greeting(\"Android\")", "Greeting(nope)"))];
        for (what, text) in edits {
            std::fs::write(&file, &text).unwrap();
            let line = services.preview(key.clone(), ":app".into(), Some("debug".into()), pid.clone()).unwrap();
            let (t0, done) = (Instant::now(), Arc::new(AtomicBool::new(false)));
            let sampler = {
                let (pid, done) = (pid.clone(), done.clone());
                std::thread::spawn(move || {
                    let mut peak = (0u64, 0u64);
                    while !done.load(Ordering::Relaxed) {
                        let p = pid.load(Ordering::Relaxed);
                        if p != 0 {
                            let daemon = |q: u32| ["org.gradle.launcher.daemon.bootstrap.GradleDaemon", "org.jetbrains.kotlin.daemon.KotlinCompileDaemon"].iter().any(|m| kiln_proc::has_arg(q, m));
                            let tree: Vec<u32> = std::iter::once(p).chain(kiln_proc::descendants(p)).filter(|&q| !daemon(q)).collect();
                            peak.0 = peak.0.max(tree.iter().filter_map(|&q| kiln_proc::footprint(q)).sum());
                            peak.1 = peak.1.max(tree.iter().filter_map(|&q| kiln_proc::rss(q)).sum());
                        }
                        std::thread::sleep(Duration::from_millis(100));
                    }
                    peak
                })
            };
            let res = loop {
                match rx.recv_timeout(Duration::from_secs(600)).expect("no result in 10 min") {
                    Ev::Preview(k, res, _, true) if k == key => break res,
                    _ => {}
                }
            };
            let secs = t0.elapsed().as_secs_f64();
            done.store(true, Ordering::Relaxed);
            let (f, r) = sampler.join().unwrap();
            let shown = res.as_ref().map(|i| (i.size(0).width.0, i.size(0).height.0));
            eprintln!("{what}: {secs:.1} s, CLI tree peak footprint {} MB, RSS {} MB: {shown:?}\n  {line}", f >> 20, r >> 20);
            assert_eq!(res.is_ok(), what != "with a compile error", "{:?}", res.err());
            if let Err(e) = res {
                assert!(e.starts_with("e: file://") && e.contains("MainActivity.kt"), "{e}");
            }
        }
        std::fs::write(&file, original).unwrap();
        let pids = std::env::var("KILN_LIVE_PIDS").ok();
        for e in sup.entries() {
            eprintln!("render started {:?} pid {} ({} MB footprint); stopping it by pid", e.kind, e.pid, kiln_proc::footprint(e.pid).unwrap_or(0) >> 20);
            if let Some(p) = &pids {
                let _ = std::fs::OpenOptions::new().create(true).append(true).open(p).and_then(|mut f| std::io::Write::write_all(&mut f, format!("{} {:?}\n", e.pid, e.kind).as_bytes()));
            }
            assert!(sup.stop(e.pid, kiln_proc::TERM_LADDER), "pid {} still running", e.pid);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
