//! Cancellable waits for observed responses. An input receipt does not prove causation.
use serde_json::{Value, json};
use spectrum_contracts::{FrameId, Generation, Image, MonotonicNanos, Rect, SurfaceId, Visibility};
use spectrum_horizon::targets::{self, WindowInfo};
use spectrum_runtime::{CaptureState, Session};
use std::collections::HashMap;
use std::io::Write;
use std::sync::{
    Arc, Mutex, MutexGuard, TryLockError,
    atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering},
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

#[derive(Clone)]
pub struct Track {
    pub action: u64,
    /// The original sanitized receipt; input text itself is never retained.
    pub receipt: Value,
    pub surface: SurfaceId,
    pub before: FrameId,
    pub sent: MonotonicNanos,
    /// Source-clock sample taken after `InputWorker::act` returned. It is not the
    /// exact OS delivery-end time and can be delayed while acquiring the session.
    pub input_return_sample: Option<MonotonicNanos>,
    pub capture_drops: Option<spectrum_horizon::CaptureDrops>,
}

/// The span before an input whose repeatedly changed tiles are excluded from the
/// whole-surface answer's `outside_prior_activity`. 2 s holds at least two ticks of a
/// seconds clock and several toggles of a caret blinking at Windows' default 530 ms.
/// A hypothesis, not a measured threshold.
pub const PRIOR_ACTIVITY_LOOKBACK_MS: u64 = 2_000;

pub fn observe(
    session: &mut Session,
    track: &Track,
    region: Option<Rect>,
    quiet: u64,
) -> Result<Value, String> {
    if session.surface().map_err(|e| e.to_string())?.id != track.surface {
        return Err("stale_reference: action was sent to a different surface".into());
    }
    let (response, now) = session
        .response_to(track.before, track.sent, region, quiet * 1_000_000)
        .map_err(|e| e.to_string())?;
    let current_drops = session.capture_drops();
    if stability_has_loss(
        response.skipped_frame_ids,
        track.capture_drops,
        current_drops,
    ) {
        return Err(format!(
            "busy: capture lost frames after input ({}); inspect the current state before taking further action",
            loss_summary(
                response.skipped_frame_ids,
                track.capture_drops,
                current_drops
            )
        ));
    }
    let freshness = session.freshness();
    let after = |at: MonotonicNanos| at.0.saturating_sub(track.sent.0) / 1_000_000;
    let motion = response.motion;
    let source = |value| match value {
        spectrum_contracts::TimeSource::Capture => "capture",
        spectrum_contracts::TimeSource::Receive => "receive",
    };
    let post_dispatch_observation = track.input_return_sample.map(|sample| {
        match session.response_to(track.before, sample, region, quiet * 1_000_000) {
            Ok((post_response, _)) => {
                let current_drops = session.capture_drops();
                if stability_has_loss(
                    post_response.skipped_frame_ids,
                    track.capture_drops,
                    current_drops,
                ) {
                    json!({
                        "status":"unavailable",
                        "sample_at_ns":sample.0,
                        "error":"busy",
                        "loss":loss_summary(post_response.skipped_frame_ids, track.capture_drops, current_drops)
                    })
                } else {
                    let post_motion = post_response.motion;
                    json!({
                        "status":"observed",
                        "sample_at_ns":sample.0,
                        "newest_frame":post_response.newest.0,
                        "changed_at_or_after_sample":post_motion.is_some(),
                        "first_change_at_or_after_sample_ms":post_motion.map(|m| m.started_at.0.saturating_sub(sample.0)/1_000_000),
                        "first_change_frame":post_motion.map(|m|m.first_frame.0),
                        "first_change_timestamp_ns":post_motion.map(|m|m.started_at.0),
                        "first_change_time_source":post_motion.map(|m|source(m.started_time_source)),
                        "comparison_frame":post_motion.and_then(|m|m.comparison_frame.map(|(frame,_,_)|frame.0)),
                        "comparison_timestamp_ns":post_motion.and_then(|m|m.comparison_frame.map(|(_,time,_)|time.0)),
                        "comparison_time_source":post_motion.and_then(|m|m.comparison_frame.map(|(_,_,origin)|source(origin))),
                        "changed_within_gap_before_sample":post_response.moving_before,
                        "resized":post_response.resized
                    })
                }
            }
            Err(error) => json!({
                "status":"unavailable",
                "sample_at_ns":sample.0,
                "error":error.kind().as_str()
            }),
        }
    });
    let live = matches!(freshness.capture, CaptureState::Alive)
        && freshness.surface == Visibility::Visible;
    let quiet_after = |m: &spectrum_runtime::Motion| {
        quiet_through_poll(now.0, m.ended_at.0, freshness.since_last_poll_nanos)
            .is_some_and(|observed| observed > quiet * 1_000_000)
    };
    let settled = live && motion.as_ref().is_some_and(quiet_after);
    // Without a caller's region, also answer outside the tiles that kept changing
    // just before the input (a clock, a caret, a video), which otherwise keep the
    // whole surface from ever being quiet. Kept separate and labelled; it never
    // changes the whole-surface fields above.
    let outside_prior_activity = if region.is_none() {
        session
            .response_outside_prior_activity(
                track.before,
                track.sent,
                quiet * 1_000_000,
                PRIOR_ACTIVITY_LOOKBACK_MS * 1_000_000,
            )
            .map_err(|e| e.to_string())?
            .map(|scoped| {
                let m = scoped.motion;
                let rect = |r: Rect| json!({"x":r.x,"y":r.y,"width":r.width,"height":r.height});
                json!({
                    "lookback_ms":scoped.lookback_ns / 1_000_000,
                    "lookback_complete":scoped.lookback_complete,
                    "lookback_frames":scoped.lookback_frames,
                    "min_changed_frames":spectrum_runtime::PRIOR_ACTIVITY_MIN_FRAMES,
                    "excluded_tiles":scoped.excluded_tiles,
                    "excluded_area":scoped.excluded_area.map(rect),
                    "changed":m.is_some(),
                    "first_change_ms":m.map(|m|after(m.started_at)),
                    "last_change_ms":m.map(|m|after(m.ended_at)),
                    "first_change_frame":m.map(|m|m.first_frame.0),
                    "frames":m.map_or(0,|m|m.frames),
                    "area":m.map(|m|rect(m.area)),
                    "settled":live && m.as_ref().is_some_and(quiet_after),
                })
            })
    } else {
        None
    };
    let outcome = response_outcome(motion.is_some(), settled, outside_prior_activity.as_ref());
    let foreground_changed = track.receipt["foreground_changed"].clone();
    let foreground_note = foreground_note(&foreground_changed, region.is_some(), outcome);
    Ok(
        json!({"outcome":outcome,"foreground_changed":foreground_changed,"foreground":track.receipt["foreground"].clone(),"foreground_note":foreground_note,"outside_prior_activity":outside_prior_activity,"action":track.action,"input_dispatch_started_at_ns":track.sent.0,"post_dispatch_observation":post_dispatch_observation,"changed":motion.is_some(),"first_change_ms":motion.map(|m|after(m.started_at)),"last_change_ms":motion.map(|m|after(m.ended_at)),"first_change_frame":motion.map(|m|m.first_frame.0),"first_change_timestamp_ns":motion.map(|m|m.started_at.0),"first_change_time_source":motion.map(|m|source(m.started_time_source)),"comparison_frame":motion.and_then(|m|m.comparison_frame.map(|(frame,_,_)|frame.0)),"comparison_timestamp_ns":motion.and_then(|m|m.comparison_frame.map(|(_,time,_)|time.0)),"comparison_time_source":motion.and_then(|m|m.comparison_frame.map(|(_,_,origin)|source(origin))),"settled":settled,"frames":motion.map_or(0,|m|m.frames),"area":motion.map(|m|json!({"x":m.area.x,"y":m.area.y,"width":m.area.width,"height":m.area.height})),"moving_before":response.moving_before,"quiet_ms":quiet,"since_sent_ms":after(now),"frame":response.newest.0,"resized":response.resized,"capture":format!("{:?}",freshness.capture).to_lowercase(),"visibility":format!("{:?}",freshness.surface).to_lowercase()}),
    )
}

/// Combines the retained receipt with a fresh observation over the current bounded
/// frame history. The two parts stay separate because observation can expire after
/// the receipt has been retained, and correlation does not establish causation.
pub fn trace_record(track: &Track, observation: Result<Value, String>) -> Value {
    let observation = match observation {
        Ok(response) => json!({"status":"available","response":response}),
        Err(error) => {
            let (kind, message) = match error.split_once(": ") {
                Some((kind, message))
                    if matches!(
                        kind,
                        "unsupported"
                            | "permission_denied"
                            | "stale_reference"
                            | "expired_frame"
                            | "quota_exceeded"
                            | "busy"
                            | "invalid_argument"
                            | "not_focused"
                            | "input_state_unknown"
                            | "input_monitor_unavailable"
                            | "cancelled_by_person"
                            | "cancelled"
                    ) =>
                {
                    (kind, message)
                }
                _ => ("unknown", error.as_str()),
            };
            json!({"status":"unavailable","error":{"kind":kind,"message":message}})
        }
    };

    json!({
        "action": track.action,
        "receipt": track.receipt.clone(),
        "baseline_frame": track.before.0,
        "input_dispatch_started_at_ns": track.sent.0,
        "input_return_sample_ns": track.input_return_sample.map(|sample| sample.0),
        "observation": observation,
        "retention": {
            "action_record": "up to 64 most recent sent actions in the current target session",
            "frame_history": "current bounded history, evaluated when trace is requested"
        }
    })
}

#[cfg(test)]
mod trace_tests {
    use super::*;

    fn track() -> Track {
        Track {
            action: 9,
            receipt: json!({"action":9,"delivery":"sent","text_chars":4}),
            surface: SurfaceId(2),
            before: FrameId(11),
            sent: MonotonicNanos(120),
            input_return_sample: Some(MonotonicNanos(130)),
            capture_drops: None,
        }
    }

    #[test]
    fn foreground_note_only_for_a_whole_surface_answer_after_a_foreground_change() {
        let yes = json!(true);
        assert!(foreground_note(&yes, false, "settled").is_some());
        assert!(foreground_note(&yes, false, "settled_outside_prior_activity").is_some());
        assert!(foreground_note(&yes, true, "settled").is_none());
        assert!(foreground_note(&yes, false, "no_change").is_none());
        assert!(foreground_note(&json!(false), false, "settled").is_none());
        assert!(foreground_note(&json!("unknown"), false, "settled").is_none());
        assert!(foreground_note(&Value::Null, false, "settled").is_none());
    }

    #[test]
    fn trace_carries_the_receipts_foreground_fields() {
        let mut t = track();
        t.receipt["foreground_changed"] = json!(true);
        t.receipt["foreground"] = json!({"before_pid":1,"after_pid":2});
        let trace = trace_record(&t, Ok(json!({"outcome":"settled"})));
        assert_eq!(trace["receipt"]["foreground_changed"], true);
        assert_eq!(trace["receipt"]["foreground"]["after_pid"], 2);
    }

    #[test]
    fn trace_record_keeps_receipt_when_frame_observation_expired() {
        let trace = trace_record(
            &track(),
            Err("expired_frame: response baseline is no longer retained".into()),
        );

        assert_eq!(trace["receipt"]["action"], 9);
        assert_eq!(trace["receipt"]["delivery"], "sent");
        assert_eq!(trace["receipt"]["text_chars"], 4);
        assert!(trace["receipt"]["text"].is_null());
        assert_eq!(trace["baseline_frame"], 11);
        assert_eq!(trace["input_dispatch_started_at_ns"], 120);
        assert_eq!(trace["input_return_sample_ns"], 130);
        assert_eq!(trace["observation"]["status"], "unavailable");
        assert_eq!(trace["observation"]["error"]["kind"], "expired_frame");
        assert_eq!(
            trace["observation"]["error"]["message"],
            "response baseline is no longer retained"
        );
    }

    #[test]
    fn trace_record_keeps_available_response_separate_from_receipt() {
        let response = json!({"changed":false,"frame":12});
        let trace = trace_record(&track(), Ok(response.clone()));

        assert_eq!(trace["receipt"]["delivery"], "sent");
        assert_eq!(trace["observation"]["status"], "available");
        assert_eq!(trace["observation"]["response"], response);
    }

    #[test]
    fn trace_record_does_not_invent_unknown_error_kinds() {
        let trace = trace_record(&track(), Err("provider-specific failure".into()));

        assert_eq!(trace["observation"]["status"], "unavailable");
        assert_eq!(trace["observation"]["error"]["kind"], "unknown");
        assert_eq!(
            trace["observation"]["error"]["message"],
            "provider-specific failure"
        );
    }
}

/// One word for what an observation of an answer shows, so that "it answered but
/// its surroundings keep changing" is not read as "nothing answered":
/// - `settled`: the whole surface (or the caller's region) changed and then was quiet;
/// - `settled_outside_prior_activity`: only without a region, the part outside the
///   tiles that kept changing before the input changed and then was quiet, while the
///   whole surface did not settle;
/// - `changed_not_settled`: something changed outside prior activity (or, with a
///   region or no prior activity, anywhere) and has not been quiet yet;
/// - `changed_only_in_prior_activity`: changes after the input fell only in tiles
///   that were already changing, so they cannot be told from that activity;
/// - `no_change`: nothing changed after the input.
fn response_outcome(changed: bool, settled: bool, scoped: Option<&Value>) -> &'static str {
    if settled {
        return "settled";
    }
    if !changed {
        return "no_change";
    }
    match scoped {
        Some(scoped) if scoped["settled"] == true => "settled_outside_prior_activity",
        Some(scoped) if scoped["changed"] != true => "changed_only_in_prior_activity",
        _ => "changed_not_settled",
    }
}

/// Qualifies a whole-surface answer that coincided with a foreground-window change.
/// Window activation repaints wide areas, so such an answer does not show the input's
/// own effect (observed on one PC, reason a hypothesis). `foreground_changed` of
/// `"unknown"` or a missing field (older receipt) adds no note.
fn foreground_note(changed: &Value, has_region: bool, outcome: &str) -> Option<&'static str> {
    (changed == &Value::Bool(true) && !has_region && outcome != "no_change").then_some(
        "the foreground window changed with this input; window activation can repaint wide areas, so this whole-surface answer may not be the input's effect. Confirm with a region around the expected change",
    )
}

/// Whether a wait for an answer is met, from [`response_outcome`].
fn response_wait_met(answer: &Value) -> bool {
    matches!(
        answer["outcome"].as_str(),
        Some("settled" | "settled_outside_prior_activity")
    )
}

fn quiet_through_poll(now_ns: u64, last_change_ns: u64, poll_age_ns: Option<u64>) -> Option<u64> {
    let poll_ns = now_ns.checked_sub(poll_age_ns?)?;
    Some(poll_ns.saturating_sub(last_change_ns))
}

fn condition_before_deadline(condition: bool, elapsed: Duration, timeout_ms: u64) -> bool {
    condition && elapsed <= Duration::from_millis(timeout_ms)
}

#[cfg(windows)]
fn known_window_hidden(window: &WindowInfo) -> Option<bool> {
    match targets::known_window_state(window) {
        targets::KnownWindowState::Hidden => Some(true),
        targets::KnownWindowState::Visible | targets::KnownWindowState::Gone => Some(false),
        targets::KnownWindowState::Unknown => None,
    }
}

#[cfg(not(windows))]
fn known_window_hidden(_: &WindowInfo) -> Option<bool> {
    Some(false)
}

fn window_absence_proven(matched: usize, hidden: usize, unknown: usize, incomplete: bool) -> bool {
    matched == 0 && hidden == 0 && unknown == 0 && !incomplete
}

enum LockWait {
    Cancelled,
    TimedOut,
}

struct PollClock {
    started: std::cell::Cell<Instant>,
    timeout_ms: u64,
    reset_after_initial_preflight: std::cell::Cell<bool>,
}

impl PollClock {
    fn after_initial_preflight(timeout_ms: u64) -> Self {
        Self {
            started: std::cell::Cell::new(Instant::now()),
            timeout_ms,
            reset_after_initial_preflight: std::cell::Cell::new(true),
        }
    }

    fn started(&self) -> Instant {
        self.started.get()
    }

    fn elapsed(&self) -> Duration {
        self.started().elapsed()
    }

    fn expired(&self) -> bool {
        !self.reset_after_initial_preflight.get()
            && self.elapsed() >= Duration::from_millis(self.timeout_ms)
    }

    fn finish_window_preflight(&self) {
        if self.reset_after_initial_preflight.replace(false) {
            self.started.set(Instant::now());
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WaitPollStart {
    Continue,
    Cancelled,
    TimedOut,
}

fn wait_poll_start(clock: &PollClock, cancelled: &AtomicBool) -> WaitPollStart {
    if cancelled.load(Ordering::Acquire) {
        WaitPollStart::Cancelled
    } else if clock.expired() {
        WaitPollStart::TimedOut
    } else {
        WaitPollStart::Continue
    }
}

fn timeout_wait_answer(mut answer: Value, clock: &PollClock) -> Value {
    answer["met"] = json!(false);
    answer["waited_ms"] = json!(clock.elapsed().as_millis());
    answer
}

fn lock_session<'a>(
    session: &'a Mutex<Session>,
    cancelled: &AtomicBool,
    started: Instant,
    timeout_ms: u64,
) -> Result<MutexGuard<'a, Session>, LockWait> {
    loop {
        if cancelled.load(Ordering::Acquire) {
            return Err(LockWait::Cancelled);
        }
        match session.try_lock() {
            Ok(guard) => return Ok(guard),
            Err(TryLockError::Poisoned(error)) => return Ok(error.into_inner()),
            Err(TryLockError::WouldBlock) => {
                if started.elapsed() >= Duration::from_millis(timeout_ms) {
                    return Err(LockWait::TimedOut);
                }
                thread::sleep(Duration::from_millis(10));
            }
        }
    }
}

fn lock_window_lifecycle<'a>(
    lifecycle: &'a std::sync::RwLock<()>,
    cancelled: &AtomicBool,
    started: Instant,
    timeout_ms: u64,
) -> Result<std::sync::RwLockReadGuard<'a, ()>, String> {
    loop {
        if cancelled.load(Ordering::Acquire) {
            return Err("cancelled: window observation was cancelled".into());
        }
        match lifecycle.try_read() {
            Ok(guard) => return Ok(guard),
            Err(TryLockError::Poisoned(_)) => {
                return Err("busy: window lifecycle state is unavailable".into());
            }
            Err(TryLockError::WouldBlock) => {
                if started.elapsed() >= Duration::from_millis(timeout_ms) {
                    return Err("busy: window close remained active until timeout".into());
                }
                thread::sleep(Duration::from_millis(10));
            }
        }
    }
}

fn with_window_lifecycle_read<T>(
    lifecycle: &std::sync::RwLock<()>,
    cancelled: &AtomicBool,
    started: Instant,
    timeout_ms: u64,
    operation: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    let _guard = lock_window_lifecycle(lifecycle, cancelled, started, timeout_ms)?;
    if cancelled.load(Ordering::Acquire) {
        return Err("cancelled: window observation was cancelled".into());
    }
    operation()
}

fn with_scoped_session_poll<T>(
    lifecycle: &std::sync::RwLock<()>,
    session: &Mutex<Session>,
    cancelled: &AtomicBool,
    clock: &PollClock,
    check_window: impl FnOnce() -> Result<(), String>,
    poll: impl FnOnce(&mut Session) -> Result<T, String>,
) -> Result<Option<T>, String> {
    with_window_lifecycle_read(
        lifecycle,
        cancelled,
        clock.started(),
        clock.timeout_ms,
        || {
            check_window()?;
            if cancelled.load(Ordering::Acquire) {
                return Err("cancelled: window observation was cancelled".into());
            }
            clock.finish_window_preflight();
            if clock.expired() {
                return Ok(None);
            }
            let mut session =
                match lock_session(session, cancelled, clock.started(), clock.timeout_ms) {
                    Ok(session) => session,
                    Err(LockWait::Cancelled) => {
                        return Err("cancelled: window observation was cancelled".into());
                    }
                    Err(LockWait::TimedOut) => {
                        return Err("busy: capture session remained locked until timeout".into());
                    }
                };
            poll(&mut session).map(Some)
        },
    )
}

fn with_text_wait_poll<T>(
    lifecycle: &std::sync::RwLock<()>,
    cancelled: &AtomicBool,
    started: Instant,
    timeout_ms: u64,
    poll: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    with_window_lifecycle_read(lifecycle, cancelled, started, timeout_ms, poll)
}

fn read_element_tree_after_preflight<T, U>(
    cancelled: &AtomicBool,
    preflight: impl FnOnce() -> Result<Option<T>, String>,
    read_tree: impl FnOnce(T) -> Result<U, String>,
) -> Result<Option<U>, String> {
    let preflight_result = preflight()?;
    if cancelled.load(Ordering::Acquire) {
        return Err("cancelled: element wait was cancelled".into());
    }
    let Some(preflight_result) = preflight_result else {
        return Ok(None);
    };
    read_tree(preflight_result).map(Some)
}

pub(crate) fn try_window_close_lock(
    lifecycle: &std::sync::RwLock<()>,
) -> Result<std::sync::RwLockWriteGuard<'_, ()>, &'static str> {
    match lifecycle.try_write() {
        Ok(guard) => Ok(guard),
        Err(TryLockError::WouldBlock) => Err("busy: a window observation is active"),
        Err(TryLockError::Poisoned(_)) => Err("busy: window lifecycle state is unavailable"),
    }
}

pub struct Job {
    pub id: Value,
    pub modern: bool,
    pub session: Arc<Mutex<Session>>,
    pub track: Track,
    pub target_check: WaitTargetCheck,
    pub region: Option<Rect>,
    pub quiet: u64,
    pub timeout: u64,
}

pub enum WaitTargetCheck {
    Window {
        expected: WindowInfo,
        allowed_processes: Option<Vec<(u32, u64)>>,
    },
    Display {
        check_topology: Box<dyn Fn() -> Result<(), String> + Send>,
    },
}

impl WaitTargetCheck {
    fn check(&self) -> Result<(), String> {
        match self {
            Self::Window {
                expected,
                allowed_processes,
            } => crate::mcp::check_scoped_window(expected, allowed_processes).map(|_| ()),
            Self::Display { check_topology } => check_topology(),
        }
    }
}

pub struct WindowJob {
    pub id: Value,
    pub modern: bool,
    pub title: Option<String>,
    pub pid: Option<u32>,
    pub absent: bool,
    pub timeout: u64,
    pub allowed_processes: Option<Vec<(u32, u64)>>,
    pub known_windows: Vec<WindowInfo>,
}

pub struct DisplayJob {
    pub id: Value,
    pub modern: bool,
    pub displays: Vec<DisplayTarget>,
    pub operation: DisplayOperation,
}

#[derive(Clone)]
pub enum DisplayOperation {
    Images,
    Measure(DisplayMeasureOptions),
    Text(DisplayTextOptions),
    Motion(DisplayMotionOptions),
}

#[derive(Clone)]
pub struct DisplayMeasureOptions {
    pub tolerance: u8,
    pub inset: u32,
    pub include_components: bool,
    pub regions: Vec<Rect>,
}

#[derive(Clone)]
pub struct DisplayTextOptions {
    pub regions: Vec<Rect>,
}

#[derive(Clone)]
pub struct DisplayMotionOptions {
    pub duration_ms: u64,
    pub gap_ms: u64,
    /// Explicit regions from the request. One entry keeps the single-ROI response;
    /// 2–4 entries request grouped output. Empty means use the target region or the
    /// whole display when the target has no region.
    pub regions: Vec<Rect>,
    pub include_first_motion_frame: bool,
    pub include_first_motion_pair: bool,
    pub include_first_motion_pair_components: bool,
    pub include_first_motion_pair_text: bool,
}

#[derive(Clone)]
pub struct DisplayTarget {
    pub display: spectrum_horizon::displays::Display,
    pub index: usize,
    pub reference: String,
    pub region: Option<Rect>,
    pub all_displays: bool,
}

pub struct ElementJob {
    pub id: Value,
    pub modern: bool,
    pub window: WindowInfo,
    pub allowed_processes: Option<Vec<(u32, u64)>>,
    pub query: spectrum_observe::values::ElementQuery,
    pub absent: bool,
    pub timeout: u64,
}

pub struct ElementsSnapshotJob {
    pub id: Value,
    pub modern: bool,
    pub window: WindowInfo,
    pub query: spectrum_observe::values::ElementQuery,
    pub target_session: String,
    pub allowed_processes: Option<Vec<(u32, u64)>>,
    pub session: Arc<Mutex<Session>>,
}

pub struct TargetElementsJob {
    pub id: Value,
    pub modern: bool,
    pub target_ref: String,
    pub target_id: u64,
    pub window: WindowInfo,
    pub query: spectrum_observe::values::ElementQuery,
    pub allowed_processes: Option<Vec<(u32, u64)>>,
    pub retirement_ids: Arc<Mutex<Vec<u64>>>,
}

pub struct TargetImageJob {
    pub id: Value,
    pub modern: bool,
    pub target_ref: String,
    pub target_id: u64,
    pub window: WindowInfo,
    pub allowed_processes: Option<Vec<(u32, u64)>>,
    pub retirement_ids: Arc<Mutex<Vec<u64>>>,
    pub region: Option<Rect>,
}

pub struct AttachedImageRequest {
    pub id: Value,
    pub modern: bool,
    pub window: WindowInfo,
    pub allowed_processes: Option<Vec<(u32, u64)>>,
    pub session: Arc<Mutex<Session>>,
    /// Source-clock sample taken with a nonblocking Session read when MCP received the
    /// request. It is used only if worker preflight finds no retained frame.
    pub requested_at: MonotonicNanos,
    /// Whether Session retained a frame when the request was queued. This distinguishes
    /// a normal worker-time pin from a no-frame request that must reject older queued data.
    pub had_frame_at_request: bool,
    /// Request-wide deadline for the initial no-frame wait. Live window enumeration and
    /// worker queueing consume this budget instead of resetting it at worker start.
    pub no_frame_deadline: Instant,
    pub region: Option<Rect>,
    pub measurement: Option<AttachedMeasureOptions>,
}

pub struct AttachedImageJob {
    pub window: WindowInfo,
    pub allowed_processes: Option<Vec<(u32, u64)>>,
    pub session: Arc<Mutex<Session>>,
    pub surface: SurfaceId,
    pub generation: Generation,
    pub capture_drops_at_start: Option<spectrum_horizon::CaptureDrops>,
    /// The exact frame retained when the worker preflight ran. If it expires before
    /// pixel materialization, the worker fails rather than substituting a newer frame.
    pub frame: Option<FrameId>,
    /// Source-clock sample used only when no frame existed at worker preflight. The
    /// worker may wait a bounded time for the first later frame, without replacing an
    /// expired pinned frame.
    pub no_frame_since: Option<MonotonicNanos>,
    /// Original request deadline used only when worker preflight finds no eligible frame.
    pub no_frame_deadline: Option<Instant>,
    pub region: Option<Rect>,
    pub measurement: Option<AttachedMeasureOptions>,
}

#[derive(Clone, Debug)]
pub struct AttachedMeasureOptions {
    pub regions: Vec<Rect>,
    pub tolerance: u8,
    pub inset: u32,
    pub include_components: bool,
}

pub struct AttachedFilmstripRequest {
    pub id: Value,
    pub modern: bool,
    pub window: WindowInfo,
    pub allowed_processes: Option<Vec<(u32, u64)>>,
    pub session: Arc<Mutex<Session>>,
    pub target_session: String,
    pub since: Option<FrameId>,
    pub count: usize,
    pub region: Option<Rect>,
}

pub struct AttachedMotionRequest {
    pub id: Value,
    pub modern: bool,
    pub window: WindowInfo,
    pub allowed_processes: Option<Vec<(u32, u64)>>,
    pub session: Arc<Mutex<Session>>,
    pub query: AttachedMotionQuery,
}

#[derive(Clone)]
pub struct AttachedMotionQuery {
    pub since: Option<FrameId>,
    pub until: Option<FrameId>,
    pub region: Option<Rect>,
    pub regions: Option<Vec<Rect>>,
    pub gap_ms: u64,
    pub oldest: bool,
}

pub struct AttachedFilmstripJob {
    pub window: WindowInfo,
    pub allowed_processes: Option<Vec<(u32, u64)>>,
    pub session: Arc<Mutex<Session>>,
    pub target_session: String,
    pub surface: SurfaceId,
    pub generation: Generation,
    pub capture_drops_at_start: Option<spectrum_horizon::CaptureDrops>,
    pub width: u32,
    pub height: u32,
    pub newest: FrameId,
    pub frames: Vec<FrameId>,
    /// Exact pixels copied under the worker-preflight session lock after historical-frame checks.
    pub pictures: Vec<Image>,
    pub changed_frames: usize,
    pub lost_frames: u64,
    pub region: Option<Rect>,
}

#[derive(Clone, Copy)]
enum ObservationSlot {
    Elements,
    TargetElements,
    TargetImage,
    Image,
    Filmstrip,
    Motion,
    Text,
}

#[derive(Default)]
struct TargetElementsState {
    active: AtomicBool,
    outer_finished: AtomicBool,
    platform_worker_active: AtomicBool,
}

#[derive(Default)]
struct TargetImageState {
    active: AtomicBool,
    outer_finished: AtomicBool,
    platform_workers: AtomicUsize,
}

pub struct AttachedTextRequest {
    pub id: Value,
    pub modern: bool,
    pub window: WindowInfo,
    pub allowed_processes: Option<Vec<(u32, u64)>>,
    pub session: Arc<Mutex<Session>>,
    pub target_session: String,
    /// Window-local physical-pixel box to read; `None` reads the whole window.
    pub region: Option<Rect>,
}

pub struct AttachedTextJob {
    pub window: WindowInfo,
    pub allowed_processes: Option<Vec<(u32, u64)>>,
    pub session: Arc<Mutex<Session>>,
    pub target_session: String,
    pub surface: SurfaceId,
    pub generation: Generation,
    pub capture_drops_at_start: Option<spectrum_horizon::CaptureDrops>,
    pub width: u32,
    pub height: u32,
    /// Window-local physical-pixel box to read; `None` reads the whole window.
    pub region: Option<Rect>,
    /// The frame retained during worker preflight. If present, the worker must read
    /// this exact frame and fail if it has expired.
    pub frame: Option<FrameId>,
    /// Wall-clock deadline used only when worker preflight found no frame. The worker
    /// may wait for the first available frame for at most two seconds.
    pub no_frame_deadline: Option<Instant>,
}

pub struct TextJob {
    pub id: Value,
    pub modern: bool,
    pub window: WindowInfo,
    pub allowed_processes: Option<Vec<(u32, u64)>>,
    pub session: Arc<Mutex<Session>>,
    pub text: String,
    pub timeout: u64,
}

pub struct StableJob {
    pub id: Value,
    pub modern: bool,
    pub window: WindowInfo,
    pub allowed_processes: Option<Vec<(u32, u64)>>,
    pub session: Arc<Mutex<Session>>,
    pub frame: FrameId,
    pub generation: Generation,
    pub capture_drops: Option<spectrum_horizon::CaptureDrops>,
    pub region: Option<Rect>,
    pub quiet: u64,
    pub timeout: u64,
}

fn stability_has_loss(
    skipped_frame_ids: u64,
    start: Option<spectrum_horizon::CaptureDrops>,
    current: Option<spectrum_horizon::CaptureDrops>,
) -> bool {
    skipped_frame_ids > 0 || capture_loss_changed(start, current)
}

pub(crate) fn capture_loss_changed(
    start: Option<spectrum_horizon::CaptureDrops>,
    current: Option<spectrum_horizon::CaptureDrops>,
) -> bool {
    match (start, current) {
        (Some(before), Some(after)) => {
            before.queue_overflow != after.queue_overflow
                || before.queue_expired != after.queue_expired
                || before.queue_oversize != after.queue_oversize
                || before.cropped != after.cropped
        }
        (Some(_), None) => true,
        (None, _) => false,
    }
}

fn loss_summary(
    skipped_frame_ids: u64,
    start: Option<spectrum_horizon::CaptureDrops>,
    current: Option<spectrum_horizon::CaptureDrops>,
) -> String {
    let drop_delta = match (start, current) {
        (Some(before), Some(after)) => format!(
            "queue_overflow:{},queue_overflow_evicted:{},queue_overflow_rejected:{},queue_expired:{},queue_oversize:{},cropped:{}",
            after.queue_overflow.saturating_sub(before.queue_overflow),
            classified_delta(before.queue_overflow_evicted, after.queue_overflow_evicted),
            classified_delta(
                before.queue_overflow_rejected,
                after.queue_overflow_rejected
            ),
            after.queue_expired.saturating_sub(before.queue_expired),
            after.queue_oversize.saturating_sub(before.queue_oversize),
            after.cropped.saturating_sub(before.cropped),
        ),
        _ => "unknown".to_owned(),
    };
    format!("skipped_frame_ids={skipped_frame_ids},drop_delta={drop_delta}")
}

fn classified_delta(before: Option<u64>, after: Option<u64>) -> String {
    match (before, after) {
        (Some(before), Some(after)) => after.saturating_sub(before).to_string(),
        _ => "unknown".to_owned(),
    }
}

// Count only the quiet interval after the wait started and up to the most recent
// successful poll. A successful poll is not a guarantee that every change arrived.
fn observed_quiet_ms(quiet_ns: u64, elapsed_ms: u128, poll_age_ns: Option<u64>) -> u128 {
    let Some(poll_age_ns) = poll_age_ns else {
        return 0;
    };
    u128::from(quiet_ns)
        .min(elapsed_ms.saturating_mul(1_000_000))
        .saturating_sub(u128::from(poll_age_ns))
        / 1_000_000
}

fn element_condition(matched: u64, complete: bool, absent: bool) -> bool {
    if absent {
        matched == 0 && complete
    } else {
        matched > 0
    }
}

fn element_window_identity_matches(current: &WindowInfo, expected: &WindowInfo) -> bool {
    crate::mcp::same_window(expected, current)
}

fn element_window_unchanged(current: &WindowInfo, expected: &WindowInfo) -> bool {
    element_window_identity_matches(current, expected) && current.bounds == expected.bounds
}

fn pin_element_wait_bounds(
    query: &spectrum_observe::values::ElementQuery,
    current: &WindowInfo,
    pinned: &mut Option<spectrum_horizon::targets::Bounds>,
) -> Result<(), String> {
    if query.at.is_none() {
        return Ok(());
    }
    if let Some(bounds) = pinned {
        if current.bounds != *bounds {
            return Err(
                "stale_reference: the window geometry changed during the point wait".into(),
            );
        }
    } else {
        *pinned = Some(current.bounds);
    }
    Ok(())
}

fn text_wait_success(
    match_result: &Value,
    frame: FrameId,
    frames_checked: u64,
    waited_ms: u128,
) -> Value {
    json!({
        "met": true,
        "matched": match_result["matched"].as_u64().unwrap_or(0),
        "matched_primary_lines": match_result["matched_primary_lines"].as_u64().unwrap_or(0),
        "matched_alternate_lines": match_result["matched_alternate_lines"].as_u64().unwrap_or(0),
        "frame": frame.0,
        "frames_checked": frames_checked,
        "waited_ms": waited_ms,
        "source": "ocr",
        "next": "text"
    })
}

fn window_matches(windows: &[WindowInfo], job: &WindowJob) -> (usize, bool) {
    let mut count = 0;
    let mut identity_incomplete = false;
    for window in windows {
        if window.blocked
            || job
                .pid
                .is_some_and(|pid| window.pid.is_some_and(|actual| actual != pid))
            || job.title.as_ref().is_some_and(|title| {
                !spectrum_observe::mask::mask(&window.title)
                    .0
                    .to_lowercase()
                    .contains(&title.to_lowercase())
            })
        {
            continue;
        }
        let possibly_in_scope = crate::mcp::possibly_allowed_window(&job.allowed_processes, window);
        if !possibly_in_scope {
            continue;
        }
        if window.pid.is_none() || window.process_start.is_none() || window.process.is_empty() {
            identity_incomplete = true;
        } else if crate::mcp::allowed_window(&job.allowed_processes, window) {
            count += 1;
        }
    }
    (count, identity_incomplete)
}

const REQUEST_PENDING: u8 = 0;
const REQUEST_CANCELLED: u8 = 1;
const REQUEST_SENDING: u8 = 2;

struct RequestState {
    phase: AtomicU8,
    cancelled: Arc<AtomicBool>,
    /// A plain wait, cancelled when input ends (see `Manager::cancel_waits_at_eof`).
    wait: bool,
}

impl RequestState {
    fn new(cancelled: Arc<AtomicBool>) -> Self {
        Self {
            phase: AtomicU8::new(REQUEST_PENDING),
            cancelled,
            wait: false,
        }
    }

    /// A wait for a condition (`wait_response`, `wait_stable`, `wait_text`,
    /// `wait_element`, `wait_window`): nothing is committed when it ends early.
    fn wait(cancelled: Arc<AtomicBool>) -> Self {
        Self {
            wait: true,
            ..Self::new(cancelled)
        }
    }

    fn cancel(&self) {
        if self
            .phase
            .compare_exchange(
                REQUEST_PENDING,
                REQUEST_CANCELLED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
        {
            self.cancelled.store(true, Ordering::Release);
        }
    }

    fn is_cancelled(&self) -> bool {
        self.phase.load(Ordering::Acquire) == REQUEST_CANCELLED
    }

    fn begin_send(&self) -> bool {
        self.phase
            .compare_exchange(
                REQUEST_PENDING,
                REQUEST_SENDING,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }
}

type Running = Arc<Mutex<HashMap<String, Arc<RequestState>>>>;
type TargetAttachOwner = Arc<Mutex<Option<(String, Arc<RequestState>)>>>;
type TargetListOwner = TargetAttachOwner;
type InteractionStartOwner = TargetAttachOwner;
pub type Output = Arc<Mutex<Box<dyn Write + Send>>>;
type OutputError = Arc<Mutex<Option<String>>>;
pub(crate) type WorkerCompletionCheck = Arc<dyn Fn() -> bool + Send + Sync>;
pub(crate) type WorkerCompletionRegistrar = Arc<dyn Fn(WorkerCompletionCheck) + Send + Sync>;

fn push_platform_worker(
    workers: &Mutex<Vec<WorkerCompletionCheck>>,
    is_finished: WorkerCompletionCheck,
) {
    let mut workers = workers.lock().unwrap_or_else(|error| error.into_inner());
    workers.retain(|worker| !worker());
    workers.push(is_finished);
}

fn platform_worker_registrar(
    workers: Arc<Mutex<Vec<WorkerCompletionCheck>>>,
) -> WorkerCompletionRegistrar {
    Arc::new(move |is_finished| push_platform_worker(&workers, is_finished))
}

fn write_json_line(output: &mut dyn Write, reply: &Value) -> Result<(), String> {
    serde_json::to_writer(&mut *output, reply)
        .map_err(|error| format!("MCP stdout write failed: {error}"))?;
    output
        .write_all(b"\n")
        .map_err(|error| format!("MCP stdout write failed: {error}"))?;
    output
        .flush()
        .map_err(|error| format!("MCP stdout flush failed: {error}"))
}

fn cancel_running(running: &Running) {
    let states = running
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .values()
        .cloned()
        .collect::<Vec<_>>();
    for state in states {
        state.cancel();
    }
}

fn latch_output_failure(error: String, output_error: &OutputError, running: &Running) {
    let mut output_error = output_error
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if output_error.is_none() {
        *output_error = Some(error);
    }
    // Keep the latch locked until the running set is captured. Registration
    // takes these locks in the same order, so it either appears in this
    // snapshot or observes the latch and is rejected.
    let states = running
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .values()
        .cloned()
        .collect::<Vec<_>>();
    drop(output_error);
    for state in states {
        state.cancel();
    }
}

/// Releases what a worker's request holds, exactly once: its running entry and,
/// through `slots`, its gates. `send_result` calls it right after writing the reply,
/// still under the output lock, and the worker calls it again at the end for the
/// paths that send nothing (a no-op if already done).
fn release_once<'a>(
    running: &'a Running,
    key: &'a str,
    state: &'a Arc<RequestState>,
    slots: impl FnOnce() + 'a,
) -> impl FnMut() + 'a {
    let mut slots = Some(slots);
    move || {
        let Some(slots) = slots.take() else {
            return;
        };
        let mut running = running.lock().unwrap_or_else(|error| error.into_inner());
        if running
            .get(key)
            .is_some_and(|current| Arc::ptr_eq(current, state))
        {
            running.remove(key);
        }
        drop(running);
        slots();
    }
}

#[allow(clippy::too_many_arguments)]
fn send_result(
    output: &Output,
    output_error: &OutputError,
    running: &Running,
    state: &RequestState,
    id: Value,
    modern: bool,
    mut result: Value,
    release: &mut dyn FnMut(),
) {
    if state.is_cancelled() {
        return;
    }
    if modern {
        result["resultType"] = json!("complete");
        result["_meta"] = json!({"io.modelcontextprotocol/serverInfo":{"name":"spectrum","version":env!("CARGO_PKG_VERSION")}});
    }
    let reply = json!({"jsonrpc":"2.0","id":id,"result":result});
    let mut output = output.lock().unwrap_or_else(|e| e.into_inner());
    {
        let output_error = output_error.lock().unwrap_or_else(|e| e.into_inner());
        if output_error.is_some() {
            return;
        }
        // The state transition is the response commit point. Once it wins, finish
        // the line rather than risking a truncated JSON-RPC response on cancellation.
        if !state.begin_send() {
            return;
        }
    }
    if let Err(error) = write_json_line(&mut **output, &reply) {
        // Keep the output lock through the latch update so the next writer must
        // observe the failure before it can write another response.
        latch_output_failure(error, output_error, running);
    }
    // Still under the output lock: see `Manager::await_written_replies`.
    release();
    drop(output);
}

pub struct Manager {
    running: Running,
    threads: Vec<JoinHandle<()>>,
    output: Output,
    output_error: OutputError,
    display_running: Arc<AtomicBool>,
    input_action_running: Arc<AtomicBool>,
    input_cancel_running: Arc<AtomicBool>,
    canvas_wait: Arc<Mutex<Option<Arc<RequestState>>>>,
    text_running: Arc<AtomicBool>,
    elements_running: Arc<AtomicUsize>,
    target_elements: Arc<TargetElementsState>,
    target_image: Arc<TargetImageState>,
    image_running: Arc<AtomicBool>,
    motion_running: Arc<AtomicBool>,
    target_attach_running: Arc<AtomicBool>,
    target_attach_owner: TargetAttachOwner,
    target_list_running: Arc<AtomicBool>,
    target_list_owner: TargetListOwner,
    interaction_start_running: Arc<AtomicBool>,
    interaction_start_owner: InteractionStartOwner,
    platform_workers: Arc<Mutex<Vec<WorkerCompletionCheck>>>,
    window_lifecycle: Arc<std::sync::RwLock<()>>,
}
impl Manager {
    pub fn new(output: Output) -> Self {
        Self {
            running: Arc::new(Mutex::new(HashMap::new())),
            threads: Vec::new(),
            output,
            output_error: Arc::new(Mutex::new(None)),
            display_running: Arc::new(AtomicBool::new(false)),
            input_action_running: Arc::new(AtomicBool::new(false)),
            input_cancel_running: Arc::new(AtomicBool::new(false)),
            canvas_wait: Arc::new(Mutex::new(None)),
            text_running: Arc::new(AtomicBool::new(false)),
            elements_running: Arc::new(AtomicUsize::new(0)),
            target_elements: Arc::new(TargetElementsState::default()),
            target_image: Arc::new(TargetImageState::default()),
            image_running: Arc::new(AtomicBool::new(false)),
            motion_running: Arc::new(AtomicBool::new(false)),
            target_attach_running: Arc::new(AtomicBool::new(false)),
            target_attach_owner: Arc::new(Mutex::new(None)),
            target_list_running: Arc::new(AtomicBool::new(false)),
            target_list_owner: Arc::new(Mutex::new(None)),
            interaction_start_running: Arc::new(AtomicBool::new(false)),
            interaction_start_owner: Arc::new(Mutex::new(None)),
            platform_workers: Arc::new(Mutex::new(Vec::new())),
            window_lifecycle: Arc::new(std::sync::RwLock::new(())),
        }
    }
    /// Waits for a reply being written to finish, together with its release.
    ///
    /// A worker writes its reply and releases its request and slots under the output
    /// lock (`send_result`). A client may send the next request as soon as it reads a
    /// reply, so the main loop calls this before checking a request against the
    /// in-flight gates: whatever reply the client has read, its request is released by
    /// then, and no gate needs an exception for answered requests.
    pub fn await_written_replies(&self) {
        drop(
            self.output
                .lock()
                .unwrap_or_else(|error| error.into_inner()),
        );
    }

    pub fn check_output_error(&self) -> Result<(), String> {
        self.output_error
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
            .map_or(Ok(()), Err)
    }

    fn register_request(
        &self,
        key: String,
        state: Arc<RequestState>,
        display: bool,
    ) -> Result<(), String> {
        self.register_request_with_cancel_slot(key, state, display, false)
    }

    fn register_request_with_cancel_slot(
        &self,
        key: String,
        state: Arc<RequestState>,
        display: bool,
        input_cancel_slot: bool,
    ) -> Result<(), String> {
        // This lock order matches latch_output_failure. Keeping the output
        // error latch locked through insertion closes the gap between the
        // start_* preflight check and registration.
        let output_error = self
            .output_error
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(error) = output_error.as_ref() {
            return Err(error.clone());
        }
        let mut running = self
            .running
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if running.contains_key(&key) {
            return Err("busy: request id is already running".into());
        }
        if display {
            if running.len() >= 8 || self.display_running.swap(true, Ordering::AcqRel) {
                return Err("busy: a display observation is already running or the request limit was reached".into());
            }
        } else if running.len() >= 8
            && !(input_cancel_slot
                && running.len() == 8
                && self.input_action_running.load(Ordering::Acquire))
        {
            return Err("busy: too many waiting requests".into());
        }
        running.insert(key, state);
        Ok(())
    }

    pub fn write_response(&self, reply: &Value) -> Result<(), String> {
        let mut output = self
            .output
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        {
            let output_error = self
                .output_error
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if let Some(error) = output_error.as_ref() {
                return Err(error.clone());
            }
        }
        if let Err(error) = write_json_line(&mut **output, reply) {
            latch_output_failure(error.clone(), &self.output_error, &self.running);
            drop(output);
            return Err(error);
        }
        Ok(())
    }

    pub fn cancel(&self, id: &Value) {
        let state = self
            .running
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&id.to_string())
            .cloned();
        if let Some(state) = state {
            state.cancel();
        }
    }
    pub fn cancel_all(&self) {
        cancel_running(&self.running);
    }
    /// Cancels the plain waits when input ends: no client is left to read their answer,
    /// and draining them would hold the exit for up to their whole timeout. Work that
    /// commits something (attachment, interaction start, input) is still drained.
    pub fn cancel_waits_at_eof(&self) {
        let waits = self
            .running
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .values()
            .filter(|state| state.wait)
            .cloned()
            .collect::<Vec<_>>();
        for state in waits {
            state.cancel();
        }
    }
    pub(crate) fn track_platform_worker(&self, is_finished: WorkerCompletionCheck) {
        push_platform_worker(&self.platform_workers, is_finished);
    }
    #[cfg(test)]
    pub(crate) fn try_window_close_guard(
        &self,
    ) -> Result<std::sync::RwLockWriteGuard<'_, ()>, &'static str> {
        try_window_close_lock(&self.window_lifecycle)
    }
    pub(crate) fn window_lifecycle_lock(&self) -> Arc<std::sync::RwLock<()>> {
        Arc::clone(&self.window_lifecycle)
    }
    pub fn is_running(&self, id: &Value) -> bool {
        self.running
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&id.to_string())
    }

    fn platform_workers_running(&self) -> bool {
        let mut workers = self
            .platform_workers
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        workers.retain(|is_finished| !is_finished());
        !workers.is_empty()
    }

    pub fn elements_observation_running(&self) -> bool {
        self.elements_running.load(Ordering::Acquire) > 0
            || self.target_elements_running()
            || self.target_image_running()
            || self.image_running.load(Ordering::Acquire)
            || self.platform_workers_running()
    }

    pub fn target_elements_running(&self) -> bool {
        self.platform_workers_running();
        self.target_elements.active.load(Ordering::Acquire)
    }

    pub fn target_image_running(&self) -> bool {
        self.platform_workers_running();
        self.target_image.active.load(Ordering::Acquire)
    }

    pub fn target_attach_running(&self) -> bool {
        self.target_attach_running.load(Ordering::Acquire)
    }

    pub fn target_list_running(&self) -> bool {
        self.target_list_running.load(Ordering::Acquire)
    }

    pub fn interaction_start_running(&self) -> bool {
        self.interaction_start_running.load(Ordering::Acquire)
    }

    pub fn any_running(&self) -> bool {
        self.any_request_running() || self.platform_workers_running()
    }

    /// Whether a request is still registered, leaving out platform workers that outlived
    /// their request's timeout: those are OS calls nothing can interrupt or join, which
    /// commit nothing, so the end of input does not wait for them (they keep the target,
    /// scope, input and close gates busy while the process lives).
    pub fn any_request_running(&self) -> bool {
        !self
            .running
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
    }

    pub fn display_running(&self) -> bool {
        self.display_running.load(Ordering::Acquire)
    }

    pub fn input_action_running(&self) -> bool {
        self.input_action_running.load(Ordering::Acquire)
    }

    pub fn attached_image_running(&self) -> bool {
        self.image_running.load(Ordering::Acquire)
    }

    pub fn attached_motion_running(&self) -> bool {
        self.motion_running.load(Ordering::Acquire)
    }

    pub fn attached_text_running(&self) -> bool {
        self.text_running.load(Ordering::Acquire)
    }

    pub fn start_input_action_task(
        &mut self,
        id: Value,
        modern: bool,
        task: impl FnOnce(Arc<AtomicBool>) -> Result<Vec<Value>, String> + Send + 'static,
    ) -> Result<(), String> {
        self.start_task(id, modern, true, false, None, task)
    }

    /// Run an `interaction_batch` in the single input-action slot. Its final
    /// masked image can leave a timed-out platform worker behind, so the task
    /// also gets the registrar that keeps exit and target changes waiting for it.
    pub fn start_input_batch_task(
        &mut self,
        id: Value,
        modern: bool,
        task: impl FnOnce(Arc<AtomicBool>, WorkerCompletionRegistrar) -> Result<Vec<Value>, String>
        + Send
        + 'static,
    ) -> Result<(), String> {
        let register_worker = platform_worker_registrar(Arc::clone(&self.platform_workers));
        self.start_task(id, modern, true, false, None, move |cancelled| {
            task(cancelled, register_worker)
        })
    }

    pub fn start_input_cancel_task(
        &mut self,
        id: Value,
        modern: bool,
        before_start: impl FnOnce() + Send + 'static,
        task: impl FnOnce(Arc<AtomicBool>) -> Result<Vec<Value>, String> + Send + 'static,
    ) -> Result<(), String> {
        if self.input_cancel_running.swap(true, Ordering::AcqRel) {
            return Err("busy: an input cancellation is already running".into());
        }
        let result = self.start_task(id, modern, false, true, Some(Box::new(before_start)), task);
        if result.is_err() {
            self.input_cancel_running.store(false, Ordering::Release);
        }
        result
    }

    /// Run an interaction grant in the background while the main loop owns
    /// candidate adoption and the response commit. The task must wait for its
    /// main-loop acknowledgement so cancellation can roll back a granted lease.
    pub fn start_interaction_start_task(
        &mut self,
        id: Value,
        task: impl FnOnce(Arc<AtomicBool>) + Send + 'static,
    ) -> Result<(), String> {
        self.check_output_error()?;
        self.threads.retain(|thread| !thread.is_finished());
        if self.input_action_running.load(Ordering::Acquire)
            || self.input_cancel_running.load(Ordering::Acquire)
        {
            return Err("busy: another input operation is active".into());
        }
        if self.interaction_start_running.swap(true, Ordering::AcqRel) {
            return Err("busy: an interaction start is already running".into());
        }
        let key = id.to_string();
        let cancelled = Arc::new(AtomicBool::new(false));
        let state = Arc::new(RequestState::new(Arc::clone(&cancelled)));
        if let Err(error) = self.register_request(key.clone(), Arc::clone(&state), false) {
            self.interaction_start_running
                .store(false, Ordering::Release);
            return Err(error);
        }
        *self
            .interaction_start_owner
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some((key.clone(), Arc::clone(&state)));
        let running = Arc::clone(&self.running);
        let interaction_start_running = Arc::clone(&self.interaction_start_running);
        let interaction_start_owner = Arc::clone(&self.interaction_start_owner);
        let task_state = Arc::clone(&state);
        let worker_key = key.clone();
        let worker = thread::Builder::new().spawn(move || {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                task(Arc::clone(&cancelled));
            }));
            let mut running = running.lock().unwrap_or_else(|error| error.into_inner());
            if running
                .get(&worker_key)
                .is_some_and(|current| Arc::ptr_eq(current, &task_state))
            {
                running.remove(&worker_key);
            }
            drop(running);
            let mut owner = interaction_start_owner
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if owner.as_ref().is_some_and(|(owner_key, current)| {
                owner_key == &worker_key && Arc::ptr_eq(current, &task_state)
            }) {
                *owner = None;
                interaction_start_running.store(false, Ordering::Release);
            }
        });
        match worker {
            Ok(worker) => {
                self.threads.push(worker);
                Ok(())
            }
            Err(error) => {
                let mut running = self
                    .running
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                if running
                    .get(&key)
                    .is_some_and(|current| Arc::ptr_eq(current, &state))
                {
                    running.remove(&key);
                }
                drop(running);
                self.release_interaction_start_owner(&key, &state);
                Err(format!(
                    "busy: interaction-start worker could not start: {error}"
                ))
            }
        }
    }

    fn release_interaction_start_owner(&self, key: &str, state: &Arc<RequestState>) {
        let mut owner = self
            .interaction_start_owner
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if owner
            .as_ref()
            .is_some_and(|(owner_key, current)| owner_key == key && Arc::ptr_eq(current, state))
        {
            *owner = None;
            self.interaction_start_running
                .store(false, Ordering::Release);
        }
    }

    /// Linearize a grant against request cancellation, adopt its InputWorker on
    /// the main loop, and write exactly one terminal response.
    pub fn complete_interaction_start(
        &self,
        id: &Value,
        modern: bool,
        commit: impl FnOnce() -> (bool, Result<Value, String>),
    ) -> Result<bool, String> {
        let state = self
            .running
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(&id.to_string())
            .cloned();
        let Some(state) = state else {
            return Ok(false);
        };
        // Even if cancellation won the response race, run the main-loop commit
        // closure so process-scoped input latches and worker ownership survive.
        // The worker receives a false acknowledgement and rolls back any
        // granted lease before its pending-start gate is released.
        let send_response = state.begin_send();
        let (adopted, committed) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(commit))
            .unwrap_or_else(|_| {
                (
                    false,
                    Err("unsupported: interaction start commit failed".into()),
                )
            });
        if !send_response {
            return Ok(false);
        }
        // The main loop will not dispatch another request until this write
        // returns. Release the operation gate before the success/error response
        // is visible so the caller's immediate follow-up action is accepted.
        let key = id.to_string();
        if adopted {
            self.release_interaction_start_owner(&key, &state);
        }
        let mut result = match committed {
            Ok(value) => json!({"content":[{"type":"text","text":value.to_string()}]}),
            Err(error) => json!({"isError":true,"content":[{"type":"text","text":error}]}),
        };
        if modern {
            result["resultType"] = json!("complete");
            result["_meta"] = json!({"io.modelcontextprotocol/serverInfo":{"name":"spectrum","version":env!("CARGO_PKG_VERSION")}});
        }
        self.write_response(&json!({"jsonrpc":"2.0","id":id,"result":result}))?;
        // Written: the request is over for the client, which may send the next one at
        // once, so it leaves the running set now rather than when the worker exits.
        // (A failed write leaves it there, for the latch to cancel and roll back.)
        let mut running = self
            .running
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if running
            .get(&key)
            .is_some_and(|current| Arc::ptr_eq(current, &state))
        {
            running.remove(&key);
        }
        Ok(true)
    }

    /// Track a main-loop-coordinated task such as attaching a target. The task
    /// owns no Server state and must send its completion to the main loop; that
    /// loop claims the response before committing and writing it.
    pub fn start_target_attach_task(
        &mut self,
        id: Value,
        task: impl FnOnce(Arc<AtomicBool>) + Send + 'static,
    ) -> Result<(), String> {
        self.check_output_error()?;
        self.threads.retain(|thread| !thread.is_finished());
        if self.target_attach_running.swap(true, Ordering::AcqRel) {
            return Err("busy: a target attachment is already running".into());
        }
        let key = id.to_string();
        let cancelled = Arc::new(AtomicBool::new(false));
        let state = Arc::new(RequestState::new(Arc::clone(&cancelled)));
        if let Err(error) = self.register_request(key.clone(), Arc::clone(&state), false) {
            self.target_attach_running.store(false, Ordering::Release);
            return Err(error);
        }
        *self
            .target_attach_owner
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some((key.clone(), Arc::clone(&state)));
        let running = Arc::clone(&self.running);
        let target_attach_running = Arc::clone(&self.target_attach_running);
        let target_attach_owner = Arc::clone(&self.target_attach_owner);
        let task_state = Arc::clone(&state);
        let worker_key = key.clone();
        let worker = thread::Builder::new().spawn(move || {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                task(Arc::clone(&cancelled));
            }));
            let mut running = running.lock().unwrap_or_else(|error| error.into_inner());
            if running
                .get(&worker_key)
                .is_some_and(|current| Arc::ptr_eq(current, &task_state))
            {
                running.remove(&worker_key);
            }
            drop(running);
            let mut owner = target_attach_owner
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if owner.as_ref().is_some_and(|(owner_key, current)| {
                owner_key == &worker_key && Arc::ptr_eq(current, &task_state)
            }) {
                *owner = None;
                target_attach_running.store(false, Ordering::Release);
            }
        });
        match worker {
            Ok(worker) => {
                self.threads.push(worker);
                Ok(())
            }
            Err(error) => {
                let mut running = self.running.lock().unwrap_or_else(|e| e.into_inner());
                if running
                    .get(&key)
                    .is_some_and(|current| Arc::ptr_eq(current, &state))
                {
                    running.remove(&key);
                }
                drop(running);
                self.release_target_attach_owner(&key, &state);
                Err(format!(
                    "busy: target attachment worker could not start: {error}"
                ))
            }
        }
    }

    fn release_target_attach_owner(&self, key: &str, state: &Arc<RequestState>) {
        let mut owner = self
            .target_attach_owner
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if owner
            .as_ref()
            .is_some_and(|(owner_key, current)| owner_key == key && Arc::ptr_eq(current, state))
        {
            *owner = None;
            self.target_attach_running.store(false, Ordering::Release);
        }
    }

    /// Starts one cancellable request whose result is committed by the MCP main
    /// loop, without occupying the target-attachment slot or gating unrelated
    /// observations and input operations.
    pub fn start_target_list_task(
        &mut self,
        id: Value,
        task: impl FnOnce(Arc<AtomicBool>) + Send + 'static,
    ) -> Result<(), String> {
        self.check_output_error()?;
        self.threads.retain(|thread| !thread.is_finished());
        if self.target_list_running.swap(true, Ordering::AcqRel) {
            return Err("busy: a target list refresh is already running".into());
        }
        let key = id.to_string();
        let cancelled = Arc::new(AtomicBool::new(false));
        let state = Arc::new(RequestState::new(Arc::clone(&cancelled)));
        if let Err(error) = self.register_request(key.clone(), Arc::clone(&state), false) {
            self.target_list_running.store(false, Ordering::Release);
            return Err(error);
        }
        *self
            .target_list_owner
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some((key.clone(), Arc::clone(&state)));
        let running = Arc::clone(&self.running);
        let target_list_running = Arc::clone(&self.target_list_running);
        let target_list_owner = Arc::clone(&self.target_list_owner);
        let task_state = Arc::clone(&state);
        let worker_key = key.clone();
        let worker = thread::Builder::new().spawn(move || {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                task(Arc::clone(&cancelled));
            }));
            let mut running = running.lock().unwrap_or_else(|error| error.into_inner());
            if running
                .get(&worker_key)
                .is_some_and(|current| Arc::ptr_eq(current, &task_state))
            {
                running.remove(&worker_key);
            }
            drop(running);
            let mut owner = target_list_owner
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if owner.as_ref().is_some_and(|(owner_key, current)| {
                owner_key == &worker_key && Arc::ptr_eq(current, &task_state)
            }) {
                *owner = None;
                target_list_running.store(false, Ordering::Release);
            }
        });
        match worker {
            Ok(worker) => {
                self.threads.push(worker);
                Ok(())
            }
            Err(error) => {
                let mut running = self.running.lock().unwrap_or_else(|e| e.into_inner());
                if running
                    .get(&key)
                    .is_some_and(|current| Arc::ptr_eq(current, &state))
                {
                    running.remove(&key);
                }
                drop(running);
                self.release_target_list_owner(&key, &state);
                Err(format!("busy: target list worker could not start: {error}"))
            }
        }
    }

    fn release_target_list_owner(&self, key: &str, state: &Arc<RequestState>) {
        let mut owner = self
            .target_list_owner
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if owner
            .as_ref()
            .is_some_and(|(owner_key, current)| owner_key == key && Arc::ptr_eq(current, state))
        {
            *owner = None;
            self.target_list_running.store(false, Ordering::Release);
        }
    }

    /// Atomically wins against request cancellation, then commits the state
    /// change and response on the MCP main loop. A cancelled request never runs
    /// the commit closure.
    pub fn complete_target_attach(
        &self,
        id: &Value,
        modern: bool,
        commit: impl FnOnce() -> Result<Value, String>,
    ) -> Result<bool, String> {
        let state = self
            .running
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(&id.to_string())
            .cloned();
        let Some(state) = state else {
            return Ok(false);
        };
        if !state.begin_send() {
            return Ok(false);
        }

        let committed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(commit))
            .unwrap_or_else(|_| Err("unsupported: target attachment commit failed".into()));
        let mut result = match committed {
            Ok(value) => json!({"content":[{"type":"text","text":value.to_string()}]}),
            Err(error) => json!({"isError":true,"content":[{"type":"text","text":error}]}),
        };
        if modern {
            result["resultType"] = json!("complete");
            result["_meta"] = json!({"io.modelcontextprotocol/serverInfo":{"name":"spectrum","version":env!("CARGO_PKG_VERSION")}});
        }
        let key = id.to_string();
        self.running
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&key);
        self.release_target_attach_owner(&key, &state);
        self.write_response(&json!({"jsonrpc":"2.0","id":id,"result":result}))?;
        Ok(true)
    }

    /// Claims a target-list response against request cancellation, then runs its
    /// scope refresh on the MCP main loop and writes the terminal response.
    pub fn complete_target_list(
        &self,
        id: &Value,
        modern: bool,
        commit: impl FnOnce() -> Result<Value, String>,
    ) -> Result<bool, String> {
        let key = id.to_string();
        let state = self
            .running
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(&key)
            .cloned();
        let Some(state) = state else {
            return Ok(false);
        };
        if !state.begin_send() {
            return Ok(false);
        }

        let committed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(commit))
            .unwrap_or_else(|_| Err("unsupported: target list commit failed".into()));
        let mut result = match committed {
            Ok(value) => json!({"content":[{"type":"text","text":value.to_string()}]}),
            Err(error) => json!({"isError":true,"content":[{"type":"text","text":error}]}),
        };
        if modern {
            result["resultType"] = json!("complete");
            result["_meta"] = json!({"io.modelcontextprotocol/serverInfo":{"name":"spectrum","version":env!("CARGO_PKG_VERSION")}});
        }
        self.running
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&key);
        self.release_target_list_owner(&key, &state);
        self.write_response(&json!({"jsonrpc":"2.0","id":id,"result":result}))?;
        Ok(true)
    }

    /// Commits a target attachment and releases its request slot without writing
    /// a response. The main loop can then continue the original request under
    /// the same JSON-RPC ID in the same dispatch turn. Commit errors are written
    /// as the original request's terminal response; cancellation suppresses it.
    pub fn complete_target_attach_continuing(
        &self,
        id: &Value,
        modern: bool,
        commit: impl FnOnce() -> Result<(), String>,
    ) -> Result<bool, String> {
        let key = id.to_string();
        let state = self
            .running
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(&key)
            .cloned();
        let Some(state) = state else {
            return Ok(false);
        };
        if !state.begin_send() {
            return Ok(false);
        }

        let committed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(commit))
            .unwrap_or_else(|_| Err("unsupported: startup attachment commit failed".into()));
        let mut running = self
            .running
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if running
            .get(&key)
            .is_some_and(|current| Arc::ptr_eq(current, &state))
        {
            running.remove(&key);
        }
        drop(running);
        self.release_target_attach_owner(&key, &state);

        match committed {
            Ok(()) => Ok(true),
            Err(error) => {
                let mut result = json!({
                    "isError":true,
                    "content":[{"type":"text","text":error}]
                });
                if modern {
                    result["resultType"] = json!("complete");
                    result["_meta"] = json!({"io.modelcontextprotocol/serverInfo":{"name":"spectrum","version":env!("CARGO_PKG_VERSION")}});
                }
                self.write_response(&json!({"jsonrpc":"2.0","id":id,"result":result}))?;
                Ok(false)
            }
        }
    }

    fn start_task(
        &mut self,
        id: Value,
        modern: bool,
        is_input_action: bool,
        is_input_cancel: bool,
        before_start: Option<Box<dyn FnOnce() + Send + 'static>>,
        task: impl FnOnce(Arc<AtomicBool>) -> Result<Vec<Value>, String> + Send + 'static,
    ) -> Result<(), String> {
        self.check_output_error()?;
        self.threads.retain(|thread| !thread.is_finished());
        if is_input_action && self.input_action_running.swap(true, Ordering::AcqRel) {
            return Err("busy: an input action is already running".into());
        }
        let key = id.to_string();
        let cancelled = Arc::new(AtomicBool::new(false));
        let state = Arc::new(RequestState::new(Arc::clone(&cancelled)));
        if let Err(error) = self.register_request_with_cancel_slot(
            key.clone(),
            Arc::clone(&state),
            false,
            is_input_cancel,
        ) {
            if is_input_action {
                self.input_action_running.store(false, Ordering::Release);
            }
            if is_input_cancel {
                self.input_cancel_running.store(false, Ordering::Release);
            }
            return Err(error);
        }
        if let Some(before_start) = before_start {
            // Reserve the request ID and cancellation slot before committing the
            // interaction cancellation. The input loop cannot dispatch another
            // request until this callback returns.
            before_start();
        }
        let running = Arc::clone(&self.running);
        let output_error = Arc::clone(&self.output_error);
        let output = Arc::clone(&self.output);
        let input_action_running = Arc::clone(&self.input_action_running);
        let input_cancel_running = Arc::clone(&self.input_cancel_running);
        self.threads.push(thread::spawn(move || {
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                task(Arc::clone(&cancelled))
            }))
            .unwrap_or_else(|_| Err("unsupported: input worker failed".into()));
            if is_input_action {
                input_action_running.store(false, Ordering::Release);
            }
            if is_input_cancel {
                input_cancel_running.store(false, Ordering::Release);
            }
            let mut release = release_once(&running, &key, &state, || {});
            if !state.is_cancelled() {
                let result = match outcome {
                    Ok(content) => json!({"content":content}),
                    Err(error) => json!({"content":[{"type":"text","text":error}],"isError":true}),
                };
                send_result(
                    &output,
                    &output_error,
                    &running,
                    &state,
                    id,
                    modern,
                    result,
                    &mut release,
                );
            }
            release();
        }));
        Ok(())
    }

    /// Runs a `canvas_wait_message` on a worker. Only one runs per server: a second
    /// concurrent wait would see the same messages, so it is refused as `busy` instead of
    /// delivering them twice to one session. The wait is a plain wait: it commits nothing,
    /// and cancellation or the end of input stops it.
    pub fn start_canvas_wait(
        &mut self,
        id: Value,
        modern: bool,
        task: impl FnOnce(&AtomicBool) -> Result<Vec<Value>, String> + Send + 'static,
    ) -> Result<(), String> {
        self.check_output_error()?;
        self.threads.retain(|thread| !thread.is_finished());
        let key = id.to_string();
        let cancelled = Arc::new(AtomicBool::new(false));
        let state = Arc::new(RequestState::wait(Arc::clone(&cancelled)));
        {
            // A cancelled wait no longer counts, so a harness may call again at once
            // while its worker is still noticing the cancellation.
            let mut slot = self.canvas_wait.lock().unwrap_or_else(|e| e.into_inner());
            if slot.as_ref().is_some_and(|other| !other.is_cancelled()) {
                return Err("busy: another canvas_wait_message is already running".into());
            }
            self.register_request(key.clone(), Arc::clone(&state), false)?;
            *slot = Some(Arc::clone(&state));
        }
        let running = Arc::clone(&self.running);
        let output_error = Arc::clone(&self.output_error);
        let output = Arc::clone(&self.output);
        let canvas_wait = Arc::clone(&self.canvas_wait);
        self.threads.push(thread::spawn(move || {
            let outcome =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| task(&cancelled)))
                    .unwrap_or_else(|_| Err("unsupported: canvas wait failed".into()));
            {
                let mut slot = canvas_wait.lock().unwrap_or_else(|e| e.into_inner());
                if slot.as_ref().is_some_and(|own| Arc::ptr_eq(own, &state)) {
                    *slot = None;
                }
            }
            let mut release = release_once(&running, &key, &state, || {});
            if !state.is_cancelled() {
                let result = match outcome {
                    Ok(content) => json!({"content":content}),
                    Err(error) => json!({"content":[{"type":"text","text":error}],"isError":true}),
                };
                send_result(
                    &output,
                    &output_error,
                    &running,
                    &state,
                    id,
                    modern,
                    result,
                    &mut release,
                );
            }
            release();
        }));
        Ok(())
    }

    pub fn start_display(&mut self, job: DisplayJob) -> Result<(), String> {
        self.start_display_task(job.id, job.modern, move |cancelled| match job.operation {
            DisplayOperation::Measure(options) => crate::mcp::run_display_measure(
                job.displays.into_iter().next().ok_or_else(|| {
                    "unsupported: display measurement target is unavailable".to_owned()
                })?,
                options,
                cancelled,
            ),
            DisplayOperation::Text(options) => crate::mcp::run_display_text(
                job.displays
                    .into_iter()
                    .next()
                    .ok_or_else(|| "unsupported: display text target is unavailable".to_owned())?,
                options,
                cancelled,
            ),
            DisplayOperation::Motion(options) => crate::mcp::run_display_motion(
                job.displays.into_iter().next().ok_or_else(|| {
                    "unsupported: display motion target is unavailable".to_owned()
                })?,
                options,
                cancelled,
            ),
            DisplayOperation::Images => crate::mcp::run_display_images(job.displays, cancelled),
        })
    }

    fn start_display_task(
        &mut self,
        id: Value,
        modern: bool,
        task: impl FnOnce(&AtomicBool) -> Result<Vec<Value>, String> + Send + 'static,
    ) -> Result<(), String> {
        self.check_output_error()?;
        self.threads.retain(|thread| !thread.is_finished());
        let key = id.to_string();
        let cancelled = Arc::new(AtomicBool::new(false));
        let state = Arc::new(RequestState::new(Arc::clone(&cancelled)));
        self.register_request(key.clone(), Arc::clone(&state), true)?;
        let running = Arc::clone(&self.running);
        let output_error = Arc::clone(&self.output_error);
        let output = Arc::clone(&self.output);
        let display_running = Arc::clone(&self.display_running);
        self.threads.push(thread::spawn(move || {
            let outcome =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| task(&cancelled)))
                    .unwrap_or_else(|_| Err("unsupported: display capture worker failed".into()));
            let mut release = release_once(&running, &key, &state, || {
                display_running.store(false, Ordering::Release);
            });
            if !state.is_cancelled() {
                let result = match outcome {
                    Ok(content) => json!({"content":content}),
                    Err(error) => json!({"content":[{"type":"text","text":error}],"isError":true}),
                };
                send_result(
                    &output,
                    &output_error,
                    &running,
                    &state,
                    id,
                    modern,
                    result,
                    &mut release,
                );
            }
            release();
        }));
        Ok(())
    }
    pub fn start_stable(&mut self, job: StableJob) -> Result<(), String> {
        self.check_output_error()?;
        self.threads.retain(|t| !t.is_finished());
        let key = job.id.to_string();
        let cancelled = Arc::new(AtomicBool::new(false));
        let state = Arc::new(RequestState::wait(Arc::clone(&cancelled)));
        self.register_request(key.clone(), Arc::clone(&state), false)?;
        let running = Arc::clone(&self.running);
        let output_error = Arc::clone(&self.output_error);
        let output = Arc::clone(&self.output);
        let window_lifecycle = Arc::clone(&self.window_lifecycle);
        self.threads.push(thread::spawn(move || {
            let clock = PollClock::after_initial_preflight(job.timeout);
            let mut last_answer = None;
            let outcome = loop {
                match wait_poll_start(&clock, &cancelled) {
                    WaitPollStart::Cancelled => break None,
                    WaitPollStart::TimedOut => {
                        if let Some(answer) = last_answer.take() {
                            break Some(Ok(timeout_wait_answer(answer, &clock)));
                        }
                        break Some(Err("busy: wait timed out before an observation was available".into()));
                    }
                    WaitPollStart::Continue => {}
                }
                let poll = with_scoped_session_poll(
                    &window_lifecycle,
                    &job.session,
                    &cancelled,
                    &clock,
                    || {
                        crate::mcp::check_scoped_window(&job.window, &job.allowed_processes)
                            .map(|_| ())
                    },
                    |session| {
                        let freshness = session.freshness();
                        if let CaptureState::Failed(error) = freshness.capture {
                            return Err(error.to_string());
                        }
                        if freshness.capture != CaptureState::Alive
                            || freshness.surface != Visibility::Visible
                        {
                            return Err(
                                "busy: the selected window is not visibly capturing".into(),
                            );
                        }
                        let surface = session.surface().map_err(|error| error.to_string())?;
                        if surface.generation != job.generation {
                            return Err(
                                "stale_reference: surface generation changed while waiting".into(),
                            );
                        }
                        let (changes, quiet) = session
                            .changes_since(job.frame, job.region)
                            .map_err(|error| error.to_string())?;
                        let current_drops = session.capture_drops();
                        if stability_has_loss(
                            changes.skipped_frame_ids,
                            job.capture_drops,
                            current_drops,
                        ) {
                            return Err(format!(
                                "busy: capture lost frames during stability wait ({}); retry with a fresh baseline",
                                loss_summary(
                                    changes.skipped_frame_ids,
                                    job.capture_drops,
                                    current_drops
                                )
                            ));
                        }
                        let observed_elapsed = clock.elapsed().as_millis();
                        let poll_age = session.freshness().since_last_poll_nanos;
                        let elapsed = clock.elapsed();
                        let quiet_ms = observed_quiet_ms(quiet, observed_elapsed, poll_age);
                        let met = condition_before_deadline(
                            quiet_ms >= u128::from(job.quiet),
                            elapsed,
                            job.timeout,
                        );
                        let answer = json!({
                            "met": met,
                            "quiet_ms": quiet_ms,
                            "waited_ms": elapsed.as_millis(),
                            "frame": changes.newest.0,
                            "changed": changes.area.is_some(),
                            "region_precision": "diff_tiles"
                        });
                        Ok((answer, met, elapsed))
                    },
                );
                match poll {
                    Ok(Some((answer, met, elapsed))) => {
                        if met || elapsed >= Duration::from_millis(job.timeout) {
                            break Some(Ok(answer));
                        }
                        last_answer = Some(answer);
                    }
                    Ok(None) => {
                        if let Some(answer) = last_answer.take() {
                            break Some(Ok(timeout_wait_answer(answer, &clock)));
                        }
                        break Some(Err("busy: wait timed out before an observation was available".into()));
                    }
                    Err(_) if cancelled.load(Ordering::Acquire) => break None,
                    Err(error) => break Some(Err(error)),
                }
                thread::sleep(Duration::from_millis(50));
            };
            let mut release = release_once(&running, &key, &state, || {});
            if let Some(outcome)=outcome {
                let (text,failed)=match outcome {Ok(value)=>{let failed=value["met"]!=true;(value.to_string(),failed)},Err(e)=>(e,true)};
                let result=json!({"content":[{"type":"text","text":text}],"isError":failed});
                send_result(
                    &output,
                    &output_error,
                    &running,
                    &state,
                    job.id,
                    job.modern,
                    result,
                    &mut release,
                );
            }
            release();
        }));
        Ok(())
    }
    pub fn start_text(&mut self, job: TextJob) -> Result<(), String> {
        self.check_output_error()?;
        self.threads.retain(|thread| !thread.is_finished());
        let key = job.id.to_string();
        let cancelled = Arc::new(AtomicBool::new(false));
        let state = Arc::new(RequestState::wait(Arc::clone(&cancelled)));
        self.register_request(key.clone(), Arc::clone(&state), false)?;
        let running = Arc::clone(&self.running);
        let output_error = Arc::clone(&self.output_error);
        let output = Arc::clone(&self.output);
        let platform_workers = Arc::clone(&self.platform_workers);
        let window_lifecycle = Arc::clone(&self.window_lifecycle);
        self.threads.push(thread::spawn(move || {
            let register_worker = platform_worker_registrar(platform_workers);
            let started = Instant::now();
            let mut last_frame = None;
            let mut frames_checked = 0u64;
            let outcome = loop {
                if cancelled.load(Ordering::Acquire) {
                    break None;
                }
            let poll = with_text_wait_poll(
                    &window_lifecycle,
                    &cancelled,
                    started,
                    job.timeout,
                    || {
                        let window = crate::mcp::check_scoped_window(
                            &job.window,
                            &job.allowed_processes,
                        )?;
                        let frame = {
                            let mut session = match lock_session(
                                &job.session,
                                &cancelled,
                                started,
                                job.timeout,
                            ) {
                                Ok(session) => session,
                                Err(LockWait::Cancelled) => {
                                    return Err("cancelled: text request was cancelled".into());
                                }
                                Err(LockWait::TimedOut) => {
                                    return Err(
                                        "busy: capture session remained locked until timeout"
                                            .into(),
                                    );
                                }
                            };
                            let freshness = session.freshness();
                            if let CaptureState::Failed(error) = freshness.capture {
                                return Err(error.to_string());
                            }
                            if freshness.surface != Visibility::Visible {
                                return Err("busy: the selected window is not visible".into());
                            }
                            session.image(None, None, Some(4 * 1024 * 1024))
                                .map_err(|error| error.to_string())?
                        };
                        let mut image = frame;
                        if last_frame == Some(image.source.id) {
                            return Ok(None);
                        }
                        let lines = spectrum_observe::redact::read_text_tracked(
                            &mut image,
                            true,
                            Some((window.id, Some((window.bounds.x, window.bounds.y)))),
                            |completion| {
                                register_worker(Arc::new(move || completion.is_finished()));
                            },
                            || {
                                if cancelled.load(Ordering::Acquire) {
                                    Err("cancelled: text request was cancelled".into())
                                } else {
                                    Ok(())
                                }
                            },
                        )
                        .map_err(|error| {
                            spectrum_observe::redact::text_error(error).to_string()
                        })?;
                        if cancelled.load(Ordering::Acquire) {
                            return Err("cancelled: text request was cancelled".into());
                        }
                        let current = crate::mcp::check_scoped_window(
                            &job.window,
                            &job.allowed_processes,
                        )?;
                        if current.bounds != window.bounds {
                            return Err(
                                "stale_reference: the designated window changed during observation"
                                    .into(),
                            );
                        }
                        let match_result = spectrum_observe::values::lines_json(
                            &lines,
                            None,
                            Some(&job.text),
                            true,
                        );
                        Ok(Some((image.source.id, match_result)))
                    },
                );
                let observation = match poll {
                    Ok(observation) => observation,
                    Err(_) if cancelled.load(Ordering::Acquire) => break None,
                    Err(error) => break Some(Err(error)),
                };
                if let Some((frame, match_result)) = observation {
                    let matched = match_result["matched"].as_u64().unwrap_or(0);
                    frames_checked += 1;
                    let elapsed = started.elapsed();
                    if condition_before_deadline(matched > 0, elapsed, job.timeout) {
                        break Some(Ok(text_wait_success(
                            &match_result,
                            frame,
                            frames_checked,
                            elapsed.as_millis(),
                        )));
                    }
                    last_frame = Some(frame);
                }
                let elapsed = started.elapsed();
                if elapsed >= Duration::from_millis(job.timeout) {
                    break Some(Ok(json!({"met":false,"frame":last_frame.map(|frame: FrameId| frame.0),"frames_checked":frames_checked,"waited_ms":elapsed.as_millis(),"source":"ocr","meaning":"text was not recognized within the deadline; absence is not proven"})));
                }
                thread::sleep(Duration::from_millis(100));
            };
            let mut release = release_once(&running, &key, &state, || {});
            if let Some(outcome) = outcome {
                let (text, failed) = match outcome {
                    Ok(value) => {
                        let failed = value["met"] != true;
                        (value.to_string(), failed)
                    }
                    Err(error) => (error, true),
                };
                let result = json!({"content":[{"type":"text","text":text}],"isError":failed});
                send_result(
                    &output,
                    &output_error,
                    &running,
                    &state,
                    job.id,
                    job.modern,
                    result,
                    &mut release,
                );
            }
            release();
        }));
        Ok(())
    }
    pub fn start_element(&mut self, job: ElementJob) -> Result<(), String> {
        self.check_output_error()?;
        self.threads.retain(|t| !t.is_finished());
        let key = job.id.to_string();
        let cancelled = Arc::new(AtomicBool::new(false));
        let state = Arc::new(RequestState::wait(Arc::clone(&cancelled)));
        self.register_request(key.clone(), Arc::clone(&state), false)?;
        let running = Arc::clone(&self.running);
        let output_error = Arc::clone(&self.output_error);
        let output = Arc::clone(&self.output);
        let register_worker = platform_worker_registrar(Arc::clone(&self.platform_workers));
        let window_lifecycle = Arc::clone(&self.window_lifecycle);
        self.threads.push(thread::spawn(move || {
            let clock = PollClock::after_initial_preflight(job.timeout);
            let mut point_bounds = None;
            let mut last_answer = None;
            let outcome = loop {
                match wait_poll_start(&clock, &cancelled) {
                    WaitPollStart::Cancelled => break None,
                    WaitPollStart::TimedOut => {
                        if let Some(answer) = last_answer.take() {
                            break Some(Ok(timeout_wait_answer(answer, &clock)));
                        }
                        break Some(Err(
                            "busy: wait timed out before an observation was available".into(),
                        ));
                    }
                    WaitPollStart::Continue => {}
                }
                let poll = with_window_lifecycle_read(
                    &window_lifecycle,
                    &cancelled,
                    clock.started(),
                    job.timeout,
                    || {
                        read_element_tree_after_preflight(
                            &cancelled,
                            || {
                                let window = crate::mcp::check_scoped_window(
                                    &job.window,
                                    &job.allowed_processes,
                                )?;
                                clock.finish_window_preflight();
                                if clock.expired() {
                                    return Ok(None);
                                }
                                pin_element_wait_bounds(&job.query, &window, &mut point_bounds)?;
                                Ok(Some(window))
                            },
                            |window| {
                                let tree = spectrum_observe::access::tree_tracked(window.id, |completion| {
                                    register_worker(Arc::new(move || completion.is_finished()));
                                })
                                .map_err(|error| {
                                    spectrum_observe::access::platform_error(error).to_string()
                                })?;
                                if cancelled.load(Ordering::Acquire) {
                                    return Err("cancelled: element wait was cancelled".into());
                                }
                                let current = crate::mcp::check_scoped_window(
                                    &job.window,
                                    &job.allowed_processes,
                                )?;
                                if !element_window_unchanged(&current, &window) {
                                    return Err(
                                        "stale_reference: the designated window changed during observation"
                                            .into(),
                                    );
                                }
                                Ok((window, tree))
                            },
                        )
                    },
                );
                let observation = match poll {
                    Ok(Some(poll)) => poll,
                    Ok(None) => {
                        if let Some(answer) = last_answer.take() {
                            break Some(Ok(timeout_wait_answer(answer, &clock)));
                        }
                        break Some(Err(
                            "busy: wait timed out before an observation was available".into(),
                        ));
                    }
                    Err(_) if cancelled.load(Ordering::Acquire) => break None,
                    Err(error) => break Some(Err(error)),
                };
                let (window, tree) = observation;
                let answer = spectrum_observe::values::elements_json(&tree.nodes, (window.bounds.x,window.bounds.y), &job.query, true, tree.complete);
                let matched = answer["matched"].as_u64().unwrap_or(0);
                let complete = answer["complete"].as_bool().unwrap_or(false);
                let elapsed = clock.elapsed();
                let met = condition_before_deadline(element_condition(matched, complete, job.absent), elapsed, job.timeout);
                if met || elapsed >= Duration::from_millis(job.timeout) {
                    break Some(Ok(json!({"met":met,"matched":matched,"complete":complete,"condition":if job.absent {"absent"} else {"present"},"waited_ms":elapsed.as_millis(),"next":"elements"})));
                }
                last_answer = Some(json!({"met":false,"matched":matched,"complete":complete,"condition":if job.absent {"absent"} else {"present"},"waited_ms":elapsed.as_millis(),"next":"elements"}));
                thread::sleep(Duration::from_millis(100));
            };
            let mut release = release_once(&running, &key, &state, || {});
            if let Some(outcome)=outcome {
                let (text,failed)=match outcome { Ok(value)=>{let failed=value["met"]!=true;(value.to_string(),failed)},Err(e)=>(e,true) };
                let result=json!({"content":[{"type":"text","text":text}],"isError":failed});
                send_result(
                    &output,
                    &output_error,
                    &running,
                    &state,
                    job.id,
                    job.modern,
                    result,
                    &mut release,
                );
            }
            release();
        }));
        Ok(())
    }

    pub fn start_elements(&mut self, job: ElementsSnapshotJob) -> Result<(), String> {
        let id = job.id.clone();
        let modern = job.modern;
        self.start_elements_tracked_task(id, modern, move |cancelled, register_worker| {
            crate::mcp::run_attached_elements_observation(job, cancelled, register_worker)
        })
    }

    pub fn start_target_elements(&mut self, job: TargetElementsJob) -> Result<(), String> {
        let id = job.id.clone();
        let modern = job.modern;
        self.start_target_elements_tracked_task(id, modern, move |cancelled, register_worker| {
            crate::mcp::run_target_elements_observation(job, cancelled, register_worker)
        })
    }

    pub fn start_target_image(&mut self, job: TargetImageJob) -> Result<(), String> {
        let id = job.id.clone();
        let modern = job.modern;
        self.start_target_image_tracked_task(id, modern, move |cancelled, register_worker| {
            crate::mcp::run_target_image_observation(job, cancelled, register_worker)
        })
    }

    #[cfg(test)]
    fn start_target_image_task(
        &mut self,
        id: Value,
        modern: bool,
        task: impl FnOnce(&AtomicBool) -> Result<Vec<Value>, String> + Send + 'static,
    ) -> Result<(), String> {
        self.start_target_image_tracked_task(id, modern, move |cancelled, _register_worker| {
            task(cancelled)
        })
    }

    fn start_target_image_tracked_task(
        &mut self,
        id: Value,
        modern: bool,
        task: impl FnOnce(&AtomicBool, WorkerCompletionRegistrar) -> Result<Vec<Value>, String>
        + Send
        + 'static,
    ) -> Result<(), String> {
        if self
            .target_image
            .active
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err("busy: a stateless target image request is already running".into());
        }
        if self
            .image_running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            self.target_image.active.store(false, Ordering::Release);
            return Err(
                "busy: an attached image, measure, filmstrip, or target image observation is already running"
                    .into(),
            );
        }
        self.target_image
            .outer_finished
            .store(false, Ordering::Release);
        self.target_image
            .platform_workers
            .store(0, Ordering::Release);
        let result =
            self.start_tracked_observation_task(id, modern, ObservationSlot::TargetImage, task);
        if result.is_err() {
            self.target_image.active.store(false, Ordering::Release);
            self.image_running.store(false, Ordering::Release);
        }
        result
    }

    #[cfg(test)]
    fn start_target_elements_task(
        &mut self,
        id: Value,
        modern: bool,
        task: impl FnOnce(&AtomicBool) -> Result<Vec<Value>, String> + Send + 'static,
    ) -> Result<(), String> {
        self.start_target_elements_tracked_task(id, modern, move |cancelled, _register_worker| {
            task(cancelled)
        })
    }

    fn start_target_elements_tracked_task(
        &mut self,
        id: Value,
        modern: bool,
        task: impl FnOnce(&AtomicBool, WorkerCompletionRegistrar) -> Result<Vec<Value>, String>
        + Send
        + 'static,
    ) -> Result<(), String> {
        if self
            .target_elements
            .active
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err("busy: a stateless target elements query is already running".into());
        }
        self.target_elements
            .outer_finished
            .store(false, Ordering::Release);
        self.target_elements
            .platform_worker_active
            .store(false, Ordering::Release);
        let result =
            self.start_tracked_observation_task(id, modern, ObservationSlot::TargetElements, task);
        if result.is_err() {
            self.target_elements.active.store(false, Ordering::Release);
        }
        result
    }

    #[cfg(test)]
    fn start_elements_task(
        &mut self,
        id: Value,
        modern: bool,
        task: impl FnOnce(&AtomicBool) -> Result<Vec<Value>, String> + Send + 'static,
    ) -> Result<(), String> {
        self.start_elements_tracked_task(id, modern, move |cancelled, _register_worker| {
            task(cancelled)
        })
    }

    fn start_elements_tracked_task(
        &mut self,
        id: Value,
        modern: bool,
        task: impl FnOnce(&AtomicBool, WorkerCompletionRegistrar) -> Result<Vec<Value>, String>
        + Send
        + 'static,
    ) -> Result<(), String> {
        self.start_tracked_observation_task(id, modern, ObservationSlot::Elements, task)
    }

    pub fn start_attached_image(&mut self, request: AttachedImageRequest) -> Result<(), String> {
        let id = request.id.clone();
        let modern = request.modern;
        self.start_attached_image_task(id, modern, move |cancelled, register_worker| {
            crate::mcp::run_attached_image_request_observation(request, cancelled, register_worker)
        })
    }

    pub fn start_attached_motion(&mut self, request: AttachedMotionRequest) -> Result<(), String> {
        let id = request.id.clone();
        let modern = request.modern;
        self.start_attached_motion_task(id, modern, move |cancelled| {
            crate::mcp::run_attached_motion_observation(request, cancelled)
        })
    }

    fn start_attached_motion_task(
        &mut self,
        id: Value,
        modern: bool,
        task: impl FnOnce(&AtomicBool) -> Result<Vec<Value>, String> + Send + 'static,
    ) -> Result<(), String> {
        if self
            .motion_running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err("busy: an attached motion observation is already running".into());
        }
        let result = self.start_tracked_observation_task(
            id,
            modern,
            ObservationSlot::Motion,
            move |cancelled, _register_worker| task(cancelled),
        );
        if result.is_err() {
            self.motion_running.store(false, Ordering::Release);
        }
        result
    }

    pub fn start_attached_filmstrip(
        &mut self,
        request: AttachedFilmstripRequest,
    ) -> Result<(), String> {
        let id = request.id.clone();
        let modern = request.modern;
        self.start_attached_filmstrip_task(id, modern, move |cancelled, register_worker| {
            crate::mcp::run_attached_filmstrip_request_observation(
                request,
                cancelled,
                register_worker,
            )
        })
    }

    fn start_attached_filmstrip_task(
        &mut self,
        id: Value,
        modern: bool,
        task: impl FnOnce(&AtomicBool, WorkerCompletionRegistrar) -> Result<Vec<Value>, String>
        + Send
        + 'static,
    ) -> Result<(), String> {
        if self
            .image_running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err(
                "busy: an attached image, measure, or filmstrip observation is already running"
                    .into(),
            );
        }
        let result =
            self.start_tracked_observation_task(id, modern, ObservationSlot::Filmstrip, task);
        if result.is_err() {
            self.image_running.store(false, Ordering::Release);
        }
        result
    }

    fn start_attached_image_task(
        &mut self,
        id: Value,
        modern: bool,
        task: impl FnOnce(&AtomicBool, WorkerCompletionRegistrar) -> Result<Vec<Value>, String>
        + Send
        + 'static,
    ) -> Result<(), String> {
        if self
            .image_running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err(
                "busy: an attached image, measure, or filmstrip observation is already running"
                    .into(),
            );
        }
        let result = self.start_tracked_observation_task(id, modern, ObservationSlot::Image, task);
        if result.is_err() {
            self.image_running.store(false, Ordering::Release);
        }
        result
    }

    pub fn start_attached_text(&mut self, request: AttachedTextRequest) -> Result<(), String> {
        let id = request.id.clone();
        let modern = request.modern;
        self.start_attached_text_task(id, modern, move |cancelled, register_worker| {
            crate::mcp::run_attached_text_request_observation(request, cancelled, register_worker)
        })
    }

    fn start_attached_text_task(
        &mut self,
        id: Value,
        modern: bool,
        task: impl FnOnce(&AtomicBool, WorkerCompletionRegistrar) -> Result<Vec<Value>, String>
        + Send
        + 'static,
    ) -> Result<(), String> {
        if self
            .text_running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err("busy: an attached text observation is already running".into());
        }
        let result = self.start_tracked_observation_task(id, modern, ObservationSlot::Text, task);
        if result.is_err() {
            self.text_running.store(false, Ordering::Release);
        }
        result
    }

    fn start_tracked_observation_task(
        &mut self,
        id: Value,
        modern: bool,
        slot: ObservationSlot,
        task: impl FnOnce(&AtomicBool, WorkerCompletionRegistrar) -> Result<Vec<Value>, String>
        + Send
        + 'static,
    ) -> Result<(), String> {
        self.check_output_error()?;
        self.threads.retain(|thread| !thread.is_finished());
        let key = id.to_string();
        let cancelled = Arc::new(AtomicBool::new(false));
        let state = Arc::new(RequestState::new(Arc::clone(&cancelled)));
        self.register_request(key.clone(), Arc::clone(&state), false)?;
        let running = Arc::clone(&self.running);
        let output_error = Arc::clone(&self.output_error);
        let output = Arc::clone(&self.output);
        self.elements_running.fetch_add(1, Ordering::AcqRel);
        let elements_running = Arc::clone(&self.elements_running);
        let platform_workers = Arc::clone(&self.platform_workers);
        let image_running = Arc::clone(&self.image_running);
        let motion_running = Arc::clone(&self.motion_running);
        let text_running = Arc::clone(&self.text_running);
        let target_elements = Arc::clone(&self.target_elements);
        let target_image = Arc::clone(&self.target_image);
        self.threads.push(thread::spawn(move || {
            let base_register_worker = platform_worker_registrar(platform_workers);
            let register_worker = if matches!(slot, ObservationSlot::TargetElements) {
                let target_elements = Arc::clone(&target_elements);
                Arc::new(move |is_finished: WorkerCompletionCheck| {
                    target_elements
                        .platform_worker_active
                        .store(true, Ordering::Release);
                    let target_elements = Arc::clone(&target_elements);
                    base_register_worker(Arc::new(move || {
                        let finished = is_finished();
                        if finished {
                            target_elements
                                .platform_worker_active
                                .store(false, Ordering::Release);
                            if target_elements.outer_finished.load(Ordering::Acquire) {
                                target_elements.active.store(false, Ordering::Release);
                            }
                        }
                        finished
                    }));
                }) as WorkerCompletionRegistrar
            } else if matches!(slot, ObservationSlot::TargetImage) {
                let target_image = Arc::clone(&target_image);
                Arc::new(move |is_finished: WorkerCompletionCheck| {
                    target_image.platform_workers.fetch_add(1, Ordering::AcqRel);
                    let target_image = Arc::clone(&target_image);
                    let completion_observed = Arc::new(AtomicBool::new(false));
                    base_register_worker(Arc::new(move || {
                        let finished = is_finished();
                        if finished && !completion_observed.swap(true, Ordering::AcqRel) {
                            let remaining = target_image
                                .platform_workers
                                .fetch_sub(1, Ordering::AcqRel)
                                .saturating_sub(1);
                            if remaining == 0 && target_image.outer_finished.load(Ordering::Acquire)
                            {
                                target_image.active.store(false, Ordering::Release);
                            }
                        }
                        finished
                    }));
                }) as WorkerCompletionRegistrar
            } else {
                base_register_worker
            };
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                task(&cancelled, register_worker)
            }))
            .unwrap_or_else(|_| {
                Err(match slot {
                    ObservationSlot::Elements => "unsupported: elements worker failed",
                    ObservationSlot::TargetElements => "unsupported: target elements worker failed",
                    ObservationSlot::TargetImage => "unsupported: target image worker failed",
                    ObservationSlot::Image => "unsupported: attached image worker failed",
                    ObservationSlot::Filmstrip => "unsupported: attached filmstrip worker failed",
                    ObservationSlot::Motion => "unsupported: attached motion worker failed",
                    ObservationSlot::Text => "unsupported: attached text worker failed",
                }
                .into())
            });
            let mut release = release_once(&running, &key, &state, || {
                elements_running.fetch_sub(1, Ordering::Release);
                match slot {
                    ObservationSlot::Elements => {}
                    ObservationSlot::TargetElements => {
                        target_elements
                            .outer_finished
                            .store(true, Ordering::Release);
                        if !target_elements
                            .platform_worker_active
                            .load(Ordering::Acquire)
                        {
                            target_elements.active.store(false, Ordering::Release);
                        }
                    }
                    ObservationSlot::TargetImage => {
                        target_image.outer_finished.store(true, Ordering::Release);
                        if target_image.platform_workers.load(Ordering::Acquire) == 0 {
                            target_image.active.store(false, Ordering::Release);
                        }
                        image_running.store(false, Ordering::Release);
                    }
                    ObservationSlot::Image | ObservationSlot::Filmstrip => {
                        image_running.store(false, Ordering::Release)
                    }
                    ObservationSlot::Motion => motion_running.store(false, Ordering::Release),
                    ObservationSlot::Text => text_running.store(false, Ordering::Release),
                }
            });
            if !state.is_cancelled() {
                let result = match outcome {
                    Ok(content) => json!({"content":content}),
                    Err(error) => json!({"content":[{"type":"text","text":error}],"isError":true}),
                };
                send_result(
                    &output,
                    &output_error,
                    &running,
                    &state,
                    id,
                    modern,
                    result,
                    &mut release,
                );
            }
            release();
        }));
        Ok(())
    }

    pub fn start_window(&mut self, job: WindowJob) -> Result<(), String> {
        self.check_output_error()?;
        self.threads.retain(|t| !t.is_finished());
        let key = job.id.to_string();
        let cancelled = Arc::new(AtomicBool::new(false));
        let state = Arc::new(RequestState::wait(Arc::clone(&cancelled)));
        self.register_request(key.clone(), Arc::clone(&state), false)?;
        let running = Arc::clone(&self.running);
        let output_error = Arc::clone(&self.output_error);
        let output = Arc::clone(&self.output);
        self.threads.push(thread::spawn(move || {
            let started = Instant::now();
            let outcome = loop {
                if cancelled.load(Ordering::Acquire) { break None; }
                let windows = match targets::list_task() {
                    Ok(windows) => windows,
                    Err(error) => break Some(Err(crate::mcp::window_discovery_error(error))),
                };
                let (count, identity_incomplete) = window_matches(&windows, &job);
                // A hidden window can change its title without being enumerated.
                // Its old title cannot safely rule it out of a title-based wait.
                let (known_hidden, known_unknown) = job.known_windows.iter()
                    .filter(|window| !window.blocked
                        && job.pid.is_none_or(|pid| window.pid == Some(pid))
                        && crate::mcp::allowed_window(&job.allowed_processes, window))
                    .fold((0, 0), |(hidden, unknown), window| match known_window_hidden(window) {
                        Some(true) => (hidden + 1, unknown),
                        Some(false) => (hidden, unknown),
                        None => (hidden, unknown + 1),
                    });
                let elapsed = started.elapsed();
                let met = condition_before_deadline(if job.absent { window_absence_proven(count, known_hidden, known_unknown, identity_incomplete) } else { count > 0 }, elapsed, job.timeout);
                if met || elapsed >= Duration::from_millis(job.timeout) {
                    break Some(Ok(json!({"met":met,"matched":count,"known_hidden_possible":known_hidden,"known_identity_unknown":known_unknown,"identity_incomplete":identity_incomplete,"condition":if job.absent {"absent"} else {"present"},"waited_ms":elapsed.as_millis(),"next":"target_list"})));
                }
                thread::sleep(Duration::from_millis(50));
            };
            let mut release = release_once(&running, &key, &state, || {});
            if let Some(outcome) = outcome {
                let (text, failed) = match outcome { Ok(value) => { let failed = value["met"] != true; (value.to_string(), failed) }, Err(e) => (e, true) };
                let result = json!({"content":[{"type":"text","text":text}],"isError":failed});
                send_result(
                    &output,
                    &output_error,
                    &running,
                    &state,
                    job.id,
                    job.modern,
                    result,
                    &mut release,
                );
            }
            release();
        }));
        Ok(())
    }
    pub fn start(&mut self, job: Job) -> Result<(), String> {
        self.check_output_error()?;
        self.threads.retain(|t| !t.is_finished());
        let key = job.id.to_string();
        let cancelled = Arc::new(AtomicBool::new(false));
        let state = Arc::new(RequestState::wait(Arc::clone(&cancelled)));
        self.register_request(key.clone(), Arc::clone(&state), false)?;
        let running = Arc::clone(&self.running);
        let output_error = Arc::clone(&self.output_error);
        let output = Arc::clone(&self.output);
        let window_lifecycle = Arc::clone(&self.window_lifecycle);
        self.threads.push(thread::spawn(move || {
            let clock = PollClock::after_initial_preflight(job.timeout);
            let mut last_answer = None;
            let outcome = loop {
                match wait_poll_start(&clock, &cancelled) {
                    WaitPollStart::Cancelled => break None,
                    WaitPollStart::TimedOut => {
                        if let Some(answer) = last_answer.take() {
                            break Some(Ok((timeout_wait_answer(answer, &clock), false)));
                        }
                        break Some(Err(
                            "busy: wait timed out before an observation was available".into(),
                        ));
                    }
                    WaitPollStart::Continue => {}
                }
                let poll = with_scoped_session_poll(
                    &window_lifecycle,
                    &job.session,
                    &cancelled,
                    &clock,
                    || job.target_check.check(),
                    |session| observe(session, &job.track, job.region, job.quiet),
                );
                match poll {
                    Err(_) if cancelled.load(Ordering::Acquire) => break None,
                    Err(error) => break Some(Err(error)),
                    Ok(None) => {
                        if let Some(answer) = last_answer.take() {
                            break Some(Ok((timeout_wait_answer(answer, &clock), false)));
                        }
                        break Some(Err(
                            "busy: wait timed out before an observation was available".into(),
                        ));
                    }
                    Ok(Some(mut answer)) => {
                        let elapsed = clock.elapsed();
                        let met = condition_before_deadline(
                            response_wait_met(&answer),
                            elapsed,
                            job.timeout,
                        );
                        if met || elapsed >= Duration::from_millis(job.timeout) {
                            answer["met"] = json!(met);
                            answer["waited_ms"] = json!(elapsed.as_millis());
                            break Some(Ok((answer, met)));
                        }
                        last_answer = Some(answer);
                    }
                }
                thread::sleep(Duration::from_millis(50));
            };
            let mut release = release_once(&running, &key, &state, || {});
            if let Some(outcome) = outcome {
                let (text, failed) = match outcome {
                    Ok((value, met)) => (value.to_string(), !met),
                    Err(e) => (e, true),
                };
                let result = json!({"content":[{"type":"text","text":text}],"isError":failed});
                send_result(
                    &output,
                    &output_error,
                    &running,
                    &state,
                    job.id,
                    job.modern,
                    result,
                    &mut release,
                );
            }
            release();
        }));
        Ok(())
    }
}
impl Drop for Manager {
    fn drop(&mut self) {
        self.cancel_all();
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    #[test]
    fn wait_text_success_exposes_alternate_only_match_basis() {
        use super::text_wait_success;
        use spectrum_contracts::FrameId;
        use spectrum_observe::ocr::{Line, Word};

        let line = Line {
            words: vec![Word {
                text: "Cancel".into(),
                bounds: (10.0, 20.0, 40.0, 8.0),
            }],
            also: vec!["Save".into()],
        };
        let match_result = spectrum_observe::values::lines_json(&[line], None, Some("save"), true);
        let result = text_wait_success(&match_result, FrameId(7), 1, 15);

        assert_eq!(result["met"], true);
        assert_eq!(result["matched"], 1);
        assert_eq!(result["matched_primary_lines"], 0);
        assert_eq!(result["matched_alternate_lines"], 1);
        assert_eq!(result["frame"], 7);
        assert_eq!(result["source"], "ocr");
    }

    #[test]
    fn interaction_start_cancel_adopts_latches_and_success_releases_gate_before_write() {
        use super::{Manager, Output};
        use serde_json::json;
        use std::io::{self, Write};
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, Mutex, mpsc};
        use std::time::{Duration, Instant};

        struct InspectSink {
            bytes: Arc<Mutex<Vec<u8>>>,
            gate: Arc<Mutex<Option<Arc<AtomicBool>>>>,
            observed_gate: Arc<Mutex<Vec<bool>>>,
        }
        impl Write for InspectSink {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                if let Some(gate) = self.gate.lock().unwrap().as_ref() {
                    self.observed_gate
                        .lock()
                        .unwrap()
                        .push(gate.load(Ordering::Acquire));
                }
                self.bytes.lock().unwrap().extend_from_slice(data);
                Ok(data.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let bytes = Arc::new(Mutex::new(Vec::new()));
        let gate = Arc::new(Mutex::new(None));
        let observed_gate = Arc::new(Mutex::new(Vec::new()));
        let output: Output = Arc::new(Mutex::new(Box::new(InspectSink {
            bytes: Arc::clone(&bytes),
            gate: Arc::clone(&gate),
            observed_gate: Arc::clone(&observed_gate),
        })));
        let mut manager = Manager::new(output);
        *gate.lock().unwrap() = Some(Arc::clone(&manager.interaction_start_running));

        let cancelled_id = json!(811);
        let (entered_tx, entered_rx) = mpsc::channel();
        let (ack_tx, ack_rx) = mpsc::channel();
        manager
            .start_interaction_start_task(cancelled_id.clone(), move |_| {
                let _ = entered_tx.send(());
                let _ = ack_rx.recv_timeout(Duration::from_secs(2));
            })
            .unwrap();
        assert!(entered_rx.recv_timeout(Duration::from_secs(2)).is_ok());
        assert!(manager.interaction_start_running());

        let notification = json!({
            "jsonrpc":"2.0",
            "method":"notifications/cancelled",
            "params":{"requestId":cancelled_id}
        });
        assert!(crate::mcp::cancel_notification(&notification, &manager));
        let adopted = Arc::new(AtomicBool::new(false));
        let adopted_by_commit = Arc::clone(&adopted);
        assert!(
            !manager
                .complete_interaction_start(&cancelled_id, false, move || {
                    adopted_by_commit.store(true, Ordering::Release);
                    (true, Ok(json!({"interaction": 1})))
                })
                .unwrap()
        );
        assert!(
            adopted.load(Ordering::Acquire),
            "cancel must still adopt process latches"
        );
        assert!(
            manager.interaction_start_running(),
            "rollback gate stays held until worker ack"
        );
        assert!(
            bytes.lock().unwrap().is_empty(),
            "cancelled request has no response"
        );

        for (id, method, params) in [
            (
                812,
                "spectrum/host/finished_inventory",
                json!({"target_session":"x"}),
            ),
            (
                813,
                "spectrum/host/finished_interaction",
                json!({"target_session":"x","interaction":1}),
            ),
            (814, "spectrum/host/cancel_interaction", json!({})),
        ] {
            let request = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
            assert!(
                crate::mcp::in_flight_wait_gate_reply(&request, &manager).is_some(),
                "{method}"
            );
        }
        assert!(crate::mcp::in_flight_target_list_refresh_reply(
            &json!({"jsonrpc":"2.0","id":815,"method":"tools/call","params":{"name":"target_list","arguments":{}}}),
            &manager,
        )
        .is_some());
        ack_tx.send(false).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while manager.interaction_start_running() || manager.is_running(&cancelled_id) {
            assert!(
                Instant::now() < deadline,
                "cancelled start did not roll back and release its gate"
            );
            std::thread::sleep(Duration::from_millis(5));
        }

        let success_id = json!(816);
        let (success_entered_tx, success_entered_rx) = mpsc::channel();
        let (success_ack_tx, success_ack_rx) = mpsc::channel();
        manager
            .start_interaction_start_task(success_id.clone(), move |_| {
                let _ = success_entered_tx.send(());
                let _ = success_ack_rx.recv_timeout(Duration::from_secs(2));
            })
            .unwrap();
        assert!(
            success_entered_rx
                .recv_timeout(Duration::from_secs(2))
                .is_ok()
        );
        assert!(
            manager
                .complete_interaction_start(&success_id, false, || {
                    (true, Ok(json!({"interaction": 2})))
                })
                .unwrap()
        );
        let observed = observed_gate.lock().unwrap();
        assert!(!observed.is_empty());
        assert!(
            observed.iter().all(|released| !released),
            "the gate must be released before response bytes become visible"
        );
        assert!(!manager.interaction_start_running());
        success_ack_tx.send(true).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while manager.is_running(&success_id) {
            assert!(
                Instant::now() < deadline,
                "successful start worker did not exit after ack"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        manager.threads.retain(|thread| !thread.is_finished());
        let reply: serde_json::Value =
            serde_json::from_slice(bytes.lock().unwrap().as_slice()).unwrap();
        assert_eq!(reply["id"], success_id);
        assert_eq!(reply["result"]["content"][0]["text"], "{\"interaction\":2}");
    }

    #[test]
    fn cancellation_before_send_commit_suppresses_response() {
        use super::{Output, OutputError, RequestState, Running, send_result};
        use std::collections::HashMap;
        use std::io::{self, Write};
        use std::sync::{Arc, Mutex, atomic::AtomicBool};

        struct Sink(Arc<Mutex<Vec<u8>>>);
        impl Write for Sink {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(data);
                Ok(data.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let bytes = Arc::new(Mutex::new(Vec::new()));
        let output: Output = Arc::new(Mutex::new(Box::new(Sink(Arc::clone(&bytes)))));
        let output_error: OutputError = Arc::new(Mutex::new(None));
        let running: Running = Arc::new(Mutex::new(HashMap::new()));
        let state = Arc::new(RequestState::new(Arc::new(AtomicBool::new(false))));
        let held_output = output.lock().unwrap();
        let writer_state = Arc::clone(&state);
        let writer_output = Arc::clone(&output);
        let writer_error = Arc::clone(&output_error);
        let writer_running = Arc::clone(&running);
        let writer = std::thread::spawn(move || {
            send_result(
                &writer_output,
                &writer_error,
                &writer_running,
                &writer_state,
                serde_json::json!(1),
                false,
                serde_json::json!({"content": []}),
                &mut || {},
            );
        });

        // The output is unavailable, so cancellation wins before the send commit
        // regardless of whether the writer has reached the mutex yet.
        state.cancel();
        drop(held_output);
        writer.join().unwrap();
        assert!(bytes.lock().unwrap().is_empty());
    }

    #[test]
    fn deferred_target_commit_wins_before_response_write() {
        use super::{Manager, Output};
        use serde_json::json;
        use std::io::Write;
        use std::sync::atomic::{AtomicBool, Ordering};

        struct CommitCheckingWriter {
            committed: Arc<AtomicBool>,
            saw_commit: Arc<AtomicBool>,
            bytes: Arc<Mutex<Vec<u8>>>,
        }
        impl Write for CommitCheckingWriter {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                if !bytes.is_empty() && self.committed.load(Ordering::Acquire) {
                    self.saw_commit.store(true, Ordering::Release);
                }
                self.bytes
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let committed = Arc::new(AtomicBool::new(false));
        let saw_commit = Arc::new(AtomicBool::new(false));
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let output: Output = Arc::new(Mutex::new(Box::new(CommitCheckingWriter {
            committed: Arc::clone(&committed),
            saw_commit: Arc::clone(&saw_commit),
            bytes: Arc::clone(&bytes),
        })));
        let mut manager = Manager::new(output);
        let (release, released) = std::sync::mpsc::sync_channel(1);
        let (started, started_rx) = std::sync::mpsc::sync_channel(1);
        manager
            .start_target_attach_task(json!(901), move |_| {
                let _ = started.send(());
                let _ = released.recv();
            })
            .unwrap();
        started_rx.recv().unwrap();

        let committed_by_closure = Arc::clone(&committed);
        assert!(
            manager
                .complete_target_attach(&json!(901), false, move || {
                    committed_by_closure.store(true, Ordering::Release);
                    Ok(json!({"attached":true}))
                })
                .unwrap()
        );
        assert!(saw_commit.load(Ordering::Acquire));
        assert!(!manager.target_attach_running());
        let output = String::from_utf8(bytes.lock().unwrap().clone()).unwrap();
        let reply: serde_json::Value = serde_json::from_str(output.trim()).unwrap();
        let content = reply["result"]["content"][0]["text"].as_str().unwrap();
        assert!(content.contains("\"attached\":true"));

        release.send(()).unwrap();
    }

    #[test]
    fn deferred_target_commit_does_not_run_after_cancellation() {
        use super::{Manager, Output};
        use serde_json::json;
        use std::sync::atomic::{AtomicBool, Ordering};

        let output: Output = Arc::new(Mutex::new(Box::new(Vec::<u8>::new())));
        let mut manager = Manager::new(output);
        let (release, released) = std::sync::mpsc::sync_channel(1);
        let (started, started_rx) = std::sync::mpsc::sync_channel(1);
        manager
            .start_target_attach_task(json!(902), move |_| {
                let _ = started.send(());
                let _ = released.recv();
            })
            .unwrap();
        started_rx.recv().unwrap();
        manager.cancel(&json!(902));

        let committed = Arc::new(AtomicBool::new(false));
        let committed_by_closure = Arc::clone(&committed);
        assert!(
            !manager
                .complete_target_attach(&json!(902), false, move || {
                    committed_by_closure.store(true, Ordering::Release);
                    Ok(json!({"attached":true}))
                })
                .unwrap()
        );
        assert!(!committed.load(Ordering::Acquire));
        assert!(manager.target_attach_running());
        release.send(()).unwrap();
    }

    #[test]
    fn late_target_attach_cleanup_cannot_clear_a_newer_slot_owner() {
        use super::{Manager, Output};
        use serde_json::json;

        let output: Output = Arc::new(Mutex::new(Box::new(Vec::<u8>::new())));
        let mut manager = Manager::new(output);
        let (release_old, released_old) = std::sync::mpsc::sync_channel(1);
        let (old_started, old_started_rx) = std::sync::mpsc::sync_channel(1);
        manager
            .start_target_attach_task(json!(903), move |_| {
                let _ = old_started.send(());
                let _ = released_old.recv();
            })
            .unwrap();
        old_started_rx.recv().unwrap();
        assert!(
            manager
                .complete_target_attach(&json!(903), false, || Ok(json!({"attached":true})))
                .unwrap()
        );
        assert!(!manager.target_attach_running());

        let (release_new, released_new) = std::sync::mpsc::sync_channel(1);
        let (new_started, new_started_rx) = std::sync::mpsc::sync_channel(1);
        manager
            .start_target_attach_task(json!(904), move |_| {
                let _ = new_started.send(());
                let _ = released_new.recv();
            })
            .unwrap();
        new_started_rx.recv().unwrap();
        assert!(manager.target_attach_running());

        release_old.send(()).unwrap();
        manager.threads.remove(0).join().unwrap();
        assert!(manager.target_attach_running());
        assert_eq!(
            manager
                .target_attach_owner
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .as_ref()
                .map(|(id, _)| id.as_str()),
            Some("904")
        );

        manager.cancel(&json!(904));
        release_new.send(()).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while manager.target_attach_running() {
            assert!(
                std::time::Instant::now() < deadline,
                "newer attach owner did not release its slot"
            );
            std::thread::yield_now();
        }
        assert!(!manager.target_attach_running());
    }

    #[test]
    fn late_target_attach_cleanup_cannot_remove_reused_request_id() {
        use super::{Manager, Output};
        use serde_json::json;

        let output: Output = Arc::new(Mutex::new(Box::new(Vec::<u8>::new())));
        let mut manager = Manager::new(output);
        let (release_old, released_old) = std::sync::mpsc::sync_channel(1);
        let (old_started, old_started_rx) = std::sync::mpsc::sync_channel(1);
        manager
            .start_target_attach_task(json!(905), move |_| {
                let _ = old_started.send(());
                let _ = released_old.recv();
            })
            .unwrap();
        old_started_rx.recv().unwrap();
        assert!(
            manager
                .complete_target_attach(&json!(905), false, || Ok(json!({"attached":true})))
                .unwrap()
        );

        let (release_new, released_new) = std::sync::mpsc::sync_channel(1);
        let (new_started, new_started_rx) = std::sync::mpsc::sync_channel(1);
        manager
            .start_target_attach_task(json!(905), move |_| {
                let _ = new_started.send(());
                let _ = released_new.recv();
            })
            .unwrap();
        new_started_rx.recv().unwrap();

        release_old.send(()).unwrap();
        manager.threads.remove(0).join().unwrap();
        assert!(manager.is_running(&json!(905)));
        assert!(manager.target_attach_running());
        assert_eq!(
            manager
                .target_attach_owner
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .as_ref()
                .map(|(id, _)| id.as_str()),
            Some("905")
        );

        manager.cancel(&json!(905));
        release_new.send(()).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while manager.target_attach_running() {
            assert!(
                std::time::Instant::now() < deadline,
                "reused request ID owner did not finish"
            );
            std::thread::yield_now();
        }
        assert!(!manager.is_running(&json!(905)));
    }

    struct FailingWriter {
        bytes: Arc<Mutex<Vec<u8>>>,
        bytes_before_error: Option<usize>,
        fail_flush: bool,
    }

    impl std::io::Write for FailingWriter {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            if let Some(remaining) = &mut self.bytes_before_error {
                if *remaining == 0 {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::BrokenPipe,
                        "injected write failure",
                    ));
                }
                let written = (*remaining).min(data.len());
                self.bytes
                    .lock()
                    .unwrap()
                    .extend_from_slice(&data[..written]);
                *remaining -= written;
                Ok(written)
            } else {
                self.bytes.lock().unwrap().extend_from_slice(data);
                Ok(data.len())
            }
        }

        fn flush(&mut self) -> std::io::Result<()> {
            if self.fail_flush {
                Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "injected flush failure",
                ))
            } else {
                Ok(())
            }
        }
    }

    fn run_async_output_failure_test(bytes_before_error: Option<usize>, fail_flush: bool) {
        use super::{Manager, Output, RequestState, send_result};
        use serde_json::json;
        use std::sync::{Arc, Mutex, atomic::AtomicBool};
        use std::time::{Duration, Instant};

        let bytes = Arc::new(Mutex::new(Vec::new()));
        let output: Output = Arc::new(Mutex::new(Box::new(FailingWriter {
            bytes: Arc::clone(&bytes),
            bytes_before_error,
            fail_flush,
        })));
        let mut manager = Manager::new(output);
        // Model a start_* call whose preflight succeeded just before another
        // worker encounters the fatal output error.
        manager.check_output_error().unwrap();
        manager
            .start_display_task(json!(40), false, |_| {
                Ok(vec![json!({"type":"text","text":"first"})])
            })
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while manager.any_running() {
            assert!(
                Instant::now() < deadline,
                "failed writer task did not finish"
            );
            std::thread::sleep(Duration::from_millis(5));
        }

        let first_output = bytes.lock().unwrap().clone();
        assert!(
            !first_output.is_empty(),
            "writer fault did not follow output bytes"
        );
        let failure = manager.check_output_error().unwrap_err();
        if fail_flush {
            assert!(failure.contains("flush"), "{failure}");
            assert!(first_output.ends_with(b"\n"));
        } else {
            assert!(failure.contains("write"), "{failure}");
            assert!(!first_output.ends_with(b"\n"));
        }

        let delayed_state = Arc::new(RequestState::new(Arc::new(AtomicBool::new(false))));
        assert!(
            manager
                .register_request("delayed".into(), Arc::clone(&delayed_state), false)
                .is_err()
        );
        assert!(!manager.is_running(&json!("delayed")));

        let later_state = RequestState::new(Arc::new(AtomicBool::new(false)));
        send_result(
            &manager.output,
            &manager.output_error,
            &manager.running,
            &later_state,
            json!(41),
            false,
            json!({"content": []}),
            &mut || {},
        );
        assert!(
            manager
                .start_display_task(json!(42), false, |_| Ok(Vec::new()))
                .is_err()
        );
        assert_eq!(
            manager.write_response(&json!({"id":43})),
            Err(failure.clone())
        );
        assert_eq!(*bytes.lock().unwrap(), first_output);
        assert_eq!(manager.check_output_error(), Err(failure));
    }

    #[test]
    fn async_partial_write_failure_is_latched_and_stops_future_output() {
        run_async_output_failure_test(Some(12), false);
    }

    #[test]
    fn async_flush_failure_is_latched_and_stops_future_output() {
        run_async_output_failure_test(None, true);
    }

    fn wait_for_output_error_lock(output_error: &super::OutputError) {
        use std::sync::TryLockError;
        use std::time::{Duration, Instant};

        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match output_error.try_lock() {
                Ok(guard) => drop(guard),
                Err(TryLockError::WouldBlock) => return,
                Err(TryLockError::Poisoned(error)) => {
                    panic!("output error lock was poisoned: {error}")
                }
            }
            assert!(
                Instant::now() < deadline,
                "operation did not acquire the output error latch"
            );
            std::thread::yield_now();
        }
    }

    #[test]
    fn registration_wins_the_latch_race_and_is_cancelled_from_snapshot() {
        use super::{Manager, Output, RequestState, latch_output_failure};
        use serde_json::json;
        use std::sync::{Arc, Mutex, atomic::AtomicBool, mpsc};
        use std::time::Duration;

        let output: Output = Arc::new(Mutex::new(Box::new(std::io::sink())));
        let manager = Manager::new(output);
        let state = Arc::new(RequestState::new(Arc::new(AtomicBool::new(false))));
        let held_running = manager.running.lock().unwrap();

        std::thread::scope(|scope| {
            let (registered_tx, registered_rx) = mpsc::channel();
            let register_state = Arc::clone(&state);
            let manager_ref = &manager;
            scope.spawn(move || {
                let result =
                    manager_ref.register_request(json!(101).to_string(), register_state, false);
                let _ = registered_tx.send(result);
            });

            // Hold `running` so registration has to retain `output_error`.
            // Observing that lock makes the next interleaving deterministic.
            wait_for_output_error_lock(&manager.output_error);
            let (latched_tx, latched_rx) = mpsc::channel();
            let manager_ref = &manager;
            scope.spawn(move || {
                latch_output_failure(
                    "injected output failure".into(),
                    &manager_ref.output_error,
                    &manager_ref.running,
                );
                let _ = latched_tx.send(());
            });

            drop(held_running);
            assert_eq!(
                registered_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
                Ok(())
            );
            latched_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        });

        assert!(manager.is_running(&json!(101)));
        assert!(
            state.is_cancelled(),
            "latch snapshot missed the registered worker"
        );
    }

    #[test]
    fn latch_wins_the_registration_race_and_rejects_the_worker() {
        use super::{Manager, Output, RequestState, latch_output_failure};
        use serde_json::json;
        use std::sync::{Arc, Mutex, atomic::AtomicBool, mpsc};
        use std::time::Duration;

        let output: Output = Arc::new(Mutex::new(Box::new(std::io::sink())));
        let manager = Manager::new(output);
        let state = Arc::new(RequestState::new(Arc::new(AtomicBool::new(false))));
        let held_running = manager.running.lock().unwrap();

        std::thread::scope(|scope| {
            let (latched_tx, latched_rx) = mpsc::channel();
            let manager_ref = &manager;
            scope.spawn(move || {
                latch_output_failure(
                    "injected output failure".into(),
                    &manager_ref.output_error,
                    &manager_ref.running,
                );
                let _ = latched_tx.send(());
            });

            // The latch owns `output_error` while blocked on `running`; a later
            // registration must wait and then observe the stored failure.
            wait_for_output_error_lock(&manager.output_error);
            let (registered_tx, registered_rx) = mpsc::channel();
            let register_state = Arc::clone(&state);
            let manager_ref = &manager;
            scope.spawn(move || {
                let result =
                    manager_ref.register_request(json!(102).to_string(), register_state, false);
                let _ = registered_tx.send(result);
            });

            drop(held_running);
            latched_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            assert_eq!(
                registered_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
                Err("injected output failure".into())
            );
        });

        assert!(!manager.is_running(&json!(102)));
        assert!(
            !state.is_cancelled(),
            "rejected worker was unexpectedly registered"
        );
    }

    #[test]
    fn cancellation_during_response_write_keeps_line_intact_and_id_reserved() {
        use super::Manager;
        use std::io::{self, Write};
        use std::sync::{Arc, Mutex, mpsc};
        use std::time::{Duration, Instant};

        struct GatedWriter {
            bytes: Arc<Mutex<Vec<u8>>>,
            started: Option<mpsc::Sender<()>>,
            release: mpsc::Receiver<()>,
        }
        impl Write for GatedWriter {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                let prefix_len = data.len().min(8);
                self.bytes
                    .lock()
                    .unwrap()
                    .extend_from_slice(&data[..prefix_len]);
                if let Some(started) = self.started.take() {
                    let _ = started.send(());
                    self.release.recv().map_err(|_| {
                        io::Error::new(io::ErrorKind::BrokenPipe, "test gate closed")
                    })?;
                }
                self.bytes
                    .lock()
                    .unwrap()
                    .extend_from_slice(&data[prefix_len..]);
                Ok(data.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let bytes = Arc::new(Mutex::new(Vec::new()));
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let output = Arc::new(Mutex::new(Box::new(GatedWriter {
            bytes: Arc::clone(&bytes),
            started: Some(started_tx),
            release: release_rx,
        }) as Box<dyn Write + Send>));
        let mut manager = Manager::new(output);
        let id = serde_json::json!(31);
        manager
            .start_display_task(id.clone(), false, |_| {
                Ok(vec![serde_json::json!({"type":"text","text":"complete"})])
            })
            .unwrap();

        let write_started = started_rx.recv_timeout(Duration::from_secs(2)).is_ok();
        let still_reserved = manager.is_running(&id);
        let (cancelled_tx, cancelled_rx) = mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                manager.cancel(&id);
                let _ = cancelled_tx.send(());
            });
            let cancel_returned_while_write_blocked =
                cancelled_rx.recv_timeout(Duration::from_secs(2)).is_ok();
            // Always release the writer before asserting, so a failed assertion
            // cannot strand the Manager's worker during Drop.
            let _ = release_tx.send(());
            assert!(write_started, "response writer did not reach the gate");
            assert!(
                cancel_returned_while_write_blocked,
                "cancel waited for the in-progress response write"
            );
            assert!(
                still_reserved,
                "request ID was reusable during its response write"
            );
        });

        let deadline = Instant::now() + Duration::from_secs(2);
        while manager.any_running() {
            assert!(Instant::now() < deadline, "response worker did not finish");
            std::thread::sleep(Duration::from_millis(5));
        }
        let response = String::from_utf8(bytes.lock().unwrap().clone()).unwrap();
        assert!(response.ends_with('\n'));
        let reply: serde_json::Value = serde_json::from_str(response.trim_end()).unwrap();
        assert_eq!(reply["id"], id);
        assert_eq!(reply["result"]["content"][0]["text"], "complete");

        manager
            .start_display_task(id.clone(), false, |_| {
                Ok(vec![serde_json::json!({"type":"text","text":"reused"})])
            })
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while manager.any_running() {
            assert!(
                Instant::now() < deadline,
                "reused request ID did not finish"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        let output = String::from_utf8(bytes.lock().unwrap().clone()).unwrap();
        let replies = output
            .lines()
            .map(serde_json::from_str::<serde_json::Value>)
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(replies.len(), 2);
        assert_eq!(replies[1]["id"], id);
        assert_eq!(replies[1]["result"]["content"][0]["text"], "reused");
    }

    #[test]
    fn cancelled_elements_worker_keeps_id_and_target_gate_until_query_returns() {
        use super::Manager;
        use serde_json::json;
        use std::io::{self, Cursor, Write};
        use std::sync::{Arc, Mutex, mpsc};
        use std::time::{Duration, Instant};

        struct Sink(Arc<Mutex<Vec<u8>>>);
        impl Write for Sink {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(data);
                Ok(data.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let bytes = Arc::new(Mutex::new(Vec::new()));
        let output = Arc::new(Mutex::new(
            Box::new(Sink(Arc::clone(&bytes))) as Box<dyn Write + Send>
        ));
        let mut manager = Manager::new(output);
        let id = json!(41);
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let (cancel_seen_tx, cancel_seen_rx) = mpsc::channel();
        manager
            .start_elements_task(id.clone(), false, move |cancelled| {
                let _ = entered_tx.send(());
                release_rx
                    .recv_timeout(Duration::from_secs(2))
                    .map_err(|_| "test query gate timed out".to_owned())?;
                let _ = cancel_seen_tx.send(cancelled.load(std::sync::atomic::Ordering::Acquire));
                Ok(vec![
                    json!({"type":"text","text":"cancelled result must not be sent"}),
                ])
            })
            .unwrap();

        let entered = entered_rx.recv_timeout(Duration::from_secs(2)).is_ok();
        let id_reserved = manager.is_running(&id);
        let duplicate = manager.start_elements_task(id.clone(), false, |_| Ok(Vec::new()));
        let target_change = crate::mcp::in_flight_wait_gate_reply(
            &json!({"jsonrpc":"2.0","id":42,"method":"tools/call","params":{"name":"target_detach","arguments":{}}}),
            &manager,
        );
        let close_window = crate::mcp::in_flight_wait_gate_reply(
            &json!({"jsonrpc":"2.0","id":43,"method":"tools/call","params":{"name":"launch_close_window","arguments":{"target_ref":"window:1"}}}),
            &manager,
        );

        let notification =
            br#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":41}}"#
                .to_vec();
        let mut input = Cursor::new([notification, b"\n".to_vec()].concat());
        let processed = crate::mcp::read_mcp_line(&mut input, || manager.check_output_error())
            .ok()
            .flatten()
            .and_then(|line| serde_json::from_slice::<serde_json::Value>(&line).ok())
            .is_some_and(|message| crate::mcp::cancel_notification(&message, &manager));
        let remains_reserved_after_cancel = manager.is_running(&id);

        // Always release the simulated non-interruptible UIA call before assertions.
        let _ = release_tx.send(());
        let cancel_seen = cancel_seen_rx
            .recv_timeout(Duration::from_secs(2))
            .unwrap_or(false);
        let deadline = Instant::now() + Duration::from_secs(2);
        while manager.any_running() || manager.threads.iter().any(|thread| !thread.is_finished()) {
            assert!(
                Instant::now() < deadline,
                "cancelled elements worker did not finish"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        manager.threads.retain(|thread| !thread.is_finished());

        assert!(entered, "elements worker did not start");
        assert!(
            id_reserved,
            "request ID was not reserved while the query ran"
        );
        assert_eq!(
            duplicate.unwrap_err(),
            "busy: request id is already running"
        );
        assert!(
            target_change
                .is_some_and(|reply| reply.to_string().contains("busy: cancel or finish waits"))
        );
        assert!(
            close_window.is_some_and(|reply| reply
                .to_string()
                .contains("busy: an attached-window observation is still active")),
            "closing a launched window was allowed during an attached elements request"
        );
        assert!(
            processed,
            "stdio cancellation notification was not dispatched"
        );
        assert!(
            remains_reserved_after_cancel,
            "cancellation released the ID before the worker exited"
        );
        assert!(
            cancel_seen,
            "worker did not observe cancellation after the gated query"
        );
        assert!(
            manager.threads.is_empty(),
            "completed worker handle was not reaped"
        );
        assert!(
            bytes.lock().unwrap().is_empty(),
            "cancelled query emitted a response"
        );

        manager
            .start_elements_task(id.clone(), false, |_| {
                Ok(vec![json!({"type":"text","text":"reused"})])
            })
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while manager.any_running() {
            assert!(
                Instant::now() < deadline,
                "reused request ID did not finish"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        let response = String::from_utf8(bytes.lock().unwrap().clone()).unwrap();
        let replies = response
            .lines()
            .map(serde_json::from_str::<serde_json::Value>)
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0]["id"], id);
        assert_eq!(replies[0]["result"]["content"][0]["text"], "reused");
    }

    #[test]
    fn cancelled_motion_worker_suppresses_output_and_releases_observation_slot() {
        use super::Manager;
        use serde_json::json;
        use std::io::{self, Write};
        use std::sync::{Arc, Mutex, mpsc};
        use std::time::{Duration, Instant};

        struct Sink(Arc<Mutex<Vec<u8>>>);
        impl Write for Sink {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(data);
                Ok(data.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let bytes = Arc::new(Mutex::new(Vec::new()));
        let output = Arc::new(Mutex::new(
            Box::new(Sink(Arc::clone(&bytes))) as Box<dyn Write + Send>
        ));
        let mut manager = Manager::new(output);
        let id = json!(177);
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        manager
            .start_attached_motion_task(id.clone(), false, move |_cancelled| {
                let _ = entered_tx.send(());
                release_rx
                    .recv_timeout(Duration::from_secs(2))
                    .map_err(|_| "test motion gate timed out".to_owned())?;
                Ok(vec![json!({"type":"text","text":"must be suppressed"})])
            })
            .unwrap();

        assert!(entered_rx.recv_timeout(Duration::from_secs(2)).is_ok());
        assert!(manager.attached_motion_running());
        assert!(manager.elements_observation_running());
        assert!(crate::mcp::in_flight_wait_gate_reply(
            &json!({"jsonrpc":"2.0","id":178,"method":"tools/call","params":{"name":"motion","arguments":{}}}),
            &manager,
        )
        .is_some());
        assert!(crate::mcp::in_flight_wait_gate_reply(
            &json!({"jsonrpc":"2.0","id":179,"method":"tools/call","params":{"name":"target_detach","arguments":{}}}),
            &manager,
        )
        .is_some());
        assert!(crate::mcp::in_flight_wait_gate_reply(
            &json!({"jsonrpc":"2.0","id":180,"method":"tools/call","params":{"name":"launch_close_window","arguments":{"target_ref":"window:1"}}}),
            &manager,
        )
        .is_some());
        assert!(crate::mcp::in_flight_input_action_reply(
            &json!({"jsonrpc":"2.0","id":181,"method":"tools/call","params":{"name":"click","arguments":{}}}),
            &manager,
        )
        .is_none(), "motion must not add a new input-action busy gate");
        manager.cancel(&id);
        let _ = release_tx.send(());

        let deadline = Instant::now() + Duration::from_secs(2);
        while manager.is_running(&id)
            || manager.attached_motion_running()
            || manager.threads.iter().any(|thread| !thread.is_finished())
        {
            assert!(Instant::now() < deadline, "motion task did not clean up");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!manager.elements_observation_running());
        assert!(!manager.any_running());
        assert!(bytes.lock().unwrap().is_empty(), "cancelled output escaped");
    }

    #[test]
    fn cancelled_target_elements_keeps_ref_and_input_gates_until_query_returns() {
        use super::Manager;
        use serde_json::json;
        use std::io::{self, Cursor, Write};
        use std::sync::{Arc, Mutex, mpsc};
        use std::time::{Duration, Instant};

        struct Sink(Arc<Mutex<Vec<u8>>>);
        impl Write for Sink {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(data);
                Ok(data.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let bytes = Arc::new(Mutex::new(Vec::new()));
        let output = Arc::new(Mutex::new(
            Box::new(Sink(Arc::clone(&bytes))) as Box<dyn Write + Send>
        ));
        let mut manager = Manager::new(output);
        let id = json!(61);
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let (cancel_seen_tx, cancel_seen_rx) = mpsc::channel();
        manager
            .start_target_elements_task(id.clone(), false, move |cancelled| {
                let _ = entered_tx.send(());
                release_rx
                    .recv_timeout(Duration::from_secs(2))
                    .map_err(|_| "test target elements gate timed out".to_owned())?;
                let _ = cancel_seen_tx.send(cancelled.load(std::sync::atomic::Ordering::Acquire));
                Ok(vec![json!({"type":"text","text":"cancelled result"})])
            })
            .unwrap();

        let entered = entered_rx.recv_timeout(Duration::from_secs(2)).is_ok();
        let reserved = manager.is_running(&id);
        let target_list = crate::mcp::in_flight_target_list_refresh_reply(
            &json!({"jsonrpc":"2.0","id":62,"method":"tools/call","params":{"name":"target_list","arguments":{}}}),
            &manager,
        );
        let target_change = crate::mcp::in_flight_wait_gate_reply(
            &json!({"jsonrpc":"2.0","id":63,"method":"tools/call","params":{"name":"target_detach","arguments":{}}}),
            &manager,
        );
        let close_window = crate::mcp::in_flight_wait_gate_reply(
            &json!({"jsonrpc":"2.0","id":70,"method":"tools/call","params":{"name":"launch_close_window","arguments":{"target_ref":"fixture:1"}}}),
            &manager,
        );
        let input_start = crate::mcp::in_flight_input_action_reply(
            &json!({"jsonrpc":"2.0","id":64,"method":"tools/call","params":{"name":"interaction_start","arguments":{}}}),
            &manager,
        );
        let duplicate = crate::mcp::in_flight_target_elements_reply(
            &json!({"jsonrpc":"2.0","id":65,"method":"tools/call","params":{"name":"target_elements","arguments":{}}}),
            &manager,
        );
        let status_allowed = crate::mcp::in_flight_wait_gate_reply(
            &json!({"jsonrpc":"2.0","id":66,"method":"tools/call","params":{"name":"scope_status","arguments":{}}}),
            &manager,
        )
        .is_none();
        let notification =
            br#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":61}}"#
                .to_vec();
        let mut input = Cursor::new([notification, b"\n".to_vec()].concat());
        let cancellation_processed =
            crate::mcp::read_mcp_line(&mut input, || manager.check_output_error())
                .ok()
                .flatten()
                .and_then(|line| serde_json::from_slice::<serde_json::Value>(&line).ok())
                .is_some_and(|message| crate::mcp::cancel_notification(&message, &manager));
        let retained_after_cancel = manager.is_running(&id);

        let _ = release_tx.send(());
        let cancel_seen = cancel_seen_rx
            .recv_timeout(Duration::from_secs(2))
            .unwrap_or(false);
        let deadline = Instant::now() + Duration::from_secs(2);
        while manager.any_running() || manager.threads.iter().any(|thread| !thread.is_finished()) {
            assert!(
                Instant::now() < deadline,
                "target elements worker did not finish"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        manager.threads.retain(|thread| !thread.is_finished());

        assert!(entered, "target elements worker did not start");
        assert!(reserved, "target elements request ID was not reserved");
        assert!(
            target_list.is_some(),
            "target_list could invalidate the pinned ref"
        );
        assert!(
            target_change.is_some(),
            "target mutation was allowed in flight"
        );
        assert!(
            close_window.is_some(),
            "window close was allowed during UIA"
        );
        assert!(
            input_start.is_some(),
            "input could start during the UIA query"
        );
        assert!(
            duplicate.is_some(),
            "a concurrent target_elements query was allowed"
        );
        assert!(
            status_allowed,
            "read-only scope status was unnecessarily gated"
        );
        assert!(
            cancellation_processed,
            "cancel notification was not dispatched"
        );
        assert!(
            retained_after_cancel,
            "cancellation released the request ID early"
        );
        assert!(
            cancel_seen,
            "worker did not observe cancellation after the query"
        );
        assert!(
            !manager.target_elements_running(),
            "target-elements slot stayed busy"
        );
        assert!(
            bytes.lock().unwrap().is_empty(),
            "cancelled target elements query emitted a response"
        );
    }

    #[test]
    fn target_elements_keeps_ref_gate_until_late_platform_worker_exits() {
        use super::Manager;
        use serde_json::json;
        use std::io::{self, Write};
        use std::sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
        };
        use std::time::{Duration, Instant};

        struct Sink(Arc<Mutex<Vec<u8>>>);
        impl Write for Sink {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(data);
                Ok(data.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let bytes = Arc::new(Mutex::new(Vec::new()));
        let output = Arc::new(Mutex::new(
            Box::new(Sink(Arc::clone(&bytes))) as Box<dyn Write + Send>
        ));
        let mut manager = Manager::new(output);
        let id = json!(67);
        let platform_finished = Arc::new(AtomicBool::new(false));
        let completion_state = Arc::clone(&platform_finished);
        manager
            .start_target_elements_tracked_task(id.clone(), false, move |_cancelled, register| {
                register(Arc::new(move || completion_state.load(Ordering::Acquire)));
                Err("busy: no answer within 2 s".into())
            })
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(2);
        while manager.is_running(&id) || manager.threads.iter().any(|thread| !thread.is_finished())
        {
            assert!(
                Instant::now() < deadline,
                "target-elements wrapper did not finish"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            manager.any_running(),
            "late platform worker lost its lifecycle gate"
        );
        assert!(
            manager.target_elements_running(),
            "late worker released the target ref gate"
        );
        assert!(
            crate::mcp::in_flight_target_list_refresh_reply(
                &json!({"jsonrpc":"2.0","id":68,"method":"tools/call","params":{"name":"target_list","arguments":{}}}),
                &manager,
            )
            .is_some(),
            "target_list refreshed the reference while UIA was still running"
        );
        assert!(
            crate::mcp::in_flight_input_action_reply(
                &json!({"jsonrpc":"2.0","id":69,"method":"tools/call","params":{"name":"click","arguments":{}}}),
                &manager,
            )
            .is_some(),
            "input started before the UIA worker exited"
        );

        platform_finished.store(true, Ordering::Release);
        assert!(
            !manager.target_elements_running(),
            "finished platform worker kept the ref gate"
        );
        assert!(
            crate::mcp::in_flight_target_list_refresh_reply(
                &json!({"jsonrpc":"2.0","id":68,"method":"tools/call","params":{"name":"target_list","arguments":{}}}),
                &manager,
            )
            .is_none(),
            "target_list remained gated after the UIA worker exited"
        );
        assert!(
            bytes
                .lock()
                .unwrap()
                .windows(b"no answer within 2 s".len())
                .any(|window| window == b"no answer within 2 s")
        );
    }

    #[test]
    fn timed_out_uia_worker_keeps_target_gate_after_request_completion() {
        use super::Manager;
        use serde_json::json;
        use std::io::{self, Write};
        use std::sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
        };
        use std::time::{Duration, Instant};

        struct Sink(Arc<Mutex<Vec<u8>>>);
        impl Write for Sink {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(data);
                Ok(data.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let bytes = Arc::new(Mutex::new(Vec::new()));
        let output = Arc::new(Mutex::new(
            Box::new(Sink(Arc::clone(&bytes))) as Box<dyn Write + Send>
        ));
        let mut manager = Manager::new(output);
        let id = json!(51);
        let uia_finished = Arc::new(AtomicBool::new(false));
        let completion_state = Arc::clone(&uia_finished);
        manager
            .start_elements_tracked_task(id.clone(), false, move |_cancelled, register| {
                register(Arc::new(move || completion_state.load(Ordering::Acquire)));
                Err("busy: no answer within 5 s".into())
            })
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(2);
        while manager.is_running(&id) {
            assert!(Instant::now() < deadline, "wrapper response did not finish");
            std::thread::sleep(Duration::from_millis(5));
        }
        while manager.threads.iter().any(|thread| !thread.is_finished()) {
            assert!(Instant::now() < deadline, "request worker did not exit");
            std::thread::sleep(Duration::from_millis(5));
        }

        let response = String::from_utf8(bytes.lock().unwrap().clone()).unwrap();
        assert!(response.contains("no answer within 5 s"));
        assert!(!manager.is_running(&id), "request ID remained reserved");
        manager.cancel(&id);
        assert!(manager.any_running(), "pending UIA worker lost its gate");
        let target_change = crate::mcp::in_flight_wait_gate_reply(
            &json!({"jsonrpc":"2.0","id":52,"method":"tools/call","params":{"name":"scope_end","arguments":{}}}),
            &manager,
        );
        assert!(target_change.is_some(), "scope mutation was not gated");
        let close_window = crate::mcp::in_flight_wait_gate_reply(
            &json!({"jsonrpc":"2.0","id":56,"method":"tools/call","params":{"name":"launch_close_window","arguments":{"target_ref":"window:1"}}}),
            &manager,
        );
        assert!(
            close_window.is_some_and(|reply| reply
                .to_string()
                .contains("busy: an attached-window observation is still active")),
            "closing a window was allowed while the timed-out UIA worker was still active"
        );

        uia_finished.store(true, Ordering::Release);
        assert!(!manager.any_running(), "completed UIA worker kept its gate");
        assert!(crate::mcp::in_flight_wait_gate_reply(
            &json!({"jsonrpc":"2.0","id":52,"method":"tools/call","params":{"name":"scope_end","arguments":{}}}),
            &manager,
        )
        .is_none());
        assert!(crate::mcp::in_flight_wait_gate_reply(
            &json!({"jsonrpc":"2.0","id":56,"method":"tools/call","params":{"name":"launch_close_window","arguments":{"target_ref":"window:1"}}}),
            &manager,
        )
        .is_none());
    }

    #[test]
    fn cancelled_attached_image_keeps_id_until_cleanup_and_tracks_late_uia_worker() {
        use super::Manager;
        use serde_json::json;
        use std::io::{self, Cursor, Write};
        use std::sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
            mpsc,
        };
        use std::time::{Duration, Instant};

        struct Sink(Arc<Mutex<Vec<u8>>>);
        impl Write for Sink {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(data);
                Ok(data.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let bytes = Arc::new(Mutex::new(Vec::new()));
        let output = Arc::new(Mutex::new(
            Box::new(Sink(Arc::clone(&bytes))) as Box<dyn Write + Send>
        ));
        let mut manager = Manager::new(output);
        let id = json!(81);
        let uia_finished = Arc::new(AtomicBool::new(false));
        let worker_finished = Arc::clone(&uia_finished);
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        manager
            .start_attached_image_task(id.clone(), false, move |cancelled, register| {
                register(Arc::new(move || worker_finished.load(Ordering::Acquire)));
                let _ = entered_tx.send(());
                release_rx
                    .recv_timeout(Duration::from_secs(2))
                    .map_err(|_| "test image gate timed out".to_owned())?;
                let _cancelled = cancelled.load(Ordering::Acquire);
                Ok(vec![json!({"type":"image","data":"must be suppressed"})])
            })
            .unwrap();

        let entered = entered_rx.recv_timeout(Duration::from_secs(2)).is_ok();
        let id_reserved = manager.is_running(&id);
        let image_slot_reserved = manager.attached_image_running();
        let notification =
            br#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":81}}"#
                .to_vec();
        let mut input = Cursor::new([notification, b"\n".to_vec()].concat());
        let cancellation_processed =
            crate::mcp::read_mcp_line(&mut input, || manager.check_output_error())
                .ok()
                .flatten()
                .and_then(|line| serde_json::from_slice::<serde_json::Value>(&line).ok())
                .is_some_and(|message| crate::mcp::cancel_notification(&message, &manager));
        let remains_reserved = manager.is_running(&id);
        let measure_busy = crate::mcp::in_flight_attached_image_reply(
            &json!({"jsonrpc":"2.0","id":82,"method":"tools/call","params":{"name":"measure","arguments":{}}}),
            &manager,
        );
        let blocked_input = [
            "interaction_start",
            "focus",
            "click",
            "type",
            "key",
            "scroll",
            "hover",
            "drag",
            "interaction_batch",
        ]
            .into_iter()
            .all(|name| {
                crate::mcp::in_flight_input_action_reply(
                    &json!({"jsonrpc":"2.0","id":84,"method":"tools/call","params":{"name":name,"arguments":{}}}),
                    &manager,
                )
                .is_some_and(|reply| reply.to_string().contains("before starting input"))
            });
        let allowed_cleanup = ["interaction_finish", "interaction_cancel", "scope_status"]
            .into_iter()
            .all(|name| {
                crate::mcp::in_flight_input_action_reply(
                    &json!({"jsonrpc":"2.0","id":85,"method":"tools/call","params":{"name":name,"arguments":{}}}),
                    &manager,
                )
                .is_none()
            });

        let _ = release_tx.send(());
        let deadline = Instant::now() + Duration::from_secs(2);
        while manager.is_running(&id) || manager.threads.iter().any(|thread| !thread.is_finished())
        {
            assert!(
                Instant::now() < deadline,
                "cancelled image worker did not finish"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        manager.threads.retain(|thread| !thread.is_finished());

        assert!(entered, "image worker did not start");
        assert!(
            id_reserved,
            "image request ID was not reserved while running"
        );
        assert!(
            image_slot_reserved,
            "image slot was not reserved while running"
        );
        assert!(
            cancellation_processed,
            "MCP cancellation was not dispatched"
        );
        assert!(
            remains_reserved,
            "cancel released the ID before worker cleanup"
        );
        assert!(
            measure_busy.is_some(),
            "measure did not share the image slot"
        );
        assert!(blocked_input, "new input was allowed during image masking");
        assert!(
            allowed_cleanup,
            "image blocking rejected cleanup/status calls"
        );
        assert!(
            !manager.is_running(&id),
            "image request ID was not released at cleanup"
        );
        assert!(
            !manager.attached_image_running(),
            "image slot survived request cleanup"
        );
        assert!(
            manager.any_running(),
            "late UIA worker lost its completion gate"
        );
        assert!(
            crate::mcp::in_flight_wait_gate_reply(
                &json!({"jsonrpc":"2.0","id":83,"method":"tools/call","params":{"name":"target_detach","arguments":{}}}),
                &manager,
            )
            .is_some(),
            "target change was not gated while the late UIA worker remained active"
        );
        assert!(
            bytes.lock().unwrap().is_empty(),
            "cancelled image emitted a response"
        );

        uia_finished.store(true, Ordering::Release);
        assert!(
            !manager.any_running(),
            "completed UIA worker kept its lifecycle gate"
        );
    }

    #[test]
    fn attached_filmstrip_shares_image_slot_and_tracks_late_uia_worker() {
        use super::Manager;
        use serde_json::json;
        use std::io::{self, Write};
        use std::sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
            mpsc,
        };
        use std::time::{Duration, Instant};

        struct Sink(Arc<Mutex<Vec<u8>>>);
        impl Write for Sink {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(data);
                Ok(data.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let output = Arc::new(Mutex::new(
            Box::new(Sink(Arc::new(Mutex::new(Vec::new())))) as Box<dyn Write + Send>
        ));
        let mut manager = Manager::new(output);
        let id = json!(121);
        let uia_finished = Arc::new(AtomicBool::new(false));
        let worker_finished = Arc::clone(&uia_finished);
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        manager
            .start_attached_filmstrip_task(id.clone(), false, move |_cancelled, register| {
                register(Arc::new(move || worker_finished.load(Ordering::Acquire)));
                let _ = entered_tx.send(());
                release_rx
                    .recv_timeout(Duration::from_secs(2))
                    .map_err(|_| "test filmstrip gate timed out".to_owned())?;
                Ok(vec![json!({"type":"image","data":"sheet"})])
            })
            .unwrap();

        assert!(entered_rx.recv_timeout(Duration::from_secs(2)).is_ok());
        assert!(manager.attached_image_running());
        assert!(crate::mcp::in_flight_attached_image_reply(
            &json!({"jsonrpc":"2.0","id":122,"method":"tools/call","params":{"name":"image","arguments":{}}}),
            &manager,
        )
        .is_some());
        assert!(crate::mcp::in_flight_input_action_reply(
            &json!({"jsonrpc":"2.0","id":123,"method":"tools/call","params":{"name":"click","arguments":{}}}),
            &manager,
        )
        .is_some());

        let _ = release_tx.send(());
        let deadline = Instant::now() + Duration::from_secs(2);
        while manager.is_running(&id) || manager.threads.iter().any(|thread| !thread.is_finished())
        {
            assert!(
                Instant::now() < deadline,
                "filmstrip request did not finish"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        manager.threads.retain(|thread| !thread.is_finished());

        assert!(!manager.attached_image_running());
        assert!(
            manager.any_running(),
            "late UIA worker lost its lifecycle gate"
        );
        assert!(crate::mcp::in_flight_wait_gate_reply(
            &json!({"jsonrpc":"2.0","id":124,"method":"tools/call","params":{"name":"scope_end","arguments":{}}}),
            &manager,
        )
        .is_some());
        uia_finished.store(true, Ordering::Release);
        assert!(!manager.any_running());
    }

    #[test]
    fn wait_text_tracks_uia_per_poll_and_after_outer_cancellation() {
        use super::{Manager, RequestState, platform_worker_registrar, with_text_wait_poll};
        use serde_json::json;
        use std::io::{self, Write};
        use std::sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
        };
        use std::time::Instant;

        struct Sink;
        impl Write for Sink {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                Ok(data.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let output = Arc::new(Mutex::new(Box::new(Sink) as Box<dyn Write + Send>));
        let manager = Manager::new(output);
        let id = json!(201);
        let cancelled = Arc::new(AtomicBool::new(false));
        manager
            .register_request(
                id.to_string(),
                Arc::new(RequestState::new(Arc::clone(&cancelled))),
                false,
            )
            .unwrap();
        let register_worker = platform_worker_registrar(Arc::clone(&manager.platform_workers));

        // Exercise the same per-poll lifecycle helper used by start_text. The
        // completed first field lookup must not clear the running second one.
        let first_done = Arc::new(AtomicBool::new(true));
        let first_completion = Arc::clone(&first_done);
        let second_done = Arc::new(AtomicBool::new(false));
        let second_completion = Arc::clone(&second_done);
        let poll = with_text_wait_poll(
            &manager.window_lifecycle,
            &cancelled,
            Instant::now(),
            1_000,
            || {
                assert!(
                    manager.try_window_close_guard().is_err(),
                    "the lifecycle read guard must cover the poll"
                );
                register_worker(Arc::new(move || first_completion.load(Ordering::Acquire)));
                register_worker(Arc::new(move || second_completion.load(Ordering::Acquire)));
                Ok(())
            },
        );
        assert!(poll.is_ok());
        assert!(manager.elements_observation_running());

        let close = || {
            crate::mcp::in_flight_wait_gate_reply(
                &json!({"jsonrpc":"2.0","id":202,"method":"tools/call","params":{"name":"launch_close_window","arguments":{"target_ref":"window:1"}}}),
                &manager,
            )
        };
        assert!(close().is_some(), "active UIA field read must block close");

        // Once the UIA cycle ends, a normal polling gap does not keep the
        // launched window busy for the full wait timeout.
        second_done.store(true, Ordering::Release);
        assert!(close().is_none(), "an idle poll gap should permit close");

        let poll = with_text_wait_poll(
            &manager.window_lifecycle,
            &cancelled,
            Instant::now(),
            1_000,
            || {
                assert!(
                    manager.try_window_close_guard().is_err(),
                    "a close must not race a poll's target/UIA/OCR checks"
                );
                Ok(())
            },
        );
        assert!(poll.is_ok());
        assert!(manager.try_window_close_guard().is_ok());

        // A later UIA timeout can outlive the outer request. Cancellation
        // removes the request, but the platform completion token keeps close
        // and scope-end gated until the native call actually exits.
        let late_done = Arc::new(AtomicBool::new(false));
        let late_completion = Arc::clone(&late_done);
        register_worker(Arc::new(move || late_completion.load(Ordering::Acquire)));
        manager.cancel(&id);
        manager
            .running
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&id.to_string());
        assert!(close().is_some());
        assert!(crate::mcp::in_flight_wait_gate_reply(
            &json!({"jsonrpc":"2.0","id":203,"method":"tools/call","params":{"name":"scope_end","arguments":{}}}),
            &manager,
        )
        .is_some());
        assert!(manager.any_running());

        late_done.store(true, Ordering::Release);
        assert!(close().is_none());
        assert!(!manager.any_running());
    }

    #[test]
    fn attached_text_slot_gates_input_and_tracks_late_uia_worker() {
        use super::Manager;
        use serde_json::json;
        use std::io::{self, Write};
        use std::sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
            mpsc,
        };
        use std::time::{Duration, Instant};

        struct Sink(Arc<Mutex<Vec<u8>>>);
        impl Write for Sink {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(data);
                Ok(data.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let bytes = Arc::new(Mutex::new(Vec::new()));
        let output = Arc::new(Mutex::new(
            Box::new(Sink(Arc::clone(&bytes))) as Box<dyn Write + Send>
        ));
        let mut manager = Manager::new(output);
        let id = json!(111);
        let uia_finished = Arc::new(AtomicBool::new(false));
        let worker_finished = Arc::clone(&uia_finished);
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        manager
            .start_attached_text_task(id.clone(), false, move |cancelled, register| {
                register(Arc::new(move || worker_finished.load(Ordering::Acquire)));
                let _ = entered_tx.send(());
                release_rx
                    .recv_timeout(Duration::from_secs(2))
                    .map_err(|_| "test text gate timed out".to_owned())?;
                let _cancelled = cancelled.load(Ordering::Acquire);
                Ok(vec![json!({"type":"text","text":"must be suppressed"})])
            })
            .unwrap();

        assert!(
            entered_rx.recv_timeout(Duration::from_secs(2)).is_ok(),
            "text worker did not start"
        );
        assert!(manager.attached_text_running());
        assert!(manager.elements_observation_running());
        assert!(crate::mcp::in_flight_attached_text_reply(
            &json!({"jsonrpc":"2.0","id":112,"method":"tools/call","params":{"name":"text","arguments":{}}}),
            &manager,
        )
        .is_some());
        assert!(crate::mcp::in_flight_attached_image_reply(
            &json!({"jsonrpc":"2.0","id":113,"method":"tools/call","params":{"name":"image","arguments":{}}}),
            &manager,
        )
        .is_none());
        assert!(
            ["interaction_start", "focus", "click", "type", "key", "scroll", "hover", "drag", "interaction_batch"]
                .into_iter()
                .all(|name| crate::mcp::in_flight_input_action_reply(
                    &json!({"jsonrpc":"2.0","id":114,"method":"tools/call","params":{"name":name,"arguments":{}}}),
                    &manager,
                )
                .is_some())
        );
        assert!(
            ["interaction_finish", "interaction_cancel", "scope_status"]
                .into_iter()
                .all(|name| crate::mcp::in_flight_input_action_reply(
                    &json!({"jsonrpc":"2.0","id":115,"method":"tools/call","params":{"name":name,"arguments":{}}}),
                    &manager,
                )
                .is_none())
        );
        assert!(crate::mcp::in_flight_wait_gate_reply(
            &json!({"jsonrpc":"2.0","id":116,"method":"tools/call","params":{"name":"target_detach","arguments":{}}}),
            &manager,
        )
        .is_some());

        manager.cancel(&id);
        assert!(manager.is_running(&id));
        let _ = release_tx.send(());
        let deadline = Instant::now() + Duration::from_secs(2);
        while manager.is_running(&id)
            || manager.attached_text_running()
            || manager.threads.iter().any(|thread| !thread.is_finished())
        {
            assert!(
                Instant::now() < deadline,
                "text request cleanup did not finish"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        manager.threads.retain(|thread| !thread.is_finished());
        assert!(
            manager.elements_observation_running(),
            "late UIA worker lost the observation lifecycle gate"
        );
        assert!(manager.any_running());
        assert!(
            bytes.lock().unwrap().is_empty(),
            "cancelled text response escaped"
        );

        uia_finished.store(true, Ordering::Release);
        assert!(!manager.elements_observation_running());
        assert!(!manager.any_running());
    }

    #[test]
    fn attached_image_slot_and_id_stay_reserved_through_response_write() {
        use super::Manager;
        use serde_json::json;
        use std::io::{self, Write};
        use std::sync::{Arc, Mutex, mpsc};
        use std::time::{Duration, Instant};

        struct GateWriter {
            bytes: Arc<Mutex<Vec<u8>>>,
            entered: mpsc::Sender<()>,
            release: mpsc::Receiver<()>,
            started: bool,
        }
        impl Write for GateWriter {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                if !self.started {
                    self.started = true;
                    let _ = self.entered.send(());
                    self.release
                        .recv_timeout(Duration::from_secs(2))
                        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "test write gate"))?;
                }
                self.bytes.lock().unwrap().extend_from_slice(data);
                Ok(data.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let bytes = Arc::new(Mutex::new(Vec::new()));
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let output = Arc::new(Mutex::new(Box::new(GateWriter {
            bytes: Arc::clone(&bytes),
            entered: entered_tx,
            release: release_rx,
            started: false,
        }) as Box<dyn Write + Send>));
        let mut manager = Manager::new(output);
        let id = json!(91);
        manager
            .start_attached_image_task(id.clone(), false, |_cancelled, _register| {
                Ok(vec![json!({"type":"image","data":"bounded"})])
            })
            .unwrap();

        let write_started = entered_rx.recv_timeout(Duration::from_secs(2)).is_ok();
        let id_reserved = manager.is_running(&id);
        let image_slot_reserved = manager.attached_image_running();
        let duplicate_image = crate::mcp::in_flight_attached_image_reply(
            &json!({"jsonrpc":"2.0","id":92,"method":"tools/call","params":{"name":"image","arguments":{}}}),
            &manager,
        );
        let _ = release_tx.send(());

        let deadline = Instant::now() + Duration::from_secs(2);
        while manager.is_running(&id) || manager.attached_image_running() {
            assert!(
                Instant::now() < deadline,
                "image response cleanup did not finish"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        while manager.threads.iter().any(|thread| !thread.is_finished()) {
            assert!(
                Instant::now() < deadline,
                "image response worker did not exit"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        manager.threads.retain(|thread| !thread.is_finished());

        assert!(write_started, "image response did not reach the writer");
        assert!(
            id_reserved,
            "request ID was released during response writing"
        );
        assert!(
            image_slot_reserved,
            "image slot was released during response writing"
        );
        assert!(
            duplicate_image.is_some(),
            "a second image passed the output gate"
        );
        assert!(
            manager.threads.is_empty(),
            "completed image worker was not reaped"
        );
        let reply = String::from_utf8(bytes.lock().unwrap().clone()).unwrap();
        assert!(reply.contains("bounded"), "image response was not written");
    }

    #[test]
    fn attached_image_can_start_while_an_input_action_is_already_running() {
        use super::{Manager, Output};
        use serde_json::json;
        use std::io::sink;
        use std::sync::{Arc, Mutex, mpsc};
        use std::time::{Duration, Instant};

        let output: Output = Arc::new(Mutex::new(Box::new(sink())));
        let mut manager = Manager::new(output);
        let (action_entered_tx, action_entered_rx) = mpsc::channel();
        let (action_release_tx, action_release_rx) = mpsc::channel();
        manager
            .start_input_action_task(json!(101), false, move |_cancelled| {
                let _ = action_entered_tx.send(());
                action_release_rx
                    .recv_timeout(Duration::from_secs(2))
                    .map_err(|_| "test input gate timed out".to_owned())?;
                Ok(Vec::new())
            })
            .unwrap();
        assert!(
            action_entered_rx
                .recv_timeout(Duration::from_secs(2))
                .is_ok(),
            "input action did not start"
        );

        let image_request = json!({"jsonrpc":"2.0","id":102,"method":"tools/call","params":{"name":"image","arguments":{}}});
        assert!(
            crate::mcp::in_flight_input_action_reply(&image_request, &manager).is_none(),
            "an image request was blocked behind the already-running action"
        );
        let (image_entered_tx, image_entered_rx) = mpsc::channel();
        manager
            .start_attached_image_task(json!(102), false, move |_cancelled, _register| {
                let _ = image_entered_tx.send(());
                Ok(vec![json!({"type":"text","text":"image complete"})])
            })
            .unwrap();
        let image_started = image_entered_rx
            .recv_timeout(Duration::from_secs(2))
            .is_ok();
        assert!(
            manager.input_action_running(),
            "the preexisting action was stopped"
        );
        let finish_busy = crate::mcp::in_flight_input_action_reply(
            &json!({"jsonrpc":"2.0","id":103,"method":"tools/call","params":{"name":"interaction_finish","arguments":{}}}),
            &manager,
        );
        let cancel_allowed = crate::mcp::in_flight_input_action_reply(
            &json!({"jsonrpc":"2.0","id":104,"method":"tools/call","params":{"name":"interaction_cancel","arguments":{}}}),
            &manager,
        );
        let status_busy = crate::mcp::in_flight_input_action_reply(
            &json!({"jsonrpc":"2.0","id":105,"method":"tools/call","params":{"name":"scope_status","arguments":{}}}),
            &manager,
        );

        let _ = action_release_tx.send(());
        let deadline = Instant::now() + Duration::from_secs(2);
        while manager.any_running() || manager.threads.iter().any(|thread| !thread.is_finished()) {
            assert!(Instant::now() < deadline, "concurrent jobs did not finish");
            std::thread::sleep(Duration::from_millis(5));
        }
        manager.threads.retain(|thread| !thread.is_finished());
        assert!(
            image_started,
            "image observation did not start concurrently"
        );
        assert!(
            finish_busy.is_some(),
            "finish bypassed an executing input action"
        );
        assert!(
            cancel_allowed.is_none(),
            "cancellation was blocked during the image/action overlap"
        );
        assert!(
            status_busy.is_some(),
            "scope status bypassed an executing input action"
        );
        assert!(
            manager.threads.is_empty(),
            "completed job handles were not reaped"
        );
    }

    #[test]
    fn raw_display_observation_allows_close_but_keeps_scope_mutations_busy() {
        use super::Manager;
        use serde_json::json;
        use std::io::{self, Write};
        use std::sync::{Arc, Mutex, mpsc};
        use std::time::{Duration, Instant};

        struct Sink;
        impl Write for Sink {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                Ok(data.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let output = Arc::new(Mutex::new(Box::new(Sink) as Box<dyn Write + Send>));
        let mut manager = Manager::new(output);
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        manager
            .start_display_task(json!(57), false, move |_| {
                let _ = entered_tx.send(());
                release_rx
                    .recv_timeout(Duration::from_secs(2))
                    .map_err(|_| "test display gate timed out".to_owned())?;
                Ok(Vec::new())
            })
            .unwrap();

        assert!(entered_rx.recv_timeout(Duration::from_secs(2)).is_ok());
        let close_window = crate::mcp::in_flight_wait_gate_reply(
            &json!({"jsonrpc":"2.0","id":58,"method":"tools/call","params":{"name":"launch_close_window","arguments":{"target_ref":"window:1"}}}),
            &manager,
        );
        let end_scope = crate::mcp::in_flight_wait_gate_reply(
            &json!({"jsonrpc":"2.0","id":59,"method":"spectrum/host/end"}),
            &manager,
        );
        let _ = release_tx.send(());
        let deadline = Instant::now() + Duration::from_secs(2);
        while manager.any_running() {
            assert!(Instant::now() < deadline, "display worker did not finish");
            std::thread::sleep(Duration::from_millis(5));
        }

        assert!(
            close_window.is_none(),
            "raw screen pixels do not hold a UIA close gate"
        );
        assert!(
            end_scope.is_some(),
            "active display jobs still hold scope changes busy"
        );
    }

    #[test]
    fn cancelling_elements_suppresses_response_while_uia_worker_remains_tracked() {
        use super::Manager;
        use serde_json::json;
        use std::io::{self, Write};
        use std::sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
            mpsc,
        };
        use std::time::{Duration, Instant};

        struct Sink(Arc<Mutex<Vec<u8>>>);
        impl Write for Sink {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(data);
                Ok(data.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let bytes = Arc::new(Mutex::new(Vec::new()));
        let output = Arc::new(Mutex::new(
            Box::new(Sink(Arc::clone(&bytes))) as Box<dyn Write + Send>
        ));
        let mut manager = Manager::new(output);
        let id = json!(53);
        let uia_finished = Arc::new(AtomicBool::new(false));
        let completion_state = Arc::clone(&uia_finished);
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        manager
            .start_elements_tracked_task(id.clone(), false, move |cancelled, register| {
                register(Arc::new(move || completion_state.load(Ordering::Acquire)));
                let _ = entered_tx.send(());
                release_rx
                    .recv_timeout(Duration::from_secs(2))
                    .map_err(|_| "test wrapper gate timed out".to_owned())?;
                assert!(cancelled.load(Ordering::Acquire));
                Ok(vec![json!({"type":"text","text":"must be suppressed"})])
            })
            .unwrap();

        assert!(entered_rx.recv_timeout(Duration::from_secs(2)).is_ok());
        manager.cancel(&id);
        let _ = release_tx.send(());
        let deadline = Instant::now() + Duration::from_secs(2);
        while manager.is_running(&id) {
            assert!(
                Instant::now() < deadline,
                "cancelled request did not finish"
            );
            std::thread::sleep(Duration::from_millis(5));
        }

        assert!(
            bytes.lock().unwrap().is_empty(),
            "cancelled response was sent"
        );
        assert!(manager.any_running(), "pending UIA worker lost its gate");
        assert!(crate::mcp::in_flight_wait_gate_reply(
            &json!({"jsonrpc":"2.0","id":54,"method":"tools/call","params":{"name":"target_detach","arguments":{}}}),
            &manager,
        )
        .is_some());
        uia_finished.store(true, Ordering::Release);
        assert!(!manager.any_running());
    }

    #[test]
    fn scoped_wait_poll_serializes_close_and_releases_between_polls() {
        use super::{
            Manager, PollClock, WaitPollStart, timeout_wait_answer, wait_poll_start,
            with_scoped_session_poll,
        };
        use serde_json::json;
        use spectrum_contracts::Delivery;
        use spectrum_horizon::synthetic::SyntheticSource;
        use spectrum_runtime::{Session, SessionConfig};
        use std::io::{self, Write};
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::mpsc;
        use std::time::Duration;

        struct Sink;
        impl Write for Sink {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let manager = Manager::new(Arc::new(
            Mutex::new(Box::new(Sink) as Box<dyn Write + Send>),
        ));
        let lifecycle = Arc::clone(&manager.window_lifecycle);
        let session = Arc::new(Mutex::new(Session::attach(
            SyntheticSource::new(8, 8, Delivery::ChangeDriven),
            SessionConfig::default(),
        )));
        let cancelled = Arc::new(AtomicBool::new(false));
        let (check_entered_tx, check_entered_rx) = mpsc::channel();
        let (release_check_tx, release_check_rx) = mpsc::channel();
        let (poll_entered_tx, poll_entered_rx) = mpsc::channel();
        let (release_poll_tx, release_poll_rx) = mpsc::channel();

        let worker = std::thread::spawn(move || {
            let clock = PollClock::after_initial_preflight(2_000);
            with_scoped_session_poll(
                &lifecycle,
                &session,
                &cancelled,
                &clock,
                || {
                    check_entered_tx.send(()).unwrap();
                    release_check_rx.recv().unwrap();
                    Ok(())
                },
                |_session| {
                    poll_entered_tx.send(()).unwrap();
                    release_poll_rx.recv().unwrap();
                    Ok(())
                },
            )
        });

        check_entered_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("worker did not enter scoped-window preflight");
        assert!(
            manager.try_window_close_guard().is_err(),
            "close raced the worker's scoped-window check"
        );
        release_check_tx.send(()).unwrap();

        poll_entered_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("worker did not enter the session observation");
        assert!(
            manager.try_window_close_guard().is_err(),
            "close raced the worker's session/history observation"
        );
        release_poll_tx.send(()).unwrap();
        assert!(worker.join().unwrap().is_ok());

        assert!(
            manager.try_window_close_guard().is_ok(),
            "close should be allowed after a poll releases its lifecycle guard"
        );

        let clock = PollClock::after_initial_preflight(1);
        let poll_started = AtomicBool::new(false);
        let result = with_scoped_session_poll(
            &manager.window_lifecycle,
            &Mutex::new(Session::attach(
                SyntheticSource::new(8, 8, Delivery::ChangeDriven),
                SessionConfig::default(),
            )),
            &AtomicBool::new(false),
            &clock,
            || {
                std::thread::sleep(Duration::from_millis(25));
                Ok(())
            },
            |_session| Ok(()),
        );
        assert!(
            result.is_ok(),
            "the first live window check should remain outside the wait timeout"
        );

        let result = with_scoped_session_poll(
            &manager.window_lifecycle,
            &Mutex::new(Session::attach(
                SyntheticSource::new(8, 8, Delivery::ChangeDriven),
                SessionConfig::default(),
            )),
            &AtomicBool::new(false),
            &clock,
            || {
                std::thread::sleep(Duration::from_millis(25));
                Ok(())
            },
            |_session| {
                poll_started.store(true, Ordering::Release);
                Ok(())
            },
        );
        assert!(result.is_ok_and(|result| result.is_none()));
        assert!(
            !poll_started.load(Ordering::Acquire),
            "a check that crosses the deadline must not start a history observation"
        );
        assert!(
            clock.elapsed() >= Duration::from_millis(1),
            "later live checks should consume the remaining wait timeout"
        );
        assert_eq!(
            wait_poll_start(&clock, &AtomicBool::new(false)),
            WaitPollStart::TimedOut,
            "a timed-out loop must not start another noninterruptible inventory"
        );
        let timed_out = timeout_wait_answer(json!({"met":true,"waited_ms":0}), &clock);
        assert_eq!(timed_out["met"], false);
        assert!(timed_out["waited_ms"].as_u64().unwrap() >= 1);
    }

    #[test]
    fn wait_response_rechecks_display_topology_between_polls() {
        use super::{Job, Manager, Track, WaitTargetCheck};
        use serde_json::json;
        use spectrum_contracts::Delivery;
        use spectrum_horizon::synthetic::SyntheticSource;
        use spectrum_runtime::{Session, SessionConfig};
        use std::io::{self, Write};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::{Duration, Instant};

        struct Sink(Arc<Mutex<Vec<u8>>>);
        impl Write for Sink {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(data);
                Ok(data.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let bytes = Arc::new(Mutex::new(Vec::new()));
        let output = Arc::new(Mutex::new(
            Box::new(Sink(Arc::clone(&bytes))) as Box<dyn Write + Send>
        ));
        let mut manager = Manager::new(output);

        let source = SyntheticSource::new(8, 8, Delivery::ChangeDriven);
        let control = source.control();
        let mut session = Session::attach(source, SessionConfig::default());
        session.pump().unwrap();
        let before = session.newest_observation().unwrap();
        let sent = session.now().unwrap();
        control.advance(1);
        control.mark_changed();
        session.pump().unwrap();
        let surface = session.surface().unwrap();
        let session = Arc::new(Mutex::new(session));

        let topology_checks = Arc::new(AtomicUsize::new(0));
        let checks = Arc::clone(&topology_checks);
        manager
            .start(Job {
                id: json!(81),
                modern: false,
                session,
                track: Track {
                    action: 1,
                    receipt: json!({"action":1,"delivery":"sent"}),
                    surface: surface.id,
                    before: before.frame,
                    sent,
                    input_return_sample: None,
                    capture_drops: None,
                },
                target_check: WaitTargetCheck::Display {
                    check_topology: Box::new(move || {
                        if checks.fetch_add(1, Ordering::AcqRel) == 0 {
                            Ok(())
                        } else {
                            Err("stale_reference: selected display topology changed".into())
                        }
                    }),
                },
                region: None,
                quiet: 10_000,
                timeout: 2_000,
            })
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(2);
        while manager.any_running() {
            assert!(Instant::now() < deadline, "display wait did not finish");
            std::thread::sleep(Duration::from_millis(5));
        }

        assert_eq!(topology_checks.load(Ordering::Acquire), 2);
        let output = String::from_utf8(bytes.lock().unwrap().clone()).unwrap();
        assert!(
            output.contains("stale_reference: selected display topology changed"),
            "the later topology error should stop the wait before another observation: {output}"
        );
    }

    #[test]
    fn close_gate_serializes_uiatree_polls_and_allows_close_between_polls() {
        use super::{Manager, RequestState};
        use serde_json::json;
        use std::io::{self, Write};
        use std::sync::atomic::{AtomicBool, Ordering};

        struct Sink;
        impl Write for Sink {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let output = Arc::new(Mutex::new(Box::new(Sink) as Box<dyn Write + Send>));
        let manager = Manager::new(output);
        let cancelled = Arc::new(AtomicBool::new(false));
        manager
            .register_request("17".into(), Arc::new(RequestState::new(cancelled)), false)
            .unwrap();

        let read_guard = manager.window_lifecycle.read().unwrap();
        assert!(
            manager.try_window_close_guard().is_err(),
            "window close raced an active UIA poll"
        );
        drop(read_guard);

        let worker_finished = Arc::new(AtomicBool::new(false));
        let completion = Arc::clone(&worker_finished);
        manager.track_platform_worker(Arc::new(move || completion.load(Ordering::Acquire)));
        let _close_guard = manager.try_window_close_guard().unwrap();
        assert!(
            crate::mcp::in_flight_wait_gate_reply(
                &json!({"jsonrpc":"2.0","id":18,"method":"tools/call","params":{"name":"launch_close_window","arguments":{"target_ref":"window:1"}}}),
                &manager,
            )
            .is_some(),
            "window close ignored a timed-out UIA worker"
        );
        drop(_close_guard);

        worker_finished.store(true, Ordering::Release);
        let _close_guard = manager.try_window_close_guard().unwrap();
        assert!(
            crate::mcp::in_flight_wait_gate_reply(
                &json!({"jsonrpc":"2.0","id":19,"method":"tools/call","params":{"name":"launch_close_window","arguments":{"target_ref":"window:1"}}}),
                &manager,
            )
            .is_none(),
            "a wait between UIA polls should still permit a window close"
        );
    }

    #[test]
    fn element_poll_rechecks_cancellation_after_waiting_for_lifecycle_lock() {
        use super::with_window_lifecycle_read;
        use std::sync::TryLockError;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::thread;
        use std::time::{Duration, Instant};

        let lifecycle = Arc::new(std::sync::RwLock::new(()));
        let close_guard = lifecycle.write().unwrap();
        let cancelled = Arc::new(AtomicBool::new(false));
        let worker_lifecycle = Arc::clone(&lifecycle);
        let worker_cancelled = Arc::clone(&cancelled);
        let operation_started = Arc::new(AtomicBool::new(false));
        let worker_operation_started = Arc::clone(&operation_started);
        let poll = thread::spawn(move || {
            with_window_lifecycle_read(
                &worker_lifecycle,
                &worker_cancelled,
                Instant::now(),
                1_000,
                || {
                    worker_operation_started.store(true, Ordering::Release);
                    Ok(())
                },
            )
        });

        thread::sleep(Duration::from_millis(25));
        cancelled.store(true, Ordering::Release);
        let result = poll.join().unwrap();
        assert!(result.is_err(), "cancelled lock wait started the UIA poll");
        assert!(
            !operation_started.load(Ordering::Acquire),
            "cancelled lock wait entered window enumeration or UIA"
        );
        drop(close_guard);

        let operation_result = with_window_lifecycle_read(
            &lifecycle,
            &AtomicBool::new(false),
            Instant::now(),
            1_000,
            || {
                assert!(
                    matches!(lifecycle.try_write(), Err(TryLockError::WouldBlock)),
                    "close gate did not remain locked through the poll operation"
                );
                Ok(())
            },
        );
        assert!(operation_result.is_ok());
        assert!(
            lifecycle.try_write().is_ok(),
            "poll did not release the close gate between iterations"
        );
    }

    #[test]
    fn element_poll_cancellation_during_window_preflight_skips_uia_read() {
        use super::read_element_tree_after_preflight;
        use std::sync::atomic::{AtomicBool, Ordering};

        let cancelled = AtomicBool::new(false);
        let uia_started = AtomicBool::new(false);
        let result = read_element_tree_after_preflight(
            &cancelled,
            || {
                // Simulate cancellation arriving while the window list is read.
                cancelled.store(true, Ordering::Release);
                Ok(Some(()))
            },
            |_| {
                uia_started.store(true, Ordering::Release);
                Ok(())
            },
        );

        assert!(
            result.is_err_and(|error| error.starts_with("cancelled:")),
            "cancellation during window preflight was not returned"
        );
        assert!(
            !uia_started.load(Ordering::Acquire),
            "the UIA read started after cancellation during window preflight"
        );
    }

    #[test]
    fn element_wait_deadline_after_window_check_skips_uia_and_returns_last_observation() {
        use super::{
            PollClock, WaitPollStart, read_element_tree_after_preflight, timeout_wait_answer,
            wait_poll_start,
        };
        use serde_json::json;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::Duration;

        let clock = PollClock::after_initial_preflight(1);
        clock.finish_window_preflight();
        let cancelled = AtomicBool::new(false);
        let uia_started = AtomicBool::new(false);
        let poll = read_element_tree_after_preflight(
            &cancelled,
            || {
                // Model a later live inventory that returns after the budget.
                std::thread::sleep(Duration::from_millis(25));
                clock.finish_window_preflight();
                if clock.expired() {
                    Ok(None)
                } else {
                    Ok(Some(()))
                }
            },
            |_| {
                uia_started.store(true, Ordering::Release);
                Ok(())
            },
        );

        assert_eq!(poll.unwrap(), None);
        assert!(!uia_started.load(Ordering::Acquire));
        assert_eq!(
            wait_poll_start(&clock, &cancelled),
            WaitPollStart::TimedOut,
            "a later loop iteration must not start another inventory after timeout"
        );
        let answer = timeout_wait_answer(
            json!({"met":true,"matched":1,"complete":true,"condition":"present","waited_ms":0,"next":"elements"}),
            &clock,
        );
        assert_eq!(answer["met"], false);
        assert_eq!(answer["matched"], 1);
        assert_eq!(answer["complete"], true);
        assert!(answer["waited_ms"].as_u64().unwrap() >= 1);
    }

    #[test]
    fn element_wait_rejects_owner_only_change_before_and_after_uia_read() {
        use super::{element_window_identity_matches, element_window_unchanged};
        use spectrum_horizon::targets::{Bounds, WindowInfo};

        let original = WindowInfo {
            id: 11,
            title: "dialog".into(),
            process: "editor.exe".into(),
            pid: Some(42),
            process_start: Some(123),
            owner: Some(10),
            bounds: Bounds {
                x: 1,
                y: 2,
                width: 30,
                height: 40,
            },
            blocked: false,
        };
        let mut changed_owner = original.clone();
        changed_owner.owner = Some(12);

        assert!(!element_window_identity_matches(&changed_owner, &original));
        assert!(!element_window_unchanged(&changed_owner, &original));
    }

    #[test]
    fn point_wait_pins_bounds_at_first_worker_poll_only() {
        use super::pin_element_wait_bounds;
        use serde_json::json;
        use spectrum_horizon::targets::{Bounds, WindowInfo};
        use spectrum_observe::values::ElementQuery;

        let mut window = WindowInfo {
            id: 11,
            title: "dialog".into(),
            process: "editor.exe".into(),
            pid: Some(42),
            process_start: Some(123),
            owner: Some(10),
            bounds: Bounds {
                x: 1,
                y: 2,
                width: 30,
                height: 40,
            },
            blocked: false,
        };
        let point = ElementQuery::parse(&json!({"at":[5,6]})).unwrap();
        let ordinary = ElementQuery::default();
        let mut pinned = None;

        pin_element_wait_bounds(&point, &window, &mut pinned).unwrap();
        assert_eq!(pinned, Some(window.bounds));
        pin_element_wait_bounds(&point, &window, &mut pinned).unwrap();

        window.bounds.x += 1;
        assert!(
            pin_element_wait_bounds(&point, &window, &mut pinned)
                .is_err_and(|error| error.starts_with("stale_reference:"))
        );

        let mut unpinned = None;
        pin_element_wait_bounds(&ordinary, &window, &mut unpinned).unwrap();
        assert!(
            unpinned.is_none(),
            "non-point waits do not pin bounds across polls"
        );
    }

    #[test]
    fn manager_drop_does_not_wait_for_tracked_platform_worker() {
        use super::Manager;
        use serde_json::json;
        use std::io::{self, Write};
        use std::sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
            mpsc,
        };
        use std::time::{Duration, Instant};

        struct Sink;
        impl Write for Sink {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                Ok(data.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let output = Arc::new(Mutex::new(Box::new(Sink) as Box<dyn Write + Send>));
        let mut manager = Manager::new(output);
        let id = json!(55);
        let uia_finished = Arc::new(AtomicBool::new(false));
        let completion_state = Arc::clone(&uia_finished);
        let (uia_started_tx, uia_started_rx) = mpsc::channel();
        let (uia_release_tx, uia_release_rx) = mpsc::channel();
        let uia_completion = Arc::clone(&uia_finished);
        let uia_thread = std::thread::spawn(move || {
            let _ = uia_started_tx.send(());
            let _ = uia_release_rx.recv();
            uia_completion.store(true, Ordering::Release);
        });

        manager
            .start_elements_tracked_task(id.clone(), false, move |_cancelled, register| {
                register(Arc::new(move || completion_state.load(Ordering::Acquire)));
                Err("busy: no answer within 5 s".into())
            })
            .unwrap();
        assert!(uia_started_rx.recv_timeout(Duration::from_secs(2)).is_ok());
        let deadline = Instant::now() + Duration::from_secs(2);
        while manager.is_running(&id) {
            assert!(Instant::now() < deadline, "wrapper response did not finish");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(manager.any_running(), "fake UIA worker was not tracked");

        let (drop_tx, drop_rx) = mpsc::channel();
        let drop_thread = std::thread::spawn(move || {
            drop(manager);
            let _ = drop_tx.send(());
        });
        let dropped_without_uia = drop_rx.recv_timeout(Duration::from_secs(2)).is_ok();
        let _ = uia_release_tx.send(());
        let _ = uia_thread.join();
        let _ = drop_thread.join();
        assert!(
            dropped_without_uia,
            "Manager::drop waited for the platform completion handle"
        );
    }

    #[test]
    fn target_image_shared_slot_keeps_cancellation_and_target_gates_available() {
        use super::{Manager, Output};
        use serde_json::json;
        use std::io::sink;
        use std::sync::atomic::Ordering;
        use std::sync::{Arc, Mutex, mpsc};
        use std::time::{Duration, Instant};

        let output: Output = Arc::new(Mutex::new(Box::new(sink())));
        let mut manager = Manager::new(output);
        let id = json!(121);
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let (cancel_seen_tx, cancel_seen_rx) = mpsc::channel();
        manager
            .start_target_image_task(id.clone(), false, move |cancelled| {
                let _ = entered_tx.send(());
                release_rx
                    .recv_timeout(Duration::from_secs(2))
                    .map_err(|_| "test target image gate timed out".to_owned())?;
                let was_cancelled = cancelled.load(Ordering::Acquire);
                let _ = cancel_seen_tx.send(was_cancelled);
                if was_cancelled {
                    Err("cancelled: target image request was cancelled".into())
                } else {
                    Ok(vec![json!({"type":"text","text":"unexpected"})])
                }
            })
            .unwrap();

        assert!(entered_rx.recv_timeout(Duration::from_secs(2)).is_ok());
        assert!(manager.attached_image_running());
        assert!(manager.target_image_running());
        assert!(crate::mcp::in_flight_target_list_refresh_reply(
            &json!({"jsonrpc":"2.0","id":122,"method":"tools/call","params":{"name":"target_list","arguments":{}}}),
            &manager,
        )
        .is_some());
        assert!(crate::mcp::in_flight_wait_gate_reply(
            &json!({"jsonrpc":"2.0","id":123,"method":"tools/call","params":{"name":"target_detach","arguments":{}}}),
            &manager,
        )
        .is_some());
        assert!(crate::mcp::in_flight_wait_gate_reply(
            &json!({"jsonrpc":"2.0","id":124,"method":"tools/call","params":{"name":"launch_close_window","arguments":{"target_ref":"window:1"}}}),
            &manager,
        )
        .is_some());
        assert!(crate::mcp::in_flight_target_image_reply(
            &json!({"jsonrpc":"2.0","id":125,"method":"tools/call","params":{"name":"target_image","arguments":{}}}),
            &manager,
        )
        .is_some());
        assert!(crate::mcp::in_flight_attached_image_reply(
            &json!({"jsonrpc":"2.0","id":126,"method":"tools/call","params":{"name":"image","arguments":{}}}),
            &manager,
        )
        .is_some());
        assert!(crate::mcp::in_flight_input_action_reply(
            &json!({"jsonrpc":"2.0","id":127,"method":"tools/call","params":{"name":"click","arguments":{}}}),
            &manager,
        )
        .is_some());
        for name in ["interaction_finish", "interaction_cancel"] {
            assert!(crate::mcp::in_flight_input_action_reply(
                &json!({"jsonrpc":"2.0","id":128,"method":"tools/call","params":{"name":name,"arguments":{}}}),
                &manager,
            )
            .is_none());
        }

        let notification =
            json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":id}});
        assert!(crate::mcp::cancel_notification(&notification, &manager));
        let _ = release_tx.send(());
        assert!(cancel_seen_rx.recv_timeout(Duration::from_secs(2)).unwrap());
        let deadline = Instant::now() + Duration::from_secs(2);
        while manager.is_running(&id)
            || manager.attached_image_running()
            || manager.target_image_running()
            || manager.threads.iter().any(|thread| !thread.is_finished())
        {
            assert!(
                Instant::now() < deadline,
                "target image worker did not clean up"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        manager.threads.retain(|thread| !thread.is_finished());
        assert!(crate::mcp::in_flight_target_list_refresh_reply(
            &json!({"jsonrpc":"2.0","id":129,"method":"tools/call","params":{"name":"target_list","arguments":{}}}),
            &manager,
        )
        .is_none());
    }

    #[test]
    fn target_image_is_busy_during_input_without_blocking_finish_or_cancel() {
        use super::{Manager, Output};
        use serde_json::json;
        use std::io::sink;
        use std::sync::atomic::Ordering;
        use std::sync::{Arc, Mutex, mpsc};
        use std::time::{Duration, Instant};

        let output: Output = Arc::new(Mutex::new(Box::new(sink())));
        let mut manager = Manager::new(output);
        let action_id = json!(141);
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        manager
            .start_input_action_task(action_id.clone(), false, move |cancelled| {
                let _ = entered_tx.send(());
                release_rx
                    .recv_timeout(Duration::from_secs(2))
                    .map_err(|_| "test active action timed out".to_owned())?;
                if cancelled.load(Ordering::Acquire) {
                    Err("cancelled: test input action".into())
                } else {
                    Ok(Vec::new())
                }
            })
            .unwrap();
        assert!(entered_rx.recv_timeout(Duration::from_secs(2)).is_ok());

        let target_image = json!({"jsonrpc":"2.0","id":142,"method":"tools/call","params":{"name":"target_image","arguments":{}}});
        assert!(
            crate::mcp::in_flight_attached_observation_during_input_reply(&target_image, &manager,)
                .is_some()
        );
        assert!(crate::mcp::in_flight_target_image_reply(&target_image, &manager).is_some());
        assert!(crate::mcp::in_flight_input_action_reply(
            &json!({"jsonrpc":"2.0","id":143,"method":"tools/call","params":{"name":"interaction_finish","arguments":{}}}),
            &manager,
        )
        .is_some(), "finish keeps its existing busy behavior during an active action");
        assert!(crate::mcp::in_flight_input_action_reply(
            &json!({"jsonrpc":"2.0","id":144,"method":"tools/call","params":{"name":"interaction_cancel","arguments":{}}}),
            &manager,
        )
        .is_none(), "cancel remains available during the action");

        assert!(crate::mcp::cancel_notification(
            &json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":action_id}}),
            &manager,
        ));
        let _ = release_tx.send(());
        let deadline = Instant::now() + Duration::from_secs(2);
        while manager.is_running(&action_id) || manager.threads.iter().any(|t| !t.is_finished()) {
            assert!(
                Instant::now() < deadline,
                "active input cleanup did not finish"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        manager.threads.retain(|thread| !thread.is_finished());
    }

    #[test]
    fn target_image_tracks_each_late_uia_completion_without_clearing_a_newer_token() {
        use super::{Manager, Output};
        use serde_json::json;
        use std::io::sink;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, Mutex};
        use std::time::{Duration, Instant};

        let output: Output = Arc::new(Mutex::new(Box::new(sink())));
        let mut manager = Manager::new(output);
        let first_finished = Arc::new(AtomicBool::new(true));
        let second_finished = Arc::new(AtomicBool::new(false));
        let first = Arc::clone(&first_finished);
        let second = Arc::clone(&second_finished);
        let id = json!(131);
        manager
            .start_target_image_tracked_task(id.clone(), false, move |_cancelled, register| {
                register(Arc::new(move || first.load(Ordering::Acquire)));
                register(Arc::new(move || second.load(Ordering::Acquire)));
                Ok(vec![json!({"type":"text","text":"complete"})])
            })
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(2);
        while manager.is_running(&id) || manager.threads.iter().any(|thread| !thread.is_finished())
        {
            assert!(
                Instant::now() < deadline,
                "target image outer worker did not finish"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        manager.threads.retain(|thread| !thread.is_finished());

        assert!(!manager.attached_image_running());
        assert!(manager.target_image_running());
        assert!(crate::mcp::in_flight_target_list_refresh_reply(
            &json!({"jsonrpc":"2.0","id":132,"method":"tools/call","params":{"name":"target_list","arguments":{}}}),
            &manager,
        )
        .is_some());
        assert!(crate::mcp::in_flight_attached_image_reply(
            &json!({"jsonrpc":"2.0","id":133,"method":"tools/call","params":{"name":"measure","arguments":{}}}),
            &manager,
        )
        .is_some());
        assert!(crate::mcp::in_flight_input_action_reply(
            &json!({"jsonrpc":"2.0","id":134,"method":"tools/call","params":{"name":"click","arguments":{}}}),
            &manager,
        )
        .is_some());

        second_finished.store(true, Ordering::Release);
        assert!(!manager.target_image_running());
        assert!(!manager.any_running());
        assert!(crate::mcp::in_flight_target_list_refresh_reply(
            &json!({"jsonrpc":"2.0","id":135,"method":"tools/call","params":{"name":"target_list","arguments":{}}}),
            &manager,
        )
        .is_none());
    }

    #[test]
    fn stdio_cancellation_notification_runs_while_async_write_is_gated() {
        use super::{Manager, RequestState};
        use std::io::{self, Cursor, Write};
        use std::sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
            mpsc,
        };
        use std::time::Duration;

        struct GatedWriter {
            started: Option<mpsc::Sender<()>>,
            release: mpsc::Receiver<()>,
        }
        impl Write for GatedWriter {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                if let Some(started) = self.started.take() {
                    let _ = started.send(());
                    self.release.recv().map_err(|_| {
                        io::Error::new(io::ErrorKind::BrokenPipe, "test gate closed")
                    })?;
                }
                Ok(data.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let output = Arc::new(Mutex::new(Box::new(GatedWriter {
            started: Some(started_tx),
            release: release_rx,
        }) as Box<dyn Write + Send>));
        let mut manager = Manager::new(output);
        manager
            .start_display_task(serde_json::json!(1), false, |_| {
                Ok(vec![serde_json::json!({"type":"text","text":"gated"})])
            })
            .unwrap();

        let write_started = started_rx.recv_timeout(Duration::from_secs(2)).is_ok();
        let cancellation_flag = Arc::new(AtomicBool::new(false));
        manager.running.lock().unwrap().insert(
            "2".into(),
            Arc::new(RequestState::new(Arc::clone(&cancellation_flag))),
        );
        let (processed_tx, processed_rx) = mpsc::channel();
        let notification =
            b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/cancelled\",\"params\":{\"requestId\":2}}\n";
        let mut input = Cursor::new(notification.as_slice());

        std::thread::scope(|scope| {
            scope.spawn(|| {
                let processed =
                    crate::mcp::read_mcp_line(&mut input, || manager.check_output_error())
                        .ok()
                        .flatten()
                        .and_then(|line| serde_json::from_slice::<serde_json::Value>(&line).ok())
                        .is_some_and(|message| crate::mcp::cancel_notification(&message, &manager));
                let _ = processed_tx.send(processed);
            });

            let notification_processed_while_write_blocked = processed_rx
                .recv_timeout(Duration::from_millis(500))
                .is_ok_and(|v| v);
            let cancellation_reached_wait = cancellation_flag.load(Ordering::Acquire);
            // Release before assertions so a failed check cannot strand the worker.
            let _ = release_tx.send(());
            assert!(write_started, "async writer did not reach the gate");
            assert!(
                notification_processed_while_write_blocked,
                "stdio cancellation notification was blocked by the output error latch"
            );
            assert!(
                cancellation_reached_wait,
                "cancellation notification did not reach Manager::cancel"
            );
        });

        manager.running.lock().unwrap().remove("2");
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while manager.any_running() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// The race behind the Windows failures in CI runs 48060947957 and 48080140656: a
    /// worker wrote its reply, and only then removed its request and released its slot.
    /// A client that sends its next request as soon as it reads the reply found the
    /// answered request still running (`target_attach`, `target_list` busy). Each reply
    /// here is held mid-write, its bytes already out to a client that may act on them:
    /// a request arriving then waits at the main loop's barrier and, past it, finds
    /// the answered request holding nothing.
    #[test]
    fn a_request_read_by_the_client_holds_no_gate() {
        use super::Manager;
        use std::io::{self, Write};
        use std::sync::mpsc;
        use std::time::Duration;
        struct GatedWriter {
            started: Option<mpsc::Sender<()>>,
            release: mpsc::Receiver<()>,
        }
        impl Write for GatedWriter {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                if let Some(started) = self.started.take() {
                    let _ = started.send(());
                    self.release.recv().map_err(|_| {
                        io::Error::new(io::ErrorKind::BrokenPipe, "test gate closed")
                    })?;
                }
                Ok(data.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let attach = serde_json::json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"target_attach","arguments":{}}});
        let end = serde_json::json!({"jsonrpc":"2.0","id":6,"method":"spectrum/host/end"});
        let list = serde_json::json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"target_list","arguments":{}}});
        let gated = |manager: &Manager| {
            [
                crate::mcp::in_flight_wait_gate_reply(&attach, manager).is_some(),
                crate::mcp::in_flight_wait_gate_reply(&end, manager).is_some(),
                crate::mcp::in_flight_target_list_refresh_reply(&list, manager).is_some(),
            ]
        };
        type Start = fn(&mut Manager, mpsc::Receiver<()>);
        let starts: [(&str, Start); 3] = [
            ("input action", |manager, go| {
                manager
                    .start_input_action_task(serde_json::json!(4), false, move |_| {
                        let _ = go.recv_timeout(Duration::from_secs(2));
                        Ok(vec![serde_json::json!({"type":"text","text":"sent"})])
                    })
                    .unwrap();
            }),
            ("target elements", |manager, go| {
                manager
                    .start_target_elements_task(serde_json::json!(4), false, move |_| {
                        let _ = go.recv_timeout(Duration::from_secs(2));
                        Ok(vec![serde_json::json!({"type":"text","text":"{}"})])
                    })
                    .unwrap();
            }),
            ("target image", |manager, go| {
                manager
                    .start_target_image_task(serde_json::json!(4), false, move |_| {
                        let _ = go.recv_timeout(Duration::from_secs(2));
                        Ok(vec![serde_json::json!({"type":"text","text":"{}"})])
                    })
                    .unwrap();
            }),
        ];
        for (name, start) in starts {
            let (started_tx, started_rx) = mpsc::channel();
            let (release_tx, release_rx) = mpsc::channel();
            let (go_tx, go_rx) = mpsc::channel::<()>();
            let output = Arc::new(Mutex::new(Box::new(GatedWriter {
                started: Some(started_tx),
                release: release_rx,
            }) as Box<dyn Write + Send>));
            let mut manager = Manager::new(output);
            start(&mut manager, go_rx);
            // Still working: the request holds the target-change and end gates (and the
            // list refresh too, for the target observations).
            let pending = (manager.any_running(), gated(&manager));
            let _ = go_tx.send(());
            let write_started = started_rx.recv_timeout(Duration::from_secs(2)).is_ok();
            let (early, answered) = std::thread::scope(|scope| {
                let (done_tx, done_rx) = mpsc::channel();
                let manager = &manager;
                let gated = &gated;
                scope.spawn(move || {
                    manager.await_written_replies();
                    let _ = done_tx.send((manager.any_running(), gated(manager)));
                });
                let early = done_rx.recv_timeout(Duration::from_millis(100)).ok();
                let _ = release_tx.send(());
                (early, done_rx.recv_timeout(Duration::from_secs(2)).ok())
            });
            assert!(write_started, "{name}: the reply was not written");
            assert!(
                pending.0 && pending.1[0] && pending.1[1],
                "{name}: {pending:?}"
            );
            assert_eq!(pending.1[2], name != "input action", "{name}: {pending:?}");
            assert_eq!(
                early, None,
                "{name}: the barrier did not wait for the write"
            );
            assert_eq!(answered, Some((false, [false; 3])), "{name}");
            drop(manager);
        }
    }

    #[test]
    fn end_of_input_cancels_plain_waits_but_not_work_that_commits() {
        use super::{Manager, RequestState};
        use std::io::{self, Write};
        use std::sync::atomic::{AtomicBool, Ordering};
        struct Sink;
        impl Write for Sink {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let manager = Manager::new(Arc::new(
            Mutex::new(Box::new(Sink) as Box<dyn Write + Send>),
        ));
        let wait = Arc::new(AtomicBool::new(false));
        let other = Arc::new(AtomicBool::new(false));
        manager
            .register_request(
                "79".into(),
                Arc::new(RequestState::wait(Arc::clone(&wait))),
                false,
            )
            .unwrap();
        manager
            .register_request(
                "80".into(),
                Arc::new(RequestState::new(Arc::clone(&other))),
                false,
            )
            .unwrap();
        manager.cancel_waits_at_eof();
        assert!(
            wait.load(Ordering::Acquire),
            "a pending wait outlived the input"
        );
        assert!(
            !other.load(Ordering::Acquire),
            "EOF must still drain committing work"
        );
        // `should_finish_mcp_loop` keeps draining until both workers have removed them.
        assert!(!crate::mcp::should_finish_mcp_loop(true, &manager));
    }

    #[test]
    fn end_of_input_does_not_wait_for_a_timed_out_platform_worker() {
        use super::Manager;
        use std::io::{self, Write};
        struct Sink;
        impl Write for Sink {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let manager = Manager::new(Arc::new(
            Mutex::new(Box::new(Sink) as Box<dyn Write + Send>),
        ));
        // A UIA call stuck in a window procedure, its request already answered `busy`.
        manager.track_platform_worker(Arc::new(|| false));
        assert!(manager.any_running(), "the gates still see it");
        assert!(crate::mcp::should_finish_mcp_loop(true, &manager));
        assert!(!crate::mcp::should_finish_mcp_loop(false, &manager));
    }

    #[test]
    fn stability_wait_rejects_detected_loss_but_does_not_invent_unknown_counters() {
        use spectrum_horizon::CaptureDrops;
        let initial = Some(CaptureDrops {
            queue_overflow: 2,
            queue_overflow_evicted: Some(1),
            queue_overflow_rejected: Some(1),
            queue_expired: 0,
            queue_oversize: 0,
            cropped: 1,
            retired_callbacks: 0,
        });
        assert!(!super::stability_has_loss(0, initial, initial));
        assert!(super::stability_has_loss(1, initial, initial));
        assert!(super::stability_has_loss(
            0,
            initial,
            Some(CaptureDrops {
                queue_overflow: 3,
                queue_overflow_evicted: Some(2),
                queue_overflow_rejected: Some(1),
                queue_expired: 0,
                queue_oversize: 0,
                cropped: 1,
                retired_callbacks: 0,
            })
        ));
        assert_eq!(
            super::loss_summary(
                1,
                initial,
                Some(CaptureDrops {
                    queue_overflow: 4,
                    queue_overflow_evicted: Some(2),
                    queue_overflow_rejected: Some(2),
                    queue_expired: 2,
                    queue_oversize: 0,
                    cropped: 1,
                    retired_callbacks: 0,
                })
            ),
            "skipped_frame_ids=1,drop_delta=queue_overflow:2,queue_overflow_evicted:1,queue_overflow_rejected:1,queue_expired:2,queue_oversize:0,cropped:0"
        );
        assert_eq!(
            super::loss_summary(0, initial, None),
            "skipped_frame_ids=0,drop_delta=unknown"
        );
        assert!(!super::capture_loss_changed(
            initial,
            Some(CaptureDrops {
                queue_overflow: 2,
                queue_overflow_evicted: Some(1),
                queue_overflow_rejected: Some(1),
                queue_expired: 0,
                queue_oversize: 0,
                cropped: 1,
                retired_callbacks: 1,
            })
        ));
        assert!(super::capture_loss_changed(
            initial,
            Some(CaptureDrops {
                queue_overflow: 2,
                queue_overflow_evicted: Some(1),
                queue_overflow_rejected: Some(1),
                queue_expired: 1,
                queue_oversize: 0,
                cropped: 1,
                retired_callbacks: 0,
            })
        ));
        assert!(super::capture_loss_changed(
            initial,
            Some(CaptureDrops {
                queue_overflow: 2,
                queue_overflow_evicted: Some(1),
                queue_overflow_rejected: Some(1),
                queue_expired: 0,
                queue_oversize: 1,
                cropped: 1,
                retired_callbacks: 0,
            })
        ));
        assert!(super::stability_has_loss(0, initial, None));
        assert!(!super::stability_has_loss(0, None, None));
        let unclassified = Some(CaptureDrops {
            queue_overflow: 2,
            queue_overflow_evicted: None,
            queue_overflow_rejected: None,
            queue_expired: 0,
            queue_oversize: 0,
            cropped: 0,
            retired_callbacks: 0,
        });
        assert_eq!(
            super::loss_summary(0, unclassified, unclassified),
            "skipped_frame_ids=0,drop_delta=queue_overflow:0,queue_overflow_evicted:unknown,queue_overflow_rejected:unknown,queue_expired:0,queue_oversize:0,cropped:0"
        );
    }
    #[test]
    fn cancelling_display_during_raw_encoding_closes_capture_without_reply() {
        use crate::capture_worker::CaptureWorker;
        use spectrum_contracts::Delivery;
        use spectrum_horizon::{displays::Display, synthetic::SyntheticSource, targets::Bounds};
        use spectrum_runtime::{Session, SessionConfig};
        use std::io::{self, Write};
        use std::sync::{Arc, Mutex, mpsc};
        use std::time::{Duration, Instant};
        struct Sink(Arc<Mutex<Vec<u8>>>);
        impl Write for Sink {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(data);
                Ok(data.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let mut manager =
            super::Manager::new(Arc::new(Mutex::new(Box::new(Sink(Arc::clone(&bytes))))));
        let source = SyntheticSource::new(8, 8, Delivery::ChangeDriven);
        let control = source.control();
        let worker = CaptureWorker::start(Session::attach(source, SessionConfig::default()));
        let held = worker.shared_session();
        let display = Display {
            bounds: Bounds {
                x: 0,
                y: 0,
                width: 8,
                height: 8,
            },
            primary: true,
        };
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        control.mark_changed();
        manager
            .start_display_task(serde_json::json!(41), false, move |cancelled| {
                crate::mcp::display_image_from_worker_with_encoder(
                    &worker,
                    display,
                    "fixture",
                    None,
                    Some(cancelled),
                    |_| {
                        entered_tx.send(()).unwrap();
                        release_rx.recv().unwrap();
                        Ok(Vec::new())
                    },
                )
            })
            .unwrap();
        entered_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        manager.cancel(&serde_json::json!(41));
        release_tx.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while manager.any_running() {
            assert!(
                Instant::now() < deadline,
                "cancelled display task did not finish"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            bytes.lock().unwrap().is_empty(),
            "cancelled capture returned a response"
        );
        let session = held.lock().unwrap();
        assert!(session.is_closed());
        assert_eq!(session.diagnostics().history_bytes, 0);
        assert_eq!(session.diagnostics().pool_bytes, 0);
    }

    #[test]
    fn display_task_cancellation_keeps_slot_until_worker_finishes() {
        use std::io::{self, Write};
        use std::sync::{Arc, Mutex, atomic::Ordering, mpsc};
        use std::time::{Duration, Instant};
        struct Sink(Arc<Mutex<Vec<u8>>>);
        impl Write for Sink {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(data);
                Ok(data.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let mut manager =
            super::Manager::new(Arc::new(Mutex::new(Box::new(Sink(Arc::clone(&bytes))))));
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        manager
            .start_display_task(serde_json::json!(1), false, move |cancelled| {
                entered_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                assert!(cancelled.load(Ordering::Acquire));
                Ok(vec![
                    serde_json::json!({"type":"text","text":"must not be sent"}),
                ])
            })
            .unwrap();
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(manager.display_running());
        manager.cancel(&serde_json::json!(1));
        assert!(
            manager
                .start_display_task(serde_json::json!(2), false, |_| Ok(vec![]))
                .unwrap_err()
                .starts_with("busy:")
        );
        release_tx.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while manager.any_running() {
            assert!(Instant::now() < deadline, "cancelled task did not finish");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!manager.display_running());
        assert!(
            bytes.lock().unwrap().is_empty(),
            "cancelled task returned a response"
        );
        manager
            .start_display_task(serde_json::json!(2), false, |_| {
                Ok(vec![serde_json::json!({"type":"text","text":"ok"})])
            })
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while manager.any_running() {
            assert!(Instant::now() < deadline, "next task did not finish");
            std::thread::sleep(Duration::from_millis(5));
        }
        let reply: serde_json::Value = serde_json::from_slice(&bytes.lock().unwrap()).unwrap();
        assert_eq!(reply["id"], 2);
        assert_eq!(reply["result"]["content"][0]["text"], "ok");
    }

    #[test]
    fn unknown_known_window_prevents_claiming_absence() {
        assert!(!super::window_absence_proven(0, 0, 1, false));
        assert!(!super::window_absence_proven(0, 1, 0, false));
        assert!(!super::window_absence_proven(0, 0, 0, true));
        assert!(!super::window_absence_proven(1, 0, 0, false));
        assert!(super::window_absence_proven(0, 0, 0, false));
    }
    use super::{
        LockWait, condition_before_deadline, element_condition, lock_session, observed_quiet_ms,
        quiet_through_poll,
    };
    #[test]
    fn case_insensitive_title_match_still_checks_window_identity() {
        use super::{WindowJob, window_matches};
        use serde_json::json;
        use spectrum_horizon::targets::{Bounds, WindowInfo};
        let job = WindowJob {
            id: json!(1),
            modern: false,
            title: Some("FiXtUrE".into()),
            pid: Some(42),
            absent: true,
            timeout: 100,
            allowed_processes: Some(vec![(42, 123)]),
            known_windows: Vec::new(),
        };
        let mut window = WindowInfo {
            id: 1,
            title: "fixture".into(),
            process: "app.exe".into(),
            pid: Some(42),
            process_start: None,
            owner: None,
            bounds: Bounds {
                x: 0,
                y: 0,
                width: 1,
                height: 1,
            },
            blocked: false,
        };
        assert_eq!(window_matches(&[window.clone()], &job), (0, true));
        window.process_start = Some(123);
        assert_eq!(window_matches(&[window.clone()], &job), (1, false));
        window.process_start = Some(999);
        assert_eq!(window_matches(&[window.clone()], &job), (0, false));
        window.process_start = None;
        window.pid = None;
        assert_eq!(window_matches(&[window.clone()], &job), (0, true));
        window.title = "other".into();
        assert_eq!(window_matches(&[window], &job), (0, false));
    }
    #[test]
    fn late_conditions_do_not_satisfy_the_wait_deadline() {
        use std::time::Duration;
        assert!(condition_before_deadline(
            true,
            Duration::from_millis(100),
            100
        ));
        assert!(!condition_before_deadline(
            true,
            Duration::from_micros(100_001),
            100
        ));
        assert!(!condition_before_deadline(
            false,
            Duration::from_millis(50),
            100
        ));
    }
    #[cfg(windows)]
    #[test]
    fn manager_retires_waits_while_session_lock_remains_held() {
        use super::{Job, Manager, StableJob, TextJob, Track, WaitTargetCheck};
        use serde_json::json;
        use spectrum_contracts::{Delivery, FrameId, Generation, MonotonicNanos, SurfaceId};
        use spectrum_horizon::{synthetic::SyntheticSource, targets};
        use spectrum_runtime::{Session, SessionConfig};
        use std::io::{BufRead, BufReader};
        use std::process::{Child, Command, Stdio};
        use std::sync::{Arc, Mutex};
        use std::time::{Duration, Instant};

        struct Fixture(Child);
        impl Drop for Fixture {
            fn drop(&mut self) {
                drop(self.0.stdin.take());
                let _ = self.0.wait();
            }
        }
        let mut fixture = Fixture(
            Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "mcp::tests::external_window_fixture",
                    "--nocapture",
                ])
                .env("SPECTRUM_EXTERNAL_WINDOW_FIXTURE", "1")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let mut output = BufReader::new(fixture.0.stdout.take().unwrap());
        let hwnd = loop {
            let mut line = String::new();
            assert_ne!(
                output.read_line(&mut line).unwrap(),
                0,
                "external fixture unavailable"
            );
            if let Some((_, value)) = line.trim().split_once("SPECTRUM_FIXTURE_HWND=") {
                break value.parse::<u64>().unwrap();
            }
        };
        let info = targets::list_task()
            .unwrap()
            .into_iter()
            .find(|w| w.id == hwnd)
            .expect("fixture must be discoverable");
        let session = Arc::new(Mutex::new(Session::attach(
            SyntheticSource::new(32, 32, Delivery::ChangeDriven),
            SessionConfig::default(),
        )));
        let held = session.lock().unwrap();
        let mut manager = Manager::new(Arc::new(Mutex::new(Box::new(std::io::stdout()))));
        manager
            .start_stable(StableJob {
                id: json!(1),
                modern: false,
                window: info.clone(),
                allowed_processes: None,
                session: Arc::clone(&session),
                frame: FrameId(1),
                generation: Generation(1),
                capture_drops: None,
                region: None,
                quiet: 100,
                timeout: 2_000,
            })
            .unwrap();
        manager
            .start_text(TextJob {
                id: json!(2),
                modern: false,
                window: info.clone(),
                allowed_processes: None,
                session: Arc::clone(&session),
                text: "fixture".into(),
                timeout: 500,
            })
            .unwrap();
        manager
            .start(Job {
                id: json!(3),
                modern: false,
                target_check: WaitTargetCheck::Window {
                    expected: info,
                    allowed_processes: None,
                },
                session: Arc::clone(&session),
                track: Track {
                    action: 1,
                    receipt: json!({"action":1,"delivery":"sent"}),
                    surface: SurfaceId(1),
                    before: FrameId(1),
                    sent: MonotonicNanos(0),
                    input_return_sample: None,
                    capture_drops: None,
                },
                region: None,
                quiet: 100,
                timeout: 500,
            })
            .unwrap();
        std::thread::sleep(Duration::from_millis(100));
        assert!(
            manager.is_running(&json!(1))
                && manager.is_running(&json!(2))
                && manager.is_running(&json!(3))
        );
        manager.cancel(&json!(1));
        let deadline = Instant::now() + Duration::from_secs(3);
        while manager.any_running() {
            assert!(
                Instant::now() < deadline,
                "workers remained active with the lock held"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        drop(held);
        drop(fixture);
    }
    #[test]
    fn locked_session_wait_can_be_cancelled_or_expire() {
        use spectrum_contracts::Delivery;
        use spectrum_horizon::synthetic::SyntheticSource;
        use spectrum_runtime::{Session, SessionConfig};
        use std::sync::{
            Mutex,
            atomic::{AtomicBool, Ordering},
        };
        use std::time::{Duration, Instant};

        let session = Mutex::new(Session::attach(
            SyntheticSource::new(8, 8, Delivery::ChangeDriven),
            SessionConfig::default(),
        ));
        let held = session.lock().unwrap();
        let cancelled = AtomicBool::new(false);
        std::thread::scope(|scope| {
            let worker = scope.spawn(|| {
                matches!(
                    lock_session(&session, &cancelled, Instant::now(), 2_000),
                    Err(LockWait::Cancelled)
                )
            });
            std::thread::sleep(Duration::from_millis(30));
            cancelled.store(true, Ordering::Release);
            assert!(worker.join().unwrap());
        });
        cancelled.store(false, Ordering::Release);
        let start = Instant::now();
        assert!(matches!(
            lock_session(&session, &cancelled, start, 50),
            Err(LockWait::TimedOut)
        ));
        assert!(start.elapsed() < Duration::from_secs(1));
        drop(held);
        assert!(lock_session(&session, &cancelled, Instant::now(), 50).is_ok());
    }
    #[test]
    fn response_stays_unsettled_until_poll_resumes() {
        use super::{Track, observe};
        use spectrum_contracts::{
            Delivery, Frame, FrameId, MonotonicNanos, SpectrumError, Surface, SurfaceId, Visibility,
        };
        use spectrum_horizon::{CaptureSource, synthetic::SyntheticSource};
        use spectrum_runtime::{Session, SessionConfig};

        struct Visible(SyntheticSource);
        impl CaptureSource for Visible {
            fn surface(&self) -> &Surface {
                self.0.surface()
            }
            fn now(&self) -> MonotonicNanos {
                self.0.now()
            }
            fn poll_frame(&mut self) -> Result<Option<Frame>, SpectrumError> {
                self.0.poll_frame()
            }
            fn visibility(&self) -> Visibility {
                Visibility::Visible
            }
        }
        let source = SyntheticSource::new(32, 32, Delivery::ChangeDriven);
        let control = source.control();
        let mut session = Session::attach(Visible(source), SessionConfig::default());
        session.pump().unwrap();
        control.advance(1);
        let sent = session.now().unwrap();
        control.mark_changed();
        session.pump().unwrap();
        let comparison_time = session.history().summary(FrameId(1)).unwrap().captured_at.0;
        let first_change_time = session.history().summary(FrameId(2)).unwrap().captured_at.0;
        let input_return_sample = MonotonicNanos(first_change_time + 1_000_000);
        control.advance(100_000_000);
        control.mark_changed();
        session.pump().unwrap();
        let track = Track {
            action: 1,
            receipt: serde_json::json!({"action":1,"delivery":"sent"}),
            surface: SurfaceId(1),
            before: FrameId(1),
            sent,
            input_return_sample: Some(input_return_sample),
            capture_drops: None,
        };
        let after_sample_time = session.history().summary(FrameId(3)).unwrap().captured_at.0;
        control.advance(1_000_000_000);
        let stalled = observe(&mut session, &track, None, 500).unwrap();
        assert_eq!(stalled["changed"], true, "{stalled}");
        assert_eq!(stalled["input_dispatch_started_at_ns"], sent.0);
        assert_eq!(stalled["first_change_frame"], 2);
        assert!(first_change_time >= sent.0);
        assert_eq!(stalled["first_change_timestamp_ns"], first_change_time);
        assert_eq!(stalled["first_change_time_source"], "capture");
        assert_eq!(stalled["comparison_frame"], 1);
        assert_eq!(stalled["comparison_timestamp_ns"], comparison_time);
        assert_eq!(stalled["comparison_time_source"], "capture");
        let post_dispatch = &stalled["post_dispatch_observation"];
        assert_eq!(post_dispatch["status"], "observed");
        assert_eq!(post_dispatch["sample_at_ns"], input_return_sample.0);
        assert_eq!(post_dispatch["changed_at_or_after_sample"], true);
        // The change-driven source captures one synthetic tick after the 100 ms
        // advance; the return sample was 1 ms after the previous changed frame.
        let expected_post_sample_delay_ns = 100_000_000 - 1_000_000 + 33_333_333;
        assert_eq!(
            after_sample_time - input_return_sample.0,
            expected_post_sample_delay_ns
        );
        assert_eq!(post_dispatch["first_change_frame"], 3);
        assert_eq!(
            post_dispatch["first_change_timestamp_ns"],
            after_sample_time
        );
        assert_eq!(post_dispatch["first_change_time_source"], "capture");
        assert_eq!(
            post_dispatch["first_change_at_or_after_sample_ms"],
            expected_post_sample_delay_ns / 1_000_000
        );
        assert_eq!(post_dispatch["comparison_frame"], 2);
        assert_eq!(post_dispatch["changed_within_gap_before_sample"], true);
        let mut equal_sample = track.clone();
        equal_sample.input_return_sample = Some(MonotonicNanos(first_change_time));
        let equal_tick = observe(&mut session, &equal_sample, None, 500).unwrap();
        assert_eq!(
            equal_tick["post_dispatch_observation"]["first_change_frame"],
            2
        );
        assert_eq!(
            equal_tick["post_dispatch_observation"]["first_change_at_or_after_sample_ms"],
            0
        );
        assert_eq!(stalled["settled"], false, "{stalled}");
        session.pump().unwrap();
        let resumed = observe(&mut session, &track, None, 500).unwrap();
        assert_eq!(resumed["settled"], true, "{resumed}");
        let mut without_return_sample = track.clone();
        without_return_sample.input_return_sample = None;
        let no_clock = observe(&mut session, &without_return_sample, None, 500).unwrap();
        assert!(no_clock["post_dispatch_observation"].is_null());
    }
    #[test]
    fn response_settling_excludes_time_since_last_poll() {
        assert_eq!(quiet_through_poll(1_000, 200, Some(700)), Some(100));
        assert_eq!(quiet_through_poll(1_000, 200, Some(0)), Some(800));
        assert_eq!(quiet_through_poll(1_000, 200, Some(900)), Some(0));
        assert_eq!(quiet_through_poll(1_000, 200, None), None);
        assert_eq!(quiet_through_poll(1_000, 200, Some(1_001)), None);
    }
    #[test]
    fn quiet_only_counts_through_the_last_successful_poll() {
        assert_eq!(
            observed_quiet_ms(10_000_000_000, 3_000, Some(2_000_000_000)),
            1_000
        );
        assert_eq!(
            observed_quiet_ms(10_000_000_000, 3_000, Some(4_000_000_000)),
            0
        );
        assert_eq!(
            observed_quiet_ms(500_000_000, 3_000, Some(100_000_000)),
            400
        );
        assert_eq!(observed_quiet_ms(10_000_000_000, 3_000, None), 0);
    }
    #[test]
    fn stopped_and_resumed_session_polling_bound_quiet() {
        use spectrum_contracts::{Delivery, FrameId};
        use spectrum_horizon::synthetic::SyntheticSource;
        use spectrum_runtime::{Session, SessionConfig};

        let source = SyntheticSource::new(32, 32, Delivery::ChangeDriven);
        let control = source.control();
        let mut session = Session::attach(source, SessionConfig::default());
        session.pump().unwrap();
        control.advance(1_000_000_000);
        let (_, quiet) = session.changes_since(FrameId(1), None).unwrap();
        let poll_age = session.freshness().since_last_poll_nanos;
        assert_eq!(observed_quiet_ms(quiet, 1_000, poll_age), 0);

        // A successful no-frame poll confirms the static session is still polled.
        session.pump().unwrap();
        let (_, quiet) = session.changes_since(FrameId(1), None).unwrap();
        let poll_age = session.freshness().since_last_poll_nanos;
        assert_eq!(observed_quiet_ms(quiet, 1_000, poll_age), 1_000);
    }
    #[test]
    fn incomplete_tree_cannot_prove_absence() {
        assert!(!element_condition(0, false, true));
        assert!(element_condition(0, true, true));
        assert!(element_condition(1, false, false));
        assert!(!element_condition(1, true, true));
    }

    #[test]
    fn unknown_bounds_cannot_prove_point_absence() {
        use spectrum_observe::access::Node;
        use spectrum_observe::values::{ElementQuery, elements_json};
        let node = Node {
            kind: "button",
            name: "File".into(),
            id: String::new(),
            value: None,
            password: false,
            enabled: Some(true),
            offscreen: Some(false),
            selected: None,
            expanded: None,
            checked: None,
            depth: 0,
            parent_index: None,
            bounds: None,
        };
        let query = ElementQuery {
            at: Some((10.0, 10.0)),
            ..ElementQuery::default()
        };
        let answer = elements_json(&[node], (0, 0), &query, true, true);
        let matched = answer["matched"].as_u64().unwrap();
        let complete = answer["complete"].as_bool().unwrap();
        assert!(!element_condition(matched, complete, true));
        assert_eq!(matched, 0);
        assert!(!complete);
    }

    #[test]
    fn unknown_enabled_state_does_not_change_structural_absence_completeness() {
        use spectrum_observe::access::Node;
        use spectrum_observe::values::{ElementQuery, elements_json};
        let node = Node {
            kind: "button",
            name: "Save".into(),
            id: String::new(),
            value: None,
            password: false,
            enabled: None,
            offscreen: Some(false),
            selected: None,
            expanded: None,
            checked: None,
            depth: 0,
            parent_index: None,
            bounds: Some((0, 0, 10, 10)),
        };
        let query = ElementQuery {
            name: Some("Missing".into()),
            ..ElementQuery::default()
        };
        let answer = elements_json(&[node], (0, 0), &query, true, true);
        let matched = answer["matched"].as_u64().unwrap();
        let complete = answer["complete"].as_bool().unwrap();
        assert_eq!(matched, 0);
        assert!(complete);
        assert!(element_condition(matched, complete, true));
    }

    #[test]
    fn unreadable_offscreen_state_cannot_prove_element_absence() {
        use spectrum_observe::access::Node;
        use spectrum_observe::values::{ElementQuery, elements_json};
        let node = Node {
            kind: "button",
            name: "Save".into(),
            id: String::new(),
            value: None,
            password: false,
            enabled: Some(true),
            offscreen: None,
            selected: None,
            expanded: None,
            checked: None,
            depth: 0,
            parent_index: None,
            bounds: Some((0, 0, 10, 10)),
        };
        let query = ElementQuery {
            name: Some("Missing".into()),
            ..ElementQuery::default()
        };
        let answer = elements_json(&[node], (0, 0), &query, true, false);
        let matched = answer["matched"].as_u64().unwrap();
        let complete = answer["complete"].as_bool().unwrap();
        assert_eq!(matched, 0);
        assert!(!complete);
        assert!(!element_condition(matched, complete, true));
    }

    #[test]
    fn cancelling_input_request_keeps_id_until_cooperative_task_exits_and_suppresses_reply() {
        use super::Manager;
        use serde_json::json;
        use std::io::{self, Write};
        use std::sync::atomic::Ordering;
        use std::sync::{Arc, Mutex, mpsc};
        use std::time::{Duration, Instant};

        struct Sink(Arc<Mutex<Vec<u8>>>);
        impl Write for Sink {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(data);
                Ok(data.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let bytes = Arc::new(Mutex::new(Vec::new()));
        let output = Arc::new(Mutex::new(
            Box::new(Sink(Arc::clone(&bytes))) as Box<dyn Write + Send>
        ));
        let mut manager = Manager::new(output);
        let id = json!(71);
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let (cancel_seen_tx, cancel_seen_rx) = mpsc::channel();
        manager
            .start_input_action_task(id.clone(), false, move |cancelled| {
                let _ = entered_tx.send(());
                release_rx
                    .recv_timeout(Duration::from_secs(2))
                    .map_err(|_| "fake input call timed out".to_owned())?;
                let _ = cancel_seen_tx.send(cancelled.load(Ordering::Acquire));
                Ok(vec![json!({"type":"text","text":"suppressed"})])
            })
            .unwrap();
        assert!(entered_rx.recv_timeout(Duration::from_secs(2)).is_ok());
        assert!(manager.input_action_running());
        manager.cancel(&id);
        assert!(
            manager.is_running(&id),
            "request id remains reserved during the OS call"
        );
        assert!(
            manager.input_action_running(),
            "action gate remains until the call exits"
        );
        let _ = release_tx.send(());

        let deadline = Instant::now() + Duration::from_secs(2);
        while manager.any_running() {
            assert!(Instant::now() < deadline, "cancelled action did not finish");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(cancel_seen_rx.recv_timeout(Duration::from_secs(2)).unwrap());
        assert!(!manager.input_action_running());
        assert!(
            bytes.lock().unwrap().is_empty(),
            "cancelled response was sent"
        );
    }

    #[test]
    fn input_action_gate_releases_before_response_write_but_keeps_request_id() {
        use super::Manager;
        use serde_json::json;
        use std::io::{self, Write};
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, Mutex, mpsc};
        use std::time::{Duration, Instant};

        struct GateSink {
            bytes: Arc<Mutex<Vec<u8>>>,
            entered: mpsc::Sender<()>,
            release: mpsc::Receiver<()>,
            first: AtomicBool,
        }
        impl Write for GateSink {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                if self.first.swap(false, Ordering::AcqRel) {
                    let _ = self.entered.send(());
                    self.release
                        .recv_timeout(Duration::from_secs(2))
                        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "sink gate"))?;
                }
                self.bytes.lock().unwrap().extend_from_slice(data);
                Ok(data.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let bytes = Arc::new(Mutex::new(Vec::new()));
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let output = Arc::new(Mutex::new(Box::new(GateSink {
            bytes: Arc::clone(&bytes),
            entered: entered_tx,
            release: release_rx,
            first: AtomicBool::new(true),
        }) as Box<dyn Write + Send>));
        let mut manager = Manager::new(output);
        let first_id = json!(72);
        manager
            .start_input_action_task(first_id.clone(), false, |_| {
                Ok(vec![json!({"type":"text","text":"done"})])
            })
            .unwrap();
        assert!(entered_rx.recv_timeout(Duration::from_secs(2)).is_ok());
        assert!(
            !manager.input_action_running(),
            "OS action completed before response write"
        );
        assert!(
            manager.is_running(&first_id),
            "request ID remains reserved during response commit"
        );
        assert_eq!(
            manager
                .start_input_action_task(first_id.clone(), false, |_| Ok(Vec::new()))
                .unwrap_err(),
            "busy: request id is already running"
        );
        manager
            .start_input_action_task(json!(73), false, |_| Ok(Vec::new()))
            .unwrap();
        assert!(
            manager.input_action_running(),
            "the next action can start before prior response write finishes"
        );
        let _ = release_tx.send(());

        let deadline = Instant::now() + Duration::from_secs(2);
        while manager.any_running() || manager.threads.iter().any(|thread| !thread.is_finished()) {
            assert!(
                Instant::now() < deadline,
                "input action response workers did not finish"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!manager.input_action_running());
        assert!(
            String::from_utf8(bytes.lock().unwrap().clone())
                .unwrap()
                .contains("done")
        );
    }

    #[test]
    fn interaction_cancel_has_one_reserved_slot_at_the_request_limit() {
        use super::{Manager, RequestState};
        use serde_json::json;
        use std::io::{self, Write};
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, Mutex, mpsc};
        use std::time::Duration;

        struct Sink(Arc<Mutex<Vec<u8>>>);
        impl Write for Sink {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(data);
                Ok(data.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let bytes = Arc::new(Mutex::new(Vec::new()));
        let output = Arc::new(Mutex::new(
            Box::new(Sink(Arc::clone(&bytes))) as Box<dyn Write + Send>
        ));
        let mut manager = Manager::new(output);
        for index in 0..7 {
            manager
                .register_request(
                    format!("wait-{index}"),
                    Arc::new(RequestState::new(Arc::new(AtomicBool::new(false)))),
                    false,
                )
                .unwrap();
        }

        let (action_entered_tx, action_entered_rx) = mpsc::channel();
        let (release_action_tx, release_action_rx) = mpsc::channel();
        manager
            .start_input_action_task(json!(81), false, move |_| {
                let _ = action_entered_tx.send(());
                release_action_rx
                    .recv_timeout(Duration::from_secs(2))
                    .map_err(|_| "fake action timed out".to_owned())?;
                Ok(Vec::new())
            })
            .unwrap();
        assert!(
            action_entered_rx
                .recv_timeout(Duration::from_secs(2))
                .is_ok()
        );
        assert_eq!(
            manager.running.lock().unwrap().len(),
            8,
            "seven unrelated waits plus the input action fill the ordinary request limit"
        );

        let (cancel_entered_tx, cancel_entered_rx) = mpsc::channel();
        let (release_cancel_tx, release_cancel_rx) = mpsc::channel();
        manager
            .start_input_cancel_task(
                json!(82),
                false,
                || {},
                move |_| {
                    let _ = cancel_entered_tx.send(());
                    // Stay registered until the test has counted the running slots.
                    release_cancel_rx
                        .recv_timeout(Duration::from_secs(2))
                        .map_err(|_| "fake cancellation timed out".to_owned())?;
                    Ok(Vec::new())
                },
            )
            .expect("interaction cancellation has one bounded reserved slot");
        assert!(
            cancel_entered_rx
                .recv_timeout(Duration::from_secs(2))
                .is_ok()
        );
        assert_eq!(manager.running.lock().unwrap().len(), 9);

        let _ = release_cancel_tx.send(());
        let _ = release_action_tx.send(());
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while manager.input_action_running() || manager.is_running(&json!(82)) {
            assert!(
                std::time::Instant::now() < deadline,
                "input tasks did not finish"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!manager.input_cancel_running.load(Ordering::Acquire));
    }

    #[test]
    fn input_cancel_pre_start_hook_runs_only_after_request_id_registration() {
        use super::Manager;
        use serde_json::json;
        use std::io::{self, Write};
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, Mutex, mpsc};
        use std::time::{Duration, Instant};

        struct Sink;
        impl Write for Sink {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                Ok(data.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let output = Arc::new(Mutex::new(Box::new(Sink) as Box<dyn Write + Send>));
        let mut manager = Manager::new(output);
        let occupied_id = json!(83);
        let (action_entered_tx, action_entered_rx) = mpsc::channel();
        let (release_action_tx, release_action_rx) = mpsc::channel();
        manager
            .start_input_action_task(occupied_id.clone(), false, move |_| {
                let _ = action_entered_tx.send(());
                release_action_rx
                    .recv_timeout(Duration::from_secs(2))
                    .map_err(|_| "fake action timed out".to_owned())?;
                Ok(Vec::new())
            })
            .unwrap();
        assert!(
            action_entered_rx
                .recv_timeout(Duration::from_secs(2))
                .is_ok()
        );

        let rejected_hook_called = Arc::new(AtomicBool::new(false));
        let rejected_hook = Arc::clone(&rejected_hook_called);
        let error = manager
            .start_input_cancel_task(
                occupied_id,
                false,
                move || rejected_hook.store(true, Ordering::Release),
                |_| Ok(Vec::new()),
            )
            .unwrap_err();
        assert_eq!(error, "busy: request id is already running");
        assert!(!rejected_hook_called.load(Ordering::Acquire));
        assert!(!manager.input_cancel_running.load(Ordering::Acquire));

        let accepted_id = json!(84);
        let running = Arc::clone(&manager.running);
        let accepted_hook_called = Arc::new(AtomicBool::new(false));
        let accepted_hook = Arc::clone(&accepted_hook_called);
        let (cancel_entered_tx, cancel_entered_rx) = mpsc::channel();
        manager
            .start_input_cancel_task(
                accepted_id.clone(),
                false,
                move || {
                    assert!(
                        running
                            .lock()
                            .unwrap()
                            .contains_key(&accepted_id.to_string())
                    );
                    accepted_hook.store(true, Ordering::Release);
                },
                move |_| {
                    let _ = cancel_entered_tx.send(());
                    Ok(Vec::new())
                },
            )
            .unwrap();
        assert!(accepted_hook_called.load(Ordering::Acquire));
        assert!(
            cancel_entered_rx
                .recv_timeout(Duration::from_secs(2))
                .is_ok()
        );

        let _ = release_action_tx.send(());
        let deadline = Instant::now() + Duration::from_secs(2);
        while manager.any_running() {
            assert!(Instant::now() < deadline, "input tasks did not finish");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn dropping_manager_cancels_input_task_and_waits_for_fake_cleanup() {
        use super::Manager;
        use serde_json::json;
        use std::io::{self, Write};
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, Mutex, mpsc};
        use std::time::Duration;

        struct Sink;
        impl Write for Sink {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                Ok(data.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let output = Arc::new(Mutex::new(Box::new(Sink) as Box<dyn Write + Send>));
        let cleanup_done = Arc::new(AtomicBool::new(false));
        let cleanup_task = Arc::clone(&cleanup_done);
        let (entered_tx, entered_rx) = mpsc::channel();
        let mut manager = Manager::new(output);
        manager
            .start_input_action_task(json!(91), false, move |cancelled| {
                entered_tx.send(()).unwrap();
                while !cancelled.load(Ordering::Acquire) {
                    std::thread::sleep(Duration::from_millis(1));
                }
                cleanup_task.store(true, Ordering::Release);
                Err("cancelled: fake cleanup complete".into())
            })
            .unwrap();
        assert!(entered_rx.recv_timeout(Duration::from_secs(2)).is_ok());

        drop(manager);
        assert!(
            cleanup_done.load(Ordering::Acquire),
            "Manager shutdown joins the cooperative action after cleanup"
        );
    }
}

/// A whole display where one tile keeps changing (a clock, a caret, a video) while an
/// input's answer is localized elsewhere, on a scripted clock.
#[cfg(test)]
mod busy_display_tests {
    use super::{Job, Manager, Track, WaitTargetCheck, observe, response_wait_met};
    use serde_json::{Value, json};
    use spectrum_contracts::{
        Capabilities, Delivery, ErrorKind, Frame, FrameId, FrameMeta, Generation, MonotonicNanos,
        PixelFormat, SpectrumError, Surface, SurfaceId, TimeSource, Visibility,
    };
    use spectrum_horizon::CaptureSource;
    use spectrum_runtime::{Session, SessionConfig};
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};

    const MS: u64 = 1_000_000;
    /// 3x2 tiles of 64 px: the busy tile is (0, 0), the answer is in (2, 1).
    const W: u32 = 192;
    const H: u32 = 128;
    /// A display changing in every 20 ms capture-worker tick (one frame per tick).
    const FRAME_MS: u64 = 20;

    struct Display {
        surface: Surface,
        clock: Arc<AtomicU64>,
        queue: Arc<Mutex<VecDeque<Frame>>>,
    }
    impl CaptureSource for Display {
        fn surface(&self) -> &Surface {
            &self.surface
        }
        fn now(&self) -> MonotonicNanos {
            MonotonicNanos(self.clock.load(Ordering::SeqCst))
        }
        fn poll_frame(&mut self) -> Result<Option<Frame>, SpectrumError> {
            Ok(self.queue.lock().unwrap().pop_front())
        }
        fn visibility(&self) -> Visibility {
            Visibility::Visible
        }
    }

    struct Script {
        session: Session,
        clock: Arc<AtomicU64>,
        queue: Arc<Mutex<VecDeque<Frame>>>,
        next_id: u64,
        t_ms: u64,
    }

    impl Script {
        fn new() -> Self {
            let clock = Arc::new(AtomicU64::new(0));
            let queue = Arc::new(Mutex::new(VecDeque::new()));
            let source = Display {
                surface: Surface {
                    id: SurfaceId(1),
                    generation: Generation(1),
                    width: W,
                    height: H,
                    format: PixelFormat::Rgba8,
                    capabilities: Capabilities {
                        delivery: Delivery::Polled,
                        time_source: TimeSource::Capture,
                    },
                },
                clock: Arc::clone(&clock),
                queue: Arc::clone(&queue),
            };
            Self {
                session: Session::attach(source, SessionConfig::default()),
                clock,
                queue,
                next_id: 1,
                t_ms: 0,
            }
        }

        /// Captures and pumps one frame every 20 ms until `end_ms`. The busy tile
        /// changes in every frame; the answer tile changes in frames captured within
        /// `answer` (ms, inclusive).
        fn run_until(&mut self, end_ms: u64, answer: Option<(u64, u64)>) {
            while self.t_ms + FRAME_MS <= end_ms {
                self.t_ms += FRAME_MS;
                let id = self.next_id;
                self.next_id += 1;
                let mut pixels = vec![0u8; (W * H * 4) as usize];
                let mut paint = |x: u32, y: u32, value: u8| {
                    pixels[((y * W + x) * 4) as usize] = value;
                };
                paint(1, 1, id as u8 | 1);
                if let Some((from, to)) = answer
                    && (from..=to).contains(&self.t_ms)
                {
                    paint(130, 70, id as u8 | 1);
                } else if answer.is_some_and(|(_, to)| self.t_ms > to) {
                    // The answer stays painted as it last was.
                    paint(130, 70, 0xEE);
                }
                self.queue.lock().unwrap().push_back(Frame {
                    meta: FrameMeta {
                        id: FrameId(id),
                        surface: SurfaceId(1),
                        generation: Generation(1),
                        captured_at: MonotonicNanos(self.t_ms * MS),
                        time_source: TimeSource::Capture,
                    },
                    width: W,
                    height: H,
                    format: PixelFormat::Rgba8,
                    pixels,
                });
                self.clock.store(self.t_ms * MS, Ordering::SeqCst);
                self.session.pump().unwrap();
            }
        }

        /// The baseline and send time of an input sent 5 ms after the newest frame.
        fn send(&mut self) -> Track {
            let before = self.session.newest_observation().unwrap().frame;
            self.clock.store(self.t_ms * MS + 5 * MS, Ordering::SeqCst);
            Track {
                action: 1,
                receipt: json!({"action":1,"delivery":"sent"}),
                surface: SurfaceId(1),
                before,
                sent: self.session.now().unwrap(),
                input_return_sample: None,
                capture_drops: None,
            }
        }
    }

    #[test]
    fn a_localized_answer_settles_outside_a_tile_that_keeps_changing() {
        let mut script = Script::new();
        script.run_until(3_000, None);
        let track = script.send();
        // The answer runs from 100 to 300 ms after the input; the busy tile never
        // stops, so the whole display never has a 300 ms quiet interval.
        script.run_until(6_000, Some((3_100, 3_300)));

        let answer = observe(&mut script.session, &track, None, 300).unwrap();
        assert_eq!(answer["changed"], true, "{answer}");
        assert_eq!(answer["settled"], false, "{answer}");
        assert_eq!(answer["moving_before"], true, "{answer}");
        let scoped = &answer["outside_prior_activity"];
        assert_eq!(scoped["excluded_tiles"], 1, "{answer}");
        assert_eq!(
            scoped["excluded_area"],
            json!({"x":0,"y":0,"width":64,"height":64})
        );
        assert_eq!(scoped["lookback_ms"], 2_000);
        assert_eq!(scoped["lookback_complete"], true, "{answer}");
        assert_eq!(scoped["changed"], true, "{answer}");
        assert_eq!(scoped["first_change_ms"], 95, "{answer}");
        // The last repaint of the answer (to its final value) is at 3,320 ms.
        assert_eq!(scoped["last_change_ms"], 315, "{answer}");
        assert_eq!(
            scoped["area"],
            json!({"x":128,"y":64,"width":64,"height":64})
        );
        assert_eq!(scoped["settled"], true, "{answer}");
        assert_eq!(answer["outcome"], "settled_outside_prior_activity");
        assert!(response_wait_met(&answer));

        // Asked with the caller's region, the narrower answer is not given and the
        // region alone decides.
        let region = spectrum_contracts::Rect {
            x: 128,
            y: 64,
            width: 64,
            height: 64,
        };
        let in_region = observe(&mut script.session, &track, Some(region), 300).unwrap();
        assert!(in_region["outside_prior_activity"].is_null());
        assert_eq!(in_region["settled"], true, "{in_region}");
        assert_eq!(in_region["outcome"], "settled");
    }

    #[test]
    fn surroundings_alone_changing_is_not_an_answer() {
        let mut script = Script::new();
        script.run_until(3_000, None);
        let track = script.send();
        script.run_until(6_000, None);

        let answer = observe(&mut script.session, &track, None, 300).unwrap();
        assert_eq!(answer["changed"], true, "{answer}");
        assert_eq!(answer["settled"], false);
        assert_eq!(answer["outside_prior_activity"]["changed"], false);
        assert_eq!(answer["outside_prior_activity"]["settled"], false);
        assert_eq!(answer["outcome"], "changed_only_in_prior_activity");
        assert!(!response_wait_met(&answer));
    }

    #[test]
    fn an_answer_still_going_on_is_not_settled() {
        let mut script = Script::new();
        script.run_until(3_000, None);
        let track = script.send();
        script.run_until(4_000, Some((3_100, 10_000)));
        let answer = observe(&mut script.session, &track, None, 300).unwrap();
        assert_eq!(answer["outside_prior_activity"]["changed"], true);
        assert_eq!(answer["outside_prior_activity"]["settled"], false);
        assert_eq!(answer["outcome"], "changed_not_settled");
        assert!(!response_wait_met(&answer));
    }

    #[test]
    fn a_wait_right_after_an_input_on_a_busy_display_does_not_expire() {
        let mut script = Script::new();
        script.run_until(3_000, None);
        let track = script.send();
        // A full 10 s wait (the longest allowed) on a display that changes in every
        // pumped frame, started right after the input: every summary after the
        // baseline is still held, so the answer is given, not `expired_frame`.
        script.run_until(13_100, Some((3_100, 3_300)));
        let answer = observe(&mut script.session, &track, None, 300).unwrap();
        assert_eq!(answer["outcome"], "settled_outside_prior_activity");
        assert_eq!(answer["since_sent_ms"], 10_095);
        // Expiry stays explicit once what followed the baseline is gone (60 s).
        script.run_until(64_000, None);
        let expired = observe(&mut script.session, &track, None, 300).unwrap_err();
        assert!(expired.starts_with("expired_frame"), "{expired}");
        assert_eq!(
            script
                .session
                .response_outside_prior_activity(track.before, track.sent, 300 * MS, 2_000 * MS)
                .unwrap_err()
                .kind(),
            ErrorKind::ExpiredFrame
        );
    }

    #[test]
    fn wait_response_is_met_with_its_scope_named_on_a_busy_display() {
        use std::io::{self, Write};
        use std::time::{Duration, Instant};

        struct Sink(Arc<Mutex<Vec<u8>>>);
        impl Write for Sink {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(data);
                Ok(data.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let run = |answer: Option<(u64, u64)>| -> (Value, bool) {
            let bytes = Arc::new(Mutex::new(Vec::new()));
            let output = Arc::new(Mutex::new(
                Box::new(Sink(Arc::clone(&bytes))) as Box<dyn Write + Send>
            ));
            let mut manager = Manager::new(output);
            let mut script = Script::new();
            script.run_until(3_000, None);
            let track = script.send();
            script.run_until(4_500, answer);
            manager
                .start(Job {
                    id: json!(7),
                    modern: false,
                    session: Arc::new(Mutex::new(script.session)),
                    track,
                    target_check: WaitTargetCheck::Display {
                        check_topology: Box::new(|| Ok(())),
                    },
                    region: None,
                    quiet: 300,
                    timeout: 200,
                })
                .unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            while manager.any_running() {
                assert!(Instant::now() < deadline, "wait did not finish");
                std::thread::sleep(Duration::from_millis(5));
            }
            let line = String::from_utf8(bytes.lock().unwrap().clone()).unwrap();
            let reply: Value = serde_json::from_str(line.trim()).unwrap();
            let result = &reply["result"];
            let body = serde_json::from_str(result["content"][0]["text"].as_str().unwrap())
                .unwrap_or_else(|_| result["content"][0]["text"].clone());
            (body, result["isError"] == true)
        };

        let (met, failed) = run(Some((3_100, 3_300)));
        assert!(!failed, "{met}");
        assert_eq!(met["met"], true);
        assert_eq!(met["settled"], false, "the whole display never settled");
        assert_eq!(met["outcome"], "settled_outside_prior_activity");

        let (unmet, failed) = run(None);
        assert!(failed, "{unmet}");
        assert_eq!(unmet["met"], false);
        assert_eq!(unmet["outcome"], "changed_only_in_prior_activity");
    }
}
