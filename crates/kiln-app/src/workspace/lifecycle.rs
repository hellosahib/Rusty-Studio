//! Closing, quitting and switching projects: the Save / Don't Save / Cancel dialog, Close Window
//! back to the start screen (as Xcode), File › New Project… and Open Recent.

use std::path::{Path, PathBuf};

use gpui::{Context, PromptButton, PromptLevel, Window, actions};

use super::{Auto, Workspace, plural};

actions!(kiln, [NewProject]);

/// File › Open Recent › <project>.
#[derive(Clone, PartialEq, gpui::Action)]
#[action(namespace = kiln, no_json)]
pub struct OpenRecent(pub PathBuf);

impl Workspace {
    /// True when no file is unsaved, or Don't Save was already chosen for this project: go
    /// ahead. Otherwise asks to save them and returns false; Save or Don't Save then runs `then`
    /// (which checks again, and passes), Cancel does nothing.
    pub(super) fn confirm_unsaved(&mut self, window: &mut Window, cx: &mut Context<Self>, then: impl FnOnce(&mut Self, &mut Window, &mut Context<Self>) + 'static) -> bool {
        let n = self.editor.as_ref().map_or(0, |e| e.read(cx).dirty().len());
        if n == 0 || self.quit_armed {
            return true;
        }
        if self.asking {
            return false;
        }
        self.asking = true;
        let msg = format!("Do you want to save the changes to {}?", plural(n, "file"));
        // Save is the default (Return). "Cancel" as a plain button gets the keyboard focus, and
        // NSAlert gives a button of that title Escape.
        let buttons = [PromptButton::ok("Save"), PromptButton::new("Don't Save"), PromptButton::new("Cancel")];
        let rx = window.prompt(PromptLevel::Warning, &msg, Some("Your changes will be lost if you don't save them."), &buttons, cx);
        cx.spawn_in(window, async move |this, cx| {
            let answer = rx.await.unwrap_or(2);
            let _ = this.update_in(cx, |w, window, cx| {
                w.asking = false;
                match answer {
                    0 => {
                        if let Some(ed) = &w.editor {
                            ed.update(cx, |ed, cx| ed.save_all(cx));
                        }
                    }
                    1 => w.quit_armed = true,
                    _ => return,
                }
                then(w, window, cx);
            });
        })
        .detach();
        false
    }

    /// ⌘W and the close button: a project goes back to the start screen; the start screen's
    /// window closes (and the app quits). True when the window should close.
    pub(super) fn close_window(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.root.is_none() {
            return true;
        }
        if self.confirm_unsaved(window, cx, |w, window, cx| w.close_project(window, cx)) {
            self.close_project(window, cx);
        }
        false
    }

    /// Stop what the project runs, then start over as a fresh start screen. The editor goes
    /// with the old state, and its language servers with it (`Lsp`'s Drop).
    fn close_project(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        eprintln!("kiln-app: closed {}", self.root.as_deref().map(Path::display).map(|d| d.to_string()).unwrap_or_default());
        self.persist_close(cx);
        self.stop_project();
        let auto = Auto { support: self.auto.support.clone(), ..Default::default() };
        // The sheet on the start screen uses the project's SDK without looking again.
        let sdk = self.found_sdk.take().or_else(|| self.services.ctx.as_ref().map(|c| c.env.sdk.clone()));
        let mock = self.services.mock;
        *self = Workspace::new(None, auto, mock, None, window, cx);
        self.found_sdk = sdk;
        cx.notify();
    }

    /// recent.json changed (or may have): the start screen's list and File › Open Recent.
    pub(super) fn refresh_recent(&mut self, cx: &mut Context<Self>) {
        self.recent = crate::recent::load(&crate::recent::path());
        cx.set_menus(crate::menus(&self.recent));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::Mock;
    use crate::theme::{Palette, Theme};
    use crate::workspace::CloseWindow;

    /// ⌘W with a project open asks about unsaved files, then goes back to the start screen
    /// with the window still open.
    #[gpui::test]
    fn close_window_returns_to_start(cx: &mut gpui::TestAppContext) {
        let root = std::env::temp_dir().join(format!("kiln-app-close-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("settings.gradle.kts"), "rootProject.name = \"r\"\n").unwrap();
        std::fs::write(root.join("A.kt"), "// A\n").unwrap();
        cx.update(|cx| cx.set_global(Theme(Palette::light())));
        let (w, vcx) = cx.add_window_view(|window, cx| Workspace::new(Some(root.clone()), Auto::default(), Some(Mock::Ok), None, window, cx));
        vcx.run_until_parked();
        let ed = w.read_with(vcx, |w, _| w.editor.clone().unwrap());
        ed.update_in(vcx, |ed, window, cx| ed.open(&root.join("A.kt"), Some((0, 0)), window, cx));
        vcx.simulate_input("x");

        // Unsaved: a dialog; Cancel keeps the project.
        vcx.dispatch_action(CloseWindow);
        assert_eq!(vcx.pending_prompt().map(|p| p.0), Some("Do you want to save the changes to 1 file?".into()));
        vcx.simulate_prompt_answer("Cancel");
        vcx.run_until_parked();
        assert!(w.read_with(vcx, |w, _| w.root.is_some()));

        // Save writes the file, then closes.
        vcx.dispatch_action(CloseWindow);
        vcx.simulate_prompt_answer("Save");
        vcx.run_until_parked();
        assert_eq!(std::fs::read_to_string(root.join("A.kt")).unwrap(), "x// A\n");
        assert!(w.read_with(vcx, |w, _| w.root.is_none() && w.editor.is_none()));
        assert!(!vcx.has_pending_prompt());
        // The start screen's ⌘W closes the window (and with it the app).
        assert!(w.update_in(vcx, |w, window, cx| w.close_window(window, cx)));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Don't Save discards: the next check passes without asking again.
    #[gpui::test]
    fn dont_save_discards(cx: &mut gpui::TestAppContext) {
        let root = std::env::temp_dir().join(format!("kiln-app-dontsave-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("settings.gradle.kts"), "rootProject.name = \"r\"\n").unwrap();
        std::fs::write(root.join("A.kt"), "// A\n").unwrap();
        cx.update(|cx| cx.set_global(Theme(Palette::light())));
        let (w, vcx) = cx.add_window_view(|window, cx| Workspace::new(Some(root.clone()), Auto::default(), Some(Mock::Ok), None, window, cx));
        vcx.run_until_parked();
        let ed = w.read_with(vcx, |w, _| w.editor.clone().unwrap());
        ed.update_in(vcx, |ed, window, cx| ed.open(&root.join("A.kt"), Some((0, 0)), window, cx));
        vcx.simulate_input("x");
        vcx.dispatch_action(CloseWindow);
        vcx.simulate_prompt_answer("Don't Save");
        vcx.run_until_parked();
        assert!(w.read_with(vcx, |w, _| w.root.is_none()));
        assert_eq!(std::fs::read_to_string(root.join("A.kt")).unwrap(), "// A\n");
        let _ = std::fs::remove_dir_all(&root);
    }
}
