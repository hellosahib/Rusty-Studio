//! Draggable splits between the navigator, the editor, the console and the right panel. Sizes
//! live in the session (src/session.rs); a double-click on a splitter resets its size.

use gpui::{Context, MouseButton, MouseDownEvent, MouseMoveEvent, Pixels, div, prelude::*, px};

use super::Workspace;
use crate::session::Split;

/// The splitter is the 10 px gap between two panels.
const GAP: f32 = 10.;

fn along(split: Split, p: gpui::Point<Pixels>) -> f32 {
    let v = if split == Split::Console { p.y } else { p.x };
    v / px(1.)
}

impl Workspace {
    pub(super) fn splitter(&self, split: Split, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        div()
            .id(match split {
                Split::Nav => "split-nav",
                Split::Console => "split-console",
                Split::Right => "split-right",
            })
            .flex_none()
            .map(|d| if split == Split::Console { d.h(px(GAP)).w_full().cursor_row_resize() } else { d.w(px(GAP)).h_full().cursor_col_resize() })
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |w, e: &MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    if e.click_count >= 2 {
                        w.drag = None;
                        w.layout.reset(split);
                    } else {
                        // From the size on screen, which a small window may have shrunk.
                        w.drag = Some((split, along(split, e.position), w.shown.get(split)));
                    }
                    cx.notify();
                }),
            )
    }

    /// Root mouse move: resize while a splitter is held. The navigator grows to the right, the
    /// console upwards and the right panel to the left.
    pub(super) fn drag_move(&mut self, e: &MouseMoveEvent, cx: &mut Context<Self>) {
        let Some((split, start, size)) = self.drag else { return };
        if e.pressed_button != Some(MouseButton::Left) {
            return self.drag_end(cx);
        }
        let delta = along(split, e.position) - start;
        self.layout.set(split, if split == Split::Nav { size + delta } else { size - delta });
        cx.notify();
    }

    pub(super) fn drag_end(&mut self, cx: &mut Context<Self>) {
        if self.drag.take().is_some() {
            self.save_session(cx);
            cx.notify();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::Mock;
    use crate::theme::{Palette, Theme};
    use crate::workspace::Auto;
    use gpui::{Modifiers, MouseUpEvent, point};

    /// Dragging the navigator's edge resizes it within its bounds; a double-click resets it.
    #[gpui::test]
    fn drag_and_reset_navigator(cx: &mut gpui::TestAppContext) {
        let dir = std::env::temp_dir().join(format!("kiln-app-split-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("settings.gradle.kts"), "rootProject.name = \"s\"\n").unwrap();
        cx.update(|cx| cx.set_global(Theme(Palette::light())));
        let (w, cx) = cx.add_window_view(|window, cx| Workspace::new(Some(dir.clone()), Auto::default(), Some(Mock::Ok), None, window, cx));
        cx.run_until_parked();
        let nav_w = |cx: &mut gpui::VisualTestContext| w.read_with(cx, |w, _| w.layout.nav_w);
        // The splitter sits right of the navigator: 10 px padding + 260 px.
        let at = point(px(10. + 260. + 5.), px(300.));
        let down = |cx: &mut gpui::VisualTestContext, click_count| {
            cx.simulate_event(MouseDownEvent { position: at, button: MouseButton::Left, click_count, modifiers: Modifiers::default(), first_mouse: false });
        };
        let move_to = |cx: &mut gpui::VisualTestContext, x: f32| {
            cx.simulate_event(MouseMoveEvent { position: point(px(x), px(300.)), pressed_button: Some(MouseButton::Left), modifiers: Modifiers::default() });
        };
        down(cx, 1);
        move_to(cx, 275. + 60.);
        assert_eq!(nav_w(cx), 320.);
        move_to(cx, 275. + 400.);
        assert_eq!(nav_w(cx), 480.);
        move_to(cx, 0.);
        assert_eq!(nav_w(cx), 180.);
        cx.simulate_event(MouseUpEvent { position: point(px(0.), px(300.)), button: MouseButton::Left, click_count: 1, modifiers: Modifiers::default() });
        assert!(w.read_with(cx, |w, _| w.drag.is_none()));
        // Moving without the button held changes nothing.
        cx.simulate_event(MouseMoveEvent { position: point(px(900.), px(300.)), pressed_button: None, modifiers: Modifiers::default() });
        assert_eq!(nav_w(cx), 180.);
        // The splitter is now at 10 + 180; a double-click there resets.
        let at = point(px(10. + 180. + 5.), px(300.));
        for click_count in [1, 2] {
            cx.simulate_event(MouseDownEvent { position: at, button: MouseButton::Left, click_count, modifiers: Modifiers::default(), first_mouse: false });
            cx.simulate_event(MouseUpEvent { position: at, button: MouseButton::Left, click_count, modifiers: Modifiers::default() });
        }
        assert_eq!(nav_w(cx), 260.);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
