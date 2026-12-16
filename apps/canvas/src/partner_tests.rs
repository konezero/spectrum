//! The Desktop chat against `examples/fake_desktop_mcp.rs`, which `cargo test` builds.
//! No Desktop, Runtime or provider is involved.

use super::*;
use canvas_core::{Author, EventKind, Revision};

struct Fake {
    dir: std::path::PathBuf,
}

impl Fake {
    fn new(name: &str, flags: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("canvas-desktop-chat-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("flags"), flags).unwrap();
        Self { dir }
    }

    fn spec(&self) -> Spec {
        let name = format!("fake_desktop_mcp{}", std::env::consts::EXE_SUFFIX);
        // Cargo puts the test binary at different depths below target/<profile>, which
        // holds examples/.
        let program = std::env::current_exe()
            .unwrap()
            .ancestors()
            .map(|dir| dir.join("examples").join(&name))
            .find(|path| path.is_file())
            .expect(
                "build the fake first: cargo test (all targets) or \
                 cargo build --example fake_desktop_mcp",
            );
        Spec {
            program,
            args: vec![self.dir.to_str().unwrap().to_owned()],
        }
    }

    fn record(&self) -> std::path::PathBuf {
        self.dir.join("record").join("desktop-chat.json")
    }

    fn partner(&self) -> (Arc<Shared>, Arc<Partner>) {
        let shared = Shared::new();
        let timing = Timing {
            poll_first: Duration::from_millis(10),
            poll_max: Duration::from_millis(20),
            exit_wait: Duration::from_secs(10),
        };
        let partner = Partner::new(
            Arc::clone(&shared),
            self.spec(),
            timing,
            Some(self.record()),
        );
        (shared, partner)
    }

    fn calls(&self, tool: &str) -> Vec<Value> {
        std::fs::read_to_string(self.dir.join("calls.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
            .filter(|c| c["name"] == tool)
            .map(|c| c["arguments"].clone())
            .collect()
    }

    fn release(&self) {
        std::fs::write(self.dir.join("release"), "").unwrap();
    }
}

impl Drop for Fake {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn choice() -> Choice {
    Choice {
        pwd: "C:\\one".into(),
        project: "p1".into(),
        catalog_id: "cat".into(),
        model: "model-a".into(),
        effort: "high".into(),
        persona: Some(("per".into(), 2)),
    }
}

fn phase(partner: &Partner) -> String {
    partner.state_json()["chat"]["phase"]
        .as_str()
        .unwrap_or("none")
        .to_owned()
}

/// Connects and starts a session.
fn open(partner: &Arc<Partner>) {
    partner.connect(true);
    until("Desktop", || partner.state_json()["available"] == "ready");
    partner.start(choice()).unwrap();
    until("the session", || phase(partner) == "open");
}

fn messages(shared: &Shared) -> Vec<(Author, String)> {
    shared
        .workspace()
        .changes_since(Revision(0))
        .unwrap()
        .events
        .into_iter()
        .filter_map(|e| match e.kind {
            EventKind::Message { author, text, .. } => Some((author, text)),
            _ => None,
        })
        .collect()
}

fn replies(shared: &Shared) -> Vec<String> {
    messages(shared)
        .into_iter()
        .filter(|(a, _)| *a == Author::Assistant)
        .map(|(_, t)| t)
        .collect()
}

#[test]
fn a_session_is_picked_started_talked_to_and_closed() {
    let fake = Fake::new("ok", "");
    let (shared, partner) = fake.partner();
    partner.connect(true);
    until("Desktop", || partner.state_json()["available"] == "ready");
    partner.load_projects();
    until("the projects", || {
        partner.state_json()["projects"]["list"]
            .as_array()
            .is_some_and(|l| l.len() == 2)
    });
    partner.load_options("C:\\one".into());
    until("the choices", || {
        partner.state_json()["options"]["providers"][0]["catalog_id"] == "cat"
    });
    partner.start(choice()).unwrap();
    until("the session", || phase(&partner) == "open");
    let start = &fake.calls("universe_chat_start")[0];
    assert_eq!(
        start["provider_selection"],
        json!({"catalog_id": "cat", "model_ref": "model-a", "effort": "high"})
    );
    assert_eq!(
        start["persona"],
        json!({"persona_id": "per", "revision": 2})
    );
    assert!(
        std::fs::read_to_string(fake.record())
            .unwrap()
            .contains("s1")
    );

    let first = partner.person_typed("what is this?").unwrap();
    until("the reply", || replies(&shared).len() == 1);
    assert_eq!(replies(&shared), ["echo: what is this?"]);
    partner.person_typed("and this?").unwrap();
    until("the second reply", || replies(&shared).len() == 2);

    let sends = fake.calls("universe_chat_send");
    let text = sends[0]["text"].as_str().unwrap();
    assert!(text.starts_with(PREAMBLE), "{text}");
    assert!(
        text.ends_with(&format!(
            "[Canvas context: workspace revision {first}, frame none, generation none, \
             pointer none]"
        )),
        "{text}"
    );
    assert!(
        !sends[1]["text"].as_str().unwrap().contains(PREAMBLE),
        "the preamble goes once"
    );
    assert_ne!(sends[0]["request_id"], sends[1]["request_id"]);
    assert_eq!(shared.outbox_json(false)[0]["channel"], "desktop");

    partner.end();
    until("the close", || {
        partner.state_json()["notice"] == "The Desktop session is closed."
    });
    assert_eq!(phase(&partner), "none");
    assert!(!fake.record().exists());
    // With the session gone the chat is the ordinary one again.
    let after = partner.person_typed("to nobody in particular").unwrap();
    assert!(!shared.is_desktop_message(Revision(after)));
    assert!(shared.is_desktop_message(Revision(first)));
    assert_eq!(fake.calls("universe_chat_send").len(), 2);
}

#[test]
fn typed_secrets_are_masked_before_they_are_sent() {
    let fake = Fake::new("mask", "");
    let (shared, partner) = fake.partner();
    open(&partner);
    partner
        .person_typed("key sk-abcdefghijklmnopqrstuvwx here")
        .unwrap();
    until("the reply", || replies(&shared).len() == 1);
    let text = fake.calls("universe_chat_send")[0]["text"].to_string();
    assert!(text.contains("[masked:"), "{text}");
    assert!(!text.contains("abcdefghij"), "{text}");
    partner.shutdown();
}

#[test]
fn a_timed_out_send_is_recovered_by_reading_and_not_sent_again() {
    let fake = Fake::new("timeout", "timeout");
    let (shared, partner) = fake.partner();
    open(&partner);
    partner.person_typed("a long one").unwrap();
    until("the reply", || replies(&shared).len() == 1);
    assert_eq!(replies(&shared), ["echo: a long one"]);
    let sends = fake.calls("universe_chat_send");
    let reads = fake.calls("universe_chat_read");
    assert_eq!(sends.len(), 1);
    assert_eq!(reads.len(), 2, "one while it ran, one with the result");
    assert_eq!(reads[0]["input_request_id"], sends[0]["request_id"]);
    partner.shutdown();
}

#[test]
fn an_adapter_that_dies_in_a_send_is_replaced_and_the_result_read() {
    let fake = Fake::new("die", "die");
    let (shared, partner) = fake.partner();
    open(&partner);
    partner.person_typed("still there?").unwrap();
    until("the reply", || replies(&shared).len() == 1);
    assert_eq!(fake.calls("universe_chat_send").len(), 1);
    partner.shutdown();
}

#[test]
fn a_send_the_runtime_never_recorded_is_repeated_exactly() {
    let fake = Fake::new("never", "never_arrived");
    let (shared, partner) = fake.partner();
    open(&partner);
    partner.person_typed("once").unwrap();
    until("the reply", || replies(&shared).len() == 1);
    let sends = fake.calls("universe_chat_send");
    assert_eq!(sends.len(), 2);
    assert_eq!(sends[0], sends[1], "the same id and the same text");
    partner.shutdown();
}

#[test]
fn a_second_message_waits_for_the_first() {
    let fake = Fake::new("queue", "slow");
    let (shared, partner) = fake.partner();
    open(&partner);
    let first = partner.person_typed("first").unwrap();
    until("the send", || fake.calls("universe_chat_send").len() == 1);
    let second = partner.person_typed("second").unwrap();
    let chat = partner.state_json()["chat"].clone();
    assert_eq!(chat["answering"], first);
    assert_eq!(chat["queued"], json!([second]));
    assert_eq!(fake.calls("universe_chat_send").len(), 1);
    fake.release();
    until("both replies", || replies(&shared).len() == 2);
    assert_eq!(replies(&shared), ["echo: first", "echo: second"]);
    partner.shutdown();
}

#[test]
fn a_lost_session_ends_and_nothing_is_sent_again() {
    let fake = Fake::new("lost", "lost_session");
    let (shared, partner) = fake.partner();
    open(&partner);
    let first = partner.person_typed("hello?").unwrap();
    until("the end", || phase(&partner) == "ended");
    let later = partner.person_typed("anyone?").unwrap();
    let state = partner.state_json();
    assert_eq!(state["unsent"], json!([first, later]));
    assert!(
        state["chat"]["detail"]
            .as_str()
            .unwrap()
            .contains("CHAT_SESSION_NOT_CONNECTED")
    );
    // Still no other partner's message, until the person leaves the session.
    assert!(shared.is_desktop_message(Revision(later)));
    assert_eq!(fake.calls("universe_chat_send").len(), 1);
    assert!(replies(&shared).is_empty());
    partner.shutdown();
}

#[test]
fn an_unreachable_runtime_keeps_the_messages_for_retry() {
    let fake = Fake::new("down", "down");
    let (shared, partner) = fake.partner();
    open(&partner);
    partner.person_typed("first").unwrap();
    until("the failure", || phase(&partner) == "failed");
    partner.person_typed("second").unwrap();
    assert_eq!(fake.calls("universe_chat_send").len(), 1);
    partner.retry();
    until("both replies", || replies(&shared).len() == 2);
    assert_eq!(replies(&shared), ["echo: first", "echo: second"]);
    let sends = fake.calls("universe_chat_send");
    assert_eq!(sends.len(), 3);
    assert_eq!(sends[0], sends[1]);
    partner.shutdown();
}

#[test]
fn a_refused_send_and_a_failed_turn_are_reported() {
    for (flags, part, unsent) in [
        ("refused", "PROJECT_NOT_REGISTERED", 1),
        ("fail_turn", "did not answer", 0),
    ] {
        let fake = Fake::new(flags, flags);
        let (shared, partner) = fake.partner();
        open(&partner);
        partner.person_typed("x").unwrap();
        until("the report", || {
            partner.state_json()["chat"]["detail"]
                .as_str()
                .is_some_and(|d| d.contains(part))
        });
        assert_eq!(
            partner.state_json()["unsent"].as_array().unwrap().len(),
            unsent
        );
        assert_eq!(fake.calls("universe_chat_send").len(), 1);
        assert!(replies(&shared).is_empty());
        partner.shutdown();
    }
}

#[test]
fn an_unconfirmed_close_is_shown_and_kept_for_the_next_start() {
    let fake = Fake::new("close", "close_unconfirmed");
    let (_, partner) = fake.partner();
    open(&partner);
    partner.end();
    until("the close", || {
        partner.state_json()["notice"]
            .as_str()
            .is_some_and(|n| n.contains("not confirmed"))
    });
    assert_eq!(partner.state_json()["leftovers"][0]["session_id"], "s1");
    partner.shutdown();

    // The next run offers it, and drops the record once the close is confirmed.
    std::fs::write(fake.dir.join("flags"), "").unwrap();
    let (_, next) = fake.partner();
    assert_eq!(next.state_json()["leftovers"][0]["session_id"], "s1");
    next.connect(true);
    next.leftover("s1", true);
    until("the leftover close", || {
        next.state_json()["leftovers"] == json!([])
    });
    assert!(!fake.record().exists());
    next.shutdown();
}

#[test]
fn closing_canvas_closes_the_session() {
    let fake = Fake::new("exit", "slow");
    let (_, partner) = fake.partner();
    open(&partner);
    partner.person_typed("unanswered").unwrap();
    until("the send", || fake.calls("universe_chat_send").len() == 1);
    partner.shutdown();
    assert_eq!(fake.calls("universe_chat_close").len(), 1);
    assert!(!fake.record().exists());
    fake.release();
}

#[test]
fn ending_while_it_starts_closes_what_started() {
    let fake = Fake::new("early", "slow_start");
    let (_, partner) = fake.partner();
    partner.connect(true);
    until("Desktop", || partner.state_json()["available"] == "ready");
    partner.start(choice()).unwrap();
    until("the start", || fake.calls("universe_chat_start").len() == 1);
    partner.end();
    fake.release();
    until("the close", || fake.calls("universe_chat_close").len() == 1);
    until("the record", || !fake.record().exists());
    assert_eq!(phase(&partner), "none");
    partner.shutdown();
}

#[test]
fn an_unconfirmed_start_is_asked_again_only_by_another_click() {
    let fake = Fake::new("start", "start_unconfirmed");
    let (_, partner) = fake.partner();
    partner.connect(true);
    until("Desktop", || partner.state_json()["available"] == "ready");
    partner.start(choice()).unwrap();
    until("the report", || phase(&partner) == "ended");
    assert_eq!(fake.calls("universe_chat_start").len(), 1);
    partner.start(choice()).unwrap();
    until("the session", || phase(&partner) == "open");
    let starts = fake.calls("universe_chat_start");
    assert_eq!(starts[0]["request_id"], starts[1]["request_id"]);
    partner.shutdown();
}

#[test]
fn an_older_or_absent_desktop_offers_nothing() {
    let fake = Fake::new("old", "old");
    let (shared, partner) = fake.partner();
    partner.connect(true);
    until("the tool check", || {
        partner.state_json()["available"] == "too_old"
    });
    assert!(partner.start(choice()).is_err());

    let fake = Fake::new("absent", "");
    let (_, absent) = fake.partner();
    absent.connect(false);
    assert_eq!(absent.state_json()["available"], "absent");
    let revision = absent.person_typed("as before").unwrap();
    assert!(!shared.is_desktop_message(Revision(revision)));

    let missing = Spec {
        program: fake.dir.join("no-such-adapter"),
        args: Vec::new(),
    };
    let broken = Partner::new(Shared::new(), missing, Timing::default(), None);
    broken.connect(true);
    until("the failure", || {
        broken.state_json()["available"] == "unavailable"
    });
}

#[test]
fn a_project_without_providers_and_a_long_reply() {
    let fake = Fake::new("long", "no_providers long_reply");
    let (shared, partner) = fake.partner();
    open(&partner);
    partner.load_options("C:\\one".into());
    until("the answer", || {
        partner.state_json()["options"]["error"]
            .as_str()
            .is_some_and(|e| e.contains("no chat provider"))
    });
    partner.person_typed("go on").unwrap();
    until("the parts", || replies(&shared).len() == 2);
    assert_eq!(
        replies(&shared)
            .iter()
            .map(|r| r.chars().count())
            .sum::<usize>(),
        20_000
    );
    partner.shutdown();
}

fn asked(partner: &Partner) -> Value {
    partner.state_json()["chat"]["approval"].clone()
}

#[test]
fn a_running_turn_is_read_until_it_has_a_result() {
    let fake = Fake::new("running", "running codex");
    let (shared, partner) = fake.partner();
    open(&partner);
    partner.person_typed("take your time").unwrap();
    until("the reply", || replies(&shared).len() == 1);
    let chat = partner.state_json()["chat"].clone();
    assert_eq!(chat["detail"], Value::Null);
    assert_eq!(chat["approvals_unsupported"], true);
    assert_eq!(fake.calls("universe_chat_send").len(), 1);
    partner.shutdown();
}

#[test]
fn a_tool_request_is_shown_and_allowed_once() {
    let fake = Fake::new("allow", "approval respond_lost");
    let (shared, partner) = fake.partner();
    open(&partner);
    partner.person_typed("run the tests").unwrap();
    until("the request", || asked(&partner)["tool"] == "Bash");
    assert_eq!(asked(&partner)["input"]["command"], "cargo test");
    assert_eq!(asked(&partner)["cwd"], "C:\\one");
    assert!(partner.answer("another", true, None, false).is_err());
    assert!(partner.answer("ref-1", true, Some("also"), false).is_err());
    partner.answer("ref-1", true, None, false).unwrap();
    assert!(
        partner.answer("ref-1", false, None, false).is_err(),
        "answered once"
    );
    until("the reply", || replies(&shared).len() == 1);
    assert_eq!(replies(&shared), ["decided: ALLOW_ONCE"]);

    // The first try was lost, so the same decision was passed on again.
    let answers = fake.calls("universe_chat_approval_respond");
    assert_eq!(answers.len(), 2);
    assert_eq!(answers[0], answers[1]);
    assert_eq!(answers[0]["request_digest"], "digest-1");
    assert_eq!(
        answers[0]["input_request_id"],
        fake.calls("universe_chat_send")[0]["request_id"]
    );
    assert_eq!(asked(&partner), Value::Null);
    partner.shutdown();
}

#[test]
fn refusing_with_an_instruction_sends_it_next() {
    let fake = Fake::new("instead", "approval");
    let (shared, partner) = fake.partner();
    open(&partner);
    partner.person_typed("run the tests").unwrap();
    until("the request", || asked(&partner)["tool"] == "Bash");
    partner.person_typed("waiting behind").unwrap();
    partner
        .answer("ref-1", false, Some("only check the format"), false)
        .unwrap();
    until("all replies", || replies(&shared).len() == 3);
    assert_eq!(
        replies(&shared),
        [
            "decided: DENY",
            "echo: only check the format",
            "echo: waiting behind"
        ]
    );
    partner.shutdown();
}

#[test]
fn an_expired_request_is_not_shown_or_answered() {
    let fake = Fake::new("expired", "approval expired");
    let (_, partner) = fake.partner();
    open(&partner);
    partner.person_typed("run the tests").unwrap();
    until("two reads", || fake.calls("universe_chat_read").len() >= 2);
    assert_eq!(asked(&partner), Value::Null);
    assert!(partner.answer("ref-1", true, None, false).is_err());
    assert!(fake.calls("universe_chat_approval_respond").is_empty());
    partner.shutdown();
}

#[test]
fn an_older_claude_code_is_named_not_waited_on() {
    let fake = Fake::new("oldcli", "old_cli");
    let (_, partner) = fake.partner();
    open(&partner);
    partner.person_typed("hello").unwrap();
    until("the report", || phase(&partner) == "failed");
    assert!(
        partner.state_json()["chat"]["detail"]
            .as_str()
            .is_some_and(|d| d.contains("2.1.259"))
    );
    partner.shutdown();
}

#[test]
fn a_tool_allowed_for_the_session_is_not_asked_again() {
    let fake = Fake::new("always", "approval_every");
    let (shared, partner) = fake.partner();
    open(&partner);
    partner.person_typed("first").unwrap();
    until("the request", || asked(&partner)["tool"] == "Bash");
    let first = asked(&partner)["request_ref"].as_str().unwrap().to_owned();
    assert!(partner.answer(&first, false, None, true).is_err());
    partner.answer(&first, true, None, true).unwrap();
    until("the reply", || replies(&shared).len() == 1);

    partner.person_typed("second").unwrap();
    until("the second reply", || replies(&shared).len() == 2);
    let answers = fake.calls("universe_chat_approval_respond");
    assert_eq!(answers.len(), 2);
    assert_eq!(answers[1]["decision"], "ALLOW_ONCE");
    assert_ne!(answers[0]["request_id"], answers[1]["request_id"]);
    assert_eq!(
        partner.state_json()["chat"]["always_allowed"],
        json!(["Bash"])
    );

    partner.ask_again();
    partner.person_typed("third").unwrap();
    until("the card again", || asked(&partner)["tool"] == "Bash");
    assert_eq!(fake.calls("universe_chat_approval_respond").len(), 2);
    partner.shutdown();
}

#[test]
fn a_see_through_area_says_where_it_lies_on_the_screen() {
    let fake = Fake::new("over", "");
    let (shared, partner) = fake.partner();
    open(&partner);
    let mut over = crate::api::Over {
        screen: (219.0, 36.0),
        scale: 1.5,
        width: 800.0,
        height: 600.0,
    };
    shared.set_over_if_changed(Some(over));
    // The layer follows the window when that moves.
    over.screen = (100.0, 40.0);
    shared.set_over_if_changed(Some(over));
    assert_eq!(shared.board_json()["over_window"]["screen_x"], 100.0);
    partner.person_typed("here").unwrap();
    until("the reply", || replies(&shared).len() == 1);
    let text = fake.calls("universe_chat_send")[0]["text"].to_string();
    assert!(text.contains("is screen (100, 40)"), "{text}");
    partner.shutdown();
}
