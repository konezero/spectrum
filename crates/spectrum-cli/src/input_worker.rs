//! One explicitly enabled input lease, watched for human take-back.
use crate::input_lock::{Acquired, InputLock};
use serde_json::{Value, json};
use spectrum_contracts::{ActionId, FrameId, Generation, InputAction, MonotonicNanos, SurfaceId};
use spectrum_horizon::CaptureDrops;
use spectrum_runtime::{FrameSummary, InputActionRequest, InputControl, InputSink, Target};
use std::sync::{
    Arc, Mutex, TryLockError, Weak,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

#[derive(Clone)]
pub(crate) struct InputFrameContext {
    pub target_session: String,
    pub baseline: FrameSummary,
    pub dispatch_started_at: MonotonicNanos,
    pub capture_drops: Option<CaptureDrops>,
}

#[derive(Clone)]
pub(crate) struct FrameAfterCandidate {
    pub action: u64,
    pub target_session: String,
    pub surface: SurfaceId,
    pub generation: Generation,
    pub width: u32,
    pub height: u32,
    pub baseline: FrameSummary,
    pub dispatch_started_at: MonotonicNanos,
    pub input_return_sample: MonotonicNanos,
    pub capture_drops: Option<CaptureDrops>,
}

#[derive(Clone)]
struct ReceiptFrameTracking {
    target_session: String,
    surface: SurfaceId,
    generation: Generation,
    width: u32,
    height: u32,
    baseline: FrameSummary,
    dispatch_started_at: MonotonicNanos,
    input_return_sample: Option<MonotonicNanos>,
    capture_drops: Option<CaptureDrops>,
}

/// How long after an action the foreground window is read again. A hypothesis, not a
/// measured activation latency; a slower activation reads as unchanged.
const FOREGROUND_SETTLE: Duration = if cfg!(test) {
    Duration::ZERO
} else {
    Duration::from_millis(100)
};

/// Receipt fields for the foreground window before and after an action. Only process
/// ids are reported, never titles. `foreground_changed` is `"unknown"` when either
/// side could not be read, never a guess.
fn foreground_report(
    before: Option<spectrum_horizon::input::ForegroundWindow>,
    after: Option<spectrum_horizon::input::ForegroundWindow>,
) -> [(&'static str, Value); 2] {
    let changed = match (before, after) {
        (Some(before), Some(after)) => json!(before.id != after.id),
        _ => json!("unknown"),
    };
    [
        ("foreground_changed", changed),
        (
            "foreground",
            json!({
                "before_pid": before.and_then(|w| w.pid),
                "after_pid": after.and_then(|w| w.pid),
            }),
        ),
    ]
}

struct InputFramePin {
    before: Option<FrameId>,
    observed: Option<InputFrameContext>,
}

struct StoredReceipt {
    interaction: u64,
    value: Value,
    frame_tracking: Option<ReceiptFrameTracking>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReceiptSnapshotError {
    Busy,
}

struct State {
    control: InputControl,
    sink: Box<dyn InputSink + Send>,
    start: Instant,
    revoked: bool,
    unsafe_input: bool,
    active: Option<u64>,
    lease_duration_ns: Option<u64>,
    lease_deadline: Option<MonotonicNanos>,
    lease_expired: bool,
    lease_renewal_unsupported: bool,
    next: u64,
    receipts: Vec<StoredReceipt>,
    finished: std::collections::VecDeque<Value>,
    finished_evicted: u64,
    /// The cross-process input lock, held while the active interaction's lease is.
    input_lock: Option<Acquired>,
}

impl State {
    /// Gives the cross-process lock back as soon as no lease is held: after finish,
    /// cancel, take-back, monitor failure or expiry, input cannot be sent anyway.
    fn release_input_lock_if_idle(&mut self) {
        if self.active.is_none() || self.lease_deadline.is_none() {
            self.input_lock = None;
        }
    }
    fn input_lock_report(&self) -> Value {
        self.input_lock
            .as_ref()
            .map(Acquired::report)
            .unwrap_or_else(|| json!({"state":"released"}))
    }
    fn revoked_error(&self) -> String {
        if self.unsafe_input {
            "input_state_unknown: input was disabled after a failed input release".into()
        } else if self.control.monitor_failed() {
            "input_monitor_unavailable: input monitoring failed; input is disabled".into()
        } else if self.lease_expired {
            "permission_denied: input lease expired without renewal; restart the MCP process with person-enabled --allow-input to begin a new interaction".into()
        } else {
            "cancelled_by_person: input was taken back".into()
        }
    }
    fn now(&self) -> spectrum_contracts::MonotonicNanos {
        spectrum_contracts::MonotonicNanos(
            self.start
                .elapsed()
                .as_nanos()
                .try_into()
                .unwrap_or(u64::MAX),
        )
    }
    fn watch(&mut self) {
        let check_at = self.now();
        self.watch_with_clock(check_at, |state| state.now(), false);
    }
    #[cfg(test)]
    fn watch_at(&mut self, now: MonotonicNanos) {
        self.watch_with_clock(now, |_| now, false);
    }
    #[cfg(test)]
    fn watch_at_times(&mut self, check_at: MonotonicNanos, after_check: MonotonicNanos) {
        self.watch_with_clock(check_at, |_| after_check, false);
    }
    fn watch_tick(&mut self) {
        let check_at = self.now();
        self.watch_with_clock(check_at, |state| state.now(), true);
    }
    #[cfg(test)]
    fn watch_tick_at(&mut self, now: MonotonicNanos) {
        self.watch_with_clock(now, |_| now, true);
    }
    #[cfg(test)]
    fn watch_tick_at_times(&mut self, check_at: MonotonicNanos, after_check: MonotonicNanos) {
        self.watch_with_clock(check_at, |_| after_check, true);
    }
    fn watch_with_clock<F>(&mut self, check_at: MonotonicNanos, after_check: F, periodic: bool)
    where
        F: FnOnce(&Self) -> MonotonicNanos,
    {
        if self.control.check_person(self.sink.as_mut(), check_at) || self.control.monitor_failed()
        {
            self.revoked = true;
        }
        let now = after_check(self);
        self.finish_watch(now, periodic);
        self.release_input_lock_if_idle();
    }
    fn finish_watch(&mut self, now: MonotonicNanos, periodic: bool) {
        if self.active.is_none() || self.revoked || self.unsafe_input {
            self.lease_duration_ns = None;
            self.lease_deadline = None;
            return;
        }
        if self
            .lease_deadline
            .is_some_and(|deadline| now.0 >= deadline.0)
        {
            self.control.end();
            self.lease_duration_ns = None;
            self.lease_deadline = None;
            self.lease_expired = true;
            return;
        }
        if self.control.lease(now).is_none() {
            self.control.end();
            self.lease_duration_ns = None;
            self.lease_deadline = None;
            return;
        }
        if !periodic || !self.sink.supports_person_takeback_monitoring() {
            return;
        }
        let (Some(duration_ns), Some(lease)) = (self.lease_duration_ns, self.control.lease(now))
        else {
            return;
        };
        match self.control.renew(lease.id, duration_ns, now) {
            Ok(renewed) => self.lease_deadline = Some(renewed.expires_at),
            Err(_) => {
                // Renewal is only valid for a live lease. Never turn a missed
                // deadline into a new grant or a fresh input-monitor baseline.
                self.control.end();
                self.lease_duration_ns = None;
                self.lease_deadline = None;
                self.lease_expired = true;
            }
        }
    }
    fn after_action(&mut self, now: MonotonicNanos) {
        if self.control.monitor_failed() {
            self.revoked = true;
        }
        if self.control.lease(now).is_none() {
            if !self.revoked
                && !self.unsafe_input
                && self
                    .lease_deadline
                    .is_some_and(|deadline| now.0 >= deadline.0)
            {
                self.lease_expired = true;
            }
            self.lease_duration_ns = None;
            self.lease_deadline = None;
        }
        self.release_input_lock_if_idle();
    }
}

pub struct InputWorker {
    lock: InputLock,
    state: Arc<Mutex<State>>,
    stop: Arc<AtomicBool>,
    thread: Mutex<Option<JoinHandle<()>>>,
    action_cancellation: Mutex<ActionCancellation>,
    cancelled_interaction: AtomicU64,
}

#[derive(Default)]
struct ActionCancellation {
    interaction: Option<u64>,
    interaction_cancelled: bool,
    active_action: Option<Weak<AtomicBool>>,
}

struct ActiveActionRegistration<'a> {
    worker: &'a InputWorker,
    cancelled: Arc<AtomicBool>,
}

impl Drop for ActiveActionRegistration<'_> {
    fn drop(&mut self) {
        self.worker.clear_action_cancel(&self.cancelled);
    }
}

impl InputWorker {
    fn watcher_stopped(&self) -> bool {
        self.thread
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_ref()
            .is_none_or(JoinHandle::is_finished)
    }
    fn require_watcher(&self) -> Result<(), String> {
        if self.watcher_stopped() {
            Err("input_monitor_unavailable: input watcher stopped; input is disabled".into())
        } else {
            Ok(())
        }
    }
    pub fn monitor_failed(&self) -> bool {
        if self.watcher_stopped() {
            return true;
        }
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.watch();
        state.control.monitor_failed()
    }
    pub fn input_state_unknown(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .unsafe_input
    }
    pub fn revoked(&self) -> bool {
        if self.watcher_stopped() {
            return true;
        }
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.watch();
        state.revoked
    }
    pub fn lease_expired(&self) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.watch();
        state.lease_expired
    }
    pub fn lease_renewal_unsupported(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .lease_renewal_unsupported
    }
    /// The cross-process input lock as this process sees it, for `scope_status`. Never
    /// probes the lock: reading status must not take it from another process.
    pub fn input_lock_status(&self) -> Value {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut status = match &state.input_lock {
            Some(lock) => lock.report(),
            None => json!({"state":"not_held"}),
        };
        status["scope"] = json!("user_session");
        status["wait_limit_ms"] = json!(self.lock.wait().as_millis() as u64);
        status["max_hold_ms"] = json!(self.lock.max_hold().as_millis() as u64);
        status["idle_limit_ms"] = json!(self.lock.idle_hold().as_millis() as u64);
        status
    }
    pub fn has_active_interaction(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active
            .is_some()
    }
    #[cfg(test)]
    pub(crate) fn expire_active_lease_for_test(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let deadline = state.lease_deadline.expect("active lease deadline");
        state.watch_at(deadline);
    }
    #[cfg(test)]
    pub(crate) fn stop_watcher_for_test(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(watcher) = self
            .thread
            .get_mut()
            .unwrap_or_else(|error| error.into_inner())
            .take()
        {
            let _ = watcher.join();
        }
    }
    pub fn retire_for_switch(&self) -> Result<bool, String> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.watch();
        if state.active.is_some() {
            return Err(
                "busy: finish or cancel the active interaction before switching targets".into(),
            );
        }
        Ok(state.revoked)
    }
    /// Rebind an active interaction to a new window without renewing its lease.
    /// Returns false when no interaction is active; then the worker can be retired.
    pub fn rebind(
        &self,
        mut sink: Box<dyn InputSink + Send>,
        target: Target,
    ) -> Result<bool, String> {
        self.require_watcher()?;
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.watch();
        if state.active.is_none() {
            return Ok(false);
        }
        if state.revoked {
            return Err(state.revoked_error());
        }
        let now = state.now();
        let unsupported_renewal = !sink.supports_person_takeback_monitoring();
        let state = &mut *state;
        if let Err(error) = state
            .control
            .rebind(state.sink.as_mut(), sink.as_mut(), target, now)
        {
            if error.kind() == spectrum_contracts::ErrorKind::CancelledByPerson
                || state.control.monitor_failed()
            {
                state.revoked = true;
            }
            return Err(error.to_string());
        }
        state.sink = sink;
        state.lease_renewal_unsupported |= unsupported_renewal;
        Ok(true)
    }
    pub fn new(sink: Box<dyn InputSink + Send>) -> Self {
        Self::with_lock(sink, InputLock::for_session())
    }

    pub(crate) fn with_lock(sink: Box<dyn InputSink + Send>, lock: InputLock) -> Self {
        let state = Arc::new(Mutex::new(State {
            control: InputControl::new(),
            sink,
            start: Instant::now(),
            revoked: false,
            unsafe_input: false,
            active: None,
            lease_duration_ns: None,
            lease_deadline: None,
            lease_expired: false,
            lease_renewal_unsupported: false,
            next: 0,
            receipts: Vec::new(),
            finished: std::collections::VecDeque::new(),
            finished_evicted: 0,
            input_lock: None,
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let watched = Arc::clone(&state);
        let stopped = Arc::clone(&stop);
        let thread = thread::spawn(move || {
            while !stopped.load(Ordering::Acquire) {
                watched
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .watch_tick();
                thread::sleep(Duration::from_millis(20));
            }
            watched
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .control
                .end();
        });
        Self {
            lock,
            state,
            stop,
            thread: Mutex::new(Some(thread)),
            action_cancellation: Mutex::new(ActionCancellation::default()),
            cancelled_interaction: AtomicU64::new(0),
        }
    }

    pub fn start(&self, target: Target, seconds: u64, frame: Option<u64>) -> Result<Value, String> {
        self.start_with_id(target, seconds, frame, &AtomicBool::new(false))
            .map(|(result, _)| result)
    }

    fn start_gate(state: &mut State, seconds: u64) -> Result<(), String> {
        state.watch();
        if state.revoked {
            return Err(state.revoked_error());
        }
        if state.active.is_some() {
            return Err("busy: an interaction is already active".into());
        }
        if state.lease_renewal_unsupported {
            return Err("permission_denied: this input backend cannot monitor keyboard takeback; no further input interaction can be granted in this MCP process".into());
        }
        if state.lease_expired {
            return Err(
                "permission_denied: input lease expired without renewal; a new person-authorized MCP session is required".into(),
            );
        }
        if !(1..=60).contains(&seconds) {
            return Err("invalid_argument: seconds must be 1 to 60".into());
        }
        Ok(())
    }

    /// Starts an interaction. Before the lease is granted it takes the cross-process
    /// input lock, waiting for it without holding this worker's state, so the watcher
    /// keeps running; `cancelled` ends the wait.
    pub(crate) fn start_with_id(
        &self,
        target: Target,
        seconds: u64,
        frame: Option<u64>,
        cancelled: &AtomicBool,
    ) -> Result<(Value, u64), String> {
        self.require_watcher()?;
        Self::start_gate(
            &mut self.state.lock().unwrap_or_else(|e| e.into_inner()),
            seconds,
        )?;
        // Dropped, and so released, on any error below.
        let input_lock = self.lock.acquire(cancelled)?;
        self.require_watcher()?;
        let (id, result) = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            Self::start_gate(&mut state, seconds)?;
            // Reserve the interaction identifier before touching the platform
            // monitor or granting an OS lease. Once grant succeeds, the rest
            // of this transition must not fail with an orphaned lease.
            let id = state
                .next
                .checked_add(1)
                .ok_or("quota_exceeded: interaction ids exhausted")?;
            let now = state.now();
            let lease_duration_ns = seconds * 1_000_000_000;
            let state = &mut *state;
            let lease = state
                .control
                .grant(state.sink.as_mut(), target, lease_duration_ns, now)
                .map_err(|e| e.to_string())?;
            state.next = id;
            state.active = Some(id);
            state.lease_duration_ns = Some(lease_duration_ns);
            state.lease_deadline = Some(lease.expires_at);
            state.lease_renewal_unsupported |= !state.sink.supports_person_takeback_monitoring();
            state.receipts.clear();
            let lock_report = input_lock.report();
            state.input_lock = Some(input_lock);
            let result = json!({"interaction":id,"lease":lease.id,"seconds":seconds,"surface":target.surface.0,"generation":target.generation.0,"start_frame":frame,"input_lock":lock_report});
            (id, result)
        };
        let mut cancellation = self
            .action_cancellation
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        cancellation.interaction = Some(id);
        cancellation.interaction_cancelled = false;
        cancellation.active_action = None;
        Ok((result, id))
    }

    #[cfg(test)]
    pub fn act(
        &self,
        id: u64,
        target: Target,
        generation: Generation,
        frame: Option<spectrum_contracts::FrameId>,
        action: &InputAction,
    ) -> Result<Value, String> {
        self.act_cancellable(
            id,
            target,
            generation,
            frame,
            action,
            Arc::new(AtomicBool::new(false)),
        )
    }

    #[cfg(test)]
    pub fn act_cancellable(
        &self,
        id: u64,
        target: Target,
        generation: Generation,
        frame: Option<spectrum_contracts::FrameId>,
        action: &InputAction,
        cancelled: Arc<AtomicBool>,
    ) -> Result<Value, String> {
        self.act_cancellable_inner(
            id,
            target,
            generation,
            InputFramePin {
                before: frame,
                observed: None,
            },
            action,
            cancelled,
        )
    }

    pub(crate) fn act_observed(
        &self,
        id: u64,
        target: Target,
        generation: Generation,
        context: InputFrameContext,
        action: &InputAction,
    ) -> Result<Value, String> {
        self.act_observed_cancellable(
            id,
            target,
            generation,
            context,
            action,
            Arc::new(AtomicBool::new(false)),
        )
    }

    pub(crate) fn act_observed_cancellable(
        &self,
        id: u64,
        target: Target,
        generation: Generation,
        context: InputFrameContext,
        action: &InputAction,
        cancelled: Arc<AtomicBool>,
    ) -> Result<Value, String> {
        if context.baseline.generation != target.generation
            || context.baseline.captured_at > context.dispatch_started_at
        {
            return Err(
                "stale_reference: input frame context does not match the target or source clock"
                    .into(),
            );
        }
        let frame = Some(context.baseline.frame);
        self.act_cancellable_inner(
            id,
            target,
            generation,
            InputFramePin {
                before: frame,
                observed: Some(context),
            },
            action,
            cancelled,
        )
    }

    fn act_cancellable_inner(
        &self,
        id: u64,
        target: Target,
        generation: Generation,
        frame_pin: InputFramePin,
        action: &InputAction,
        cancelled: Arc<AtomicBool>,
    ) -> Result<Value, String> {
        {
            let mut cancellation = self
                .action_cancellation
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if cancellation.interaction != Some(id) {
                return Err("stale_reference: unknown or completed interaction".into());
            }
            if cancellation.interaction_cancelled {
                return Err("cancelled: the interaction is already being cancelled".into());
            }
            if cancellation
                .active_action
                .as_ref()
                .and_then(Weak::upgrade)
                .is_some()
            {
                return Err("busy: an input action is already active".into());
            }
            cancellation.active_action = Some(Arc::downgrade(&cancelled));
        }
        let _registration = ActiveActionRegistration {
            worker: self,
            cancelled: Arc::clone(&cancelled),
        };
        (|| {
            self.require_watcher()?;
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.watch();
            if state.active != Some(id) {
                return Err("stale_reference: unknown or completed interaction".into());
            }
            if state.receipts.len() >= 64 {
                return Err("quota_exceeded: finish this interaction before more input".into());
            }
            if state.revoked {
                return Err(state.revoked_error());
            }
            // Registered so that the lock's hold limit can stop this action; refused
            // once that limit has passed.
            let _lock_action = match &state.input_lock {
                Some(Acquired::Held(held)) => Some(held.begin_action(&cancelled)?),
                _ => None,
            };
            let now = state.now();
            let state = &mut *state;
            let foreground_before = state.sink.foreground_window();
            let typed = match action {
                InputAction::Type { text } => Some((text.as_str(), state.sink.focused_text())),
                _ => None,
            };
            // A resize inside the interaction (fullscreen, say) must not end it: a
            // caller that names the new generation has seen the new geometry.
            state.control.follow_generation(target, generation);
            let receipt = state.control.act_cancellable(
                state.sink.as_mut(),
                InputActionRequest {
                    target,
                    generation,
                    action,
                    frame_before: frame_pin.before,
                    now,
                },
                &cancelled,
            );
            if state.control.taken_back() {
                state.revoked = true;
            }
            if matches!(
                &receipt.delivery,
                spectrum_contracts::DeliveryStatus::Refused {
                    kind: spectrum_contracts::ErrorKind::CancelledByPerson,
                    ..
                } | spectrum_contracts::DeliveryStatus::Partial {
                    kind: spectrum_contracts::ErrorKind::CancelledByPerson,
                    ..
                } | spectrum_contracts::DeliveryStatus::Refused {
                    kind: spectrum_contracts::ErrorKind::InputStateUnknown,
                    ..
                } | spectrum_contracts::DeliveryStatus::Partial {
                    kind: spectrum_contracts::ErrorKind::InputStateUnknown,
                    ..
                }
            ) {
                state.revoked = true;
            }
            if matches!(
                &receipt.delivery,
                spectrum_contracts::DeliveryStatus::Refused {
                    kind: spectrum_contracts::ErrorKind::InputStateUnknown,
                    ..
                } | spectrum_contracts::DeliveryStatus::Partial {
                    kind: spectrum_contracts::ErrorKind::InputStateUnknown,
                    ..
                }
            ) {
                state.unsafe_input = true;
            }
            let after_action = state.now();
            state.after_action(after_action);
            let mut result = spectrum_observe::input::receipt_json(&receipt);
            if let Some((text, before)) = typed
                && receipt.delivery == spectrum_contracts::DeliveryStatus::Sent
            {
                let sink = &mut state.sink;
                result["text_check"] =
                    json!(check_typed_text(text, before.as_deref(), || sink.focused_text()));
            }
            result["input_lock"] = state.input_lock_report();
            if !matches!(
                &receipt.delivery,
                spectrum_contracts::DeliveryStatus::Refused { .. }
            ) {
                // Sampled once the window system has had a moment to apply a
                // focus change the action caused; an unread side is `unknown`.
                if !FOREGROUND_SETTLE.is_zero() {
                    thread::sleep(FOREGROUND_SETTLE);
                }
                let foreground_after = state.sink.foreground_window();
                for (key, value) in foreground_report(foreground_before, foreground_after) {
                    result[key] = value;
                }
            }
            let frame_tracking = frame_pin.observed.map(|context| ReceiptFrameTracking {
                target_session: context.target_session,
                surface: target.surface,
                generation: target.generation,
                width: target.width,
                height: target.height,
                baseline: context.baseline,
                dispatch_started_at: context.dispatch_started_at,
                input_return_sample: None,
                capture_drops: context.capture_drops,
            });
            state.receipts.push(StoredReceipt {
                interaction: id,
                value: result.clone(),
                frame_tracking,
            });
            Ok(result)
        })()
    }

    pub(crate) fn record_input_return_sample(
        &self,
        target_session: &str,
        action: u64,
        sample: Option<MonotonicNanos>,
    ) -> Option<Value> {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        let receipt = state.receipts.iter_mut().find(|receipt| {
            receipt.value["action"].as_u64() == Some(action)
                && receipt
                    .frame_tracking
                    .as_ref()
                    .is_some_and(|tracking| tracking.target_session == target_session)
        })?;
        let tracking = receipt.frame_tracking.as_mut()?;
        if tracking.input_return_sample.is_none() {
            tracking.input_return_sample = sample;
        }
        Some(receipt.value.clone())
    }

    pub(crate) fn receipt_snapshot_for_action(
        &self,
        target_session: &str,
        action: u64,
    ) -> Option<Value> {
        let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        receipt_snapshot_in_state(&state, target_session, action)
    }

    /// Read the canonical receipt without blocking an MCP request loop behind an OS input call.
    pub(crate) fn try_receipt_snapshot_for_action(
        &self,
        target_session: &str,
        action: u64,
    ) -> Result<Option<Value>, ReceiptSnapshotError> {
        let state = match self.state.try_lock() {
            Ok(state) => state,
            Err(TryLockError::Poisoned(error)) => error.into_inner(),
            Err(TryLockError::WouldBlock) => return Err(ReceiptSnapshotError::Busy),
        };
        Ok(receipt_snapshot_in_state(&state, target_session, action))
    }

    /// Do not let a receipt retained across rebind acquire a frame from the new session.
    pub(crate) fn clear_frame_after_tracking(&self) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        for receipt in &mut state.receipts {
            receipt.frame_tracking = None;
        }
    }

    pub(crate) fn frame_after_candidates(
        &self,
        target_session: &str,
        wait_for_state: bool,
    ) -> Vec<FrameAfterCandidate> {
        let state = if wait_for_state {
            self.state.lock().unwrap_or_else(|error| error.into_inner())
        } else {
            match self.state.try_lock() {
                Ok(state) => state,
                Err(TryLockError::Poisoned(error)) => error.into_inner(),
                Err(TryLockError::WouldBlock) => return Vec::new(),
            }
        };
        let Some(active) = state.active else {
            return Vec::new();
        };
        state
            .receipts
            .iter()
            .filter_map(|receipt| {
                if receipt.interaction != active
                    || receipt.value["frame_after"].as_u64().is_some()
                    || receipt.value["delivery"] == "refused"
                {
                    return None;
                }
                let tracking = receipt.frame_tracking.as_ref()?;
                if tracking.target_session != target_session
                    || receipt.value["frame_before"].as_u64() != Some(tracking.baseline.frame.0)
                {
                    return None;
                }
                Some(FrameAfterCandidate {
                    action: receipt.value["action"].as_u64()?,
                    target_session: tracking.target_session.clone(),
                    surface: tracking.surface,
                    generation: tracking.generation,
                    width: tracking.width,
                    height: tracking.height,
                    baseline: tracking.baseline.clone(),
                    dispatch_started_at: tracking.dispatch_started_at,
                    input_return_sample: tracking.input_return_sample?,
                    capture_drops: tracking.capture_drops,
                })
            })
            .collect()
    }

    pub(crate) fn note_frame_after(
        &self,
        target_session: &str,
        action: u64,
        frame: FrameId,
        wait_for_state: bool,
    ) -> Option<Value> {
        let mut state = if wait_for_state {
            self.state.lock().unwrap_or_else(|error| error.into_inner())
        } else {
            match self.state.try_lock() {
                Ok(state) => state,
                Err(TryLockError::Poisoned(error)) => error.into_inner(),
                Err(TryLockError::WouldBlock) => return None,
            }
        };
        let active = state.active?;
        let index = state.receipts.iter().position(|receipt| {
            let Some(generation) = receipt.value["generation"].as_u64().map(Generation) else {
                return false;
            };
            receipt.interaction == active
                && receipt.value["action"].as_u64() == Some(action)
                && receipt.value["frame_after"].is_null()
                && receipt.value["delivery"] != "refused"
                && receipt.frame_tracking.as_ref().is_some_and(|tracking| {
                    tracking.target_session == target_session
                        && tracking.generation == generation
                        && frame > tracking.baseline.frame
                })
        })?;
        if !state.control.note_frame_after(ActionId(action), frame) {
            return None;
        }
        let receipt = &mut state.receipts[index];
        receipt.value["frame_after"] = json!(frame.0);
        Some(receipt.value.clone())
    }

    fn clear_action_cancel(&self, cancelled: &Arc<AtomicBool>) {
        let mut cancellation = self
            .action_cancellation
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if cancellation
            .active_action
            .as_ref()
            .and_then(Weak::upgrade)
            .is_some_and(|active| Arc::ptr_eq(&active, cancelled))
        {
            cancellation.active_action = None;
        }
    }

    fn cancel_active_action(&self) {
        let mut cancellation = self
            .action_cancellation
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(id) = cancellation.interaction {
            self.cancelled_interaction.store(id, Ordering::Release);
            cancellation.interaction_cancelled = true;
        }
        if let Some(cancelled) = cancellation.active_action.as_ref().and_then(Weak::upgrade) {
            cancelled.store(true, Ordering::Release);
        }
    }

    /// Publish trusted-host cancellation before optional frame bookkeeping.
    pub(crate) fn request_cancel_active(&self) {
        self.cancel_active_action();
    }

    pub(crate) fn request_cancel_action_for(&self, id: u64) {
        let mut cancellation = self
            .action_cancellation
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if cancellation.interaction != Some(id) {
            return;
        }
        // Interaction IDs start at one. Publish the exact-ID cancel intent
        // independently of State, which an active OS call may hold.
        self.cancelled_interaction.store(id, Ordering::Release);
        cancellation.interaction_cancelled = true;
        if let Some(cancelled) = cancellation.active_action.as_ref().and_then(Weak::upgrade) {
            cancelled.store(true, Ordering::Release);
        }
    }

    pub(crate) fn is_interaction_cancelled(&self, id: u64) -> bool {
        self.cancelled_interaction.load(Ordering::Acquire) == id
    }

    pub fn finish(&self, id: u64, cancelled: bool, frame: Option<u64>) -> Result<Value, String> {
        if cancelled {
            self.request_cancel_action_for(id);
        }
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(result) = state
            .finished
            .iter()
            .find(|r| r["interaction"].as_u64() == Some(id))
        {
            return Ok(result.clone());
        }
        if state.active != Some(id) {
            return Err("stale_reference: unknown or completed interaction".into());
        }
        state.watch();
        let cancelled =
            cancelled || state.revoked || self.cancelled_interaction.load(Ordering::Acquire) == id;
        Ok(Self::finish_locked(&mut state, id, cancelled, frame))
    }

    /// The trusted host can recover the active interaction after quiescing,
    /// without needing a provider-supplied interaction or target reference.
    pub fn cancel_active(&self, frame: Option<u64>) -> Option<Value> {
        self.cancel_active_action();
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let id = state.active?;
        state.watch();
        Some(Self::finish_locked(&mut state, id, true, frame))
    }

    /// Read only an already-finished interaction; never finish an active one.
    pub fn finished_interaction(&self, id: u64) -> Option<Value> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state
            .finished
            .iter()
            .find(|r| r["interaction"].as_u64() == Some(id))
            .cloned()
    }

    /// Bounded identifiers only; eviction is counted for this worker lifetime.
    pub fn finished_inventory(&self) -> (Vec<Value>, u64) {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let items = state
            .finished
            .iter()
            .map(|r| {
                json!({
                    "interaction":r["interaction"], "status":r["status"]
                })
            })
            .collect();
        (items, state.finished_evicted)
    }

    /// Copy bounded finished results when the host-controlled server retires this worker.
    pub fn finished_snapshot(&self) -> (Vec<Value>, u64) {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        (
            state.finished.iter().cloned().collect(),
            state.finished_evicted,
        )
    }

    fn finish_locked(state: &mut State, id: u64, cancelled: bool, frame: Option<u64>) -> Value {
        state.control.end();
        state.active = None;
        state.lease_duration_ns = None;
        state.lease_deadline = None;
        state.input_lock = None;
        let receipts = std::mem::take(&mut state.receipts)
            .into_iter()
            .map(|receipt| receipt.value)
            .collect::<Vec<_>>();
        let result = json!({"interaction":id,"status":if cancelled {"cancelled"} else {"completed"},"end_frame":frame,"receipts":receipts});
        state.finished.push_back(result.clone());
        if state.finished.len() > 64 {
            state.finished.pop_front();
            state.finished_evicted = state.finished_evicted.saturating_add(1);
        }
        result
    }
}

impl Drop for InputWorker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self
            .thread
            .get_mut()
            .unwrap_or_else(|error| error.into_inner())
            .take()
        {
            let _ = thread.join();
        }
    }
}

fn receipt_snapshot_in_state(state: &State, target_session: &str, action: u64) -> Option<Value> {
    if let Some(active) = state.active
        && let Some(receipt) = state.receipts.iter().find(|receipt| {
            receipt.interaction == active
                && receipt.value["action"].as_u64() == Some(action)
                && receipt
                    .frame_tracking
                    .as_ref()
                    .is_some_and(|tracking| tracking.target_session == target_session)
        })
    {
        return Some(receipt.value.clone());
    }
    state.finished.iter().rev().find_map(|interaction| {
        interaction["receipts"]
            .as_array()?
            .iter()
            .find(|receipt| receipt["action"].as_u64() == Some(action))
            .cloned()
    })
}

/// How long typed text may take to show in the focused field before it counts as
/// different.
const TYPED_TEXT_SETTLE: Duration = Duration::from_millis(600);

/// Whether the focused field shows `text` after it was typed: `matches`, `differs`, or
/// `unknown` when the field cannot be read or did not change. `before` is its value from
/// before the typing and `read` gives its value now. Only this word leaves the worker,
/// never a field's value.
fn check_typed_text(
    text: &str,
    before: Option<&str>,
    mut read: impl FnMut() -> Option<String>,
) -> &'static str {
    let lines = |s: &str| s.replace("\r\n", "\n").replace('\r', "\n");
    let text = lines(text);
    let text = text.trim_end_matches('\n');
    let Some(before) = before.map(lines) else {
        return "unknown";
    };
    if text.is_empty() || text.contains(|c: char| c.is_control() && c != '\n') {
        return "unknown";
    }
    let deadline = std::time::Instant::now() + TYPED_TEXT_SETTLE;
    loop {
        let Some(now) = read().map(|s| lines(&s)) else {
            return "unknown";
        };
        if now != before && now.contains(text) {
            return "matches";
        }
        if std::time::Instant::now() >= deadline {
            return if now == before { "unknown" } else { "differs" };
        }
        thread::sleep(Duration::from_millis(60));
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn typed_text_is_compared_with_the_focused_field() {
        let check = |text, before: Option<&str>, after: Option<&str>| {
            super::check_typed_text(text, before, || after.map(str::to_owned))
        };
        let korean = "시험이 끝났습니다.";
        assert_eq!(check(korean, Some(""), Some(korean)), "matches");
        assert_eq!(check(korean, Some(""), Some("이이 다다다다.")), "differs");
        assert_eq!(check("a\nb\n", Some("x"), Some("xa\rb\r")), "matches");
        assert_eq!(check("a\nb", Some(""), Some("ab")), "differs");
        assert_eq!(check("abc", Some("same"), Some("same")), "unknown");
        assert_eq!(check("abc", None, Some("abc")), "unknown");
        assert_eq!(check("abc", Some(""), None), "unknown");
        assert_eq!(check("a\tb", Some(""), Some("a")), "unknown");
    }

    use super::*;
    use spectrum_contracts::{Button, ErrorKind, Generation, SpectrumError, SurfaceId, TimeSource};
    use spectrum_runtime::{DeliveryError, ScreenAction};

    struct Fake {
        person: Arc<AtomicBool>,
    }
    impl InputSink for Fake {
        fn supports_person_takeback_monitoring(&self) -> bool {
            true
        }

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
            self.person.swap(false, Ordering::AcqRel)
        }
        fn is_at(&mut self, _: i32, _: i32) -> Result<bool, SpectrumError> {
            Ok(true)
        }
        fn deliver(&mut self, _: &ScreenAction) -> Result<(), DeliveryError> {
            Ok(())
        }
    }
    struct GrantProbeSink {
        reset_calls: Arc<std::sync::atomic::AtomicUsize>,
        cursor_calls: Arc<std::sync::atomic::AtomicUsize>,
    }
    impl InputSink for GrantProbeSink {
        fn reset_input_monitor(&mut self) -> Result<(), SpectrumError> {
            self.reset_calls.fetch_add(1, Ordering::AcqRel);
            Ok(())
        }
        fn origin(&mut self) -> Result<(i32, i32), SpectrumError> {
            Ok((0, 0))
        }
        fn cursor(&mut self) -> Result<(i32, i32), SpectrumError> {
            self.cursor_calls.fetch_add(1, Ordering::AcqRel);
            Ok((0, 0))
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
        fn deliver(&mut self, _: &ScreenAction) -> Result<(), DeliveryError> {
            Ok(())
        }
    }
    struct PointerOnly;
    impl InputSink for PointerOnly {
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
        fn is_at(&mut self, _: i32, _: i32) -> Result<bool, SpectrumError> {
            Ok(true)
        }
        fn deliver(&mut self, _: &ScreenAction) -> Result<(), DeliveryError> {
            Ok(())
        }
    }
    struct PartialSink;
    impl InputSink for PartialSink {
        fn supports_person_takeback_monitoring(&self) -> bool {
            true
        }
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
        fn is_at(&mut self, _: i32, _: i32) -> Result<bool, SpectrumError> {
            Ok(true)
        }
        fn deliver(&mut self, _: &ScreenAction) -> Result<(), DeliveryError> {
            Err(DeliveryError {
                partly: true,
                error: SpectrumError::new(ErrorKind::Busy, "fixture partial delivery"),
            })
        }
    }
    fn target() -> Target {
        Target {
            surface: SurfaceId(1),
            generation: Generation(1),
            width: 100,
            height: 100,
        }
    }

    #[test]
    fn interaction_id_overflow_is_rejected_before_monitor_reset_or_lease_grant() {
        let reset_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let cursor_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let worker = InputWorker::new(Box::new(GrantProbeSink {
            reset_calls: Arc::clone(&reset_calls),
            cursor_calls: Arc::clone(&cursor_calls),
        }));
        worker
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .next = u64::MAX;

        let error = worker.start(target(), 60, None).unwrap_err();
        assert!(error.contains("quota_exceeded: interaction ids exhausted"));
        assert_eq!(reset_calls.load(Ordering::Acquire), 0);
        assert_eq!(cursor_calls.load(Ordering::Acquire), 0);
        let state = worker
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        assert!(state.control.lease(state.now()).is_none());
        assert!(state.active.is_none());
    }
    fn state_with_lease(sink: Box<dyn InputSink + Send>, duration_ns: u64) -> State {
        let mut state = State {
            control: InputControl::new(),
            sink,
            start: Instant::now(),
            revoked: false,
            unsafe_input: false,
            active: None,
            lease_duration_ns: None,
            lease_deadline: None,
            lease_expired: false,
            lease_renewal_unsupported: false,
            next: 0,
            receipts: Vec::new(),
            finished: std::collections::VecDeque::new(),
            finished_evicted: 0,
            input_lock: None,
        };
        let lease = state
            .control
            .grant(
                state.sink.as_mut(),
                target(),
                duration_ns,
                MonotonicNanos(0),
            )
            .unwrap();
        state.active = Some(1);
        state.lease_duration_ns = Some(duration_ns);
        state.lease_deadline = Some(lease.expires_at);
        state
    }

    fn frame_context(target_session: &str) -> InputFrameContext {
        InputFrameContext {
            target_session: target_session.into(),
            baseline: FrameSummary {
                frame: FrameId(5),
                generation: Generation(1),
                captured_at: MonotonicNanos(10),
                time_source: TimeSource::Capture,
                diff: None,
            },
            dispatch_started_at: MonotonicNanos(12),
            capture_drops: Some(CaptureDrops {
                queue_overflow: 0,
                queue_overflow_evicted: None,
                queue_overflow_rejected: None,
                queue_expired: 0,
                queue_oversize: 0,
                cropped: 0,
                retired_callbacks: 0,
            }),
        }
    }

    fn click_action() -> InputAction {
        InputAction::Click {
            x: 1.0,
            y: 2.0,
            button: Button::Left,
            count: 1,
        }
    }

    #[test]
    fn frame_after_updates_typed_and_retained_receipt_before_finish_freezes_it() {
        let worker = InputWorker::new(Box::new(Fake {
            person: Arc::new(AtomicBool::new(false)),
        }));
        let interaction = worker.start(target(), 60, None).unwrap()["interaction"]
            .as_u64()
            .unwrap();
        let receipt = worker
            .act_observed(
                interaction,
                target(),
                target().generation,
                frame_context("session-a"),
                &click_action(),
            )
            .unwrap();
        let action = receipt["action"].as_u64().unwrap();
        assert_eq!(receipt["frame_before"], 5);
        assert_eq!(receipt["frame_after"], Value::Null);
        worker.record_input_return_sample("session-a", action, Some(MonotonicNanos(20)));
        assert_eq!(worker.frame_after_candidates("session-a", true).len(), 1);
        assert!(
            worker
                .note_frame_after("session-b", action, FrameId(6), true)
                .is_none()
        );
        let updated = worker
            .note_frame_after("session-a", action, FrameId(6), true)
            .unwrap();
        assert_eq!(updated["frame_after"], 6);
        assert_eq!(
            worker
                .state
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .control
                .receipt_of(ActionId(action))
                .unwrap()
                .frame_after,
            Some(FrameId(6))
        );

        let finished = worker.finish(interaction, false, Some(6)).unwrap();
        assert_eq!(finished["receipts"][0]["frame_after"], 6);
        assert_eq!(
            worker.finished_interaction(interaction),
            Some(finished.clone())
        );
        assert!(worker.frame_after_candidates("session-a", true).is_empty());
        assert!(
            worker
                .note_frame_after("session-a", action, FrameId(7), true)
                .is_none()
        );
        assert_eq!(
            worker.finish(interaction, false, Some(8)).unwrap(),
            finished
        );
    }

    #[test]
    fn target_session_retirement_leaves_unresolved_frame_after_unknown() {
        let worker = InputWorker::new(Box::new(Fake {
            person: Arc::new(AtomicBool::new(false)),
        }));
        let interaction = worker.start(target(), 60, None).unwrap()["interaction"]
            .as_u64()
            .unwrap();
        let receipt = worker
            .act_observed(
                interaction,
                target(),
                target().generation,
                frame_context("old-session"),
                &click_action(),
            )
            .unwrap();
        let action = receipt["action"].as_u64().unwrap();
        worker.record_input_return_sample("old-session", action, Some(MonotonicNanos(20)));
        worker.clear_frame_after_tracking();

        assert!(
            worker
                .frame_after_candidates("old-session", true)
                .is_empty()
        );
        assert!(
            worker
                .record_input_return_sample("old-session", action, Some(MonotonicNanos(30)))
                .is_none()
        );
        assert!(
            worker
                .note_frame_after("new-session", action, FrameId(6), true)
                .is_none()
        );
        assert_eq!(
            worker.finish(interaction, false, None).unwrap()["receipts"][0]["frame_after"],
            Value::Null
        );
    }

    #[test]
    fn finish_before_return_sample_freezes_unknown_and_ignores_late_sample() {
        let worker = InputWorker::new(Box::new(Fake {
            person: Arc::new(AtomicBool::new(false)),
        }));
        let interaction = worker.start(target(), 60, None).unwrap()["interaction"]
            .as_u64()
            .unwrap();
        let receipt = worker
            .act_observed(
                interaction,
                target(),
                target().generation,
                frame_context("cancel-race-session"),
                &click_action(),
            )
            .unwrap();
        let action = receipt["action"].as_u64().unwrap();

        // Models cancellation winning after OS delivery returned but before the
        // wrapper could sample the capture clock and update its active receipt.
        let finished = worker.finish(interaction, true, None).unwrap();
        assert_eq!(finished["receipts"][0]["frame_after"], Value::Null);
        assert!(worker
            .record_input_return_sample(
                "cancel-race-session",
                action,
                Some(MonotonicNanos(20)),
            )
            .is_none());
        assert_eq!(
            worker.finish(interaction, true, Some(99)).unwrap(),
            finished,
            "the frozen cancellation result is idempotent"
        );
    }

    #[test]
    fn partially_delivered_action_can_receive_a_validated_frame_after() {
        let worker = InputWorker::new(Box::new(PartialSink));
        let interaction = worker.start(target(), 60, None).unwrap()["interaction"]
            .as_u64()
            .unwrap();
        let receipt = worker
            .act_observed(
                interaction,
                target(),
                target().generation,
                frame_context("session-partial"),
                &click_action(),
            )
            .unwrap();
        assert_eq!(receipt["delivery"], "partial");
        let action = receipt["action"].as_u64().unwrap();
        worker.record_input_return_sample("session-partial", action, Some(MonotonicNanos(20)));

        assert_eq!(
            worker.frame_after_candidates("session-partial", true).len(),
            1
        );
        assert_eq!(
            worker
                .note_frame_after("session-partial", action, FrameId(6), true)
                .unwrap()["frame_after"],
            6
        );
        assert_eq!(
            worker.finish(interaction, false, None).unwrap()["receipts"][0]["frame_after"],
            6
        );
    }

    #[test]
    fn capture_side_candidate_read_does_not_wait_behind_os_delivery() {
        use std::sync::mpsc;

        struct BlockingSink {
            entered: mpsc::Sender<()>,
            release: mpsc::Receiver<()>,
        }
        impl InputSink for BlockingSink {
            fn supports_person_takeback_monitoring(&self) -> bool {
                true
            }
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
            fn is_at(&mut self, _: i32, _: i32) -> Result<bool, SpectrumError> {
                Ok(true)
            }
            fn deliver(&mut self, _: &ScreenAction) -> Result<(), DeliveryError> {
                self.entered.send(()).unwrap();
                self.release
                    .recv_timeout(Duration::from_secs(2))
                    .map_err(|_| DeliveryError {
                        partly: false,
                        error: SpectrumError::new(ErrorKind::Busy, "fixture timed out"),
                    })
            }
        }

        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let worker = Arc::new(InputWorker::new(Box::new(BlockingSink {
            entered: entered_tx,
            release: release_rx,
        })));
        let interaction = worker.start(target(), 60, None).unwrap()["interaction"]
            .as_u64()
            .unwrap();
        let action_worker = Arc::clone(&worker);
        let action = thread::spawn(move || {
            action_worker.act_observed_cancellable(
                interaction,
                target(),
                target().generation,
                frame_context("session-lock"),
                &click_action(),
                Arc::new(AtomicBool::new(false)),
            )
        });
        entered_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("fake OS delivery did not start");

        let started = Instant::now();
        assert!(
            worker
                .frame_after_candidates("session-lock", false)
                .is_empty()
        );
        assert!(started.elapsed() < Duration::from_millis(250));

        release_tx.send(()).unwrap();
        assert!(action.join().unwrap().is_ok());
        worker.finish(interaction, false, None).unwrap();
    }
    #[test]
    fn only_periodic_watch_renews_the_existing_lease_for_the_requested_window() {
        let person = Arc::new(AtomicBool::new(false));
        let mut state = state_with_lease(
            Box::new(Fake {
                person: Arc::clone(&person),
            }),
            1_000_000_000,
        );
        let id = state.control.lease(MonotonicNanos(0)).unwrap().id;

        state.watch_at(MonotonicNanos(200_000_000));
        assert_eq!(state.lease_deadline, Some(MonotonicNanos(1_000_000_000)));

        state.watch_tick_at(MonotonicNanos(400_000_000));
        let renewed = state.control.lease(MonotonicNanos(400_000_000)).unwrap();
        assert_eq!(renewed.id, id);
        assert_eq!(renewed.expires_at, MonotonicNanos(1_400_000_000));
        assert!(!state.lease_expired);
    }

    #[test]
    fn periodic_watch_does_not_renew_without_full_takeback_monitoring() {
        let mut state = state_with_lease(Box::new(PointerOnly), 1_000_000_000);

        state.watch_tick_at(MonotonicNanos(400_000_000));
        assert_eq!(state.lease_deadline, Some(MonotonicNanos(1_000_000_000)));
        assert!(!state.lease_expired);
        assert!(!state.control.monitor_failed());

        state.watch_tick_at(MonotonicNanos(1_000_000_000));
        assert!(state.lease_expired);
        assert_eq!(state.active, Some(1));
        assert!(state.control.lease(MonotonicNanos(1_000_000_000)).is_none());
        assert!(
            !state.revoked,
            "unsupported keyboard observation is not takeback"
        );
        assert!(!state.control.monitor_failed());
    }

    #[test]
    fn unsupported_takeback_monitor_allows_only_the_initial_lease_segment() {
        let worker = InputWorker::new(Box::new(PointerOnly));
        let id = worker.start(target(), 60, None).unwrap()["interaction"]
            .as_u64()
            .unwrap();
        worker.expire_active_lease_for_test();

        let result = worker
            .act(
                id,
                target(),
                Generation(1),
                None,
                &InputAction::Key {
                    key: spectrum_contracts::Key::ENTER,
                },
            )
            .unwrap();
        assert_eq!(result["delivery"], "refused");
        assert_eq!(result["error"]["kind"], "permission_denied");
        assert_eq!(
            worker.finish(id, false, None).unwrap()["status"],
            "completed"
        );
        assert!(
            worker
                .start(target(), 60, None)
                .unwrap_err()
                .contains("cannot monitor keyboard takeback")
        );
    }

    #[test]
    fn finishing_early_does_not_regrant_an_unmonitored_lease() {
        let worker = InputWorker::new(Box::new(PointerOnly));
        let id = worker.start(target(), 60, None).unwrap()["interaction"]
            .as_u64()
            .unwrap();

        assert_eq!(
            worker.finish(id, false, None).unwrap()["status"],
            "completed"
        );
        assert!(
            !worker.lease_expired(),
            "the original segment has not expired"
        );
        assert!(
            worker
                .start(target(), 60, None)
                .unwrap_err()
                .contains("cannot monitor keyboard takeback")
        );
    }

    #[test]
    fn periodic_watch_does_not_renew_after_the_lease_deadline() {
        let person = Arc::new(AtomicBool::new(false));
        let mut state = state_with_lease(Box::new(Fake { person }), 1_000_000_000);
        let id = state.control.lease(MonotonicNanos(0)).unwrap().id;

        state.watch_tick_at(MonotonicNanos(1_000_000_000));
        assert!(state.lease_expired);
        assert_eq!(state.active, Some(1));
        assert!(state.control.lease(MonotonicNanos(1_000_000_000)).is_none());
        assert!(
            state
                .control
                .renew(id, 1_000_000_000, MonotonicNanos(1_000_000_000))
                .is_err()
        );

        let result = InputWorker::finish_locked(&mut state, 1, false, None);
        assert_eq!(result["status"], "completed");
        assert!(
            state.lease_expired,
            "finishing must preserve the timeout latch"
        );
        state.watch_tick_at(MonotonicNanos(2_000_000_000));
        assert!(state.control.lease(MonotonicNanos(2_000_000_000)).is_none());
    }

    #[test]
    fn monitor_check_that_returns_after_deadline_cannot_renew_or_hide_expiry_from_finish() {
        let person = Arc::new(AtomicBool::new(false));
        let mut renewal = state_with_lease(
            Box::new(Fake {
                person: Arc::clone(&person),
            }),
            1_000_000_000,
        );
        let id = renewal.control.lease(MonotonicNanos(0)).unwrap().id;

        renewal.watch_tick_at_times(MonotonicNanos(990_000_000), MonotonicNanos(1_010_000_000));

        assert!(renewal.lease_expired);
        assert!(
            renewal
                .control
                .lease(MonotonicNanos(1_010_000_000))
                .is_none()
        );
        assert!(
            renewal
                .control
                .renew(id, 1_000_000_000, MonotonicNanos(1_010_000_000))
                .is_err()
        );

        let mut finish = state_with_lease(Box::new(Fake { person }), 1_000_000_000);
        finish.watch_at_times(MonotonicNanos(990_000_000), MonotonicNanos(1_010_000_000));
        assert!(finish.lease_expired);
        let result = InputWorker::finish_locked(&mut finish, 1, false, None);
        assert_eq!(result["status"], "completed");
        assert!(
            finish.lease_expired,
            "finish must preserve post-check expiry"
        );
    }

    #[test]
    fn human_takeback_prevents_periodic_lease_renewal() {
        let person = Arc::new(AtomicBool::new(false));
        let mut state = state_with_lease(
            Box::new(Fake {
                person: Arc::clone(&person),
            }),
            1_000_000_000,
        );
        person.store(true, Ordering::Release);

        state.watch_tick_at(MonotonicNanos(200_000_000));

        assert!(state.revoked);
        assert!(!state.lease_expired);
        assert!(state.control.lease(MonotonicNanos(200_000_000)).is_none());
    }

    #[test]
    fn monitor_failure_prevents_periodic_lease_renewal() {
        struct CursorFailure(Arc<AtomicBool>);
        impl InputSink for CursorFailure {
            fn origin(&mut self) -> Result<(i32, i32), SpectrumError> {
                Ok((0, 0))
            }
            fn cursor(&mut self) -> Result<(i32, i32), SpectrumError> {
                if self.0.load(Ordering::Acquire) {
                    Err(SpectrumError::new(ErrorKind::Busy, "cursor unavailable"))
                } else {
                    Ok((0, 0))
                }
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
            fn deliver(&mut self, _: &ScreenAction) -> Result<(), DeliveryError> {
                Ok(())
            }
        }
        let failure = Arc::new(AtomicBool::new(false));
        let mut state =
            state_with_lease(Box::new(CursorFailure(Arc::clone(&failure))), 1_000_000_000);
        failure.store(true, Ordering::Release);

        state.watch_tick_at(MonotonicNanos(200_000_000));

        assert!(state.revoked);
        assert!(state.control.monitor_failed());
        assert!(!state.lease_expired);
        assert!(state.control.lease(MonotonicNanos(200_000_000)).is_none());
    }

    #[test]
    fn in_flight_action_crossing_deadline_latches_expiry_before_watcher_runs() {
        use std::sync::mpsc;

        struct BlockingSink {
            entered: mpsc::Sender<()>,
            release: mpsc::Receiver<()>,
        }
        impl InputSink for BlockingSink {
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
            fn is_at(&mut self, _: i32, _: i32) -> Result<bool, SpectrumError> {
                Ok(true)
            }
            fn deliver(&mut self, _: &ScreenAction) -> Result<(), DeliveryError> {
                self.entered.send(()).unwrap();
                self.release
                    .recv_timeout(Duration::from_secs(3))
                    .map_err(|_| SpectrumError::new(ErrorKind::Busy, "fixture timed out"))?;
                Err(DeliveryError {
                    partly: true,
                    error: SpectrumError::new(ErrorKind::Busy, "delivery deadline reached"),
                })
            }
        }
        let deadline = MonotonicNanos(50_000_000);
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let state = Arc::new(Mutex::new(state_with_lease(
            Box::new(BlockingSink {
                entered: entered_tx,
                release: release_rx,
            }),
            deadline.0,
        )));
        let action_state = Arc::clone(&state);
        let action = thread::spawn(move || {
            let mut state = action_state.lock().unwrap_or_else(|e| e.into_inner());
            let state = &mut *state;
            state.watch_at(MonotonicNanos(0));
            let receipt = state.control.act(
                state.sink.as_mut(),
                target(),
                Generation(1),
                &InputAction::Key {
                    key: spectrum_contracts::Key::ENTER,
                },
                None,
                MonotonicNanos(0),
            );
            state.after_action(MonotonicNanos(deadline.0 + 1));
            receipt
        });
        entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("fake delivery did not block");

        let watcher_state = Arc::clone(&state);
        let (watcher_waiting_tx, watcher_waiting_rx) = mpsc::channel();
        let watcher = thread::spawn(move || {
            assert!(matches!(
                watcher_state.try_lock(),
                Err(std::sync::TryLockError::WouldBlock)
            ));
            watcher_waiting_tx.send(()).unwrap();
            watcher_state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .watch_tick_at(MonotonicNanos(deadline.0 + 1));
        });
        watcher_waiting_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("watcher did not reach the held state lock");
        release_tx.send(()).unwrap();
        let receipt = action.join().unwrap();
        watcher.join().unwrap();

        assert!(matches!(
            receipt.delivery,
            spectrum_contracts::DeliveryStatus::Partial {
                kind: ErrorKind::Busy,
                ..
            }
        ));
        let state = state.lock().unwrap_or_else(|e| e.into_inner());
        assert!(state.lease_expired);
        assert!(
            state
                .control
                .lease(MonotonicNanos(deadline.0 + 1))
                .is_none()
        );
        assert!(state.lease_duration_ns.is_none());
    }

    #[test]
    fn cancellation_stops_cancellable_delivery_and_preserves_its_receipt() {
        use std::sync::mpsc;

        struct CancellableSink {
            entered: mpsc::Sender<()>,
            released: Arc<AtomicBool>,
        }
        impl InputSink for CancellableSink {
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
            fn is_at(&mut self, _: i32, _: i32) -> Result<bool, SpectrumError> {
                Ok(true)
            }
            fn deliver(&mut self, _: &ScreenAction) -> Result<(), DeliveryError> {
                Ok(())
            }
            fn deliver_cancellable(
                &mut self,
                _: &ScreenAction,
                cancelled: &AtomicBool,
            ) -> Result<(), DeliveryError> {
                // The first event is delivered before the test can cancel, so the
                // receipt is partial however quickly cancellation arrives.
                let mut delivered = 1;
                self.entered.send(()).unwrap();
                while !cancelled.load(Ordering::Acquire) {
                    delivered += 1;
                    thread::sleep(Duration::from_millis(2));
                }
                self.released.store(true, Ordering::Release);
                Err(DeliveryError {
                    partly: delivered > 0,
                    error: SpectrumError::new(ErrorKind::Cancelled, "fixture cancelled"),
                })
            }
        }
        let (entered_tx, entered_rx) = mpsc::channel();
        let released = Arc::new(AtomicBool::new(false));
        let worker = Arc::new(InputWorker::new(Box::new(CancellableSink {
            entered: entered_tx,
            released: Arc::clone(&released),
        })));
        let id = worker.start(target(), 60, None).unwrap()["interaction"]
            .as_u64()
            .unwrap();
        let action_worker = Arc::clone(&worker);
        let action = thread::spawn(move || {
            action_worker.act(
                id,
                target(),
                Generation(1),
                None,
                &InputAction::Key {
                    key: spectrum_contracts::Key::ENTER,
                },
            )
        });
        entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("delivery did not start");
        let (cancel_started_tx, cancel_started_rx) = mpsc::channel();
        let (cancelled_tx, cancelled_rx) = mpsc::channel();
        let cancel_worker = Arc::clone(&worker);
        let cancel = thread::spawn(move || {
            cancel_started_tx.send(()).unwrap();
            cancelled_tx
                .send(cancel_worker.cancel_active(None))
                .unwrap();
        });
        let started = cancel_started_rx.recv_timeout(Duration::from_secs(2));
        let receipt = action.join().unwrap().unwrap();
        let cancelled = cancelled_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        cancel.join().unwrap();
        assert!(started.is_ok());
        assert!(released.load(Ordering::Acquire), "fake sink cleanup ran");
        let cancelled = cancelled.unwrap();
        assert_eq!(receipt["delivery"], "partial");
        assert_eq!(receipt["error"]["kind"], "cancelled");
        assert_eq!(cancelled["status"], "cancelled");
        assert_eq!(cancelled["receipts"], json!([receipt]));
        assert!(
            !worker.revoked(),
            "request cancellation is not human take-back"
        );
        assert!(worker.cancel_active(None).is_none());
    }

    #[test]
    fn interaction_cancel_latched_before_action_registration_prevents_delivery() {
        use std::sync::atomic::AtomicUsize;

        struct CountingSink(Arc<AtomicUsize>);
        impl InputSink for CountingSink {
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
            fn is_at(&mut self, _: i32, _: i32) -> Result<bool, SpectrumError> {
                Ok(true)
            }
            fn deliver(&mut self, _: &ScreenAction) -> Result<(), DeliveryError> {
                self.0.fetch_add(1, Ordering::AcqRel);
                Ok(())
            }
        }

        let delivered = Arc::new(AtomicUsize::new(0));
        let worker = InputWorker::new(Box::new(CountingSink(Arc::clone(&delivered))));
        let id = worker.start(target(), 60, None).unwrap()["interaction"]
            .as_u64()
            .unwrap();

        // This is the MCP interaction_cancel path reaching the worker before the
        // queued action has registered its per-request cancellation token.
        worker.request_cancel_action_for(id);
        let error = worker
            .act_cancellable(
                id,
                target(),
                Generation(1),
                None,
                &InputAction::Key {
                    key: spectrum_contracts::Key::ENTER,
                },
                Arc::new(AtomicBool::new(false)),
            )
            .unwrap_err();
        assert!(error.starts_with("cancelled:"), "{error}");
        assert_eq!(delivered.load(Ordering::Acquire), 0);
        assert_eq!(
            worker.finish(id, false, None).unwrap()["status"],
            "cancelled",
            "finish must preserve a previously latched interaction cancellation"
        );
    }

    #[test]
    fn trusted_host_cancel_latch_is_observed_by_normal_finish() {
        let worker = InputWorker::new(Box::new(Fake {
            person: Arc::new(AtomicBool::new(false)),
        }));
        let id = worker.start(target(), 60, None).unwrap()["interaction"]
            .as_u64()
            .unwrap();

        worker.cancel_active_action();
        let result = worker.finish(id, false, None).unwrap();

        assert_eq!(result["status"], "cancelled");
    }

    #[test]
    fn committed_async_cancel_blocks_next_action_and_finishes_after_reply_cancellation() {
        use std::sync::atomic::AtomicUsize;
        use std::sync::mpsc;
        use std::time::{Duration, Instant};

        struct CountingSink(Arc<AtomicUsize>);
        impl InputSink for CountingSink {
            fn supports_person_takeback_monitoring(&self) -> bool {
                true
            }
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
            fn is_at(&mut self, _: i32, _: i32) -> Result<bool, SpectrumError> {
                Ok(true)
            }
            fn deliver(&mut self, _: &ScreenAction) -> Result<(), DeliveryError> {
                self.0.fetch_add(1, Ordering::AcqRel);
                Ok(())
            }
        }

        let delivered = Arc::new(AtomicUsize::new(0));
        let worker = Arc::new(InputWorker::new(Box::new(CountingSink(Arc::clone(
            &delivered,
        )))));
        let id = worker.start(target(), 60, None).unwrap()["interaction"]
            .as_u64()
            .unwrap();
        let earlier_receipt = worker
            .act(
                id,
                target(),
                Generation(1),
                None,
                &InputAction::Key {
                    key: spectrum_contracts::Key::ENTER,
                },
            )
            .unwrap();
        assert_eq!(earlier_receipt["delivery"], "sent");

        let output_bytes = Arc::new(Mutex::new(Vec::new()));
        struct Sink(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for Sink {
            fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(data);
                Ok(data.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let output = Arc::new(Mutex::new(
            Box::new(Sink(Arc::clone(&output_bytes))) as Box<dyn std::io::Write + Send>
        ));
        let mut manager = crate::wait_response::Manager::new(output);
        let cancel_request_id = serde_json::json!(707);
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let cancel_worker = Arc::clone(&worker);
        let latch_worker = Arc::clone(&worker);
        manager
            .start_input_cancel_task(
                cancel_request_id.clone(),
                false,
                move || latch_worker.request_cancel_action_for(id),
                move |_| {
                    entered_tx.send(()).unwrap();
                    release_rx
                        .recv_timeout(Duration::from_secs(2))
                        .map_err(|_| "fake cancel task timed out".to_owned())?;
                    let finished = cancel_worker.finish(id, true, None)?;
                    Ok(vec![
                        serde_json::json!({"type":"text","text":finished.to_string()}),
                    ])
                },
            )
            .unwrap();
        assert!(manager.is_running(&cancel_request_id));
        assert!(entered_rx.recv_timeout(Duration::from_secs(2)).is_ok());

        let error = worker
            .act_cancellable(
                id,
                target(),
                Generation(1),
                None,
                &InputAction::Key {
                    key: spectrum_contracts::Key::ENTER,
                },
                Arc::new(AtomicBool::new(false)),
            )
            .unwrap_err();
        assert!(error.starts_with("cancelled:"), "{error}");
        assert_eq!(delivered.load(Ordering::Acquire), 1);

        // A normal finish racing the asynchronous cancellation observes the
        // committed intent instead of overwriting it with `completed`.
        let finished = worker.finish(id, false, None).unwrap();
        assert_eq!(finished["status"], "cancelled");
        assert_eq!(finished["receipts"], serde_json::json!([earlier_receipt]));

        // Once the cancellation intent is committed, cancelling its MCP request
        // suppresses only the response; interaction cleanup still completes.
        manager.cancel(&cancel_request_id);
        let _ = release_tx.send(());
        let deadline = Instant::now() + Duration::from_secs(2);
        while manager.any_running() {
            assert!(Instant::now() < deadline, "cancel task did not complete");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(worker.finished_interaction(id).unwrap(), finished);
        assert!(output_bytes.lock().unwrap().is_empty());
    }

    #[test]
    fn successful_delivery_with_final_observed_takeback_sets_worker_revoked_latch() {
        struct PersonAfterDelivery {
            person: bool,
        }
        impl InputSink for PersonAfterDelivery {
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
                std::mem::take(&mut self.person)
            }
            fn observe_person_input(&mut self) -> Result<bool, SpectrumError> {
                Ok(self.person_input_since_last_check())
            }
            fn is_at(&mut self, _: i32, _: i32) -> Result<bool, SpectrumError> {
                Ok(true)
            }
            fn deliver(&mut self, _: &ScreenAction) -> Result<(), DeliveryError> {
                self.person = true;
                Ok(())
            }
        }

        let worker = InputWorker::new(Box::new(PersonAfterDelivery { person: false }));
        let id = worker.start(target(), 60, None).unwrap()["interaction"]
            .as_u64()
            .unwrap();
        let receipt = worker
            .act(
                id,
                target(),
                Generation(1),
                None,
                &InputAction::Key {
                    key: spectrum_contracts::Key::ENTER,
                },
            )
            .unwrap();

        assert_eq!(
            receipt["delivery"], "sent",
            "completed OS delivery stays a sent receipt"
        );
        assert!(
            worker.revoked(),
            "the final observer's takeback is latched immediately"
        );
        assert!(
            worker
                .start(target(), 60, None)
                .unwrap_err()
                .contains("cancelled_by_person")
        );
    }

    #[test]
    fn watcher_failure_clears_the_cancellable_action_registration() {
        let mut worker = InputWorker::new(Box::new(PointerOnly));
        let id = worker.start(target(), 60, None).unwrap()["interaction"]
            .as_u64()
            .unwrap();
        worker.stop_watcher_for_test();

        let error = worker
            .act_cancellable(
                id,
                target(),
                Generation(1),
                None,
                &InputAction::Key {
                    key: spectrum_contracts::Key::ENTER,
                },
                Arc::new(AtomicBool::new(false)),
            )
            .unwrap_err();
        assert!(error.contains("input watcher stopped"));
        assert!(
            worker
                .action_cancellation
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .active_action
                .is_none()
        );
    }

    #[test]
    fn cancelling_an_unknown_interaction_does_not_cancel_the_active_action() {
        use std::sync::mpsc;

        struct CancellableSink(mpsc::Sender<()>);
        impl InputSink for CancellableSink {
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
            fn is_at(&mut self, _: i32, _: i32) -> Result<bool, SpectrumError> {
                Ok(true)
            }
            fn deliver(&mut self, _: &ScreenAction) -> Result<(), DeliveryError> {
                Ok(())
            }
            fn deliver_cancellable(
                &mut self,
                _: &ScreenAction,
                cancelled: &AtomicBool,
            ) -> Result<(), DeliveryError> {
                self.0.send(()).unwrap();
                while !cancelled.load(Ordering::Acquire) {
                    thread::sleep(Duration::from_millis(2));
                }
                Err(DeliveryError {
                    partly: true,
                    error: SpectrumError::new(ErrorKind::Cancelled, "request cancelled"),
                })
            }
        }

        let (entered_tx, entered_rx) = mpsc::channel();
        let worker = Arc::new(InputWorker::new(Box::new(CancellableSink(entered_tx))));
        let id = worker.start(target(), 60, None).unwrap()["interaction"]
            .as_u64()
            .unwrap();
        let action_cancelled = Arc::new(AtomicBool::new(false));
        let action_worker = Arc::clone(&worker);
        let action_token = Arc::clone(&action_cancelled);
        let action = thread::spawn(move || {
            action_worker.act_cancellable(
                id,
                target(),
                Generation(1),
                None,
                &InputAction::Key {
                    key: spectrum_contracts::Key::ENTER,
                },
                action_token,
            )
        });
        entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("fake input call did not start");

        let (finish_started_tx, finish_started_rx) = mpsc::channel();
        let (finish_result_tx, finish_result_rx) = mpsc::channel();
        let finish_worker = Arc::clone(&worker);
        let wrong_finish = thread::spawn(move || {
            finish_started_tx.send(()).unwrap();
            finish_result_tx
                .send(finish_worker.finish(id + 1, true, None))
                .unwrap();
        });
        finish_started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("wrong-id finish did not start");
        thread::sleep(Duration::from_millis(20));
        assert!(
            !action_cancelled.load(Ordering::Acquire),
            "a stale interaction id must not cancel an unrelated active action"
        );
        assert!(finish_result_rx.try_recv().is_err());

        worker.request_cancel_action_for(id);
        let receipt = action.join().unwrap().unwrap();
        assert_eq!(receipt["error"]["kind"], "cancelled");
        assert_eq!(
            finish_result_rx
                .recv_timeout(Duration::from_secs(2))
                .unwrap()
                .unwrap_err(),
            "stale_reference: unknown or completed interaction"
        );
        wrong_finish.join().unwrap();
    }
    #[test]
    fn partial_monitor_failure_keeps_receipt_and_revokes_worker() {
        struct FailingMonitor;
        impl InputSink for FailingMonitor {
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
            fn is_at(&mut self, _: i32, _: i32) -> Result<bool, SpectrumError> {
                Ok(true)
            }
            fn deliver(&mut self, _: &ScreenAction) -> Result<(), DeliveryError> {
                Err(DeliveryError {
                    partly: true,
                    error: SpectrumError::new(
                        ErrorKind::InputMonitorUnavailable,
                        "monitor unavailable",
                    ),
                })
            }
        }
        let worker = InputWorker::new(Box::new(FailingMonitor));
        let id = worker.start(target(), 60, None).unwrap()["interaction"]
            .as_u64()
            .unwrap();
        let receipt = worker
            .act(
                id,
                target(),
                Generation(1),
                None,
                &InputAction::Key {
                    key: spectrum_contracts::Key::ENTER,
                },
            )
            .unwrap();
        assert_eq!(receipt["error"]["kind"], "input_monitor_unavailable");
        assert!(worker.monitor_failed());
        assert!(worker.revoked());
        assert!(!worker.input_state_unknown());
        let finished = worker.finish(id, true, None).unwrap();
        assert_eq!(
            finished["receipts"][0]["error"]["kind"],
            "input_monitor_unavailable"
        );
        assert!(
            worker
                .start(target(), 60, None)
                .unwrap_err()
                .contains("input_monitor_unavailable")
        );
    }
    #[test]
    fn failed_key_release_revokes_worker_without_claiming_human_takeback() {
        struct UnsafeSink(Fake);
        impl InputSink for UnsafeSink {
            fn origin(&mut self) -> Result<(i32, i32), SpectrumError> {
                self.0.origin()
            }
            fn cursor(&mut self) -> Result<(i32, i32), SpectrumError> {
                self.0.cursor()
            }
            fn is_foreground(&mut self) -> Result<bool, SpectrumError> {
                self.0.is_foreground()
            }
            fn person_input_since_last_check(&mut self) -> bool {
                self.0.person_input_since_last_check()
            }
            fn is_at(&mut self, x: i32, y: i32) -> Result<bool, SpectrumError> {
                self.0.is_at(x, y)
            }
            fn deliver(&mut self, _: &ScreenAction) -> Result<(), DeliveryError> {
                Err(DeliveryError {
                    partly: true,
                    error: SpectrumError::new(ErrorKind::InputStateUnknown, "release failed"),
                })
            }
        }
        let worker = InputWorker::new(Box::new(UnsafeSink(Fake {
            person: Arc::new(AtomicBool::new(false)),
        })));
        let id = worker.start(target(), 60, None).unwrap()["interaction"]
            .as_u64()
            .unwrap();
        let action = InputAction::Key {
            key: spectrum_contracts::Key::parse("Ctrl+F").unwrap(),
        };
        let receipt = worker
            .act(id, target(), Generation(1), None, &action)
            .unwrap();
        assert_eq!(receipt["error"]["kind"], "input_state_unknown");
        assert!(worker.revoked());
        assert!(worker.input_state_unknown());
        assert!(
            worker
                .act(id, target(), Generation(1), None, &action)
                .unwrap_err()
                .contains("input_state_unknown")
        );
        worker.finish(id, true, None).unwrap();
        assert!(worker.retire_for_switch().unwrap());
        assert!(
            worker
                .start(target(), 60, None)
                .unwrap_err()
                .contains("input_state_unknown")
        );
    }
    #[test]
    fn interaction_records_delivery_without_text_and_finishes() {
        let person = Arc::new(AtomicBool::new(false));
        let worker = InputWorker::new(Box::new(Fake { person }));
        assert!(worker.start(target(), 0, None).is_err());
        let started = worker.start(target(), 60, Some(3)).unwrap();
        let id = started["interaction"].as_u64().unwrap();
        assert!(worker.finished_interaction(id).is_none());
        assert!(worker.start(target(), 1, None).is_err());
        assert!(worker.retire_for_switch().unwrap_err().contains("busy"));
        let receipt = worker
            .act(
                id,
                target(),
                Generation(1),
                Some(spectrum_contracts::FrameId(3)),
                &InputAction::Type {
                    text: "private value".into(),
                },
            )
            .unwrap();
        assert_eq!(receipt["delivery"], "sent");
        assert!(!receipt.to_string().contains("private value"));
        let result = worker.finish(id, false, Some(4)).unwrap();
        assert!(!worker.retire_for_switch().unwrap());
        assert_eq!(result["status"], "completed");
        assert_eq!(result["receipts"].as_array().unwrap().len(), 1);
        assert_eq!(worker.finished_interaction(id), Some(result.clone()));
        assert!(
            !worker
                .finished_interaction(id)
                .unwrap()
                .to_string()
                .contains("private value")
        );
        assert_eq!(worker.finish(id, false, Some(5)).unwrap(), result);
        assert!(
            worker
                .act(
                    id,
                    target(),
                    Generation(1),
                    None,
                    &InputAction::Key {
                        key: spectrum_contracts::Key::ENTER
                    }
                )
                .is_err()
        );
    }
    #[test]
    fn finished_inventory_counts_worker_local_evictions() {
        let worker = InputWorker::new(Box::new(Fake {
            person: Arc::new(AtomicBool::new(false)),
        }));
        for _ in 0..65 {
            let id = worker.start(target(), 60, None).unwrap()["interaction"]
                .as_u64()
                .unwrap();
            worker.finish(id, false, None).unwrap();
        }
        let (items, evicted) = worker.finished_inventory();
        assert_eq!(evicted, 1);
        assert_eq!(items.len(), 64);
        assert_eq!(items[0]["interaction"], 2);
        assert_eq!(items[63]["interaction"], 65);
        assert!(
            items
                .iter()
                .all(|item| item.as_object().unwrap().len() == 2)
        );
    }
    #[test]
    fn foreground_report_says_changed_unchanged_or_unknown_with_pids_only() {
        use spectrum_horizon::input::ForegroundWindow as W;
        let w = |id, pid| Some(W { id, pid: Some(pid) });
        let report = |b, a| {
            let [(_, changed), (_, fg)] = foreground_report(b, a);
            (changed, fg)
        };
        let (changed, fg) = report(w(1, 10), w(2, 20));
        assert_eq!(changed, json!(true));
        assert_eq!(fg, json!({"before_pid": 10, "after_pid": 20}));
        assert_eq!(report(w(1, 10), w(1, 10)).0, json!(false));
        assert_eq!(report(None, w(1, 10)).0, json!("unknown"));
        let (changed, fg) = report(w(1, 10), None);
        assert_eq!(changed, json!("unknown"));
        assert_eq!(fg, json!({"before_pid": 10, "after_pid": null}));
    }

    #[test]
    fn receipt_reports_foreground_change_from_the_sink() {
        use spectrum_horizon::input::ForegroundWindow as W;
        struct Fg {
            front: u64,
            activates: bool,
            readable: bool,
        }
        impl InputSink for Fg {
            fn origin(&mut self) -> Result<(i32, i32), SpectrumError> {
                Ok((0, 0))
            }
            fn cursor(&mut self) -> Result<(i32, i32), SpectrumError> {
                Ok((0, 0))
            }
            fn is_foreground(&mut self) -> Result<bool, SpectrumError> {
                Ok(true)
            }
            fn foreground_window(&mut self) -> Option<W> {
                self.readable.then_some(W {
                    id: self.front,
                    pid: Some(self.front as u32 + 100),
                })
            }
            fn person_input_since_last_check(&mut self) -> bool {
                false
            }
            fn is_at(&mut self, _: i32, _: i32) -> Result<bool, SpectrumError> {
                Ok(true)
            }
            fn deliver(&mut self, _: &ScreenAction) -> Result<(), DeliveryError> {
                if self.activates {
                    self.front += 1;
                }
                Ok(())
            }
        }
        let click = InputAction::Click {
            x: 5.0,
            y: 5.0,
            button: Button::Left,
            count: 1,
        };
        let run = |activates, readable| {
            let worker = InputWorker::new(Box::new(Fg {
                front: 1,
                activates,
                readable,
            }));
            let id = worker.start(target(), 60, None).unwrap()["interaction"]
                .as_u64()
                .unwrap();
            worker
                .act(id, target(), Generation(1), None, &click)
                .unwrap()
        };
        let changed = run(true, true);
        assert_eq!(changed["foreground_changed"], json!(true));
        assert_eq!(changed["foreground"]["before_pid"], 101);
        assert_eq!(changed["foreground"]["after_pid"], 102);
        assert!(!changed.to_string().contains("title"));
        assert_eq!(run(false, true)["foreground_changed"], json!(false));
        assert_eq!(run(true, false)["foreground_changed"], json!("unknown"));
    }

    #[test]
    fn a_sink_that_cannot_read_the_foreground_reports_unknown() {
        let worker = InputWorker::new(Box::new(Fake {
            person: Arc::new(AtomicBool::new(false)),
        }));
        let id = worker.start(target(), 60, None).unwrap()["interaction"]
            .as_u64()
            .unwrap();
        let receipt = worker
            .act(
                id,
                target(),
                Generation(1),
                None,
                &InputAction::Key {
                    key: spectrum_contracts::Key::ENTER,
                },
            )
            .unwrap();
        assert_eq!(receipt["foreground_changed"], json!("unknown"));
    }

    #[test]
    fn human_takeback_cannot_be_granted_again_by_the_model() {
        let person = Arc::new(AtomicBool::new(false));
        let worker = InputWorker::new(Box::new(Fake {
            person: Arc::clone(&person),
        }));
        let id = worker.start(target(), 60, None).unwrap()["interaction"]
            .as_u64()
            .unwrap();
        person.store(true, Ordering::Release);
        let result = worker.act(
            id,
            target(),
            Generation(1),
            None,
            &InputAction::Key {
                key: spectrum_contracts::Key::ENTER,
            },
        );
        assert!(
            result
                .unwrap_err()
                .contains(ErrorKind::CancelledByPerson.as_str())
        );
        worker.finish(id, true, None).unwrap();
        assert!(
            worker
                .start(target(), 60, None)
                .unwrap_err()
                .contains("cancelled_by_person")
        );
        assert!(worker.retire_for_switch().unwrap());
    }

    #[test]
    fn finish_observes_takeback_and_keeps_the_interaction_revoked() {
        struct FinishThreadTakeback {
            finishing_thread: Arc<Mutex<Option<std::thread::ThreadId>>>,
        }
        impl InputSink for FinishThreadTakeback {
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
                Ok(self
                    .finishing_thread
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .as_ref()
                    == Some(&std::thread::current().id()))
            }
            fn is_at(&mut self, _: i32, _: i32) -> Result<bool, SpectrumError> {
                Ok(true)
            }
            fn deliver(&mut self, _: &ScreenAction) -> Result<(), DeliveryError> {
                Ok(())
            }
        }

        let finishing_thread = Arc::new(Mutex::new(None));
        let worker = InputWorker::new(Box::new(FinishThreadTakeback {
            finishing_thread: Arc::clone(&finishing_thread),
        }));
        let id = worker.start(target(), 60, None).unwrap()["interaction"]
            .as_u64()
            .unwrap();
        let receipt = worker
            .act(
                id,
                target(),
                Generation(1),
                None,
                &InputAction::Key {
                    key: spectrum_contracts::Key::ENTER,
                },
            )
            .unwrap();
        assert_eq!(receipt["delivery"], "sent");

        *finishing_thread
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(std::thread::current().id());
        let result = worker.finish(id, false, None).unwrap();

        assert_eq!(result["status"], "cancelled");
        assert_eq!(result["receipts"], serde_json::json!([receipt]));
        assert!(
            worker
                .start(target(), 60, None)
                .unwrap_err()
                .contains("cancelled_by_person")
        );
    }

    #[test]
    fn an_interaction_goes_on_after_a_resize_for_the_new_generation_only() {
        let worker = InputWorker::new(Box::new(Fake {
            person: Arc::new(AtomicBool::new(false)),
        }));
        let id = worker.start(target(), 60, None).unwrap()["interaction"]
            .as_u64()
            .unwrap();
        let key = InputAction::Key {
            key: spectrum_contracts::Key::ENTER,
        };
        let resized = Target {
            generation: Generation(3),
            ..target()
        };
        let act = |generation| {
            worker.act(id, resized, generation, None, &key).unwrap()["delivery"].clone()
        };
        assert_eq!(act(target().generation), "refused");
        assert_eq!(act(resized.generation), "sent");
        assert_eq!(act(target().generation), "refused");
    }

    #[test]
    fn active_interaction_keeps_receipts_across_target_rebinding() {
        let person = Arc::new(AtomicBool::new(false));
        let worker = InputWorker::new(Box::new(Fake {
            person: Arc::clone(&person),
        }));
        let id = worker.start(target(), 60, None).unwrap()["interaction"]
            .as_u64()
            .unwrap();
        let key = InputAction::Key {
            key: spectrum_contracts::Key::ENTER,
        };
        assert_eq!(
            worker
                .act(id, target(), target().generation, None, &key)
                .unwrap()["delivery"],
            "sent"
        );
        let other = Target {
            surface: SurfaceId(2),
            generation: Generation(2),
            ..target()
        };
        assert!(
            worker
                .rebind(
                    Box::new(Fake {
                        person: Arc::clone(&person)
                    }),
                    other
                )
                .unwrap()
        );
        let old = worker
            .act(id, target(), target().generation, None, &key)
            .unwrap();
        assert_ne!(old["delivery"], "sent");
        assert_eq!(
            worker.act(id, other, other.generation, None, &key).unwrap()["delivery"],
            "sent"
        );
        let result = worker.finish(id, false, None).unwrap();
        let receipts = result["receipts"].as_array().unwrap();
        assert_eq!(receipts.len(), 3);
        assert_eq!(receipts[0]["surface"], 1);
        assert_eq!(receipts[2]["surface"], 2);
    }

    fn fake_sink() -> Box<dyn InputSink + Send> {
        Box::new(Fake {
            person: Arc::new(AtomicBool::new(false)),
        })
    }

    fn shared_lock(path: &std::path::Path, wait_ms: u64) -> InputLock {
        InputLock::at(
            path.to_path_buf(),
            Duration::from_millis(wait_ms),
            crate::input_lock::MAX_HOLD,
        )
    }

    fn lock_test_path(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "spectrum-worker-lock-{}-{name}.lock",
            std::process::id()
        ))
    }

    fn remove_lock_files(path: &std::path::Path) {
        let _ = std::fs::remove_file(path.with_extension("holder"));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn a_second_worker_on_the_same_lock_is_busy_until_the_first_finishes() {
        let path = lock_test_path("two-workers");
        let first = InputWorker::with_lock(fake_sink(), shared_lock(&path, 0));
        let second = InputWorker::with_lock(fake_sink(), shared_lock(&path, 100));
        let started = first.start(target(), 60, None).unwrap();
        assert_eq!(started["input_lock"]["state"], "held");
        let id = started["interaction"].as_u64().unwrap();
        let receipt = first
            .act(id, target(), target().generation, None, &click_action())
            .unwrap();
        assert_eq!(receipt["delivery"], "sent");
        assert_eq!(receipt["input_lock"]["state"], "held");
        assert_eq!(first.input_lock_status()["state"], "held");

        let error = second.start(target(), 60, None).unwrap_err();
        assert!(
            error.starts_with("busy: another Spectrum process"),
            "{error}"
        );
        // A refused start leaves no interaction and no lease behind.
        assert!(!second.has_active_interaction());
        assert_eq!(second.input_lock_status()["state"], "not_held");

        let finished = first.finish(id, false, None).unwrap();
        assert_eq!(finished["receipts"][0]["input_lock"]["state"], "held");
        assert_eq!(first.input_lock_status()["state"], "not_held");
        let started = second.start(target(), 60, None).unwrap();
        assert_eq!(started["input_lock"]["state"], "held");
        drop(second);
        drop(first);
        remove_lock_files(&path);
    }

    #[test]
    fn person_takeback_releases_the_lock_for_other_processes() {
        let path = lock_test_path("takeback");
        let person = Arc::new(AtomicBool::new(false));
        let first = InputWorker::with_lock(
            Box::new(Fake {
                person: Arc::clone(&person),
            }),
            shared_lock(&path, 0),
        );
        let second = InputWorker::with_lock(fake_sink(), shared_lock(&path, 2_000));
        first.start(target(), 60, None).unwrap();
        person.store(true, Ordering::Release);
        assert!(first.revoked());
        assert_eq!(first.input_lock_status()["state"], "not_held");
        // The interaction stays open for its receipts, but the lock is free.
        assert!(first.has_active_interaction());
        let started = second.start(target(), 60, None).unwrap();
        assert_eq!(started["input_lock"]["state"], "held");
        drop(second);
        drop(first);
        remove_lock_files(&path);
    }

    #[test]
    fn an_unavailable_lock_is_reported_in_start_and_receipts() {
        let worker = InputWorker::with_lock(fake_sink(), InputLock::unavailable("no location"));
        let started = worker.start(target(), 60, None).unwrap();
        assert_eq!(started["input_lock"]["state"], "unavailable");
        let id = started["interaction"].as_u64().unwrap();
        let receipt = worker
            .act(id, target(), target().generation, None, &click_action())
            .unwrap();
        assert_eq!(receipt["delivery"], "sent");
        assert_eq!(receipt["input_lock"]["state"], "unavailable");
        assert_eq!(receipt["input_lock"]["reason"], "no location");
    }

    #[test]
    fn a_held_lock_past_its_limit_refuses_input_without_sending() {
        let path = lock_test_path("limit");
        let delivered = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let worker = InputWorker::with_lock(
            Box::new(DeliveryCounter(Arc::clone(&delivered))),
            InputLock::at(path.clone(), Duration::ZERO, Duration::from_millis(50)),
        );
        let id = worker.start(target(), 60, None).unwrap()["interaction"]
            .as_u64()
            .unwrap();
        thread::sleep(Duration::from_millis(150));
        let error = worker
            .act(id, target(), target().generation, None, &click_action())
            .unwrap_err();
        assert!(error.starts_with("quota_exceeded:"), "{error}");
        assert_eq!(delivered.load(Ordering::Acquire), 0);
        assert_eq!(worker.input_lock_status()["state"], "expired");
        // Finishing still works and returns the group.
        assert_eq!(
            worker.finish(id, false, None).unwrap()["status"],
            "completed"
        );
        drop(worker);
        remove_lock_files(&path);
    }

    struct DeliveryCounter(Arc<std::sync::atomic::AtomicUsize>);
    impl InputSink for DeliveryCounter {
        fn supports_person_takeback_monitoring(&self) -> bool {
            true
        }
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
        fn is_at(&mut self, _: i32, _: i32) -> Result<bool, SpectrumError> {
            Ok(true)
        }
        fn deliver(&mut self, _: &ScreenAction) -> Result<(), DeliveryError> {
            self.0.fetch_add(1, Ordering::AcqRel);
            Ok(())
        }
    }

    const LOCK_CHILD_ENV: &str = "SPECTRUM_INPUT_LOCK_TEST_CHILD";

    /// The body of a child process started by
    /// `two_processes_never_hold_the_input_lock_at_once`; without its variable this
    /// returns at once. It uses a fake sink, so no real input is sent.
    #[test]
    fn input_lock_child_process() {
        use std::io::Write;
        let Ok(spec) = std::env::var(LOCK_CHILD_ENV) else {
            return;
        };
        let mut parts = spec.splitn(3, '|');
        let (mode, wait_ms, path) = (
            parts.next().unwrap(),
            parts.next().unwrap().parse::<u64>().unwrap(),
            std::path::PathBuf::from(parts.next().unwrap()),
        );
        let worker = InputWorker::with_lock(fake_sink(), shared_lock(&path, wait_ms));
        let mut out = std::io::stdout();
        match worker.start(target(), 60, None) {
            Ok(started) => {
                let id = started["interaction"].as_u64().unwrap();
                let receipt = worker
                    .act(id, target(), target().generation, None, &click_action())
                    .unwrap();
                writeln!(
                    out,
                    "CHILD started {} {}",
                    receipt["delivery"], receipt["input_lock"]["state"]
                )
                .unwrap();
                out.flush().unwrap();
                if mode == "hold" {
                    let mut line = String::new();
                    let _ = std::io::stdin().read_line(&mut line);
                }
                worker.finish(id, false, None).unwrap();
                writeln!(out, "CHILD finished").unwrap();
            }
            Err(error) => writeln!(out, "CHILD error {error}").unwrap(),
        }
        out.flush().unwrap();
    }

    struct LockChild {
        process: std::process::Child,
        lines: std::sync::mpsc::Receiver<String>,
    }

    impl LockChild {
        fn spawn(mode: &str, wait_ms: u64, path: &std::path::Path) -> Self {
            use std::io::BufRead;
            use std::process::{Command, Stdio};
            let mut process = Command::new(std::env::current_exe().unwrap())
                .args([
                    "input_worker::tests::input_lock_child_process",
                    "--exact",
                    "--nocapture",
                    "--test-threads=1",
                ])
                .env(
                    LOCK_CHILD_ENV,
                    format!("{mode}|{wait_ms}|{}", path.display()),
                )
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            let stdout = process.stdout.take().unwrap();
            let (send, lines) = std::sync::mpsc::channel();
            thread::spawn(move || {
                for line in std::io::BufReader::new(stdout)
                    .lines()
                    .map_while(Result::ok)
                {
                    // libtest prints the test's name on the same line first.
                    if let Some((_, line)) = line.split_once("CHILD ") {
                        let _ = send.send(line.to_owned());
                    }
                }
            });
            Self { process, lines }
        }

        fn next(&self) -> String {
            self.lines
                .recv_timeout(Duration::from_secs(60))
                .expect("child process reported nothing")
        }

        fn release(&mut self) {
            use std::io::Write;
            let stdin = self.process.stdin.as_mut().unwrap();
            stdin.write_all(b"finish\n").unwrap();
            stdin.flush().unwrap();
        }
    }

    impl Drop for LockChild {
        fn drop(&mut self) {
            let _ = self.process.kill();
            let _ = self.process.wait();
        }
    }

    #[test]
    fn two_processes_never_hold_the_input_lock_at_once() {
        let path = lock_test_path("processes");
        // A holds the lock for its interaction.
        let mut a = LockChild::spawn("hold", 0, &path);
        assert_eq!(a.next(), r#"started "sent" "held""#);
        // B waits briefly, then fails with busy naming A.
        let b = LockChild::spawn("try", 200, &path);
        let busy = b.next();
        assert!(
            busy.starts_with("error busy: another Spectrum process"),
            "{busy}"
        );
        assert!(busy.contains(&format!("pid {}", a.process.id())), "{busy}");
        // C waits long enough for A to finish, and then gets it.
        let c = LockChild::spawn("try", 30_000, &path);
        thread::sleep(Duration::from_millis(300));
        a.release();
        assert_eq!(a.next(), "finished");
        assert_eq!(c.next(), r#"started "sent" "held""#);
        assert_eq!(c.next(), "finished");
        // D dies while holding it; the OS releases the lock and E gets it.
        let mut d = LockChild::spawn("hold", 0, &path);
        assert_eq!(d.next(), r#"started "sent" "held""#);
        d.process.kill().unwrap();
        d.process.wait().unwrap();
        let e = LockChild::spawn("try", 10_000, &path);
        assert_eq!(e.next(), r#"started "sent" "held""#);
        assert_eq!(e.next(), "finished");
        drop((a, b, c, d, e));
        remove_lock_files(&path);
    }
}
