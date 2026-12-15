//! The SDK Manager (shown in the editor's place) and the licence dialog. Every change shows the exact command
//! first and runs only after Run is clicked; each licence is shown and answered by the user.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::time::Duration;

use gpui::{Context, FontWeight, Window, div, prelude::*, px, relative};
use kiln_android::sdk::{self, Op, Tool};

use super::{Workspace, pill};
use crate::icons::icon;
use crate::theme::{MONO_FONT, Palette};

pub struct SdkRow {
    pub path: String,
    pub version: String,
    pub name: String,
    pub obsolete: bool,
}

/// What the SDK Manager shows for one SDK root.
pub struct SdkView {
    pub root: PathBuf,
    pub rows: Vec<SdkRow>,
    /// cmdline-tools older than the SDK's XML (`sdk::outdated`).
    pub warning: Option<String>,
    /// The root has no cmdline-tools of its own.
    pub note: Option<String>,
}

// ponytail: reads only package.xml files (a few ms), so it runs on the UI thread.
pub fn sdk_view(root: &Path) -> SdkView {
    let pkgs = sdk::installed(root);
    let tools = sdk::cmdline_tools(root);
    let warning = tools.as_ref().and_then(|t| sdk::outdated(t, &pkgs));
    let note = tools.is_none().then(|| "No cmdline-tools in this SDK: the IDE SDK's sdkmanager runs the commands.".to_string());
    let rows = pkgs.into_iter().map(|p| SdkRow { path: p.path, version: p.version, name: p.display_name, obsolete: p.obsolete }).collect();
    SdkView { root: root.to_path_buf(), rows, warning, note }
}

/// `--sdk-list`: the panel's rows, one per line.
pub fn print_sdk(v: &SdkView) {
    println!("SDK {}", v.root.display());
    for r in &v.rows {
        println!("{}\t{}\t{}{}", r.path, r.version, r.name, if r.obsolete { " (obsolete)" } else { "" });
    }
    for (label, text) in [("warning", &v.warning), ("note", &v.note)] {
        if let Some(t) = text {
            println!("{label}: {t}");
        }
    }
}

/// A command waiting for the user's Run.
#[derive(Clone, Debug, PartialEq)]
pub struct Planned {
    pub op: Op,
    pub program: PathBuf,
    pub args: Vec<String>,
}

impl Planned {
    pub fn line(&self) -> String {
        shell_line(&self.program, &self.args)
    }
}

/// The command for `op` on `packages` in `root`. A root without cmdline-tools (a new or test
/// SDK) is driven by the IDE SDK's. Install and Update need sdkmanager: the Android CLI has no
/// per-licence prompt.
pub fn plan(op: Op, packages: &[String], root: &Path, ide_sdk: &Path, path_var: &OsStr) -> Result<Planned, String> {
    let tools = sdk::cmdline_tools(root).or_else(|| sdk::cmdline_tools(ide_sdk));
    let cli = sdk::android_cli(path_var);
    let tool = match sdk::tool_for(op, tools.as_ref(), cli.as_deref()) {
        Some(Tool::AndroidCli(_)) if op != Op::Uninstall => {
            return Err("No sdkmanager: install cmdline-tools;latest first. Rusty Studio does not install with the Android CLI, which accepts licences without showing them.".into());
        }
        Some(t) => t,
        None => return Err(format!("No sdkmanager in {}/cmdline-tools and no Android CLI on PATH", root.display())),
    };
    let (program, args) = sdk::command_line(&tool, root, op, packages);
    Ok(Planned { op, program, args })
}

/// A banner's one short line and the detail under it: split at the first ": ".
pub fn headline(text: &str) -> (&str, Option<&str>) {
    match text.split_once(": ") {
        Some((h, d)) => (h, Some(d)),
        None => (text, None),
    }
}

fn shell_line(program: &Path, args: &[String]) -> String {
    std::iter::once(program.display().to_string())
        .chain(args.iter().cloned())
        .map(|a| if a.contains(|c: char| " ;'\"$&|<>()*?".contains(c)) { format!("'{}'", a.replace('\'', "'\\''")) } else { a })
        .collect::<Vec<_>>()
        .join(" ")
}

/// The SDK Manager's state.
#[derive(Default)]
pub struct SdkUi {
    /// `--sdk-root`, else the project's SDK.
    pub root: Option<PathBuf>,
    view: Option<SdkView>,
    confirm: Option<Planned>,
    running: Option<Planned>,
    error: Option<String>,
    /// The licence sdkmanager waits on: id, text, and where the answer goes.
    licence: Option<(String, String, Sender<bool>)>,
    /// Scripted runs (`--sdk-install`) decline every licence.
    pub scripted: bool,
    /// Shown in the editor's place.
    pub open: bool,
}

impl Workspace {
    fn sdk_root(&self) -> Option<PathBuf> {
        self.sdk.root.clone().or_else(|| self.services.ctx.as_ref().map(|c| c.env.sdk.clone()))
    }

    pub(super) fn refresh_sdk(&mut self) {
        self.sdk.view = self.sdk_root().map(|r| sdk_view(&r));
    }

    /// Work out the command and show it; nothing runs until Run.
    pub(super) fn sdk_plan(&mut self, op: Op, packages: Vec<String>, cx: &mut Context<Self>) {
        let (Some(root), Some(ctx)) = (self.sdk_root(), self.services.ctx.clone()) else { return };
        if self.sdk.running.is_some() {
            return;
        }
        let path = ctx.env.vars.iter().find(|(k, _)| k == "PATH").map(|(_, v)| v.clone()).unwrap_or_default();
        match plan(op, &packages, &root, &ctx.env.sdk, path.as_ref()) {
            Ok(p) => {
                eprintln!("kiln-app: SDK {op:?} waits for Run: {}", p.line());
                self.sdk.confirm = Some(p);
                self.sdk.error = None;
            }
            Err(e) => {
                eprintln!("kiln-app: SDK {op:?}: {e}");
                self.sdk.error = Some(e);
            }
        }
        cx.notify();
    }

    pub(super) fn sdk_run(&mut self, cx: &mut Context<Self>) {
        let Some(p) = self.sdk.confirm.take() else { return };
        eprintln!("kiln-app: SDK running {}", p.line());
        self.build_lines.clear();
        self.push_line(format!("$ {}", p.line()));
        self.pane = super::Pane::Build;
        self.services.sdk_run(p.program.clone(), p.args.clone(), p.op);
        self.sdk.running = Some(p);
        cx.notify();
    }

    pub(super) fn on_sdk_licence(&mut self, id: String, text: String, reply: Sender<bool>, window: &mut Window, cx: &mut Context<Self>) {
        eprintln!("kiln-app: licence dialog: {id} ({} lines)", text.lines().count());
        self.sdk.licence = Some((id, text, reply));
        if self.sdk.scripted {
            // Let the dialog paint, then decline it the way the Decline button does.
            cx.spawn_in(window, async move |this, cx| {
                cx.background_executor().timer(Duration::from_millis(500)).await;
                let _ = this.update(cx, |w, cx| w.answer_licence(false, cx));
            })
            .detach();
        }
    }

    pub(super) fn answer_licence(&mut self, yes: bool, cx: &mut Context<Self>) {
        let Some((id, _, reply)) = self.sdk.licence.take() else { return };
        eprintln!("kiln-app: licence {id} {}", if yes { "accepted by the user" } else { "declined" });
        self.push_line(format!("Licence {id}: {}", if yes { "accepted" } else { "declined" }));
        let _ = reply.send(yes);
        cx.notify();
    }

    pub(super) fn on_sdk_done(&mut self, res: Result<bool, String>, cx: &mut Context<Self>) {
        let p = self.sdk.running.take();
        let what = p.map(|p| format!("{:?}", p.op)).unwrap_or_default();
        let (ok, msg) = match res {
            Ok(true) => (true, format!("SDK {what} finished")),
            Ok(false) => (false, format!("SDK {what} failed or a licence was declined: nothing was installed for it")),
            Err(e) => (false, format!("SDK {what}: {e}")),
        };
        eprintln!("kiln-app: {msg}");
        self.push_line(msg.clone());
        self.note = Some(msg);
        self.refresh_sdk();
        if self.sdk.scripted {
            self.finish(ok, cx);
        }
    }

    pub(super) fn open_sdk(&mut self, cx: &mut Context<Self>) {
        self.sdk.open = true;
        self.refresh_sdk();
        cx.notify();
    }

    /// The SDK Manager, in the editor's place (like Xcode's Settings › Components): status and
    /// the command waiting for Run stay on top, the installed list scrolls under them.
    pub(super) fn sdk_manager(&self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let button = |id: (&'static str, usize), label: &'static str| {
            div().id(id).h(px(24.)).px(px(12.)).flex().flex_none().items_center().rounded(px(6.)).bg(p.ctl).text_size(px(12.)).whitespace_nowrap().child(label)
        };
        let busy = self.sdk.running.is_some() || self.sdk.confirm.is_some();
        let banner = |text: String, ic: &'static str, color, bg| {
            let (head, detail) = headline(&text);
            let (head, detail) = (head.to_string(), detail.map(str::to_string));
            div()
                .p(px(10.))
                .flex()
                .gap(px(8.))
                .rounded(px(8.))
                .bg(bg)
                .child(icon(ic, 14., color))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .child(div().truncate().font_weight(FontWeight::SEMIBOLD).child(head))
                        .children(detail.map(|d| div().text_size(px(11.)).text_color(p.muted).child(d))),
                )
        };
        let header = div()
            .h(px(40.))
            .flex_none()
            .px(px(8.))
            .flex()
            .items_center()
            .border_b_1()
            .border_color(p.hair)
            .child(
                div()
                    .h(px(28.))
                    .px(px(10.))
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .rounded(px(8.))
                    .bg(p.ctl)
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(icon("download", 14., p.accent))
                    .child("SDK Manager")
                    .child(
                        div()
                            .id("sdk-close")
                            .flex()
                            .on_click(cx.listener(|w, _, _, cx| {
                                w.sdk.open = false;
                                cx.notify();
                            }))
                            .child(icon("x", 12., p.muted)),
                    ),
            );
        let card = div().flex_1().min_h(px(0.)).flex().flex_col().overflow_hidden().bg(p.editor).border_1().border_color(p.hair).rounded(px(14.)).text_size(px(13.));
        let Some(view) = &self.sdk.view else {
            return card.child(header).child(div().p(px(16.)).text_color(p.muted).child("Open a project to find its SDK")).into_any_element();
        };
        let rows = view.rows.iter().enumerate().map(|(ix, r)| {
            let del = r.path.clone();
            div()
                .h(px(34.))
                .flex()
                .items_center()
                .gap(px(12.))
                .px(px(16.))
                .border_b_1()
                .border_color(p.hair)
                .child(div().flex_1().min_w(px(0.)).truncate().child(r.name.clone()))
                .child(div().flex_1().min_w(px(0.)).max_w(px(260.)).truncate().font_family(MONO_FONT).text_size(px(11.)).text_color(p.muted).child(r.path.clone()))
                .child(div().w(px(70.)).flex_none().text_color(p.muted).child(r.version.clone()))
                .child(div().w(px(64.)).flex_none().text_size(px(11.)).text_color(p.git).when(r.obsolete, |d| d.child("Obsolete")))
                // Quieter than a button: a red text action; it still only plans the command.
                .child(div().w(px(76.)).flex_none().flex().justify_end().when(!busy, |d| {
                    d.child(
                        div()
                            .id(("sdk-uninstall", ix))
                            .px(px(6.))
                            .rounded(px(5.))
                            .text_size(px(12.))
                            .text_color(p.err)
                            .hover(|s| s.bg(p.hov))
                            .on_click(cx.listener(move |w, _, _, cx| w.sdk_plan(Op::Uninstall, vec![del.clone()], cx)))
                            .child("Uninstall"),
                    )
                }))
        });
        // Capped so a short window still shows some of the list; it scrolls past that.
        let top = div()
            .id("sdk-top")
            .flex_none()
            .max_h(relative(0.65))
            .overflow_y_scroll()
            .p(px(16.))
            .flex()
            .flex_col()
            .gap(px(10.))
            .child(div().flex().gap(px(6.)).text_size(px(12.)).child(div().flex_none().text_color(p.muted).child("Android SDK location")).child(div().truncate().font_family(MONO_FONT).child(view.root.display().to_string())))
            .when_some(view.warning.clone(), |d, w| d.child(banner(w, "warn", p.git, p.warn_tint)))
            .when_some(view.note.clone(), |d, n| d.child(banner(n, "warn", p.muted, p.ctl)))
            .when_some(self.sdk.error.clone(), |d, e| d.child(banner(e, "xcircle", p.err, p.err_tint)))
            .when_some(self.sdk.confirm.as_ref(), |d, plan| {
                let uninstall = plan.op == Op::Uninstall;
                d.child(
                    div()
                        .p(px(10.))
                        .flex()
                        .flex_col()
                        .gap(px(8.))
                        .rounded(px(8.))
                        .bg(if uninstall { p.err_tint } else { p.accent_tint })
                        .child(div().font_weight(FontWeight::SEMIBOLD).child(format!("{:?}: run this command?", plan.op)))
                        .child(div().font_family(MONO_FONT).text_size(px(11.)).child(plan.line()))
                        .child(
                            div()
                                .flex()
                                .gap(px(6.))
                                .child(
                                    button(("sdk-run", 0), if uninstall { "Uninstall" } else { "Run" })
                                        .bg(if uninstall { p.err } else { p.accent })
                                        .text_color(p.on_accent)
                                        .on_click(cx.listener(|w, _, _, cx| w.sdk_run(cx))),
                                )
                                .child(button(("sdk-cancel", 0), "Cancel").on_click(cx.listener(|w, _, _, cx| {
                                    w.sdk.confirm = None;
                                    cx.notify();
                                }))),
                        ),
                )
            })
            .when_some(self.sdk.running.as_ref(), |d, r| {
                d.child(div().flex().items_center().gap(px(6.)).text_size(px(12.)).child(icon("spin", 13., p.accent)).child(format!("{:?} running: output in Build", r.op)))
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(div().flex_1().min_w(px(0.)).h(px(28.)).px(px(8.)).flex().items_center().rounded(px(7.)).bg(p.ctl).text_size(px(12.)).child(self.sdk_input.clone()))
                    .when(!busy, |d| {
                        d.child(button(("sdk-install", 0), "Install").on_click(cx.listener(|w, _, _, cx| {
                            let pkg = w.sdk_input.read(cx).text.trim().to_string();
                            if !pkg.is_empty() {
                                w.sdk_plan(Op::Install, pkg.split_whitespace().map(str::to_string).collect(), cx);
                            }
                        })))
                    }),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .text_size(px(12.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.muted)
                    .child(format!("Installed ({})", view.rows.len()))
                    // No per-row Update: Kiln has no remote listing to know a newer revision exists.
                    .when(!busy, |d| {
                        d.child(div().ml_auto().child(button(("sdk-update-all", 0), "Update All").on_click(cx.listener(|w, _, _, cx| w.sdk_plan(Op::Update, vec![], cx)))))
                    }),
            );
        card.child(header)
            .child(top)
            .child(div().id("sdk-rows").flex_1().min_h(px(0.)).overflow_y_scroll().pb(px(12.)).border_t_1().border_color(p.hair).children(rows))
            .into_any_element()
    }

    /// The licence sdkmanager is waiting on, over the whole window.
    pub(super) fn licence_dialog(&self, p: &Palette, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let (id, text, _) = self.sdk.licence.as_ref()?;
        Some(
            div().absolute().inset_0().flex().items_center().justify_center().bg(gpui::black().opacity(0.25)).occlude().child(
                div()
                    .w(px(640.))
                    .max_h(px(560.))
                    .p(px(18.))
                    .flex()
                    .flex_col()
                    .gap(px(12.))
                    .bg(p.glass)
                    .border_1()
                    .border_color(p.hair)
                    .rounded(px(14.))
                    .shadow(p.shadow())
                    .text_size(px(13.))
                    .child(div().text_size(px(15.)).font_weight(FontWeight::SEMIBOLD).child(format!("Licence {id}")))
                    .child(div().text_color(p.muted).child("sdkmanager needs your answer to install the package. Read the licence, then accept or decline it."))
                    .child(
                        div()
                            .id("licence-text")
                            .flex_1()
                            .min_h(px(120.))
                            .overflow_y_scroll()
                            .p(px(10.))
                            .rounded(px(8.))
                            .bg(p.editor)
                            .font_family(MONO_FONT)
                            .text_size(px(11.))
                            .children(text.lines().map(|l| div().child(l.to_string()))),
                    )
                    .child(
                        div()
                            .flex()
                            .justify_end()
                            .gap(px(8.))
                            .child(pill("licence-decline", p).on_click(cx.listener(|w, _, _, cx| w.answer_licence(false, cx))).child("Decline"))
                            .child(
                                pill("licence-accept", p)
                                    .bg(p.accent)
                                    .text_color(p.on_accent)
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .on_click(cx.listener(|w, _, _, cx| w.answer_licence(true, cx)))
                                    .child("Accept"),
                            ),
                    ),
            ),
        )
    }

    pub(super) fn sdk_has_plan(&self) -> bool {
        self.sdk.confirm.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(p: &Path, s: &str) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, s).unwrap();
    }

    fn package(path: &str, rev: &str, name: &str, obsolete: bool) -> String {
        let (maj, min) = rev.split_once('.').unwrap();
        format!(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="no"?><ns2:repository xmlns:ns2="http://schemas.android.com/repository/android/common/02"><localPackage path="{path}" obsolete="{obsolete}"><revision><major>{maj}</major><minor>{min}</minor></revision><display-name>{name}</display-name></localPackage></ns2:repository>"#
        )
    }

    #[test]
    fn rows_and_plans() {
        let tmp = std::env::temp_dir().join(format!("kiln-app-sdk-{}", std::process::id()));
        let (root, ide) = (tmp.join("root"), tmp.join("ide"));
        write(&root.join("platform-tools/package.xml"), &package("platform-tools", "36.0", "Android SDK Platform-Tools", false));
        write(&root.join("tools/package.xml"), &package("tools", "26.1", "Android SDK Tools", true));
        let v = sdk_view(&root);
        let rows: Vec<_> = v.rows.iter().map(|r| (r.path.as_str(), r.version.as_str(), r.obsolete)).collect();
        assert_eq!(rows, [("platform-tools", "36.0", false), ("tools", "26.1", true)]);
        assert!(v.warning.is_none());
        assert!(v.note.is_some(), "the root has no cmdline-tools");

        // No sdkmanager anywhere: nothing to run.
        let none = OsStr::new("");
        assert!(plan(Op::Install, &["platforms;android-36".into()], &root, &ide, none).is_err());
        // The IDE SDK's sdkmanager drives the root.
        let sdkm = ide.join("cmdline-tools/latest/bin/sdkmanager");
        write(&sdkm, "#!/bin/sh\n");
        let p = plan(Op::Install, &["platforms;android-36".into()], &root, &ide, none).unwrap();
        assert_eq!(p.program, sdkm);
        assert_eq!(p.line(), format!("{} --sdk_root={} 'platforms;android-36'", sdkm.display(), root.display()));
        assert_eq!(plan(Op::Uninstall, &["tools".into()], &root, &ide, none).unwrap().args, [format!("--sdk_root={}", root.display()), "--uninstall".into(), "tools".into()]);
        assert_eq!(plan(Op::Update, &[], &root, &ide, none).unwrap().args[1], "--update");
        // Only the Android CLI: uninstall uses it, install refuses (no per-licence prompt).
        std::fs::remove_dir_all(&ide).unwrap();
        let bin = tmp.join("bin");
        write(&bin.join("android"), "#!/bin/sh\n");
        let path = bin.as_os_str();
        assert!(plan(Op::Install, &["tools".into()], &root, &ide, path).is_err());
        assert!(plan(Op::Update, &[], &root, &ide, path).is_err());
        assert_eq!(plan(Op::Uninstall, &["tools".into()], &root, &ide, path).unwrap().args[0], "--no-metrics");
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn banner_headline() {
        assert_eq!(headline("cmdline-tools 19.0 is older than this SDK: x uses SDK XML 04. Update it."), ("cmdline-tools 19.0 is older than this SDK", Some("x uses SDK XML 04. Update it.")));
        assert_eq!(headline("No sdkmanager"), ("No sdkmanager", None));
    }
}
