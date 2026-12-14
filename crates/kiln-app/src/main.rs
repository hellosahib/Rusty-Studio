//! Kiln desktop app (gpui). `kiln-app [--project <path>] [--run] [--mock ok|fail|nodevice] [--expect-log <text>]`.

mod buffer;
mod editor;
mod highlight;
mod icons;
mod logring;
mod services;
mod theme;
mod tree;
mod workspace;

use std::path::PathBuf;

use gpui::{App, Bounds, KeyBinding, TitlebarOptions, WindowBounds, WindowOptions, point, prelude::*, px, size};

use crate::services::Mock;
use crate::theme::Theme;
use crate::workspace::{Quit, Run, Stop, Workspace, palette_for};

fn main() {
    let mut project = None;
    let mut run = false;
    let mut mock = None;
    let mut expect = None;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--project" => project = args.next().map(PathBuf::from),
            "--run" => run = true,
            "--expect-log" => expect = Some(args.next().unwrap_or_else(|| usage())),
            "--mock" => {
                mock = args.next().as_deref().and_then(Mock::parse);
                if mock.is_none() {
                    usage();
                }
            }
            _ => usage(),
        }
    }
    fn usage() -> ! {
        eprintln!("usage: kiln-app [--project <path>] [--run] [--mock ok|fail|nodevice] [--expect-log <text>]");
        std::process::exit(2);
    }

    extern "C" fn on_term(_: libc::c_int) {
        workspace::TERM.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    // SAFETY: the handler only stores to an atomic, which is async-signal-safe.
    unsafe {
        libc::signal(libc::SIGTERM, on_term as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, on_term as *const () as libc::sighandler_t);
    }

    gpui_platform::application().with_assets(icons::Icons).run(move |cx: &mut App| {
        cx.bind_keys(editor::bindings());
        cx.bind_keys([
            KeyBinding::new("cmd-r", Run, None),
            KeyBinding::new("cmd-.", Stop, None),
            KeyBinding::new("cmd-q", Quit, None),
        ]);
        cx.on_window_closed(|cx, _| cx.quit()).detach();
        let bounds = Bounds::centered(None, size(px(1440.), px(880.)), cx);
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    title: Some("Kiln".into()),
                    appears_transparent: true,
                    traffic_light_position: Some(point(px(16.), px(20.))),
                }),
                window_min_size: Some(size(px(900.), px(560.))),
                app_id: Some("dev.kiln.Kiln".into()),
                ..Default::default()
            },
            move |window, cx| {
                cx.set_global(Theme(palette_for(window)));
                cx.new(|cx| Workspace::new(project, run, mock, expect, window, cx))
            },
        )
        .detach();
        cx.activate(true);
    });
}
