//! Input to the designated window: who may act, and the actions. See
//! docs/phase4-input-design.md.
//!
//! - **Leases.** A harness (local API, `canvas lease`) can ask for one. The person grants
//!   it in the canvas window within `REQUEST_TTL_NS` of the request (after that it is
//!   gone), unless the app was started with `--input always`; with
//!   `--input never` nothing is granted. The person can also let the model act, from the
//!   canvas window, and can end any lease there.
//! - **Checks.** Done by `spectrum_runtime::InputControl`: the lease, the surface and its
//!   generation, the person moving the pointer or typing, bounds, and focus for keys.
//! - **Taking back.** The person's pointer and keyboard are watched while a lease is
//!   held. Once they take control back, `--input always` grants nothing by itself until
//!   they allow a harness request.
//! - **Scope.** Only a designated window takes input; with the whole screen observed, or
//!   nothing, every action is refused.
//! - Typed text goes to the window and nowhere else: not to the state, the event log or
//!   any receipt.

use serde_json::{Value, json};
use spectrum_contracts::{
    DeliveryStatus, ErrorKind, FrameId, Generation, InputAction, MonotonicNanos, Receipt, Sent,
    SpectrumError, SurfaceId,
};
use spectrum_runtime::{
    DeliveryError, InputControl, InputSink, LeaseInfo, MAX_LEASE_NS, Target as InputTarget,
};

use crate::observe::Target;

/// Who grants leases (`--input`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputPolicy {
    /// The person allows each lease in the canvas window (the default).
    Ask,
    Always,
    Never,
}

impl InputPolicy {
    pub fn parse(s: &str) -> Result<Self, String> {
        match s {
            "ask" => Ok(Self::Ask),
            "always" => Ok(Self::Always),
            "never" => Ok(Self::Never),
            other => Err(format!(
                "unknown --input value: {other} (use ask, always or never)"
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::Always => "always",
            Self::Never => "never",
        }
    }
}

/// How long a request waits for the person. Shorter than `canvas lease` waits, so that
/// nothing is granted to a harness that has stopped waiting.
pub const REQUEST_TTL_NS: u64 = 60 * 1_000_000_000;

/// A harness's request for a lease, waiting for the person.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LeaseRequest {
    pub id: u64,
    pub seconds: u64,
    /// Who asked: "harness" (local API) or "model".
    pub by: &'static str,
    pub refused: bool,
    pub expires_at: MonotonicNanos,
}

/// How long after an action its answer is followed. The history keeps 10 s of frames'
/// summaries, so this leaves room to ask and to finish.
const FOLLOWED_MS: u64 = 8_000;
/// Actions whose answers are kept: as many as the receipts.
const ANSWERS_KEPT: usize = 64;

/// What the whole window did after an action, as it was last worked out.
struct Followed {
    action: u64,
    surface: SurfaceId,
    before: FrameId,
    from: MonotonicNanos,
    capture_drops: Option<spectrum_horizon::CaptureDrops>,
    record: Option<Value>,
    /// Settled, or followed for as long as it is.
    done: bool,
}

pub struct Control {
    pub policy: InputPolicy,
    input: InputControl,
    sink: Option<(u64, Box<dyn InputSink + Send>)>,
    request: Option<LeaseRequest>,
    next_request: u64,
    /// Who holds the lease: "harness" or "model".
    holder: Option<&'static str>,
    /// The person took control back and has not allowed a harness request since.
    taken_back: bool,
    followed: std::collections::VecDeque<Followed>,
}

fn refused(kind: ErrorKind, detail: impl Into<String>) -> SpectrumError {
    SpectrumError::new(kind, detail)
}

/// The designated window as an input target, or why there is none.
pub fn window_of(target: Option<&Target>) -> Result<u64, SpectrumError> {
    match target {
        Some(Target::Window { id, .. }) => Ok(*id),
        Some(Target::Screen) => Err(refused(
            ErrorKind::Unsupported,
            "input goes only to a designated window, not the whole screen",
        )),
        None => Err(refused(ErrorKind::Unsupported, "no window is designated")),
    }
}

#[cfg(windows)]
fn new_sink(window: u64) -> Result<Box<dyn InputSink + Send>, SpectrumError> {
    Ok(Box::new(
        spectrum_horizon::input::windows::WindowsInput::new(window as isize),
    ))
}

#[cfg(target_os = "linux")]
fn new_sink(window: u64) -> Result<Box<dyn InputSink + Send>, SpectrumError> {
    let id = u32::try_from(window)
        .map_err(|_| refused(ErrorKind::InvalidArgument, "not an X11 window id"))?;
    Ok(Box::new(spectrum_horizon::input::x11::X11Input::connect(
        None, id,
    )?))
}

#[cfg(not(any(windows, target_os = "linux")))]
fn new_sink(_window: u64) -> Result<Box<dyn InputSink + Send>, SpectrumError> {
    Err(refused(
        ErrorKind::Unsupported,
        "no input backend on this platform",
    ))
}

impl Control {
    #[cfg(test)]
    pub(crate) fn set_test_sink(&mut self, window: u64, sink: Box<dyn InputSink + Send>) {
        self.sink = Some((window, sink));
    }
    pub fn new(policy: InputPolicy) -> Self {
        Self {
            policy,
            input: InputControl::new(),
            sink: None,
            followed: std::collections::VecDeque::new(),
            request: None,
            next_request: 0,
            holder: None,
            taken_back: false,
        }
    }

    /// Makes the sink for `window` when the designated window changed (which ends any
    /// lease on the old one).
    fn ensure_sink(&mut self, window: u64) -> Result<(), SpectrumError> {
        if self.sink.as_ref().is_none_or(|(w, _)| *w != window) {
            self.input.end();
            self.holder = None;
            self.sink = None;
            self.sink = Some((window, new_sink(window)?));
        }
        Ok(())
    }

    /// Grants a lease now: the person's decision (or `--input always`).
    pub fn grant(
        &mut self,
        window: u64,
        target: InputTarget,
        seconds: u64,
        by: &'static str,
        now: MonotonicNanos,
    ) -> Result<LeaseInfo, SpectrumError> {
        let duration = seconds.saturating_mul(1_000_000_000).min(MAX_LEASE_NS);
        self.ensure_sink(window)?;
        let (_, sink) = self.sink.as_mut().expect("made above");
        let lease = self.input.grant(sink.as_mut(), target, duration, now)?;
        self.holder = Some(by);
        self.request = None;
        Ok(lease)
    }

    /// A harness or the model asks for a lease. Granted at once with `--input always`
    /// unless the person has taken control back, refused with `never`; otherwise it
    /// waits for the person (`Ok(None)`).
    pub fn ask(
        &mut self,
        window: u64,
        target: InputTarget,
        seconds: u64,
        by: &'static str,
        now: MonotonicNanos,
    ) -> Result<Option<LeaseInfo>, SpectrumError> {
        // A new grant starts from where the cursor is now: first see what the person did
        // under the current lease.
        self.watch(now);
        match self.policy {
            InputPolicy::Never => Err(refused(
                ErrorKind::PermissionDenied,
                "input is turned off (--input never)",
            )),
            InputPolicy::Always if !self.taken_back => {
                self.grant(window, target, seconds, by, now).map(Some)
            }
            InputPolicy::Always | InputPolicy::Ask => {
                self.next_request += 1;
                self.request = Some(LeaseRequest {
                    id: self.next_request,
                    seconds,
                    by,
                    refused: false,
                    expires_at: MonotonicNanos(now.0.saturating_add(REQUEST_TTL_NS)),
                });
                Ok(None)
            }
        }
    }

    /// The person answers a pending request.
    pub fn answer(
        &mut self,
        id: u64,
        allow: bool,
        window: Result<u64, SpectrumError>,
        target: Option<InputTarget>,
        now: MonotonicNanos,
    ) -> Result<(), SpectrumError> {
        let waiting = |r: &LeaseRequest| r.id == id && !r.refused && now < r.expires_at;
        let Some(request) = self.request.filter(waiting) else {
            return Err(refused(ErrorKind::StaleReference, "no such lease request"));
        };
        if !allow {
            self.request = Some(LeaseRequest {
                refused: true,
                ..request
            });
            return Ok(());
        }
        let target =
            target.ok_or_else(|| refused(ErrorKind::Busy, "the window has no frame yet"))?;
        self.grant(window?, target, request.seconds, request.by, now)?;
        if request.by == "harness" {
            self.taken_back = false;
        }
        Ok(())
    }

    /// The holder ends its own lease.
    pub fn release(&mut self, by: &'static str, now: MonotonicNanos) {
        // Releasing does not hide what the person did before it.
        self.watch(now);
        if self.holder(now) == Some(by) {
            self.input.end();
            self.holder = None;
        }
    }

    /// The person takes control back in the canvas window.
    pub fn take_back(&mut self) {
        self.input.take_back();
        self.person_has_control();
    }

    /// Notices the person using the mouse or keyboard while a lease is held, which ends
    /// it. True when it just did.
    pub fn watch(&mut self, now: MonotonicNanos) -> bool {
        let Some((_, sink)) = self.sink.as_mut() else {
            return false;
        };
        let stepped_in = self.input.check_person(sink.as_mut(), now);
        if self.input.monitor_failed() {
            self.holder = None;
        }
        if stepped_in {
            self.person_has_control();
        }
        stepped_in
    }

    fn person_has_control(&mut self) {
        self.holder = None;
        self.taken_back = true;
    }

    pub fn lease(&self, now: MonotonicNanos) -> Option<LeaseInfo> {
        self.input.lease(now)
    }

    pub fn holder(&self, now: MonotonicNanos) -> Option<&'static str> {
        self.lease(now).and(self.holder)
    }

    /// Sends one action under the current lease.
    pub fn act(
        &mut self,
        window: u64,
        target: InputTarget,
        generation: Option<Generation>,
        action: &InputAction,
        frame_before: Option<FrameId>,
        now: MonotonicNanos,
    ) -> Receipt {
        let generation = generation.unwrap_or(target.generation);
        match self.ensure_sink(window) {
            Ok(()) => {
                let (_, sink) = self.sink.as_mut().expect("made above");
                let receipt =
                    self.input
                        .act(sink.as_mut(), target, generation, action, frame_before, now);
                if let DeliveryStatus::Refused { kind, .. } | DeliveryStatus::Partial { kind, .. } =
                    &receipt.delivery
                    && *kind == ErrorKind::CancelledByPerson
                {
                    self.person_has_control();
                }
                receipt
            }
            // No backend for the window: refused like any other action, with a receipt.
            Err(e) => {
                let mut c = InputControl::new();
                let mut none = NoSink(e);
                c.act(&mut none, target, generation, action, frame_before, now)
            }
        }
    }

    pub fn note_frame(&mut self, frame: FrameId) {
        self.input.note_frame(frame);
    }

    pub fn note_sent(&mut self, action: u64, sent: Sent) {
        self.input
            .note_sent(spectrum_contracts::ActionId(action), sent);
    }

    /// Starts following how the window answers an action sent from `from` (the
    /// capture's time), when `before` was the newest frame.
    pub fn follow(
        &mut self,
        action: u64,
        surface: SurfaceId,
        before: Option<FrameId>,
        from: MonotonicNanos,
        capture_drops: Option<spectrum_horizon::CaptureDrops>,
    ) {
        let Some(before) = before else { return };
        self.followed.push_back(Followed {
            action,
            surface,
            before,
            from,
            capture_drops,
            record: None,
            done: false,
        });
        while self.followed.len() > ANSWERS_KEPT {
            self.followed.pop_front();
        }
    }

    /// The actions whose answers are still followed.
    pub fn following(
        &self,
    ) -> Vec<(
        u64,
        SurfaceId,
        FrameId,
        MonotonicNanos,
        Option<spectrum_horizon::CaptureDrops>,
    )> {
        self.followed
            .iter()
            .filter(|f| !f.done)
            .map(|f| (f.action, f.surface, f.before, f.from, f.capture_drops))
            .collect()
    }

    /// Takes in what the observer says the window did after `action` (the answer of
    /// `Observer::response` for the whole surface). When the history can no longer say,
    /// what was kept is final.
    pub fn record(&mut self, action: u64, answer: Result<Value, SpectrumError>) {
        let Some(f) = self.followed.iter_mut().find(|f| f.action == action) else {
            return;
        };
        match answer {
            Ok(v) => {
                let mut record = serde_json::Map::new();
                for key in [
                    "changed",
                    "first_change_ms",
                    "last_change_ms",
                    "frames",
                    "area",
                    "settled",
                    "moving_before",
                    "resized",
                    "since_sent_ms",
                    "since_last_poll_nanos",
                    "capture",
                    "visibility",
                ] {
                    record.insert(key.to_owned(), v[key].clone());
                }
                f.done =
                    v["settled"] == true || v["since_sent_ms"].as_u64().unwrap_or(0) >= FOLLOWED_MS;
                f.record = Some(Value::Object(record));
            }
            Err(e) => {
                if e.kind() == ErrorKind::Busy {
                    f.record = None;
                }
                f.done = true;
            }
        }
    }

    pub fn response_drops(&self, action: u64) -> Option<Option<spectrum_horizon::CaptureDrops>> {
        self.followed
            .iter()
            .find(|f| f.action == action)
            .map(|f| f.capture_drops)
    }

    /// What was recorded of the window's answer to `action`, with whether it is final.
    pub fn recorded(&self, action: u64) -> Option<Value> {
        let f = self.followed.iter().find(|f| f.action == action)?;
        let mut record = f.record.clone()?;
        record["final"] = Value::Bool(f.done);
        Some(record)
    }

    pub fn receipt(&self, action: u64) -> Option<Receipt> {
        self.input
            .receipt_of(spectrum_contracts::ActionId(action))
            .cloned()
    }

    pub fn state_json(&self, now: MonotonicNanos) -> Value {
        json!({
            "policy": self.policy.as_str(),
            "taken_back": self.taken_back,
            "input_monitor_failed": self.input.monitor_failed(),
            "lease": self.lease(now).map(|l| json!({
                "id": l.id,
                "holder": self.holder,
                "expires_in_ms": (l.expires_at.0.saturating_sub(now.0)) / 1_000_000,
            })),
            "request": self.request.filter(|r| now < r.expires_at).map(|r| json!({
                "id": r.id, "seconds": r.seconds, "by": r.by, "refused": r.refused,
            })),
        })
    }
}

/// Stands in when no backend could be made: every action is refused with that reason.
struct NoSink(SpectrumError);

impl InputSink for NoSink {
    fn origin(&mut self) -> Result<(i32, i32), SpectrumError> {
        Err(self.0.clone())
    }
    fn cursor(&mut self) -> Result<(i32, i32), SpectrumError> {
        Err(self.0.clone())
    }
    fn is_foreground(&mut self) -> Result<bool, SpectrumError> {
        Err(self.0.clone())
    }
    fn person_input_since_last_check(&mut self) -> bool {
        false
    }
    fn is_at(&mut self, _: i32, _: i32) -> Result<bool, SpectrumError> {
        Err(self.0.clone())
    }
    fn deliver(&mut self, _: &spectrum_runtime::ScreenAction) -> Result<(), DeliveryError> {
        Err(self.0.clone().into())
    }
}

pub use spectrum_observe::input::{action_from, receipt_json};

#[cfg(test)]
mod tests {
    use super::*;
    use spectrum_contracts::{ActionId, Button, Key, SurfaceId};
    use std::sync::{Arc, Mutex};

    #[test]
    fn actions_are_read_from_json_and_bad_ones_refused() {
        let click = action_from(
            "click",
            &json!({"x": 3, "y": 4, "button": "right", "count": 2}),
        );
        assert_eq!(
            click.unwrap(),
            InputAction::Click {
                x: 3.0,
                y: 4.0,
                button: Button::Right,
                count: 2
            }
        );
        assert_eq!(
            action_from("key", &json!({"key": "PageDown"})).unwrap(),
            InputAction::Key {
                key: Key::parse("PageDown").unwrap()
            }
        );
        assert_eq!(
            action_from("scroll", &json!({"x": 1, "y": 2, "dy": 500})).unwrap(),
            InputAction::Scroll {
                x: 1.0,
                y: 2.0,
                dx: 0,
                dy: 100
            }
        );
        for (kind, args) in [
            ("click", json!({"x": 1})),
            ("click", json!({"x": 1, "y": 2, "button": "fourth"})),
            ("type", json!({})),
            ("key", json!({"key": "f13"})),
            ("drag", json!({"x": 1, "y": 2})),
            ("hover", json!({"x": 1})),
            ("wiggle", json!({})),
        ] {
            assert!(action_from(kind, &args).is_err(), "{kind} {args}");
        }
    }

    #[test]
    fn the_answer_to_an_action_is_followed_until_it_settles() {
        let mut c = Control::new(InputPolicy::Never);
        let answer = |settled: bool, since: u64| {
            json!({"changed": true, "first_change_ms": 30, "last_change_ms": 700, "frames": 12,
                   "area": null, "settled": settled, "moving_before": false, "resized": false,
                   "since_sent_ms": since, "since_last_poll_nanos": 456, "capture":"alive", "visibility":"visible", "frame": 99, "kind": "left out"})
        };
        // Without a frame before it there is nothing to count from.
        c.follow(1, SurfaceId(7), None, MonotonicNanos(5), None);
        assert!(c.following().is_empty());
        c.follow(2, SurfaceId(7), Some(FrameId(3)), MonotonicNanos(5), None);
        assert_eq!(
            c.following(),
            [(2, SurfaceId(7), FrameId(3), MonotonicNanos(5), None)]
        );
        assert_eq!(c.recorded(2), None);
        // Still changing: kept, not final, and only the fields that stay true.
        c.record(2, Ok(answer(false, 900)));
        let now = c.recorded(2).unwrap();
        assert_eq!(
            (&now["final"], &now["last_change_ms"]),
            (&json!(false), &json!(700))
        );
        assert!(now.get("kind").is_none() && now.get("frame").is_none());
        assert_eq!(now["since_last_poll_nanos"], 456);
        assert_eq!(now["capture"], "alive");
        assert_eq!(now["visibility"], "visible");
        assert_eq!(c.following().len(), 1);
        // Settled: final, and no longer followed.
        c.record(2, Ok(answer(true, 1500)));
        assert_eq!(c.recorded(2).unwrap()["final"], true);
        assert!(c.following().is_empty());
        // Never settling is given up on after a while.
        c.follow(3, SurfaceId(7), Some(FrameId(4)), MonotonicNanos(6), None);
        c.record(3, Ok(answer(false, FOLLOWED_MS)));
        assert_eq!(c.recorded(3).unwrap()["final"], true);
        // Nothing answered in all that time: recorded as that, and final.
        c.follow(5, SurfaceId(7), Some(FrameId(6)), MonotonicNanos(8), None);
        c.record(
            5,
            Ok(
                json!({"changed": false, "first_change_ms": null, "last_change_ms": null,
                      "frames": 0, "area": null, "settled": false, "moving_before": false,
                      "resized": false, "since_sent_ms": FOLLOWED_MS}),
            ),
        );
        let silent = c.recorded(5).unwrap();
        assert_eq!(
            (&silent["changed"], &silent["final"]),
            (&json!(false), &json!(true))
        );
        // The history can no longer say: what there is stays.
        c.follow(4, SurfaceId(7), Some(FrameId(5)), MonotonicNanos(7), None);
        c.record(4, Ok(answer(false, 100)));
        c.record(4, Err(SpectrumError::new(ErrorKind::ExpiredFrame, "gone")));
        let kept = c.recorded(4).unwrap();
        assert_eq!(
            (&kept["final"], &kept["since_sent_ms"]),
            (&json!(true), &json!(100))
        );
        c.follow(6, SurfaceId(7), Some(FrameId(5)), MonotonicNanos(7), None);
        c.record(6, Ok(answer(false, 100)));
        c.record(
            6,
            Err(SpectrumError::new(ErrorKind::Busy, "capture lost frames")),
        );
        assert!(c.recorded(6).is_none());
        // The oldest are let go.
        for n in 10..10 + ANSWERS_KEPT as u64 {
            c.follow(n, SurfaceId(7), Some(FrameId(1)), MonotonicNanos(1), None);
        }
        assert!(c.recorded(2).is_none() && c.followed.len() == ANSWERS_KEPT);
    }

    #[test]
    fn a_receipt_never_carries_typed_text() {
        let r = Receipt {
            action: ActionId(3),
            kind: "type",
            target: None,
            to: None,
            text_len: Some(7),
            surface: SurfaceId(1),
            generation: Generation(1),
            delivery: DeliveryStatus::Refused {
                kind: ErrorKind::NotFocused,
                detail: "click it first".into(),
            },
            frame_before: Some(FrameId(9)),
            frame_after: None,
            sent: None,
        };
        let v = receipt_json(&r);
        assert_eq!(v["text_chars"], 7);
        assert_eq!(v["delivery"], "refused");
        assert_eq!(v["error"]["kind"], "not_focused");
        assert!(v.get("text").is_none());
    }

    #[test]
    fn a_request_the_person_did_not_answer_in_time_is_gone() {
        let t = InputTarget {
            surface: SurfaceId(1),
            generation: Generation(1),
            width: 10,
            height: 10,
        };
        let mut c = Control::new(InputPolicy::Ask);
        c.ask(42, t, 60, "harness", MonotonicNanos(5)).unwrap();
        let late = MonotonicNanos(5 + REQUEST_TTL_NS);
        assert_eq!(c.state_json(MonotonicNanos(late.0 - 1))["request"]["id"], 1);
        assert!(c.state_json(late)["request"].is_null());
        // Allowing it now grants nothing.
        assert_eq!(
            c.answer(1, true, Ok(42), Some(t), late).unwrap_err().kind(),
            ErrorKind::StaleReference
        );
        assert!(c.lease(late).is_none());
    }

    /// A window whose pointer the test moves as the person would.
    #[derive(Clone, Default)]
    struct Pointer(Arc<Mutex<(i32, i32)>>);

    impl Pointer {
        fn person_moves(&self) {
            self.0.lock().unwrap().0 += 40;
        }
    }

    impl InputSink for Pointer {
        fn origin(&mut self) -> Result<(i32, i32), SpectrumError> {
            Ok((0, 0))
        }
        fn cursor(&mut self) -> Result<(i32, i32), SpectrumError> {
            Ok(*self.0.lock().unwrap())
        }
        fn is_foreground(&mut self) -> Result<bool, SpectrumError> {
            Ok(true)
        }
        fn person_input_since_last_check(&mut self) -> bool {
            false
        }
        fn is_at(&mut self, _: i32, _: i32) -> Result<bool, SpectrumError> {
            Ok(true)
        }
        fn deliver(&mut self, a: &spectrum_runtime::ScreenAction) -> Result<(), DeliveryError> {
            // A real click moves the pointer to its point.
            if let spectrum_runtime::ScreenAction::Click { x, y, .. } = a {
                *self.0.lock().unwrap() = (*x, *y);
            }
            Ok(())
        }
    }

    #[test]
    fn monitor_failure_is_visible_and_not_person_takeback() {
        use std::sync::atomic::{AtomicBool, Ordering};
        struct Monitor(Arc<AtomicBool>);
        impl InputSink for Monitor {
            fn origin(&mut self) -> Result<(i32, i32), SpectrumError> {
                Ok((0, 0))
            }
            fn cursor(&mut self) -> Result<(i32, i32), SpectrumError> {
                Ok((0, 0))
            }
            fn is_foreground(&mut self) -> Result<bool, SpectrumError> {
                Ok(true)
            }
            fn person_input_since_last_check(&mut self) -> bool {
                false
            }
            fn observe_person_input(&mut self) -> Result<bool, SpectrumError> {
                if self.0.load(Ordering::Acquire) {
                    Err(SpectrumError::new(
                        ErrorKind::InputMonitorUnavailable,
                        "monitor unavailable",
                    ))
                } else {
                    Ok(false)
                }
            }
            fn is_at(&mut self, _: i32, _: i32) -> Result<bool, SpectrumError> {
                Ok(true)
            }
            fn deliver(&mut self, _: &spectrum_runtime::ScreenAction) -> Result<(), DeliveryError> {
                Ok(())
            }
        }
        let target = InputTarget {
            surface: SurfaceId(1),
            generation: Generation(1),
            width: 100,
            height: 100,
        };
        let now = MonotonicNanos(1);
        let failed = Arc::new(AtomicBool::new(false));
        let mut control = Control::new(InputPolicy::Always);
        control.sink = Some((42, Box::new(Monitor(Arc::clone(&failed)))));
        assert!(
            control
                .ask(42, target, 60, "harness", now)
                .unwrap()
                .is_some()
        );
        failed.store(true, Ordering::Release);
        assert!(!control.watch(now));
        let state = control.state_json(now);
        assert_eq!(state["input_monitor_failed"], true);
        assert_eq!(state["taken_back"], false);
        assert!(state["lease"].is_null());
        failed.store(false, Ordering::Release);
        assert_eq!(
            control
                .ask(42, target, 60, "harness", now)
                .unwrap_err()
                .kind(),
            ErrorKind::InputMonitorUnavailable
        );
    }

    #[test]
    fn after_the_person_takes_control_back_always_waits_for_them() {
        let t = InputTarget {
            surface: SurfaceId(1),
            generation: Generation(1),
            width: 100,
            height: 100,
        };
        let now = MonotonicNanos(1);
        let person = Pointer::default();
        let mut c = Control::new(InputPolicy::Always);
        c.sink = Some((42, Box::new(person.clone())));
        let ask = |c: &mut Control| c.ask(42, t, 60, "harness", now).unwrap().is_some();
        let allow = |c: &mut Control| {
            let id = c.state_json(now)["request"]["id"].as_u64().unwrap();
            c.answer(id, true, Ok(42), Some(t), now).unwrap();
        };
        let click = action_from("click", &json!({"x": 1, "y": 1})).unwrap();

        // What the person does while no lease is held is their own business.
        assert!(ask(&mut c));
        c.release("harness", now);
        person.person_moves();
        assert!(ask(&mut c));

        // Asking again does not hide the movement, with no action in between.
        person.person_moves();
        assert!(!ask(&mut c));
        assert!(c.lease(now).is_none());
        assert_eq!(c.state_json(now)["taken_back"], true);
        let receipt = c.act(42, t, None, &click, None, now);
        assert_eq!(
            receipt_json(&receipt)["error"]["kind"],
            "cancelled_by_person"
        );

        // Allowing a request gives the standing grant back.
        allow(&mut c);
        assert_eq!(c.state_json(now)["taken_back"], false);
        c.release("harness", now);
        assert!(ask(&mut c));

        // Nor does releasing hide it.
        person.person_moves();
        c.release("harness", now);
        assert!(!ask(&mut c));

        // The button, and an action that finds the person, do the same.
        allow(&mut c);
        c.take_back();
        assert!(!ask(&mut c));
        allow(&mut c);
        person.person_moves();
        let receipt = c.act(42, t, None, &click, None, now);
        assert_eq!(receipt_json(&receipt)["delivery"], "refused");
        assert!(!ask(&mut c));

        // Letting the model act is not allowing the harness.
        c.grant(42, t, 60, "model", now).unwrap();
        c.release("model", now);
        assert!(!ask(&mut c));

        // Watching notices it at once.
        allow(&mut c);
        assert!(!c.watch(now));
        person.person_moves();
        assert!(c.watch(now));
        assert!(c.lease(now).is_none() && c.holder(now).is_none());
    }

    #[test]
    fn only_a_designated_window_takes_input() {
        assert_eq!(window_of(None).unwrap_err().kind(), ErrorKind::Unsupported);
        assert_eq!(
            window_of(Some(&Target::Screen)).unwrap_err().kind(),
            ErrorKind::Unsupported
        );
        let w = Target::Window {
            id: 42,
            title: "t".into(),
            process: "p".into(),
            pid: None,
        };
        assert_eq!(window_of(Some(&w)).unwrap(), 42);
        let mut c = Control::new(InputPolicy::Never);
        let t = InputTarget {
            surface: SurfaceId(1),
            generation: Generation(1),
            width: 10,
            height: 10,
        };
        assert_eq!(
            c.ask(42, t, 60, "harness", MonotonicNanos(0))
                .unwrap_err()
                .kind(),
            ErrorKind::PermissionDenied
        );
        let mut c = Control::new(InputPolicy::Ask);
        assert_eq!(
            c.ask(42, t, 60, "harness", MonotonicNanos(0)).unwrap(),
            None
        );
        assert_eq!(c.state_json(MonotonicNanos(0))["request"]["by"], "harness");
    }
}
