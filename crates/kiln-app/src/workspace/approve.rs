//! The MCP approval card: a call an agent made that Kiln's flags don't cover waits here for the
//! user (kiln-mcp's `Approver`, which refuses it after 60 s). Non-modal, top right. Deny has the
//! focus, so Return and Escape both deny; allowing takes a click or Tab first, and neither counts
//! in the card's first second, so keys typed for the editor can't approve.

use std::collections::VecDeque;
use std::sync::mpsc::Sender;
use std::time::Instant;

use gpui::{Context, FocusHandle, Focusable, FontWeight, Window, actions, div, prelude::*, px};
use kiln_mcp::{Answer, Ask};

use super::Workspace;
use crate::icons::icon;
use crate::theme::{MONO_FONT, Palette};

actions!(approval, [DenyCall, PressChoice, NextChoice, PrevChoice]);

pub fn bindings() -> Vec<gpui::KeyBinding> {
    let c = Some("ApprovalCard");
    vec![
        gpui::KeyBinding::new("escape", DenyCall, c),
        gpui::KeyBinding::new("enter", PressChoice, c),
        gpui::KeyBinding::new("space", PressChoice, c),
        gpui::KeyBinding::new("tab", NextChoice, c),
        gpui::KeyBinding::new("shift-tab", PrevChoice, c),
    ]
}

/// Cards waiting, oldest first; only the first shows.
pub(super) struct Approvals {
    queue: VecDeque<(Ask, Sender<Answer>)>,
    /// The focused button: 0 Deny, 1 Allow Once, 2 Allow for This Session.
    choice: usize,
    focus: FocusHandle,
    /// When the card on top appeared: allowing, by key or click, waits out [`GRACE`].
    shown: Instant,
}

/// The card takes the keyboard from whatever had it; this long, only denying counts.
const GRACE: std::time::Duration = std::time::Duration::from_secs(1);

const CHOICES: [Answer; 3] = [Answer::Deny, Answer::Once, Answer::Session];

impl Approvals {
    pub fn new(focus: FocusHandle) -> Self {
        Approvals { queue: VecDeque::new(), choice: 0, focus, shown: Instant::now() }
    }
}

impl Workspace {
    pub(super) fn on_approve(&mut self, ask: Ask, reply: Sender<Answer>, window: &mut Window, cx: &mut Context<Self>) {
        eprintln!("kiln-app: MCP asks to {} ({})", ask.what, ask.tool);
        self.approvals.queue.push_back((ask, reply));
        if self.approvals.queue.len() == 1 {
            self.approvals.choice = 0;
            self.approvals.shown = Instant::now();
            window.focus(&self.approvals.focus, cx);
        }
        cx.notify();
    }

    /// Answer the card on top. Allowing a tool for the session answers its other cards too.
    pub(super) fn answer_approval(&mut self, answer: Answer, window: &mut Window, cx: &mut Context<Self>) {
        if answer != Answer::Deny && self.approvals.shown.elapsed() < GRACE {
            return;
        }
        let Some((ask, reply)) = self.approvals.queue.pop_front() else { return };
        eprintln!("kiln-app: MCP {} {}", ask.tool, match answer {
            Answer::Once => "allowed once",
            Answer::Session => "allowed for this session",
            Answer::Deny => "denied",
        });
        let _ = reply.send(answer);
        if answer == Answer::Session {
            let (same, rest) = std::mem::take(&mut self.approvals.queue).into_iter().partition(|(a, _)| a.tool == ask.tool);
            self.approvals.queue = rest;
            for (_, r) in Vec::from_iter(same) {
                let _ = r.send(Answer::Session);
            }
        }
        self.after_card(window, cx);
    }

    /// Cards whose call was already refused (60 s): gone without an answer.
    pub(super) fn expire_approvals(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let now = Instant::now();
        let before = self.approvals.queue.len();
        self.approvals.queue.retain(|(a, _)| a.deadline > now);
        if self.approvals.queue.len() != before {
            eprintln!("kiln-app: MCP approval timed out");
            self.after_card(window, cx);
        }
    }

    /// The next card gets Deny's focus; with none left the keyboard goes back to the editor.
    fn after_card(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.approvals.choice = 0;
        if self.approvals.queue.is_empty() {
            match &self.editor {
                Some(ed) => window.focus(&ed.focus_handle(cx), cx),
                None => window.focus(&self.focus, cx),
            }
        } else {
            self.approvals.shown = Instant::now();
            window.focus(&self.approvals.focus, cx);
        }
        cx.notify();
    }

    pub(super) fn approvals_empty(&self) -> bool {
        self.approvals.queue.is_empty()
    }

    /// Dropping the replies refuses every waiting call (the project closed).
    pub(super) fn drop_approvals(&mut self) {
        self.approvals.queue.clear();
    }

    fn choices(&self) -> usize {
        if self.approvals.queue.front().is_some_and(|(a, _)| a.session_ok) { 3 } else { 2 }
    }

    fn move_choice(&mut self, step: usize, cx: &mut Context<Self>) {
        if self.approvals.shown.elapsed() < GRACE {
            return;
        }
        let n = self.choices();
        self.approvals.choice = (self.approvals.choice + step) % n;
        cx.notify();
    }

    /// "tap at 720, 1560 on Pixel 9 (emulator-5554)".
    fn approval_text(&self, ask: &Ask) -> String {
        let on = match &ask.device {
            None => String::new(),
            Some(None) => " on the only connected device".into(),
            Some(Some(s)) => match self.devices.iter().find(|d| d.serial == *s).and_then(|d| d.model.as_deref()) {
                Some(m) => format!(" on {m} ({s})"),
                None => format!(" on {s}"),
            },
        };
        format!("{}{on}", ask.what)
    }

    pub(super) fn approval_card(&self, p: &Palette, cx: &mut Context<Self>) -> Option<impl IntoElement + use<>> {
        let (ask, _) = self.approvals.queue.front()?;
        let who = match &ask.client {
            Some(c) => format!("Asked by the MCP client \u{201c}{c}\u{201d}."),
            None => "Asked by an MCP client.".into(),
        };
        let waiting = self.approvals.queue.len() - 1;
        let choice = self.approvals.choice;
        let button = |ix: usize, id: &'static str, label: &'static str| {
            div()
                .id(id)
                .debug_selector(move || id.into())
                .h(px(26.))
                .px(px(12.))
                .flex()
                .flex_none()
                .items_center()
                .rounded(px(7.))
                .text_size(px(12.))
                .font_weight(FontWeight::SEMIBOLD)
                .bg(p.ctl)
                .border_2()
                .border_color(if ix == choice { p.accent } else { gpui::transparent_black() })
                .child(label)
                .on_click(cx.listener(move |w, _, window, cx| w.answer_approval(CHOICES[ix], window, cx)))
        };
        Some(
            div()
                .id("approval-card")
                .debug_selector(|| "approval-card".into())
                .track_focus(&self.approvals.focus)
                .key_context("ApprovalCard")
                .on_action(cx.listener(|w, _: &DenyCall, window, cx| w.answer_approval(Answer::Deny, window, cx)))
                .on_action(cx.listener(|w, _: &PressChoice, window, cx| w.answer_approval(CHOICES[w.approvals.choice], window, cx)))
                .on_action(cx.listener(|w, _: &NextChoice, _, cx| w.move_choice(1, cx)))
                .on_action(cx.listener(|w, _: &PrevChoice, _, cx| {
                    let n = w.choices();
                    w.move_choice(n - 1, cx)
                }))
                .absolute()
                .top(px(64.))
                .right(px(16.))
                .w(px(400.))
                .p(px(14.))
                .flex()
                .flex_col()
                .gap(px(8.))
                .bg(p.glass)
                .border_1()
                .border_color(p.hair)
                .rounded(px(12.))
                .shadow(p.shadow())
                .occlude()
                .text_size(px(13.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .child(icon("warn", 15., p.git))
                        .child(div().font_weight(FontWeight::SEMIBOLD).child(format!("Allow {}?", ask.tool))),
                )
                .child(div().font_family(MONO_FONT).text_size(px(12.)).child(self.approval_text(ask)))
                .when(ask.first_build, |d| {
                    d.child(div().text_color(p.muted).child("Rusty Studio has never built this project: this runs the project's own build scripts."))
                })
                .child(div().text_color(p.muted).child(who))
                .child(div().text_color(p.muted).text_size(px(12.)).child(if waiting > 0 {
                    format!("Refused if not answered within 60 s. {waiting} more waiting.")
                } else {
                    "Refused if not answered within 60 s.".into()
                }))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .pt(px(4.))
                        .when(ask.session_ok, |d| d.child(button(2, "approval-session", "Allow for This Session")))
                        .child(div().flex_1())
                        .child(button(0, "approval-deny", "Deny"))
                        .child(button(1, "approval-once", "Allow Once")),
                ),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::Mock;
    use crate::theme::{Palette, Theme};
    use crate::workspace::Auto;
    use std::sync::mpsc::{Receiver, channel};
    use std::time::Duration;

    fn ask(tool: &str, deadline: Duration) -> Ask {
        Ask {
            tool: tool.into(),
            what: "tap at 720, 1560".into(),
            device: Some(Some("emulator-5554".into())),
            first_build: false,
            client: Some("claude-code".into()),
            session_ok: tool == "tap",
            deadline: Instant::now() + deadline,
        }
    }

    /// The card's keys: Return and Escape deny (Deny has the focus), Tab moves to Allow Once and
    /// then Allow for This Session, and a session answer clears that tool's other cards.
    #[gpui::test]
    fn card_keys(cx: &mut gpui::TestAppContext) {
        let root = std::env::temp_dir().join(format!("kiln-app-approve-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("settings.gradle.kts"), "rootProject.name = \"r\"\n").unwrap();
        cx.update(|cx| {
            cx.set_global(Theme(Palette::light()));
            cx.bind_keys(crate::editor::bindings());
            cx.bind_keys(bindings());
        });
        let (w, vcx) = cx.add_window_view(|window, cx| Workspace::new(Some(root.clone()), Auto::default(), Some(Mock::Ok), None, window, cx));
        vcx.run_until_parked();
        fn show(w: &gpui::Entity<Workspace>, vcx: &mut gpui::VisualTestContext, tool: &str, deadline: Duration) -> Receiver<Answer> {
            let (tx, rx) = channel();
            w.update_in(vcx, |w, window, cx| w.on_approve(ask(tool, deadline), tx, window, cx));
            vcx.run_until_parked();
            rx
        }
        // As if the card has been up for a while.
        let settle = |w: &gpui::Entity<Workspace>, vcx: &mut gpui::VisualTestContext| w.update(vcx, |w, _| w.approvals.shown -= GRACE);
        let long = Duration::from_secs(60);

        let rx = show(&w, vcx, "tap", long);
        assert!(vcx.debug_bounds("approval-card").is_some(), "the card shows");
        assert_eq!(w.read_with(vcx, |w, _| w.approval_text(&w.approvals.queue[0].0)), "tap at 720, 1560 on emulator-5554");
        vcx.simulate_keystrokes("enter");
        assert_eq!(rx.try_recv(), Ok(Answer::Deny), "Return on the default focus denies");
        assert!(vcx.debug_bounds("approval-card").is_none());

        let rx = show(&w, vcx, "tap", long);
        vcx.simulate_keystrokes("escape");
        assert_eq!(rx.try_recv(), Ok(Answer::Deny));

        // Typed the moment it appears (keys meant for the editor): Tab is ignored, Return denies.
        let rx = show(&w, vcx, "run_gradle_task", long);
        vcx.simulate_keystrokes("tab enter");
        assert_eq!(rx.try_recv(), Ok(Answer::Deny));

        let rx = show(&w, vcx, "run_gradle_task", long);
        settle(&w, vcx);
        vcx.simulate_keystrokes("tab enter");
        assert_eq!(rx.try_recv(), Ok(Answer::Once));
        // No session choice for Gradle tasks: Tab twice wraps back to Deny.
        let rx = show(&w, vcx, "run_gradle_task", long);
        settle(&w, vcx);
        vcx.simulate_keystrokes("tab tab enter");
        assert_eq!(rx.try_recv(), Ok(Answer::Deny));

        // Two taps and a task wait; the session answer covers both taps, the task still waits.
        let (a, b, c) = (show(&w, vcx, "tap", long), show(&w, vcx, "run_gradle_task", long), show(&w, vcx, "tap", long));
        settle(&w, vcx);
        vcx.simulate_keystrokes("shift-tab enter");
        assert_eq!((a.try_recv(), c.try_recv()), (Ok(Answer::Session), Ok(Answer::Session)));
        assert!(b.try_recv().is_err());
        assert_eq!(w.read_with(vcx, |w, _| w.approvals.queue.len()), 1);
        // The next card has its own second: an instant click on Allow Once does nothing.
        let once = vcx.debug_bounds("approval-once").unwrap();
        vcx.simulate_click(once.center(), gpui::Modifiers::default());
        assert!(b.try_recv().is_err());
        settle(&w, vcx);
        vcx.simulate_click(once.center(), gpui::Modifiers::default());
        assert_eq!(b.try_recv(), Ok(Answer::Once));

        // A card past its deadline goes; the call was refused on the server side already.
        let rx = show(&w, vcx, "tap", Duration::ZERO);
        w.update_in(vcx, |w, window, cx| w.expire_approvals(window, cx));
        vcx.run_until_parked();
        assert!(vcx.debug_bounds("approval-card").is_none());
        assert!(matches!(rx.try_recv(), Err(std::sync::mpsc::TryRecvError::Disconnected)));
        let _ = std::fs::remove_dir_all(&root);
    }
}
