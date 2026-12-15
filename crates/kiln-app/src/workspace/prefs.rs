//! settings.json and themes in the window: apply them, Kiln › Settings… (opens the file in the
//! editor), Kiln › Import Theme…, and the footer chip for a file that doesn't parse.

use gpui::{Context, PathPromptOptions, SharedString, Window, div, prelude::*, px};

use super::Workspace;
use crate::settings::{Settings, Store};
use crate::theme::{Palette, Theme};

impl Workspace {
    /// Open settings.json (creating it with the defaults) when Kiln has a support folder.
    pub(super) fn load_prefs(&mut self, cx: &mut Context<Self>) {
        if let Some(support) = &self.auto.support {
            self.prefs = Some(Store::open(support.join("settings.json")));
        }
        self.apply_prefs(cx);
    }

    /// Theme, editor font and tab width from the current values (the defaults without a file).
    pub(super) fn apply_prefs(&mut self, cx: &mut Context<Self>) {
        let s = self.prefs.as_ref().map(|p| p.values.clone()).unwrap_or_default();
        let (palette, err) = crate::vstheme::resolve(&s.theme, self.dark_appearance, self.auto.support.as_deref());
        self.theme_error = err;
        cx.set_global(Theme(palette));
        if let Some(ed) = &self.editor {
            ed.update(cx, |ed, cx| {
                ed.apply_settings(s.font_size, s.tab_width, cx);
                if let Some(l) = &mut ed.lsp {
                    l.apply_settings(&s);
                }
            });
        }
        if let Some(t) = &self.terminal {
            t.update(cx, |t, cx| t.set_prefs(s.font_size, s.terminal_scrollback, s.terminal_option_as_meta, cx));
        }
        self.services.emulator_stream = s.emulator_stream.clone(); // used from the next stream on
        cx.set_global::<Settings>(s);
        self.sync_index(cx);
        cx.notify();
    }

    /// Read settings.json again if it changed (saved here, or by another editor).
    pub(super) fn reload_prefs(&mut self, cx: &mut Context<Self>) {
        if self.prefs.as_mut().is_some_and(Store::reload_if_changed) {
            if let Some(e) = self.prefs.as_ref().and_then(|p| p.error.as_ref()) {
                eprintln!("kiln-app: settings.json: {e} (keeping the last good values)");
            }
            self.apply_prefs(cx);
        }
    }

    /// Kiln › Settings…: settings.json in the editor, or TextEdit before a project is open.
    pub(super) fn open_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(path) = self.prefs.as_ref().map(|p| p.path.clone()) else { return };
        match &self.editor {
            Some(ed) => {
                self.sdk.open = false;
                ed.update(cx, |ed, cx| ed.open(&path, None, window, cx));
            }
            None => {
                let _ = std::process::Command::new("open").arg("-t").arg(&path).spawn();
            }
        }
    }

    /// Kiln › Import Theme…: pick a VS Code theme JSON, save it as a Kiln theme and select it.
    pub(super) fn prompt_import_theme(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions { files: true, directories: false, multiple: false, prompt: Some("Import".into()) });
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(Ok(Some(paths))) = rx.await
                && let Some(p) = paths.into_iter().next()
            {
                let _ = this.update(cx, |w, cx| w.import_theme(&p, cx));
            }
        })
        .detach();
    }

    fn import_theme(&mut self, file: &std::path::Path, cx: &mut Context<Self>) {
        let (Some(support), Some(prefs)) = (self.auto.support.clone(), self.prefs.as_mut()) else { return };
        self.note = Some(match crate::vstheme::import(file, &support).and_then(|(name, _)| prefs.set("theme", name.clone().into()).map(|()| name)) {
            Ok(name) => format!("Theme \"{name}\" imported and selected"),
            Err(e) => format!("Import Theme: {e}"),
        });
        self.apply_prefs(cx);
    }

    /// settings.json or its theme can't be used: the reason, in the footer until it's fixed.
    pub(super) fn prefs_chip(&self, p: &Palette) -> Option<impl IntoElement + use<>> {
        let err = self.prefs.as_ref().and_then(|s| s.error.clone()).map(|e| format!("settings.json: {e}")).or_else(|| self.theme_error.clone())?;
        let tip = SharedString::from(err.clone());
        Some(
            div()
                .id("prefs-error")
                .h(px(22.))
                .px(px(8.))
                .flex()
                .items_center()
                .gap(px(6.))
                .rounded(px(6.))
                .text_color(p.err)
                .child(crate::icons::icon("xcircle", 13., p.err))
                .child(super::truncate(&err, 90))
                .tooltip(move |_, cx| cx.new(|_| super::Tip(tip.clone())).into()),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::Mock;
    use crate::workspace::Auto;

    /// A bad edit to settings.json keeps the last good values and shows the error; fixing it
    /// applies the new values (font size reaches the editor, theme the palette).
    #[gpui::test]
    fn settings_reload_and_fallback(cx: &mut gpui::TestAppContext) {
        let base = std::env::temp_dir().join(format!("kiln-app-prefs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        cx.update(|cx| cx.set_global(Theme(Palette::light())));
        let auto = Auto { support: Some(base.clone()), ..Default::default() };
        let (w, cx) = cx.add_window_view(|window, cx| Workspace::new(None, auto, Some(Mock::Ok), None, window, cx));
        cx.run_until_parked();
        let file = base.join("settings.json");
        assert!(file.exists());
        let state = |cx: &mut gpui::VisualTestContext| {
            w.update(cx, |w, cx| {
                w.reload_prefs(cx);
                (cx.global::<Settings>().font_size, cx.global::<Theme>().0.dark, w.prefs.as_ref().unwrap().error.is_some())
            })
        };
        std::fs::write(&file, "{\"font_size\": 16, \"theme\": \"dark\"}").unwrap();
        assert_eq!(state(cx), (16., true, false));
        std::fs::write(&file, "{\"font_size\": 18,,}").unwrap();
        assert_eq!(state(cx), (16., true, true));
        std::fs::write(&file, "{\"theme\": \"light\"}").unwrap();
        assert_eq!(state(cx), (13., false, false));
        let _ = std::fs::remove_dir_all(&base);
    }
}
