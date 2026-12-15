//! The app's click-to-approve gate. A side-effecting call its opt-in flags don't cover is shown
//! to the user as a card; the call waits for the answer, at most [`Approver`]'s timeout, and is
//! refused with "not approved in Rusty Studio" on Deny, on a timeout, or when the card goes away.
//!
//! Who decides, per transport:
//! - headless `rusty mcp`: the `--allow-*` flags only; a refusal names the flag.
//! - the app's HTTP server: the app's flags, else the user's click.
//! - a call `rusty mcp` forwarded to the app: the client's flags first (a refusal there stays a
//!   refusal and nobody is asked), then the app's flags, else the user's click. So forwarding
//!   never relaxes a gate: it needs the client's flags AND (the app's flags OR a click).
//!
//! Nothing in a call's arguments or in device or project text ever approves it.

use std::collections::HashSet;
use std::sync::Mutex;
use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::time::{Duration, Instant};

use crate::tools::{Allow, Call, gate, plain, read_only};

/// The user's answer on the card.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Answer {
    Once,
    /// Allow this tool until the project closes (offered for device input only).
    Session,
    Deny,
}

/// One call waiting for the user.
#[derive(Clone, Debug, PartialEq)]
pub struct Ask {
    pub tool: String,
    /// [`Call::describe`]: what it does, in plain words.
    pub what: String,
    /// [`Call::device`]: the device it acts on (Some(None): the only online one).
    pub device: Option<Option<String>>,
    /// Kiln has never built the project, and a build runs its build scripts.
    pub first_build: bool,
    /// The client's own name (`clientInfo.name`), when known. Self-reported: display only.
    pub client: Option<String>,
    /// "Allow for this session" is offered.
    pub session_ok: bool,
    /// The call is refused at this instant if nobody answered.
    pub deadline: Instant,
}

/// Tools the user may allow for the rest of the session: input on a device the user can watch.
/// Arbitrary Gradle tasks, new projects and first builds need a click each time.
pub const SESSION_TOOLS: [&str; 3] = ["tap", "swipe", "type_text"];

pub struct Approver {
    /// Show the card; the answer comes back on the sender. Dropping it denies.
    show: Box<dyn Fn(Ask, Sender<Answer>) + Send + Sync>,
    timeout: Duration,
    session: Mutex<HashSet<String>>,
    /// clientInfo names seen by `initialize` over HTTP: one name is shown, several are not.
    http_clients: Mutex<HashSet<String>>,
}

/// What the gate decided, for the command log: None when the flags decided.
pub type Approval = Option<&'static str>;
/// The approval tag and the gate's verdict (Err: the refusal the model sees).
pub type Decision = (Approval, Result<(), String>);

impl Approver {
    pub const TIMEOUT: Duration = Duration::from_secs(60);

    pub fn new(timeout: Duration, show: impl Fn(Ask, Sender<Answer>) + Send + Sync + 'static) -> Self {
        Approver { show: Box::new(show), timeout, session: Mutex::default(), http_clients: Mutex::default() }
    }

    /// Ask the user about `call`, blocking until the answer or the timeout.
    pub fn decide(&self, tool: &str, call: &Call, first_build: bool, client: Option<String>) -> Decision {
        let session_ok = SESSION_TOOLS.contains(&tool);
        if session_ok && self.session.lock().unwrap_or_else(|e| e.into_inner()).contains(tool) {
            return (Some("session"), Ok(()));
        }
        let (tx, rx) = channel();
        let ask = Ask {
            tool: tool.into(),
            what: call.describe(),
            device: call.device().map(|d| d.map(str::to_string)),
            first_build,
            client: client.map(|c| plain(&c, 60)),
            session_ok,
            deadline: Instant::now() + self.timeout,
        };
        (self.show)(ask, tx);
        match rx.recv_timeout(self.timeout) {
            Ok(Answer::Once) => (Some("once"), Ok(())),
            Ok(Answer::Session) if session_ok => {
                self.session.lock().unwrap_or_else(|e| e.into_inner()).insert(tool.into());
                (Some("session"), Ok(()))
            }
            Ok(Answer::Session) => (Some("once"), Ok(())),
            Ok(Answer::Deny) | Err(RecvTimeoutError::Disconnected) => {
                (Some("denied"), Err(format!("{tool} was not approved in Rusty Studio: the user denied it.")))
            }
            Err(RecvTimeoutError::Timeout) => (
                Some("timeout"),
                Err(format!("{tool} was not approved in Rusty Studio: nobody answered within {} s.", self.timeout.as_secs())),
            ),
        }
    }

    /// An HTTP `initialize` named its client.
    pub fn saw_http_client(&self, name: &str) {
        self.http_clients.lock().unwrap_or_else(|e| e.into_inner()).insert(name.chars().take(60).collect());
    }

    /// The HTTP client's name, when exactly one has introduced itself (never a guess).
    pub fn http_client(&self) -> Option<String> {
        let seen = self.http_clients.lock().unwrap_or_else(|e| e.into_inner());
        if seen.len() == 1 { seen.iter().next().cloned() } else { None }
    }
}

/// Who decides a call, in order (see the module doc).
pub(crate) struct Policy<'a> {
    /// A forwarded call: the client's flags, which must allow it before anyone is asked.
    pub client_flags: Option<Allow>,
    pub allow: Allow,
    pub approver: Option<&'a Approver>,
    pub client: Option<String>,
}

impl Policy<'_> {
    pub fn flags(allow: Allow) -> Policy<'static> {
        Policy { client_flags: None, allow, approver: None, client: None }
    }

    pub fn check(&self, tool: &str, call: &Call, built: bool) -> Decision {
        if let Some(c) = self.client_flags
            && let Err(m) = gate(tool, c, built)
        {
            return (None, Err(m));
        }
        match (gate(tool, self.allow, built), self.approver) {
            (Ok(()), _) => (None, Ok(())),
            (Err(m), None) => (None, Err(m)),
            (Err(_), Some(a)) => a.decide(tool, call, !read_only(tool) && !built, self.client.clone()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::parse_call;
    use serde_json::{Map, Value, json};
    use std::sync::Arc;

    fn call(name: &str, args: Value) -> Call {
        parse_call(name, args.as_object().unwrap_or(&Map::new())).unwrap()
    }

    /// An approver whose "user" answers with `answer` (None: never answers), counting cards.
    fn user(answer: Option<Answer>, timeout_ms: u64) -> (Approver, Arc<Mutex<Vec<Ask>>>) {
        let asked = Arc::new(Mutex::new(Vec::new()));
        let a = asked.clone();
        let held = Mutex::new(Vec::new());
        let approver = Approver::new(Duration::from_millis(timeout_ms), move |ask, reply| {
            a.lock().unwrap().push(ask);
            match answer {
                Some(x) => _ = reply.send(x),
                None => held.lock().unwrap().push(reply), // the card stays up, unanswered
            }
        });
        (approver, asked)
    }

    const ALL: Allow = Allow { device_input: true, gradle_tasks: true, first_build: true, create_project: true };

    #[test]
    fn allow_once_and_deny() {
        let tap = call("tap", json!({"x": 720, "y": 1560, "serial": "emulator-5554"}));
        let (a, asked) = user(Some(Answer::Once), 1000);
        let p = Policy { approver: Some(&a), client: Some("claude-code".into()), ..Policy::flags(Allow::default()) };
        assert_eq!(p.check("tap", &tap, true), (Some("once"), Ok(())));
        assert_eq!(p.check("tap", &tap, true), (Some("once"), Ok(())), "once is once: asked again");
        let ask = asked.lock().unwrap()[0].clone();
        assert_eq!((ask.what.as_str(), ask.device), ("tap at 720, 1560", Some(Some("emulator-5554".into()))));
        assert_eq!((ask.client.as_deref(), ask.first_build, ask.session_ok), (Some("claude-code"), false, true));
        assert_eq!(asked.lock().unwrap().len(), 2);

        let (a, _) = user(Some(Answer::Deny), 1000);
        let p = Policy { approver: Some(&a), ..Policy::flags(Allow::default()) };
        let (log, r) = p.check("run_gradle_task", &call("run_gradle_task", json!({"task": ":app:clean"})), true);
        assert_eq!(log, Some("denied"));
        assert!(r.unwrap_err().contains("not approved in Rusty Studio"));
    }

    #[test]
    fn timeout_and_a_vanished_card_refuse() {
        let (a, asked) = user(None, 50);
        let p = Policy { approver: Some(&a), ..Policy::flags(Allow::default()) };
        let t = Instant::now();
        let (log, r) = p.check("create_project", &call("create_project", json!({"template": "none", "name": "A", "min_sdk": 24, "dir": "/nonexistent/kiln-a"})), true);
        assert!(t.elapsed() >= Duration::from_millis(50));
        assert_eq!(log, Some("timeout"));
        assert!(r.unwrap_err().contains("not approved in Rusty Studio: nobody answered within"));
        assert!(asked.lock().unwrap()[0].what.starts_with("create a none project \u{201c}A\u{201d}"));
        // The UI dropped the reply (project closed, app quitting): denied at once.
        let gone = Approver::new(Duration::from_secs(60), |_, reply| drop(reply));
        let p = Policy { approver: Some(&gone), ..Policy::flags(Allow::default()) };
        assert_eq!(p.check("tap", &call("tap", json!({"x": 1, "y": 2})), true).0, Some("denied"));
    }

    #[test]
    fn session_allow_is_per_tool_and_device_input_only() {
        let (a, asked) = user(Some(Answer::Session), 1000);
        let p = Policy { approver: Some(&a), ..Policy::flags(Allow::default()) };
        let tap = call("tap", json!({"x": 1, "y": 2}));
        assert_eq!(p.check("tap", &tap, true), (Some("session"), Ok(())));
        assert_eq!(p.check("tap", &tap, true), (Some("session"), Ok(())));
        assert_eq!(asked.lock().unwrap().len(), 1, "remembered: not asked again");
        assert_eq!(p.check("swipe", &call("swipe", json!({"x1": 1, "y1": 2, "x2": 3, "y2": 4})), true).0, Some("session"));
        assert_eq!(asked.lock().unwrap().len(), 2, "another tool asks");
        // Not offered for Gradle tasks: a Session answer counts once.
        let task = call("run_gradle_task", json!({"task": "clean"}));
        assert_eq!(p.check("run_gradle_task", &task, true).0, Some("once"));
        assert_eq!(p.check("run_gradle_task", &task, true).0, Some("once"));
        assert_eq!(asked.lock().unwrap().len(), 4);
        assert!(!asked.lock().unwrap()[2].session_ok);
    }

    #[test]
    fn flags_decide_first_and_read_only_never_asks() {
        let (a, asked) = user(Some(Answer::Deny), 1000);
        let p = Policy { approver: Some(&a), ..Policy::flags(ALL) };
        assert_eq!(p.check("tap", &call("tap", json!({"x": 1, "y": 2})), false), (None, Ok(())));
        let p = Policy { approver: Some(&a), ..Policy::flags(Allow::default()) };
        assert_eq!(p.check("screenshot", &call("screenshot", json!({})), false), (None, Ok(())));
        assert!(asked.lock().unwrap().is_empty());
        // Never built: a build asks, and the card says why.
        assert_eq!(p.check("build", &call("build", json!({"module": ":app"})), false).0, Some("denied"));
        let ask = asked.lock().unwrap()[0].clone();
        assert!(ask.first_build && ask.what == "build an APK of :app", "{ask:?}");
        // Headless: no approver, the refusal names the flag.
        let (log, r) = Policy::flags(Allow::default()).check("tap", &call("tap", json!({"x": 1, "y": 2})), true);
        assert_eq!(log, None);
        assert!(r.unwrap_err().contains("--allow-device-input"));
    }

    #[test]
    fn forwarded_needs_the_client_flags_and_then_the_app() {
        let tap = call("tap", json!({"x": 1, "y": 2}));
        let (a, asked) = user(Some(Answer::Once), 1000);
        // The client's flags refuse: refused naming the flag, nobody is asked.
        let p = Policy { client_flags: Some(Allow::default()), approver: Some(&a), ..Policy::flags(Allow::default()) };
        let (log, r) = p.check("tap", &tap, true);
        assert_eq!(log, None);
        assert!(r.unwrap_err().contains("--allow-device-input"));
        assert!(asked.lock().unwrap().is_empty());
        // The client allows: the app's flags don't, so the user is asked.
        let p = Policy { client_flags: Some(ALL), approver: Some(&a), ..Policy::flags(Allow::default()) };
        assert_eq!(p.check("tap", &tap, true), (Some("once"), Ok(())));
        assert_eq!(asked.lock().unwrap().len(), 1);
        // Both flag sets allow: no card.
        let p = Policy { client_flags: Some(ALL), approver: Some(&a), ..Policy::flags(ALL) };
        assert_eq!(p.check("tap", &tap, true), (None, Ok(())));
        // The client allows, the user denies: refused.
        let (d, _) = user(Some(Answer::Deny), 1000);
        let p = Policy { client_flags: Some(ALL), approver: Some(&d), ..Policy::flags(Allow::default()) };
        assert!(p.check("tap", &tap, true).1.unwrap_err().contains("not approved in Rusty Studio"));
    }

    #[test]
    fn descriptions_are_plain_and_escaped() {
        assert_eq!(call("run_gradle_task", json!({"task": ":app:clean"})).describe(), "run Gradle task :app:clean");
        assert_eq!(call("swipe", json!({"x1": 1, "y1": 2, "x2": 3, "y2": 4})).describe(), "swipe from 1, 2 to 3, 4 over 300 ms");
        let t = call("type_text", json!({"text": "ok\n\u{202e}evil"})).describe();
        assert_eq!(t, "type \u{201c}ok\\u{a}\\u{202e}evil\u{201d}");
        let long = call("type_text", json!({"text": "x".repeat(500)})).describe();
        assert!(long.chars().count() < 210 && long.contains('\u{2026}'));
        assert_eq!(call("install_and_run", json!({"variant": "freeDebug"})).describe(), "build, install and launch the app module (freeDebug)");
        assert_eq!(call("tap", json!({"x": 1, "y": 2})).device(), Some(None));
    }

    #[test]
    fn http_client_name_only_when_unambiguous() {
        let (a, _) = user(None, 10);
        assert_eq!(a.http_client(), None);
        a.saw_http_client("claude-code");
        a.saw_http_client("claude-code");
        assert_eq!(a.http_client().as_deref(), Some("claude-code"));
        a.saw_http_client("other");
        assert_eq!(a.http_client(), None);
    }
}
