//! The New Project sheet on the start screen: template, name, package, save location, minimum
//! SDK. Create writes the project with `kiln_android::newproject::create` (the code `kiln new`
//! and MCP `create_project` run), then opens and syncs it.

use std::path::{Path, PathBuf};

use gpui::{App, Context, Entity, FontWeight, PathPromptOptions, SharedString, Subscription, Window, div, prelude::*, px};
use kiln_android::newproject::{self, COMPILE_SDK, MIN_SDK_FLOOR, Spec, Template};

use super::{Workspace, pill};
use crate::icons::icon;
use crate::input::LineInput;
use crate::services::Job;
use crate::theme::Palette;

const DEFAULT_NAME: &str = "My Application";

#[derive(Clone, Copy, PartialEq)]
enum Field {
    Name,
    Package,
    Location,
    Sdk,
}

pub struct Sheet {
    template: Template,
    name: Entity<LineInput>,
    package: Entity<LineInput>,
    location: Entity<LineInput>,
    /// What the package and location fields were last set to from the name: they follow the
    /// name until the user edits them.
    package_auto: String,
    location_auto: String,
    min_sdk: u32,
    /// The SDK and its installed platforms; None while `env::detect` runs.
    sdk: Option<Result<(PathBuf, Vec<u32>), String>>,
    error: Option<String>,
    _subs: Vec<Subscription>,
}

/// `~/AndroidStudioProjects/<name without spaces>`, where Android Studio puts projects.
fn default_location(name: &str) -> String {
    let folder: String = name.chars().filter(|c| c.is_alphanumeric() || "-_.".contains(*c)).collect();
    let folder = folder.trim_matches('.');
    let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
    home.join("AndroidStudioProjects").join(if folder.is_empty() { "MyApplication" } else { folder }).display().to_string()
}

/// Installed platforms a project may name as its minimum: the floor to compileSdk.
fn min_sdk_options(platforms: &[u32]) -> Vec<u32> {
    let v: Vec<u32> = platforms.iter().copied().filter(|n| (MIN_SDK_FLOOR..=COMPILE_SDK).contains(n)).collect();
    if v.is_empty() { vec![MIN_SDK_FLOOR] } else { v }
}

impl Sheet {
    fn spec(&self, cx: &App) -> Result<Spec, (Field, String)> {
        let name = self.name.read(cx).text.clone();
        let package = self.package.read(cx).text.trim().to_string();
        let dir = PathBuf::from(self.location.read(cx).text.trim());
        newproject::check_name(&name).map_err(|e| (Field::Name, e))?;
        newproject::check_package(&package).map_err(|e| (Field::Package, e))?;
        if !dir.is_absolute() {
            return Err((Field::Location, "Choose a folder (a full path)".into()));
        }
        newproject::check_dir(&dir).map_err(|e| (Field::Location, e))?;
        match &self.sdk {
            None => return Err((Field::Sdk, "Looking for the Android SDK…".into())),
            Some(Err(e)) => return Err((Field::Sdk, e.clone())),
            Some(Ok((sdk, platforms))) if !platforms.contains(&COMPILE_SDK) => {
                return Err((Field::Sdk, format!("Install platforms;android-{COMPILE_SDK} in {} (SDK Manager)", sdk.display())));
            }
            Some(Ok(_)) => {}
        }
        Ok(Spec { template: self.template, name, package, min_sdk: self.min_sdk, dir })
    }

    /// One line for scripted checks.
    fn describe(&self, cx: &App) -> String {
        let options = self.sdk.as_ref().and_then(|s| s.as_ref().ok()).map(|(_, p)| min_sdk_options(p)).unwrap_or_default();
        let state = match self.spec(cx) {
            Ok(_) => "Create enabled".to_string(),
            Err((_, e)) => format!("Create disabled: {e}"),
        };
        format!(
            "template {}; name {:?}; package {}; location {}; min SDK {} of {:?}; language Kotlin; AGP {} · Gradle {} · Kotlin {}; {state}",
            self.template.id(),
            self.name.read(cx).text,
            self.package.read(cx).text,
            self.location.read(cx).text,
            self.min_sdk,
            options,
            newproject::AGP,
            newproject::GRADLE,
            newproject::KOTLIN
        )
    }
}

impl Workspace {
    /// Open the sheet; `folder` (an empty folder Open Folder was pointed at) becomes the location.
    pub(super) fn open_new_sheet(&mut self, folder: Option<PathBuf>, window: &mut Window, cx: &mut Context<Self>) {
        let folder = folder.filter(|f| newproject::check_dir(f).is_ok());
        let name_text = folder.as_ref().and_then(|f| f.file_name()).map_or(DEFAULT_NAME.to_string(), |n| n.to_string_lossy().into_owned());
        let package_text = newproject::package_from_name(&name_text);
        let location_text = folder.as_ref().map_or_else(|| default_location(&name_text), |f| f.display().to_string());
        let name = cx.new(|cx| LineInput::new(&name_text, "My Application", cx));
        let package = cx.new(|cx| LineInput::new(&package_text, "com.example.myapplication", cx));
        let location = cx.new(|cx| LineInput::new(&location_text, "/Users/you/AndroidStudioProjects/MyApplication", cx));
        let subs = vec![
            cx.observe(&name, |w, name, cx| {
                let text = name.read(cx).text.clone();
                let Some(s) = w.new_sheet.as_mut() else { return };
                let (pkg, loc) = (newproject::package_from_name(&text), default_location(&text));
                if s.package.read(cx).text == s.package_auto {
                    s.package_auto = pkg.clone();
                    s.package.update(cx, |i, cx| i.set(&pkg, cx));
                }
                if s.location.read(cx).text == s.location_auto {
                    s.location_auto = loc.clone();
                    s.location.update(cx, |i, cx| i.set(&loc, cx));
                }
                cx.notify();
            }),
            cx.observe(&package, |_, _, cx| cx.notify()),
            cx.observe(&location, |_, _, cx| cx.notify()),
        ];
        self.new_sheet = Some(Sheet {
            template: self.auto.template.unwrap_or(Template::Compose),
            name,
            package,
            location,
            package_auto: package_text,
            // A folder from Open Folder stays put when the name changes.
            location_auto: if folder.is_some() { String::new() } else { location_text },
            min_sdk: MIN_SDK_FLOOR,
            sdk: None,
            error: None,
            _subs: subs,
        });
        // env::detect reads the login shell's environment (up to 5 s): off the UI thread.
        cx.spawn_in(window, async move |this, cx| {
            let found = cx
                .background_executor()
                .spawn(async move {
                    let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
                    kiln_android::env::detect(&home)
                        .map(|e| {
                            let platforms = newproject::installed_platforms(&e.sdk);
                            (e.sdk, platforms)
                        })
                        .map_err(|e| format!("{e:#}"))
                })
                .await;
            let _ = this.update_in(cx, |w, window, cx| w.sheet_ready(found, window, cx));
        })
        .detach();
        cx.notify();
    }

    fn sheet_ready(&mut self, found: Result<(PathBuf, Vec<u32>), String>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(s) = self.new_sheet.as_mut() else { return };
        if let Ok((_, platforms)) = &found {
            s.min_sdk = min_sdk_options(platforms)[0];
        }
        s.sdk = Some(found);
        if let Some(dir) = self.auto.create_project.take() {
            let name = dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            s.name.update(cx, |i, cx| i.set(&name, cx));
            s.location_auto = String::new();
            s.location.update(cx, |i, cx| i.set(&dir.display().to_string(), cx));
            // The name observer runs on the next flush; set the package here so Create sees it.
            let pkg = newproject::package_from_name(&name);
            s.package_auto = pkg.clone();
            s.package.update(cx, |i, cx| i.set(&pkg, cx));
            eprintln!("kiln-app: new project sheet: {}", s.describe(cx));
            if !self.create_new_project(window, cx) {
                self.finish(false, cx);
            }
            return;
        }
        eprintln!("kiln-app: new project sheet: {}", s.describe(cx));
        cx.notify();
    }

    /// Create's click. False when the sheet is invalid or the write failed (shown inline).
    fn create_new_project(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(s) = self.new_sheet.as_mut() else { return false };
        let spec = match s.spec(cx) {
            Ok(spec) => spec,
            Err((_, e)) => {
                eprintln!("kiln-app: create refused: {e}");
                return false;
            }
        };
        let Some(Ok((sdk, _))) = &s.sdk else { return false };
        match newproject::create(&spec, sdk) {
            Ok(files) => {
                eprintln!("kiln-app: created {} ({}, {} files)", spec.dir.display(), spec.template.title(), files.len());
                self.new_sheet = None;
                // Open it, then sync (start_auto runs the job once the project is open). Pinned
                // versions resolve from the local cache with no network request.
                self.auto.job = Some(Job::Sync);
                self.open_project(&spec.dir, window, cx);
                true
            }
            Err(e) => {
                eprintln!("kiln-app: create failed: {e:#}");
                s.error = Some(format!("{e:#}"));
                cx.notify();
                false
            }
        }
    }

    fn choose_location(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions { files: false, directories: true, multiple: false, prompt: Some("Choose".into()) });
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(Ok(Some(paths))) = rx.await
                && let Some(parent) = paths.into_iter().next()
            {
                let _ = this.update(cx, |w, cx| {
                    let Some(s) = w.new_sheet.as_mut() else { return };
                    let name = s.name.read(cx).text.clone();
                    let folder = PathBuf::from(default_location(&name));
                    let dir = parent.join(folder.file_name().unwrap_or_default());
                    s.location_auto = String::new();
                    s.location.update(cx, |i, cx| i.set(&dir.display().to_string(), cx));
                });
            }
        })
        .detach();
    }

    pub(super) fn new_project_sheet(&self, p: &Palette, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let s = self.new_sheet.as_ref()?;
        let check = s.spec(cx);
        let error_for = |f: Field| match &check {
            Err((g, e)) if *g == f => Some(e.clone()),
            _ => None,
        };
        let label = |t: &'static str| div().w(px(116.)).flex_none().text_color(p.muted).child(t);
        let field = |id: &'static str, input: &Entity<LineInput>, err: Option<String>| {
            div()
                .id(id)
                .flex_1()
                .min_w(px(0.))
                .h(px(28.))
                .px(px(8.))
                .flex()
                .items_center()
                .rounded(px(6.))
                .bg(p.editor)
                .border_1()
                .border_color(if err.is_some() { p.err } else { p.hair })
                .child(input.clone())
        };
        let row = |l: &'static str, body: gpui::AnyElement, err: Option<String>| {
            div().flex().flex_col().gap(px(4.)).child(div().flex().items_center().gap(px(12.)).child(label(l)).child(body)).when_some(err, |d, e| {
                d.child(div().pl(px(128.)).text_size(px(11.)).text_color(p.err).child(e))
            })
        };
        let card = |t: Template, ic: &'static str| {
            let on = s.template == t;
            div()
                .id(SharedString::from(format!("tpl-{}", t.id())))
                .flex_1()
                .p(px(12.))
                .flex()
                .flex_col()
                .gap(px(6.))
                .rounded(px(10.))
                .bg(if on { p.accent_tint } else { p.editor })
                .border_2()
                .border_color(if on { p.accent } else { p.hair })
                .cursor_pointer()
                .child(div().size(px(32.)).rounded(px(8.)).bg(if on { p.accent } else { p.ctl }).flex().items_center().justify_center().child(icon(ic, 18., if on { p.on_accent } else { p.text })))
                .child(div().font_weight(FontWeight::SEMIBOLD).child(t.title()))
                .child(div().text_size(px(11.)).text_color(p.muted).child(t.detail()))
                .on_click(cx.listener(move |w, _, _, cx| {
                    if let Some(s) = w.new_sheet.as_mut() {
                        s.template = t;
                    }
                    cx.notify();
                }))
        };
        let options = match &s.sdk {
            Some(Ok((_, platforms))) => min_sdk_options(platforms),
            _ => vec![],
        };
        let sdk_picker = div().flex_1().flex().flex_wrap().gap(px(6.)).children(options.into_iter().map(|n| {
            let on = n == s.min_sdk;
            pill_small(SharedString::from(format!("min-{n}")), p)
                .bg(if on { p.accent } else { p.ctl })
                .text_color(if on { p.on_accent } else { p.text })
                .child(format!("API {n}"))
                .on_click(cx.listener(move |w, _, _, cx| {
                    if let Some(s) = w.new_sheet.as_mut() {
                        s.min_sdk = n;
                    }
                    cx.notify();
                }))
        }));
        let valid = check.is_ok();
        Some(
            div().absolute().inset_0().flex().items_center().justify_center().bg(gpui::black().opacity(0.25)).occlude().child(
                div()
                    .id("new-project-sheet")
                    .w(px(640.))
                    .p(px(18.))
                    .flex()
                    .flex_col()
                    .gap(px(14.))
                    .bg(p.glass)
                    .border_1()
                    .border_color(p.hair)
                    .rounded(px(14.))
                    .shadow(p.shadow())
                    .text_size(px(13.))
                    .child(div().text_size(px(15.)).font_weight(FontWeight::SEMIBOLD).child("New Project"))
                    .child(
                        div()
                            .flex()
                            .gap(px(10.))
                            .child(card(Template::Compose, "sparkle"))
                            .child(card(Template::Views, "phone"))
                            .child(card(Template::NoActivity, "files")),
                    )
                    .child(row("Name", field("np-name", &s.name, error_for(Field::Name)).into_any_element(), error_for(Field::Name)))
                    .child(row("Package name", field("np-package", &s.package, error_for(Field::Package)).into_any_element(), error_for(Field::Package)))
                    .child(row(
                        "Save location",
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .flex()
                            .gap(px(8.))
                            .child(field("np-location", &s.location, error_for(Field::Location)))
                            .child(pill("np-choose", p).on_click(cx.listener(|w, _, window, cx| w.choose_location(window, cx))).child("Choose…"))
                            .into_any_element(),
                        error_for(Field::Location),
                    ))
                    .child(row("Minimum SDK", sdk_picker.into_any_element(), error_for(Field::Sdk)))
                    .child(row("Language", div().child("Kotlin").into_any_element(), None))
                    .when_some(s.error.clone(), |d, e| d.child(div().text_size(px(12.)).text_color(p.err).child(e)))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .pt(px(4.))
                            .child(
                                div()
                                    .flex_1()
                                    .text_size(px(11.))
                                    .text_color(p.muted)
                                    .child(format!("AGP {} · Gradle {} · Kotlin {}", newproject::AGP, newproject::GRADLE, newproject::KOTLIN)),
                            )
                            .child(pill("np-cancel", p).on_click(cx.listener(|w, _, _, cx| {
                                w.new_sheet = None;
                                cx.notify();
                            })).child("Cancel"))
                            .child(
                                pill("np-create", p)
                                    .bg(p.accent)
                                    .text_color(p.on_accent)
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .when(!valid, |d| d.opacity(0.4))
                                    .when(valid, |d| d.on_click(cx.listener(|w, _, window, cx| { w.create_new_project(window, cx); })))
                                    .child("Create"),
                            ),
                    ),
            ),
        )
    }
}

fn pill_small(id: SharedString, p: &Palette) -> gpui::Stateful<gpui::Div> {
    div().id(id).h(px(24.)).px(px(10.)).flex().items_center().rounded_full().bg(p.ctl).text_size(px(12.)).whitespace_nowrap().cursor_pointer()
}

/// The folder name a recent-list row shows.
pub fn folder_name(p: &Path) -> String {
    p.file_name().map_or_else(|| p.display().to_string(), |n| n.to_string_lossy().into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::Mock;
    use crate::theme::Theme;
    use crate::workspace::Auto;
    use gpui::Focusable;

    /// Open Folder on a folder that isn't a Gradle project stays on the start screen, and its
    /// New Project… starts the sheet in that folder, named after it.
    #[gpui::test]
    fn not_gradle_then_sheet(cx: &mut gpui::TestAppContext) {
        let dir = std::env::temp_dir().join(format!("kiln-app-notgradle-{}/Empty", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        cx.update(|cx| cx.set_global(Theme(Palette::light())));
        let (w, cx) = cx.add_window_view(|window, cx| Workspace::new(Some(dir.clone()), Auto::default(), Some(Mock::Ok), None, window, cx));
        let (root, not_gradle) = w.read_with(cx, |w, _| (w.root.clone(), w.not_gradle.clone()));
        assert_eq!((root, not_gradle), (None, Some(dir.canonicalize().unwrap())));
        w.update_in(cx, |w, window, cx| w.open_new_sheet(w.not_gradle.clone(), window, cx));
        let (name, package, location) = w.read_with(cx, |w, cx| {
            let s = w.new_sheet.as_ref().unwrap();
            (s.name.read(cx).text.clone(), s.package.read(cx).text.clone(), s.location.read(cx).text.clone())
        });
        assert_eq!((name.as_str(), package.as_str()), ("Empty", "com.example.empty"));
        assert_eq!(PathBuf::from(location), dir.canonicalize().unwrap());

        // A fresh sheet: package and location follow the typed name until the package is edited.
        let read = |w: &Entity<Workspace>, cx: &mut gpui::VisualTestContext| {
            w.read_with(cx, |w, cx| {
                let s = w.new_sheet.as_ref().unwrap();
                (s.package.read(cx).text.clone(), s.location.read(cx).text.clone())
            })
        };
        w.update_in(cx, |w, window, cx| {
            w.open_new_sheet(None, window, cx);
            let f = w.new_sheet.as_ref().unwrap().name.read(cx).focus_handle(cx);
            window.focus(&f, cx);
        });
        cx.simulate_input("X");
        let (package, location) = read(&w, cx);
        assert_eq!(package, "com.example.myapplicationx");
        assert!(location.ends_with("AndroidStudioProjects/MyApplicationX"), "{location}");
        w.update_in(cx, |w, _, cx| w.new_sheet.as_ref().unwrap().package.update(cx, |i, cx| i.set("dev.kiln.mine", cx)));
        cx.simulate_input("Y");
        let (package, location) = read(&w, cx);
        assert_eq!(package, "dev.kiln.mine");
        assert!(location.ends_with("AndroidStudioProjects/MyApplicationXY"), "{location}");
        let _ = std::fs::remove_dir_all(dir.parent().unwrap());
    }

    #[test]
    fn defaults() {
        assert!(default_location("My Application").ends_with("AndroidStudioProjects/MyApplication"));
        assert!(default_location("!!").ends_with("AndroidStudioProjects/MyApplication"));
        assert!(default_location("..").ends_with("AndroidStudioProjects/MyApplication"));
        assert_eq!(min_sdk_options(&[21, 29, 36, 37]), [29, 36]);
        assert_eq!(min_sdk_options(&[]), [MIN_SDK_FLOOR]);
    }
}
