//! The navigator's Device Manager tab and the right panel's Running Devices.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use gpui::{Bounds, Context, FontWeight, ImageSource, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, Point, Window, canvas, div, img, point, prelude::*, px};

use super::{Nav, RightTab, Workspace, device_label, pill};
use crate::icons::icon;
use crate::services::{AvdRow, FRAME_WIDTH, Pointer};
use kiln_android::emulator::Avd;
use crate::theme::Palette;

/// Without gRPC, Running Devices pulls `screencap` frames at this rate (~3.8 fps measured).
const FPS: f64 = 4.0;
/// The screen view's width in the right panel (340 px less its padding and border).
const VIEW_W: f32 = 314.;

/// The device pixel under `click`, for a view at `view` showing a `dev` sized screen.
pub fn to_device(click: Point<Pixels>, view: Bounds<Pixels>, dev: (u32, u32)) -> Option<(i32, i32)> {
    let (w, h) = (f32::from(view.size.width), f32::from(view.size.height));
    let (x, y) = (f32::from(click.x - view.origin.x), f32::from(click.y - view.origin.y));
    if w <= 0. || h <= 0. || !(0. ..w).contains(&x) || !(0. ..h).contains(&y) {
        return None;
    }
    Some(((x / w * dev.0 as f32) as i32, (y / h * dev.1 as f32) as i32))
}

/// `pos` pulled inside `view`: a drag released off the screen ends at its edge.
pub fn clamp_into(pos: Point<Pixels>, view: Bounds<Pixels>) -> Point<Pixels> {
    let c = |v: Pixels, lo: Pixels, len: Pixels| px(f32::from(v).clamp(f32::from(lo), f32::from(lo + len) - 1.).max(f32::from(lo)));
    point(c(pos.x, view.origin.x, view.size.width), c(pos.y, view.origin.y, view.size.height))
}

/// The panel's Back, Home and Overview: label, W3C key value (gRPC), adb keycode.
const KEYS: [(&str, &str, &str); 3] = [("Back", "GoBack", "KEYCODE_BACK"), ("Home", "GoHome", "KEYCODE_HOME"), ("Overview", "AppSwitch", "KEYCODE_APP_SWITCH")];

/// An AVD's specs as two lines (API, ABI, screen size; then density, RAM, Play Store), each kept
/// on one line in the narrow navigator so "560 dpi" never splits.
pub fn avd_specs(a: &Avd) -> [String; 2] {
    let (mut one, mut two) = (Vec::new(), Vec::new());
    one.extend(a.api.as_ref().map(|v| format!("API {v}")));
    one.extend(a.abi.clone());
    one.extend(a.lcd.map(|(w, h, _)| format!("{w}×{h}")));
    two.extend(a.lcd.map(|(_, _, dpi)| format!("{dpi} dpi")));
    two.extend(a.ram_mb.map(|m| format!("{m} MB RAM")));
    if a.play_store {
        two.push("Play Store".into());
    }
    [one.join(" · "), two.join(" · ")]
}

/// `--avds`: one line per AVD with what its Boot or Stop button would do.
pub fn print_avds(rows: &[AvdRow]) {
    for r in rows {
        let a = &r.avd;
        let action = match (&r.serial, r.ours) {
            (None, _) => format!("Boot → emulator::boot(\"{}\", headless): emulator -avd {} … -no-window -read-only", a.name, a.name),
            (Some(s), true) => format!("Stop → emulator::kill(\"{s}\"): adb -s {s} emu kill"),
            (Some(_), false) => "no Stop: started outside Rusty Studio".into(),
        };
        let state = r.serial.as_deref().map_or("stopped".to_string(), |s| format!("running {s}"));
        println!("{}\tAPI {}\t{}\t{}\t{action}", a.name, a.api.as_deref().unwrap_or("?"), a.abi.as_deref().unwrap_or("?"), state);
    }
}

impl Workspace {
    pub(super) fn set_nav(&mut self, nav: Nav, cx: &mut Context<Self>) {
        self.nav = nav;
        if nav == Nav::Devices {
            self.services.avds();
            self.services.devices();
        }
        cx.notify();
    }

    pub(super) fn toggle_sidebar(&mut self, cx: &mut Context<Self>) {
        self.nav_open = !self.nav_open;
        cx.notify();
    }

    /// The right-hand panel holds Running Devices; frames flow only while it is open.
    pub(super) fn toggle_right(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.right_open = !self.right_open;
        self.set_right_tab(self.preview.tab, window, cx);
    }

    /// The board's right panel (ApplePreview's aside): 340 px, glass, scrolls when the screen
    /// is taller than the window.
    pub(super) fn right_panel(&self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .id("right-panel")
            .w(px(self.shown.right_w))
            .flex_none()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap(px(12.))
            .p(px(12.))
            .bg(p.glass)
            .border_1()
            .border_color(p.hair)
            .rounded(px(16.))
            .shadow(p.shadow())
            .child(div().flex().gap(px(12.)).text_size(px(13.)).children([(RightTab::Devices, "Running Devices"), (RightTab::Preview, "Preview")].map(|(tab, label)| {
                let on = self.preview.tab == tab;
                div()
                    .id(label)
                    .cursor_pointer()
                    .font_weight(if on { FontWeight::SEMIBOLD } else { FontWeight::NORMAL })
                    .text_color(if on { p.text } else { p.muted })
                    .child(label)
                    .on_click(cx.listener(move |w, _, window, cx| w.set_right_tab(tab, window, cx)))
            })))
            .child(match self.preview.tab {
                RightTab::Devices => self.running_devices(p, cx).into_any_element(),
                RightTab::Preview => self.preview_panel(p, cx).into_any_element(),
            })
    }

    /// Frames flow only while Running Devices is the visible tab.
    pub(super) fn start_frames(&mut self) {
        if self.frame_stop.is_some() {
            return;
        }
        let Some(serial) = self.device().map(|d| d.serial.clone()) else { return };
        let stop = Arc::new(AtomicBool::new(false));
        self.frame_stop = Some(stop.clone());
        eprintln!("kiln-app: Running Devices streams {serial}");
        self.frame_serial = Some(serial.clone());
        self.services.frames(serial, FPS, stop);
    }

    pub(super) fn stop_frames(&mut self, window: &mut Window) {
        if let Some(stop) = self.frame_stop.take() {
            stop.store(true, Ordering::Relaxed);
        }
        if let Some((old, _, _)) = self.screen.take() {
            let _ = window.drop_image(old);
        }
        self.frames_seen = None;
    }

    pub(super) fn on_frame(&mut self, image: Arc<gpui::RenderImage>, w: u32, h: u32, window: &mut Window, cx: &mut Context<Self>) {
        self.services.frame_pending.store(false, Ordering::Relaxed);
        if self.frame_stop.is_none() {
            return; // a frame that was in flight when the panel closed
        }
        if let Some((old, _, _)) = self.screen.replace((image, w, h)) {
            let _ = window.drop_image(old);
        }
        let n = self.frames_seen.get_or_insert((0, Instant::now()));
        n.0 += 1;
        if let Some(want) = self.auto.frames {
            let secs = n.1.elapsed().as_secs_f64();
            eprintln!("kiln-app: frame {}: device {w}×{h}, shown {FRAME_WIDTH} px wide, {:.1} s", n.0, secs);
            if n.0 >= want {
                // The first frame starts the clock, so n frames span n - 1 intervals.
                eprintln!("kiln-app: {} frames, {:.2} fps", n.0, (n.0 - 1) as f64 / secs.max(0.001));
                self.finish(true, cx);
            }
        }
    }

    pub(super) fn device_manager(&self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let header = |t: &'static str| div().pt(px(8.)).pb(px(4.)).px(px(6.)).text_size(px(12.)).font_weight(FontWeight::SEMIBOLD).text_color(p.muted).child(t);
        let devices = self.devices.iter().map(|d| {
            let on = d.state == "device";
            div()
                .flex()
                .flex_col()
                .px(px(8.))
                .py(px(5.))
                .rounded(px(7.))
                .child(div().flex().items_center().gap(px(6.)).child(icon("phone", 14., if on { p.ok } else { p.muted })).child(device_label(d, &self.avds)))
                .child(div().pl(px(20.)).text_size(px(11.)).text_color(p.muted).child(format!(
                    "{} · {}{}",
                    d.serial,
                    d.state,
                    d.abi.as_deref().map(|a| format!(" · {a}")).unwrap_or_default()
                )))
        });
        let avds = self.avds.iter().enumerate().map(|(ix, r)| {
            let a = &r.avd;
            let specs = avd_specs(a);
            let status = match (&r.serial, r.ours) {
                (Some(s), true) => format!("Running as {s}, started by Rusty Studio"),
                (Some(s), false) => format!("Running as {s}, started outside Rusty Studio"),
                (None, _) => "Stopped".into(),
            };
            let name = a.name.clone();
            let serial = r.serial.clone();
            let button = |id: &'static str, label: &'static str| {
                div().id((id, ix)).h(px(22.)).px(px(10.)).flex().items_center().rounded(px(6.)).bg(p.ctl).text_size(px(12.)).child(label)
            };
            div()
                .flex()
                .flex_col()
                .gap(px(2.))
                .px(px(8.))
                .py(px(5.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .child(icon("phone", 14., if r.serial.is_some() { p.ok } else { p.muted }))
                        .child(div().flex_1().truncate().child(a.display_name.clone().unwrap_or_else(|| a.name.replace('_', " "))))
                        .when(r.serial.is_none(), |d| {
                            d.child(button("boot", "Boot").on_click(cx.listener(move |w, _, _, _| w.services.boot_avd(name.clone()))))
                        })
                        .when_some(serial.filter(|_| r.ours), |d, s| {
                            d.child(button("stop-emu", "Stop").on_click(cx.listener(move |w, _, _, _| w.services.stop_emulator(s.clone()))))
                        }),
                )
                .children(specs.into_iter().filter(|l| !l.is_empty()).map(|l| div().pl(px(20.)).text_size(px(11.)).text_color(p.muted).truncate().child(l)))
                .child(div().pl(px(20.)).text_size(px(11.)).text_color(p.muted).child(status))
        });
        div()
            .id("device-manager")
            .flex_1()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .text_size(px(13.))
            .child(header("Connected"))
            .when(self.devices.is_empty(), |d| d.child(div().px(px(8.)).text_color(p.muted).child("No device connected")))
            .children(devices)
            .child(header("Virtual Devices"))
            .when(self.avds.is_empty(), |d| d.child(div().px(px(8.)).text_color(p.muted).child("No AVDs in ~/.android/avd")))
            .children(avds)
    }

    pub(super) fn running_devices(&self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(device) = self.device() else {
            return div().p(px(8.)).text_size(px(13.)).text_color(p.muted).child("No device connected").into_any_element();
        };
        let serial = device.serial.clone();
        let label = device_label(device, &self.avds);
        let bounds = self.screen_bounds.clone();
        let screen = self.screen.as_ref().map(|(image, w, h)| {
            let view_h = VIEW_W * *h as f32 / (*w).max(1) as f32;
            let dev = (*w, *h);
            let serial = serial.clone();
            div()
                .id("screen")
                .debug_selector(|| "screen-image".into())
                .relative()
                .flex_none() // never squeezed: taps map against this box's size
                .w(px(VIEW_W))
                .h(px(view_h))
                .rounded(px(12.))
                .overflow_hidden()
                .cursor_pointer()
                .child(img(ImageSource::Render(image.clone())).size_full())
                // Pinned to the box: an unplaced absolute child sits after the image, a screen lower.
                .child(canvas(move |b, _, _| bounds.set(b), |_, _, _, _| {}).absolute().inset_0())
                .on_mouse_down(MouseButton::Left, {
                    let serial = serial.clone();
                    cx.listener(move |w, e: &MouseDownEvent, _, _| {
                        let at = to_device(e.position, w.screen_bounds.get(), dev);
                        eprintln!("kiln-app: screen down at {:?} in {:?} → device {at:?}", e.position, w.screen_bounds.get());
                        if let Some((x, y)) = at {
                            w.services.pointer(serial.clone(), Pointer::Down, x, y);
                        }
                    })
                })
                .on_mouse_move({
                    let serial = serial.clone();
                    cx.listener(move |w, e: &MouseMoveEvent, _, _| {
                        if e.pressed_button == Some(MouseButton::Left)
                            && let Some((x, y)) = to_device(e.position, w.screen_bounds.get(), dev)
                        {
                            w.services.pointer(serial.clone(), Pointer::Move, x, y);
                        }
                    })
                })
                .on_mouse_up(MouseButton::Left, {
                    let serial = serial.clone();
                    cx.listener(move |w, e: &MouseUpEvent, _, _| {
                        let at = to_device(e.position, w.screen_bounds.get(), dev);
                        eprintln!("kiln-app: screen up at {:?} → device {at:?}", e.position);
                        if let Some((x, y)) = at {
                            w.services.pointer(serial.clone(), Pointer::Up, x, y);
                        }
                    })
                })
                .on_mouse_up_out(MouseButton::Left, cx.listener(move |w, e: &MouseUpEvent, _, _| {
                    let view = w.screen_bounds.get();
                    if let Some((x, y)) = to_device(clamp_into(e.position, view), view, dev) {
                        w.services.pointer(serial.clone(), Pointer::Up, x, y);
                    }
                }))
        });
        let fps = self.frames_seen.map(|(n, t)| format!("{:.1} fps", n.saturating_sub(1) as f64 / t.elapsed().as_secs_f64().max(0.001)));
        div()
            .flex_1()
            .flex()
            .flex_col()
            .items_center()
            .gap(px(8.))
            .text_size(px(12.))
            .child(
                div()
                    .flex()
                    .w_full()
                    .gap(px(8.))
                    .text_color(p.muted)
                    .child(div().flex_1().min_w(px(0.)).truncate().child(label))
                    .child(div().flex_none().children(fps)),
            )
            .child(match screen {
                Some(s) => s.into_any_element(),
                None => div().h(px(200.)).flex().items_center().text_color(p.muted).child("Waiting for the first frame…").into_any_element(),
            })
            .child(div().flex().gap(px(6.)).children(KEYS.iter().map(|&(label, key, code)| {
                let serial = serial.clone();
                pill(label, p).text_size(px(12.)).on_click(cx.listener(move |w, _, _, _| w.services.key(serial.clone(), key, code))).child(label)
            })))
            .child(
                pill("hub", p)
                    .text_size(px(12.))
                    .on_click(cx.listener(move |w, _, _, _| w.services.device_hub(serial.clone())))
                    .child("Open Device Hub (full speed)"),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{point, size};

    #[test]
    fn click_maps_to_device_pixels() {
        let view = Bounds { origin: point(px(100.), px(50.)), size: size(px(240.), px(520.)) };
        assert_eq!(to_device(point(px(100.), px(50.)), view, (1440, 3120)), Some((0, 0)));
        assert_eq!(to_device(point(px(220.), px(310.)), view, (1440, 3120)), Some((720, 1560)));
        assert_eq!(to_device(point(px(99.), px(60.)), view, (1440, 3120)), None);
        assert_eq!(to_device(point(px(340.), px(60.)), view, (1440, 3120)), None);
        // Released off the screen: the edge, never outside the device.
        assert_eq!(to_device(clamp_into(point(px(400.), px(10.)), view), view, (1440, 3120)), Some((1434, 0)));
        assert_eq!(to_device(clamp_into(point(px(150.), px(600.)), view), view, (1440, 3120)), Some((300, 3114)));
    }

    #[test]
    fn specs_keep_density_together() {
        let mut a = Avd {
            name: "x".into(),
            dir: Default::default(),
            display_name: None,
            abi: Some("arm64-v8a".into()),
            lcd: Some((1440, 3120, 560)),
            ram_mb: Some(2048),
            play_store: true,
            api: Some("35".into()),
        };
        assert_eq!(avd_specs(&a), ["API 35 · arm64-v8a · 1440×3120".to_string(), "560 dpi · 2048 MB RAM · Play Store".into()]);
        (a.lcd, a.ram_mb, a.play_store) = (None, None, false);
        assert_eq!(avd_specs(&a), ["API 35 · arm64-v8a".to_string(), String::new()]);
    }
}
