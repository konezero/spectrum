//! Input leases and action delivery. See `docs/phase4-input-design.md`.
//!
//! No action reaches a surface without a lease on it:
//! - **Exclusive and short.** A lease lasts at most `MAX_LEASE` and can be renewed. It
//!   is bound to one surface and generation; a resize or recreation makes it stale,
//!   unless the host lets it follow the resize (`InputControl::follow_generation`).
//! - **Ended by the person.** If the real cursor is not where the last action left it,
//!   or the backend saw the person's own input, the lease ends before anything else
//!   is sent. Callers also poll `check_person` while a lease lasts, so this counts when
//!   no action follows. Until the next grant, actions say `cancelled_by_person`.
//! - **Inside the surface only.** Positions are in its pixels and must lie inside it,
//!   or for a click, scroll or hover on a pop-up of the surface, and no other window may cover the point (`not_focused`); the hit test and input
//!   delivery are separate operations, so window changes between them can race.
//! - **Text in bounded pieces.** At most `MAX_TYPE_UNITS` per action, as a backend may
//!   take a while to type it.
//! - **Keyboard needs focus.** Typing and keys are refused unless the surface is in
//!   the foreground (`not_focused`); an explicit focus action asks the OS to activate it.
//!
//! Every action returns a `Receipt`: delivery status and the frame ids around it, never
//! the typed text. Delivery is not proof of a UI outcome.
//!
//! The platform side is horizon's `InputSink`, which works in screen pixels.

use std::collections::VecDeque;

use spectrum_contracts::{
    ActionId, DeliveryStatus, ErrorKind, FrameId, Generation, InputAction, MonotonicNanos, Receipt,
    Sent, SpectrumError, SurfaceId,
};
pub use spectrum_horizon::input::{DeliveryError, InputSink, ScreenAction};

/// The longest a lease lasts before it must be renewed.
pub const MAX_LEASE_NS: u64 = 60 * 1_000_000_000;
/// How far (in screen pixels, either axis) the cursor may be from where the last action
/// left it before that counts as the person moving it.
pub const CURSOR_SLACK: i32 = 2;
/// The longest text of one `type` action, in UTF-16 units. The Windows backend takes
/// over 30 ms for each, and the person's button waits until an action is delivered.
pub const MAX_TYPE_UNITS: usize = 500;
/// Receipts kept for `receipt` and `note_frame`.
const RECEIPTS_KEPT: usize = 64;

/// The surface an action is for, as it is now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Target {
    pub surface: SurfaceId,
    pub generation: Generation,
    pub width: u32,
    pub height: u32,
}

/// Caller-provided context for one input action, kept together with the frame and
/// generation the action was resolved against.
#[derive(Debug, Clone, Copy)]
pub struct InputActionRequest<'a> {
    pub target: Target,
    pub generation: Generation,
    pub action: &'a InputAction,
    pub frame_before: Option<FrameId>,
    pub now: MonotonicNanos,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LeaseInfo {
    pub id: u64,
    pub surface: SurfaceId,
    pub generation: Generation,
    pub expires_at: MonotonicNanos,
}

/// Holds at most one input lease and sends actions under it.
#[derive(Default)]
pub struct InputControl {
    lease: Option<LeaseInfo>,
    next_lease: u64,
    next_action: u64,
    /// Where the last action (or the grant) left the cursor.
    expected_cursor: Option<(i32, i32)>,
    /// The person ended the last lease; the next grant clears it.
    taken_back: bool,
    /// Backend could not release injected input; this controller cannot grant again.
    input_state_unknown: bool,
    /// Monitoring failed while this controller was in use.
    monitor_failed: bool,
    receipts: VecDeque<Receipt>,
}

fn error(kind: ErrorKind, detail: impl Into<String>) -> SpectrumError {
    SpectrumError::new(kind, detail)
}

impl InputControl {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn monitor_failed(&self) -> bool {
        self.monitor_failed
    }

    /// Whether the person has taken control back since the most recent grant.
    pub fn taken_back(&self) -> bool {
        self.taken_back
    }

    fn lose_monitor(&mut self) {
        self.end();
        self.monitor_failed = true;
    }

    fn read_cursor(&mut self, sink: &mut dyn InputSink) -> Result<(i32, i32), SpectrumError> {
        sink.cursor().map_err(|_| {
            self.lose_monitor();
            error(
                ErrorKind::InputMonitorUnavailable,
                "cannot monitor the cursor; input is disabled",
            )
        })
    }

    /// The lease, if one is held and has not expired at `now`.
    pub fn lease(&self, now: MonotonicNanos) -> Option<LeaseInfo> {
        self.lease.filter(|l| now < l.expires_at)
    }

    /// Grants a lease on `target` for `duration_ns` (at most `MAX_LEASE_NS`). Granting
    /// is the person's decision; the caller makes sure of that. Any earlier lease ends.
    pub fn grant(
        &mut self,
        sink: &mut dyn InputSink,
        target: Target,
        duration_ns: u64,
        now: MonotonicNanos,
    ) -> Result<LeaseInfo, SpectrumError> {
        if self.input_state_unknown {
            return Err(error(
                ErrorKind::InputStateUnknown,
                "injected input could not be released; input is disabled",
            ));
        }
        if self.monitor_failed {
            return Err(error(
                ErrorKind::InputMonitorUnavailable,
                "input monitoring failed; input is disabled",
            ));
        }
        if let Err(error) = sink.reset_input_monitor() {
            self.lose_monitor();
            return Err(error);
        }
        let cursor = self.read_cursor(sink)?;
        self.next_lease += 1;
        let lease = LeaseInfo {
            id: self.next_lease,
            surface: target.surface,
            generation: target.generation,
            expires_at: MonotonicNanos(now.0.saturating_add(duration_ns.min(MAX_LEASE_NS))),
        };
        self.lease = Some(lease);
        self.expected_cursor = Some(cursor);
        self.taken_back = false;
        Ok(lease)
    }

    /// Extends the lease `id` by up to `MAX_LEASE_NS` from `now`.
    pub fn renew(
        &mut self,
        id: u64,
        duration_ns: u64,
        now: MonotonicNanos,
    ) -> Result<LeaseInfo, SpectrumError> {
        match &mut self.lease {
            Some(l) if l.id == id && now < l.expires_at => {
                l.expires_at = MonotonicNanos(now.0.saturating_add(duration_ns.min(MAX_LEASE_NS)));
                Ok(*l)
            }
            _ => Err(error(
                ErrorKind::PermissionDenied,
                "no such input lease (ended or expired)",
            )),
        }
    }

    /// Rebind an existing person-authorized lease without extending its deadline.
    /// `new_sink` must be initialized before this call so its input baseline overlaps
    /// the old sink's watch. Both sinks are checked before committing the change.
    pub fn rebind(
        &mut self,
        old_sink: &mut dyn InputSink,
        new_sink: &mut dyn InputSink,
        target: Target,
        now: MonotonicNanos,
    ) -> Result<LeaseInfo, SpectrumError> {
        let mut lease = self.lease(now).ok_or_else(|| {
            error(
                ErrorKind::PermissionDenied,
                "no active input lease to rebind",
            )
        })?;
        if let Err(error) = old_sink
            .check_input_monitor()
            .and_then(|()| new_sink.check_input_monitor())
        {
            self.lose_monitor();
            return Err(error);
        }
        let old_cursor = self.read_cursor(old_sink)?;
        let old_intervened = self
            .person_stepped_in(old_sink, old_cursor)
            .inspect_err(|_| self.lose_monitor())?;
        if old_intervened {
            self.take_back();
            return Err(error(
                ErrorKind::CancelledByPerson,
                "the person took back input before the target changed",
            ));
        }
        let new_cursor = self.read_cursor(new_sink)?;
        let new_intervened = self
            .person_stepped_in(new_sink, new_cursor)
            .inspect_err(|_| self.lose_monitor())?;
        if new_intervened {
            self.take_back();
            return Err(error(
                ErrorKind::CancelledByPerson,
                "the person took back input while the target changed",
            ));
        }
        lease.surface = target.surface;
        lease.generation = target.generation;
        self.lease = Some(lease);
        Ok(lease)
    }

    /// Moves the lease to `target`'s newer generation, for a caller whose positions
    /// (`generation`) already refer to it: a window that went fullscreen, say. Nothing
    /// changes for another surface or for positions from an older generation, and the
    /// deadline stays. A host whose leases a person approved need not call this.
    pub fn follow_generation(&mut self, target: Target, generation: Generation) {
        if let Some(lease) = &mut self.lease
            && lease.surface == target.surface
            && generation == target.generation
            && lease.generation < target.generation
        {
            lease.generation = target.generation;
        }
    }

    /// Ends the lease (a release, an expiry, or the session ending).
    pub fn end(&mut self) {
        self.lease = None;
        self.expected_cursor = None;
    }

    /// The person takes control back (their end button, mouse or keyboard).
    pub fn take_back(&mut self) {
        self.end();
        self.taken_back = true;
    }

    /// Ends the lease if the person has used the mouse or keyboard since the grant or
    /// the last action, and says whether it did.
    pub fn check_person(&mut self, sink: &mut dyn InputSink, now: MonotonicNanos) -> bool {
        if self.lease(now).is_none() {
            return false;
        }
        let Ok(cursor) = self.read_cursor(sink) else {
            return false;
        };
        let stepped_in = match self.person_stepped_in(sink, cursor) {
            Ok(value) => value,
            Err(_) => {
                self.lose_monitor();
                return false;
            }
        };
        if stepped_in {
            self.take_back();
        }
        stepped_in
    }

    fn person_stepped_in(
        &self,
        sink: &mut dyn InputSink,
        cursor: (i32, i32),
    ) -> Result<bool, SpectrumError> {
        let moved = self.expected_cursor.is_some_and(|(ex, ey)| {
            (cursor.0 - ex).abs() > CURSOR_SLACK || (cursor.1 - ey).abs() > CURSOR_SLACK
        });
        if moved {
            Ok(true)
        } else {
            sink.observe_person_input()
        }
    }

    fn receipt(
        &mut self,
        action: &InputAction,
        target: Target,
        frame_before: Option<FrameId>,
    ) -> Receipt {
        self.next_action += 1;
        Receipt {
            action: ActionId(self.next_action),
            kind: action.kind(),
            target: action.position(),
            to: action.destination(),
            text_len: match action {
                InputAction::Type { text } => Some(text.chars().count()),
                _ => None,
            },
            surface: target.surface,
            generation: target.generation,
            delivery: DeliveryStatus::Sent,
            frame_before,
            frame_after: None,
            sent: None,
        }
    }

    fn keep(&mut self, receipt: Receipt) -> Receipt {
        self.receipts.push_back(receipt.clone());
        while self.receipts.len() > RECEIPTS_KEPT {
            self.receipts.pop_front();
        }
        receipt
    }

    /// Sends `action` for `target` as it is now (`generation` is the one the caller's
    /// positions refer to). Always returns a receipt; a refusal, or a delivery that
    /// stopped part-way, says why.
    pub fn act(
        &mut self,
        sink: &mut dyn InputSink,
        target: Target,
        generation: Generation,
        action: &InputAction,
        frame_before: Option<FrameId>,
        now: MonotonicNanos,
    ) -> Receipt {
        let cancelled = std::sync::atomic::AtomicBool::new(false);
        self.act_cancellable(
            sink,
            InputActionRequest {
                target,
                generation,
                action,
                frame_before,
                now,
            },
            &cancelled,
        )
    }

    pub fn act_cancellable(
        &mut self,
        sink: &mut dyn InputSink,
        request: InputActionRequest<'_>,
        cancelled: &std::sync::atomic::AtomicBool,
    ) -> Receipt {
        let outcome = self.check_and_send(
            sink,
            request.target,
            request.generation,
            request.action,
            request.now,
            cancelled,
        );
        let mut receipt = self.receipt(request.action, request.target, request.frame_before);
        if let Err(DeliveryError { partly, error }) = outcome {
            let (kind, detail) = (error.kind(), error.detail().to_owned());
            receipt.delivery = if partly {
                DeliveryStatus::Partial { kind, detail }
            } else {
                DeliveryStatus::Refused { kind, detail }
            };
        }
        self.keep(receipt)
    }

    fn check_and_send(
        &mut self,
        sink: &mut dyn InputSink,
        target: Target,
        generation: Generation,
        action: &InputAction,
        now: MonotonicNanos,
        cancelled: &std::sync::atomic::AtomicBool,
    ) -> Result<(), DeliveryError> {
        if cancelled.load(std::sync::atomic::Ordering::Acquire) {
            return Err(error(ErrorKind::Cancelled, "the input request was cancelled").into());
        }
        let action_started = std::time::Instant::now();
        let Some(lease) = self.lease(now) else {
            self.end();
            let refusal = if self.taken_back {
                error(
                    ErrorKind::CancelledByPerson,
                    "the person took control back; there is no input lease",
                )
            } else {
                error(
                    ErrorKind::PermissionDenied,
                    "no input lease: the person must grant one",
                )
            };
            return Err(refusal.into());
        };
        if lease.surface != target.surface {
            return Err(error(
                ErrorKind::PermissionDenied,
                "the lease is for another surface",
            )
            .into());
        }
        if generation != target.generation || lease.generation != target.generation {
            return Err(error(
                ErrorKind::StaleReference,
                format!(
                    "the surface is now generation {}; positions must be re-resolved",
                    target.generation.0
                ),
            )
            .into());
        }
        if let Err(error) = sink.check_input_monitor() {
            self.lose_monitor();
            return Err(error.into());
        }
        // The person comes first: if they moved the cursor or used the keyboard, the
        // lease ends before anything is sent.
        let cursor = self.read_cursor(sink)?;
        let intervened = self
            .person_stepped_in(sink, cursor)
            .inspect_err(|_| self.lose_monitor())?;
        if intervened {
            self.take_back();
            return Err(error(
                ErrorKind::CancelledByPerson,
                "the person used the mouse or keyboard; the input lease has ended",
            )
            .into());
        }
        let screen = match action {
            InputAction::Focus => ScreenAction::Focus,
            InputAction::Click {
                x,
                y,
                button,
                count,
            } => {
                let (sx, sy) = self.to_screen(sink, target, *x, *y)?;
                if !(1..=2).contains(count) {
                    return Err(error(ErrorKind::InvalidArgument, "count must be 1 or 2").into());
                }
                Self::uncovered(sink, sx, sy)?;
                ScreenAction::Click {
                    x: sx,
                    y: sy,
                    button: *button,
                    count: *count,
                }
            }
            InputAction::Scroll { x, y, dx, dy } => {
                let (sx, sy) = self.to_screen(sink, target, *x, *y)?;
                Self::uncovered(sink, sx, sy)?;
                ScreenAction::Scroll {
                    x: sx,
                    y: sy,
                    dx: *dx,
                    dy: *dy,
                }
            }
            InputAction::Hover { x, y } => {
                let (sx, sy) = self.to_screen(sink, target, *x, *y)?;
                Self::uncovered(sink, sx, sy)?;
                ScreenAction::Hover { x: sx, y: sy }
            }
            InputAction::Drag {
                x,
                y,
                to_x,
                to_y,
                button,
            } => {
                // Both ends use one screen-origin sample so a window move between
                // endpoint conversion cannot mix two coordinate bases.
                let from_local = Self::surface_point(target, *x, *y)?;
                let to_local = Self::surface_point(target, *to_x, *to_y)?;
                if from_local == to_local {
                    return Err(error(
                        ErrorKind::InvalidArgument,
                        "a drag needs two different points",
                    )
                    .into());
                }
                let origin = sink.origin()?;
                let from = Self::screen_point_at_origin(from_local, origin);
                let to = Self::screen_point_at_origin(to_local, origin);
                Self::uncovered(sink, from.0, from.1)?;
                Self::uncovered(sink, to.0, to.1)?;
                ScreenAction::Drag {
                    x: from.0,
                    y: from.1,
                    to_x: to.0,
                    to_y: to.1,
                    button: *button,
                }
            }
            InputAction::Type { text } => {
                if text.is_empty() {
                    return Err(error(ErrorKind::InvalidArgument, "nothing to type").into());
                }
                if text.encode_utf16().count() > MAX_TYPE_UNITS {
                    return Err(error(
                        ErrorKind::QuotaExceeded,
                        format!("at most {MAX_TYPE_UNITS} UTF-16 units per action; split the text"),
                    )
                    .into());
                }
                Self::focused(sink)?;
                ScreenAction::Type { text: text.clone() }
            }
            InputAction::Key { key } => {
                Self::focused(sink)?;
                ScreenAction::Key { key: *key }
            }
        };
        if cancelled.load(std::sync::atomic::Ordering::Acquire) {
            return Err(error(ErrorKind::Cancelled, "the input request was cancelled").into());
        }
        let deadline = action_started.checked_add(std::time::Duration::from_nanos(
            lease.expires_at.0.saturating_sub(now.0),
        ));
        sink.set_delivery_deadline(deadline);
        let delivered = sink.deliver_cancellable(&screen, cancelled);
        sink.set_delivery_deadline(None);
        if let Err(e) = &delivered {
            if e.error.kind() == ErrorKind::InputMonitorUnavailable {
                self.lose_monitor();
            }
            if e.error.kind() == ErrorKind::InputStateUnknown {
                self.end();
                self.input_state_unknown = true;
            }
            // The person stepped in while it was being delivered.
            if e.error.kind() == ErrorKind::CancelledByPerson {
                self.take_back();
            }
            // A partial delivery that cannot continue safely must not leave a
            // lease available for a later action in the same interaction.
            if e.partly && e.error.kind() == ErrorKind::Busy {
                self.end();
            }
        }
        let partly_delivered = delivered.as_ref().err().is_some_and(|error| error.partly);
        if self.lease.is_some() && (delivered.is_ok() || partly_delivered) {
            // Where this action left the cursor: a pointer action moves it to its point,
            // a drag to its end, or elsewhere when it stopped part-way.
            let expected = match screen {
                ScreenAction::Click { x, y, .. }
                | ScreenAction::Scroll { x, y, .. }
                | ScreenAction::Hover { x, y } => (x, y),
                ScreenAction::Drag { to_x, to_y, .. } if delivered.is_ok() => (to_x, to_y),
                ScreenAction::Drag { .. } => match self.read_cursor(sink) {
                    Ok(cursor) => cursor,
                    Err(_) => return delivered,
                },
                _ => cursor,
            };
            self.expected_cursor = Some(expected);
        }
        // Our own input is not the person's. A request cancellation may race with a
        // human key press; the final observer must still latch take-back, and that
        // signal wins over a cooperative-cancellation receipt without discarding it.
        match sink.observe_person_input() {
            Ok(true) => {
                self.take_back();
                if let Err(delivery_error) = &delivered
                    && !matches!(
                        delivery_error.error.kind(),
                        ErrorKind::InputMonitorUnavailable | ErrorKind::InputStateUnknown
                    )
                {
                    return Err(DeliveryError {
                        partly: delivery_error.partly,
                        error: error(
                            ErrorKind::CancelledByPerson,
                            format!(
                                "the person took control back during delivery; {}",
                                delivery_error.error.detail()
                            ),
                        ),
                    });
                }
            }
            Ok(false) => {}
            Err(error) => {
                self.lose_monitor();
                if delivered.is_ok() {
                    return Err(DeliveryError {
                        partly: true,
                        error,
                    });
                }
            }
        }
        delivered
    }

    fn uncovered(sink: &mut dyn InputSink, x: i32, y: i32) -> Result<(), SpectrumError> {
        if sink.is_at(x, y)? {
            Ok(())
        } else {
            Err(error(
                ErrorKind::NotFocused,
                "another window is over that point; nothing was sent",
            ))
        }
    }

    fn focused(sink: &mut dyn InputSink) -> Result<(), SpectrumError> {
        if sink.is_foreground()? {
            Ok(())
        } else {
            Err(error(
                ErrorKind::NotFocused,
                "the window is not in the foreground; click it first",
            ))
        }
    }

    fn to_screen(
        &self,
        sink: &mut dyn InputSink,
        target: Target,
        x: f64,
        y: f64,
    ) -> Result<(i32, i32), SpectrumError> {
        let outside = match Self::surface_point(target, x, y) {
            Ok(point) => return Ok(Self::screen_point_at_origin(point, sink.origin()?)),
            Err(outside) => outside,
        };
        // A menu of the window may open past its edge: that part takes input too.
        let near = |v: f64| v.is_finite() && v.abs() < 65_536.0;
        if near(x)
            && near(y)
            && let Ok(origin) = sink.origin()
        {
            let point = Self::screen_point_at_origin((x.floor() as i32, y.floor() as i32), origin);
            if sink.is_popup_at(point.0, point.1)? {
                return Ok(point);
            }
        }
        Err(outside)
    }

    fn surface_point(target: Target, x: f64, y: f64) -> Result<(i32, i32), SpectrumError> {
        let inside = x.is_finite()
            && y.is_finite()
            && (0.0..f64::from(target.width)).contains(&x)
            && (0.0..f64::from(target.height)).contains(&y);
        if !inside {
            return Err(error(
                ErrorKind::InvalidArgument,
                format!(
                    "({x}, {y}) is outside the {}x{} surface",
                    target.width, target.height
                ),
            ));
        }
        Ok((x.floor() as i32, y.floor() as i32))
    }

    fn screen_point_at_origin((x, y): (i32, i32), (ox, oy): (i32, i32)) -> (i32, i32) {
        (ox + x, oy + y)
    }

    /// Notes a new frame: receipts of what was sent (in whole or in part) that still
    /// wait get it as their first frame after.
    pub fn note_frame(&mut self, frame: FrameId) {
        for r in self.receipts.iter_mut() {
            if r.frame_after.is_none()
                && !matches!(r.delivery, DeliveryStatus::Refused { .. })
                && r.frame_before.is_none_or(|b| frame > b)
            {
                r.frame_after = Some(frame);
            }
        }
    }

    /// Notes the first already-validated successor for one receipt. The caller must
    /// establish the frame's target-session and history provenance before using this.
    pub fn note_frame_after(&mut self, action: ActionId, frame: FrameId) -> bool {
        let Some(receipt) = self.receipts.iter_mut().find(|r| r.action == action) else {
            return false;
        };
        if receipt.frame_after.is_some()
            || matches!(receipt.delivery, DeliveryStatus::Refused { .. })
            || receipt.frame_before.is_some_and(|before| frame <= before)
        {
            return false;
        }
        receipt.frame_after = Some(frame);
        true
    }

    /// Notes when an action was sent, in the capture source's time. Only the caller
    /// can tell: `act` is given the lease's clock. A refused action was not sent.
    pub fn note_sent(&mut self, action: ActionId, sent: Sent) {
        let kept = self.receipts.iter_mut().find(|r| r.action == action);
        if let Some(r) = kept
            && !matches!(r.delivery, DeliveryStatus::Refused { .. })
        {
            r.sent = Some(sent);
        }
    }

    /// A kept receipt, as it is now.
    pub fn receipt_of(&self, action: ActionId) -> Option<&Receipt> {
        self.receipts.iter().find(|r| r.action == action)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use spectrum_contracts::{Button, Key};

    #[derive(Default)]
    struct Fake {
        origin: (i32, i32),
        origin_samples: VecDeque<(i32, i32)>,
        origin_reads: usize,
        origin_error: bool,
        cursor: (i32, i32),
        cursor_unavailable: bool,
        fail_cursor_after_delivery: bool,
        foreground: bool,
        person: bool,
        monitor_unavailable: bool,
        observation_unavailable: bool,
        /// Another window lies over the surface.
        covered: bool,
        /// A pop-up of the surface, as screen `(left, top, right, bottom)`.
        popup: Option<(i32, i32, i32, i32)>,
        /// How the next delivery fails.
        fails: Option<DeliveryError>,
        sent: Vec<ScreenAction>,
    }

    impl InputSink for Fake {
        fn check_input_monitor(&mut self) -> Result<(), SpectrumError> {
            if self.monitor_unavailable {
                Err(error(ErrorKind::Busy, "input monitoring unavailable"))
            } else {
                Ok(())
            }
        }
        fn origin(&mut self) -> Result<(i32, i32), SpectrumError> {
            self.origin_reads += 1;
            if self.origin_error {
                Err(error(ErrorKind::StaleReference, "origin unavailable"))
            } else {
                Ok(self.origin_samples.pop_front().unwrap_or(self.origin))
            }
        }
        fn cursor(&mut self) -> Result<(i32, i32), SpectrumError> {
            if self.cursor_unavailable {
                Err(error(ErrorKind::Busy, "cursor unavailable"))
            } else {
                Ok(self.cursor)
            }
        }
        fn is_foreground(&mut self) -> Result<bool, SpectrumError> {
            Ok(self.foreground)
        }
        fn person_input_since_last_check(&mut self) -> bool {
            std::mem::take(&mut self.person)
        }
        fn observe_person_input(&mut self) -> Result<bool, SpectrumError> {
            if self.observation_unavailable {
                Err(error(ErrorKind::Busy, "input observation unavailable"))
            } else {
                Ok(self.person_input_since_last_check())
            }
        }
        fn is_at(&mut self, _: i32, _: i32) -> Result<bool, SpectrumError> {
            Ok(!self.covered)
        }
        fn is_popup_at(&mut self, x: i32, y: i32) -> Result<bool, SpectrumError> {
            Ok(self
                .popup
                .is_some_and(|(l, t, r, b)| (l..r).contains(&x) && (t..b).contains(&y)))
        }
        fn deliver(&mut self, action: &ScreenAction) -> Result<(), DeliveryError> {
            if let Some(e) = self.fails.take() {
                if self.fail_cursor_after_delivery {
                    self.cursor_unavailable = true;
                }
                return Err(e);
            }
            // A real click moves the cursor to its point.
            match action {
                ScreenAction::Click { x, y, .. }
                | ScreenAction::Scroll { x, y, .. }
                | ScreenAction::Hover { x, y } => self.cursor = (*x, *y),
                ScreenAction::Drag { to_x, to_y, .. } => self.cursor = (*to_x, *to_y),
                _ => {}
            }
            self.sent.push(action.clone());
            Ok(())
        }
    }

    const T: Target = Target {
        surface: SurfaceId(7),
        generation: Generation(1),
        width: 300,
        height: 200,
    };

    #[test]
    fn human_input_observed_after_request_cancellation_revokes_lease_and_keeps_partial_receipt() {
        use std::sync::atomic::{AtomicBool, Ordering};

        struct CancelAndTakeBack {
            person: bool,
        }
        impl InputSink for CancelAndTakeBack {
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
            fn is_at(&mut self, _: i32, _: i32) -> Result<bool, SpectrumError> {
                Ok(true)
            }
            fn deliver(&mut self, _: &ScreenAction) -> Result<(), DeliveryError> {
                unreachable!("the cancellable path is used")
            }
            fn deliver_cancellable(
                &mut self,
                _: &ScreenAction,
                cancelled: &AtomicBool,
            ) -> Result<(), DeliveryError> {
                self.person = true;
                cancelled.store(true, Ordering::Release);
                Err(DeliveryError {
                    partly: true,
                    error: error(ErrorKind::Cancelled, "request cancelled after one unit"),
                })
            }
        }

        let mut control = InputControl::new();
        let mut sink = CancelAndTakeBack { person: false };
        control
            .grant(&mut sink, T, MAX_LEASE_NS, MonotonicNanos(0))
            .unwrap();
        let cancelled = AtomicBool::new(false);
        let receipt = control.act_cancellable(
            &mut sink,
            InputActionRequest {
                target: T,
                generation: T.generation,
                action: &InputAction::Type {
                    text: "secret".into(),
                },
                frame_before: None,
                now: MonotonicNanos(1),
            },
            &cancelled,
        );
        assert!(matches!(
            receipt.delivery,
            DeliveryStatus::Partial {
                kind: ErrorKind::CancelledByPerson,
                ..
            }
        ));
        assert!(control.lease(MonotonicNanos(1)).is_none());

        let next = control.act(
            &mut sink,
            T,
            T.generation,
            &click(5.0, 5.0),
            None,
            MonotonicNanos(2),
        );
        assert!(matches!(
            next.delivery,
            DeliveryStatus::Refused {
                kind: ErrorKind::CancelledByPerson,
                ..
            }
        ));
    }

    #[test]
    fn unavailable_monitor_refuses_grant_and_ends_previous_lease() {
        let mut control = InputControl::new();
        let mut sink = Fake::default();
        control
            .grant(&mut sink, T, MAX_LEASE_NS, MonotonicNanos(0))
            .unwrap();
        sink.monitor_unavailable = true;
        let error = control
            .grant(&mut sink, T, MAX_LEASE_NS, MonotonicNanos(1))
            .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Busy);
        assert!(control.lease(MonotonicNanos(1)).is_none());
        assert!(sink.sent.is_empty());
    }

    #[test]
    fn unavailable_monitor_refuses_action_and_ends_lease() {
        let mut control = InputControl::new();
        let mut sink = Fake::default();
        control
            .grant(&mut sink, T, MAX_LEASE_NS, MonotonicNanos(0))
            .unwrap();
        sink.monitor_unavailable = true;
        let receipt = control.act(
            &mut sink,
            T,
            T.generation,
            &click(5.0, 5.0),
            None,
            MonotonicNanos(1),
        );
        assert!(matches!(
            receipt.delivery,
            DeliveryStatus::Refused {
                kind: ErrorKind::Busy,
                ..
            }
        ));
        assert!(control.lease(MonotonicNanos(1)).is_none());
        assert!(sink.sent.is_empty());
    }

    #[test]
    fn failed_observation_refuses_action_even_after_monitor_check_succeeds() {
        let mut control = InputControl::new();
        let mut sink = Fake::default();
        control
            .grant(&mut sink, T, MAX_LEASE_NS, MonotonicNanos(0))
            .unwrap();
        sink.observation_unavailable = true;
        let receipt = control.act(
            &mut sink,
            T,
            T.generation,
            &click(5.0, 5.0),
            None,
            MonotonicNanos(1),
        );
        assert!(matches!(
            receipt.delivery,
            DeliveryStatus::Refused {
                kind: ErrorKind::Busy,
                ..
            }
        ));
        assert!(control.lease(MonotonicNanos(1)).is_none());
        assert!(sink.sent.is_empty());
    }

    #[test]
    fn idle_observation_failure_latches_without_claiming_person_input() {
        let mut control = InputControl::new();
        let mut sink = Fake::default();
        control
            .grant(&mut sink, T, MAX_LEASE_NS, MonotonicNanos(0))
            .unwrap();
        sink.observation_unavailable = true;
        assert!(!control.check_person(&mut sink, MonotonicNanos(1)));
        assert!(control.monitor_failed());
        assert!(control.lease(MonotonicNanos(1)).is_none());
        sink.observation_unavailable = false;
        assert_eq!(
            control
                .grant(&mut sink, T, MAX_LEASE_NS, MonotonicNanos(2))
                .unwrap_err()
                .kind(),
            ErrorKind::InputMonitorUnavailable
        );
        assert!(sink.sent.is_empty());
    }

    #[test]
    fn lost_cursor_monitor_ends_lease_without_claiming_person_input() {
        let mut control = InputControl::new();
        let mut sink = Fake::default();
        control
            .grant(&mut sink, T, MAX_LEASE_NS, MonotonicNanos(0))
            .unwrap();
        sink.cursor_unavailable = true;
        assert!(!control.check_person(&mut sink, MonotonicNanos(1)));
        assert!(control.monitor_failed());
        assert!(control.lease(MonotonicNanos(1)).is_none());
        sink.cursor_unavailable = false;
        assert_eq!(
            control
                .grant(&mut sink, T, MAX_LEASE_NS, MonotonicNanos(2))
                .unwrap_err()
                .kind(),
            ErrorKind::InputMonitorUnavailable
        );
    }

    #[test]
    fn cursor_failure_after_partial_drag_preserves_original_receipt() {
        let mut control = InputControl::new();
        let mut sink = Fake::default();
        control
            .grant(&mut sink, T, MAX_LEASE_NS, MonotonicNanos(0))
            .unwrap();
        sink.fail_cursor_after_delivery = true;
        sink.fails = Some(DeliveryError {
            partly: true,
            error: error(ErrorKind::NotFocused, "window covered"),
        });
        let action = InputAction::Drag {
            x: 10.0,
            y: 10.0,
            to_x: 20.0,
            to_y: 20.0,
            button: Button::Left,
        };
        let receipt = control.act(&mut sink, T, T.generation, &action, None, MonotonicNanos(1));
        assert!(matches!(
            receipt.delivery,
            DeliveryStatus::Partial {
                kind: ErrorKind::NotFocused,
                ..
            }
        ));
        assert!(control.monitor_failed());
        assert!(control.lease(MonotonicNanos(1)).is_none());
        assert_eq!(
            control.receipt_of(receipt.action).unwrap().delivery,
            receipt.delivery
        );
    }

    #[test]
    fn unavailable_monitor_prevents_rebinding() {
        let mut control = InputControl::new();
        let mut old = Fake::default();
        let mut new = Fake {
            monitor_unavailable: true,
            ..Fake::default()
        };
        control
            .grant(&mut old, T, MAX_LEASE_NS, MonotonicNanos(0))
            .unwrap();
        let error = control
            .rebind(&mut old, &mut new, T, MonotonicNanos(1))
            .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Busy);
        assert!(control.lease(MonotonicNanos(1)).is_none());
    }

    #[test]
    fn partially_delivered_busy_action_ends_lease_and_keeps_receipt() {
        let mut control = InputControl::new();
        let mut sink = Fake {
            foreground: true,
            ..Fake::default()
        };
        control
            .grant(&mut sink, T, MAX_LEASE_NS, MonotonicNanos(0))
            .unwrap();
        sink.fails = Some(DeliveryError {
            partly: true,
            error: error(ErrorKind::Busy, "input monitoring unavailable"),
        });
        let receipt = control.act(
            &mut sink,
            T,
            T.generation,
            &InputAction::Type { text: "abc".into() },
            None,
            MonotonicNanos(1),
        );
        assert!(matches!(
            receipt.delivery,
            DeliveryStatus::Partial {
                kind: ErrorKind::Busy,
                ..
            }
        ));
        assert!(control.lease(MonotonicNanos(1)).is_none());
        assert!(control.receipt_of(receipt.action).is_some());
    }

    #[test]
    fn partial_monitor_failure_latches_and_preserves_receipt() {
        let mut control = InputControl::new();
        let mut sink = Fake {
            foreground: true,
            ..Fake::default()
        };
        control
            .grant(&mut sink, T, MAX_LEASE_NS, MonotonicNanos(0))
            .unwrap();
        sink.fails = Some(DeliveryError {
            partly: true,
            error: error(ErrorKind::InputMonitorUnavailable, "monitor unavailable"),
        });
        let receipt = control.act(
            &mut sink,
            T,
            T.generation,
            &InputAction::Type { text: "abc".into() },
            None,
            MonotonicNanos(1),
        );
        assert!(matches!(
            receipt.delivery,
            DeliveryStatus::Partial {
                kind: ErrorKind::InputMonitorUnavailable,
                ..
            }
        ));
        assert!(control.monitor_failed());
        assert!(control.lease(MonotonicNanos(1)).is_none());
        assert!(control.receipt_of(receipt.action).is_some());
        assert_eq!(
            control
                .grant(&mut sink, T, MAX_LEASE_NS, MonotonicNanos(2))
                .unwrap_err()
                .kind(),
            ErrorKind::InputMonitorUnavailable
        );
    }

    fn at(s: u64) -> MonotonicNanos {
        MonotonicNanos(s * 1_000_000_000)
    }

    fn click(x: f64, y: f64) -> InputAction {
        InputAction::Click {
            x,
            y,
            button: Button::Left,
            count: 1,
        }
    }

    fn refused(r: &Receipt) -> ErrorKind {
        match &r.delivery {
            DeliveryStatus::Refused { kind, .. } => *kind,
            _ => panic!("not refused: {r:?}"),
        }
    }

    fn sink() -> Fake {
        Fake {
            origin: (100, 50),
            cursor: (5, 5),
            foreground: true,
            ..Fake::default()
        }
    }

    #[test]
    fn nothing_is_sent_without_a_lease() {
        let (mut c, mut s) = (InputControl::new(), sink());
        let r = c.act(&mut s, T, T.generation, &click(10.0, 10.0), None, at(1));
        assert_eq!(refused(&r), ErrorKind::PermissionDenied);
        assert!(s.sent.is_empty());
    }

    #[test]
    fn focus_requires_current_lease_and_respects_person_takeback() {
        let (mut control, mut sink) = (InputControl::new(), sink());
        assert_eq!(
            refused(&control.act(&mut sink, T, T.generation, &InputAction::Focus, None, at(0))),
            ErrorKind::PermissionDenied
        );
        control.grant(&mut sink, T, MAX_LEASE_NS, at(0)).unwrap();
        assert_eq!(
            control
                .act(&mut sink, T, T.generation, &InputAction::Focus, None, at(1))
                .delivery,
            DeliveryStatus::Sent
        );
        assert_eq!(sink.sent, [ScreenAction::Focus]);
        sink.person = true;
        assert_eq!(
            refused(&control.act(&mut sink, T, T.generation, &InputAction::Focus, None, at(2))),
            ErrorKind::CancelledByPerson
        );
        assert_eq!(sink.sent.len(), 1);
    }

    #[test]
    fn a_lease_follows_a_resize_only_for_positions_from_the_new_generation() {
        let (mut control, mut sink) = (InputControl::new(), sink());
        let granted = control.grant(&mut sink, T, 10_000_000_000, at(0)).unwrap();
        let resized = Target {
            generation: Generation(3),
            ..T
        };
        let act = |control: &mut InputControl, sink: &mut Fake, generation| {
            control.act(sink, resized, generation, &click(1.0, 1.0), None, at(1))
        };
        assert_eq!(
            refused(&act(&mut control, &mut sink, resized.generation)),
            ErrorKind::StaleReference
        );

        // Positions from before the resize do not move the lease.
        control.follow_generation(resized, T.generation);
        assert_eq!(control.lease(at(1)), Some(granted));
        // Nor does another surface.
        let other = Target {
            surface: SurfaceId(8),
            ..resized
        };
        control.follow_generation(other, other.generation);
        assert_eq!(control.lease(at(1)), Some(granted));
        assert!(sink.sent.is_empty());

        control.follow_generation(resized, resized.generation);
        let followed = control.lease(at(1)).unwrap();
        assert_eq!(followed.generation, resized.generation);
        assert_eq!(followed.id, granted.id);
        assert_eq!(followed.expires_at, granted.expires_at);
        assert_eq!(
            refused(&act(&mut control, &mut sink, T.generation)),
            ErrorKind::StaleReference
        );
        assert_eq!(
            act(&mut control, &mut sink, resized.generation).delivery,
            DeliveryStatus::Sent
        );

        // It never goes back.
        control.follow_generation(T, T.generation);
        assert_eq!(control.lease(at(1)).unwrap().generation, resized.generation);
    }

    #[test]
    fn rebinding_preserves_deadline_and_rejects_old_target() {
        let (mut control, mut old, mut new) = (InputControl::new(), sink(), sink());
        let first = control.grant(&mut old, T, 10_000_000_000, at(0)).unwrap();
        let other = Target {
            surface: SurfaceId(8),
            generation: Generation(2),
            ..T
        };
        let rebound = control.rebind(&mut old, &mut new, other, at(2)).unwrap();
        assert_eq!(rebound.id, first.id);
        assert_eq!(rebound.expires_at, first.expires_at);
        assert_eq!(
            refused(&control.act(&mut new, T, T.generation, &click(1.0, 1.0), None, at(3))),
            ErrorKind::PermissionDenied
        );
        assert_eq!(
            control
                .act(
                    &mut new,
                    other,
                    other.generation,
                    &click(1.0, 1.0),
                    None,
                    at(3)
                )
                .delivery,
            DeliveryStatus::Sent
        );
        assert!(control.rebind(&mut new, &mut old, T, at(10)).is_err());
    }

    #[test]
    fn rebinding_does_not_discard_human_takeback() {
        for old_person in [true, false] {
            let (mut control, mut old, mut new) = (InputControl::new(), sink(), sink());
            control.grant(&mut old, T, MAX_LEASE_NS, at(0)).unwrap();
            if old_person {
                old.person = true
            } else {
                new.person = true
            }
            let err = control
                .rebind(
                    &mut old,
                    &mut new,
                    Target {
                        surface: SurfaceId(8),
                        ..T
                    },
                    at(1),
                )
                .unwrap_err();
            assert_eq!(err.kind(), ErrorKind::CancelledByPerson);
            assert!(control.lease(at(1)).is_none());
        }
    }

    #[test]
    fn hover_and_drag_move_the_pointer_and_check_every_point() {
        let (mut c, mut s) = (InputControl::new(), sink());
        c.grant(&mut s, T, MAX_LEASE_NS, at(0)).unwrap();
        let drag = |x, y, to_x, to_y| InputAction::Drag {
            x,
            y,
            to_x,
            to_y,
            button: Button::Left,
        };
        let hover = InputAction::Hover { x: 10.0, y: 20.0 };
        let r = c.act(&mut s, T, T.generation, &hover, None, at(1));
        assert_eq!(r.delivery, DeliveryStatus::Sent);
        assert_eq!(
            (r.kind, r.target, r.to),
            ("hover", Some((10.0, 20.0)), None)
        );
        // The pointer is where each left it, which is not the person moving it.
        let r = c.act(
            &mut s,
            T,
            T.generation,
            &drag(1.0, 2.0, 30.0, 40.0),
            None,
            at(2),
        );
        assert_eq!(r.delivery, DeliveryStatus::Sent);
        assert_eq!((r.target, r.to), (Some((1.0, 2.0)), Some((30.0, 40.0))));
        let r = c.act(&mut s, T, T.generation, &click(30.0, 40.0), None, at(3));
        assert_eq!(r.delivery, DeliveryStatus::Sent);
        assert_eq!(
            s.sent[..2],
            [
                ScreenAction::Hover { x: 110, y: 70 },
                ScreenAction::Drag {
                    x: 101,
                    y: 52,
                    to_x: 130,
                    to_y: 90,
                    button: Button::Left
                }
            ]
        );

        // Nothing is pressed unless both ends are inside, apart and uncovered.
        for (action, kind) in [
            (drag(1.0, 2.0, 300.0, 2.0), ErrorKind::InvalidArgument),
            (drag(-1.0, 2.0, 3.0, 2.0), ErrorKind::InvalidArgument),
            (drag(5.0, 5.0, 5.4, 5.0), ErrorKind::InvalidArgument),
        ] {
            let r = c.act(&mut s, T, T.generation, &action, None, at(4));
            assert_eq!(refused(&r), kind, "{action:?}");
        }
        s.covered = true;
        for action in [drag(1.0, 2.0, 30.0, 2.0), hover] {
            let r = c.act(&mut s, T, T.generation, &action, None, at(5));
            assert_eq!(refused(&r), ErrorKind::NotFocused, "{action:?}");
        }
        assert_eq!(s.sent.len(), 3);
    }

    #[test]
    fn drag_uses_one_origin_sample_for_both_endpoints() {
        let (mut control, mut sink) = (InputControl::new(), sink());
        control.grant(&mut sink, T, MAX_LEASE_NS, at(0)).unwrap();
        sink.origin_samples.extend([(100, 50), (500, 400)]);

        let receipt = control.act(
            &mut sink,
            T,
            T.generation,
            &InputAction::Drag {
                x: 1.0,
                y: 2.0,
                to_x: 30.0,
                to_y: 40.0,
                button: Button::Left,
            },
            None,
            at(1),
        );

        assert_eq!(receipt.delivery, DeliveryStatus::Sent);
        assert_eq!(sink.origin_reads, 1);
        assert_eq!(
            sink.sent,
            [ScreenAction::Drag {
                x: 101,
                y: 52,
                to_x: 130,
                to_y: 90,
                button: Button::Left,
            }]
        );
    }

    #[test]
    fn same_pixel_fractional_drag_is_rejected_before_origin_query() {
        let (mut control, mut sink) = (InputControl::new(), sink());
        control.grant(&mut sink, T, MAX_LEASE_NS, at(0)).unwrap();
        sink.origin_error = true;

        let receipt = control.act(
            &mut sink,
            T,
            T.generation,
            &InputAction::Drag {
                x: 5.1,
                y: 5.2,
                to_x: 5.9,
                to_y: 5.8,
                button: Button::Left,
            },
            None,
            at(1),
        );

        assert_eq!(refused(&receipt), ErrorKind::InvalidArgument);
        assert_eq!(sink.origin_reads, 0);
        assert!(sink.sent.is_empty());
    }

    #[test]
    fn invalid_input_points_are_rejected_before_origin_query() {
        let (mut control, mut sink) = (InputControl::new(), sink());
        control.grant(&mut sink, T, MAX_LEASE_NS, at(0)).unwrap();
        sink.origin_error = true;

        let invalid_start = control.act(
            &mut sink,
            T,
            T.generation,
            &InputAction::Click {
                x: -1.0,
                y: 2.0,
                button: Button::Left,
                count: 1,
            },
            None,
            at(1),
        );
        // A finite point outside may be on a pop-up, so the origin is asked for; when it
        // cannot be read the point is still refused as outside.
        assert_eq!(refused(&invalid_start), ErrorKind::InvalidArgument);
        assert_eq!(sink.origin_reads, 1);
        sink.origin_reads = 0;

        let not_a_point = control.act(
            &mut sink,
            T,
            T.generation,
            &click(f64::NAN, 2.0),
            None,
            at(1),
        );
        assert_eq!(refused(&not_a_point), ErrorKind::InvalidArgument);
        assert_eq!(sink.origin_reads, 0);

        let invalid_end = control.act(
            &mut sink,
            T,
            T.generation,
            &InputAction::Drag {
                x: 1.0,
                y: 2.0,
                to_x: 300.0,
                to_y: 40.0,
                button: Button::Left,
            },
            None,
            at(2),
        );
        assert_eq!(refused(&invalid_end), ErrorKind::InvalidArgument);
        assert_eq!(sink.origin_reads, 0);

        let valid_points = control.act(
            &mut sink,
            T,
            T.generation,
            &InputAction::Drag {
                x: 1.0,
                y: 2.0,
                to_x: 30.0,
                to_y: 40.0,
                button: Button::Left,
            },
            None,
            at(3),
        );
        assert_eq!(refused(&valid_points), ErrorKind::StaleReference);
        assert_eq!(sink.origin_reads, 1);
        assert!(sink.sent.is_empty());
    }

    #[test]
    fn a_drag_stopped_part_way_says_so() {
        let (mut c, mut s) = (InputControl::new(), sink());
        c.grant(&mut s, T, MAX_LEASE_NS, at(0)).unwrap();
        let drag = InputAction::Drag {
            x: 1.0,
            y: 2.0,
            to_x: 30.0,
            to_y: 40.0,
            button: Button::Left,
        };
        let stopped = |kind| DeliveryError {
            partly: true,
            error: error(kind, "stopped"),
        };
        // Something else in the way: the lease stays, and the pointer is taken to be
        // where it was left.
        s.fails = Some(stopped(ErrorKind::NotFocused));
        let r = c.act(&mut s, T, T.generation, &drag, None, at(1));
        assert!(
            matches!(r.delivery, DeliveryStatus::Partial { .. }),
            "{r:?}"
        );
        let r = c.act(&mut s, T, T.generation, &click(3.0, 3.0), None, at(2));
        assert_eq!(r.delivery, DeliveryStatus::Sent);
        // The person stepping in ends it.
        s.fails = Some(stopped(ErrorKind::CancelledByPerson));
        c.act(&mut s, T, T.generation, &drag, None, at(3));
        assert!(c.lease(at(3)).is_none());
        let r = c.act(&mut s, T, T.generation, &drag, None, at(4));
        assert_eq!(refused(&r), ErrorKind::CancelledByPerson);
    }

    #[test]
    fn a_click_goes_to_the_screen_point_of_the_surface_pixel() {
        let (mut c, mut s) = (InputControl::new(), sink());
        c.grant(&mut s, T, 30 * 1_000_000_000, at(0)).unwrap();
        let r = c.act(
            &mut s,
            T,
            T.generation,
            &click(10.5, 20.9),
            Some(FrameId(3)),
            at(1),
        );
        assert_eq!(r.delivery, DeliveryStatus::Sent);
        assert_eq!(r.kind, "click");
        assert_eq!(r.target, Some((10.5, 20.9)));
        assert_eq!(r.frame_before, Some(FrameId(3)));
        assert_eq!(
            s.sent,
            [ScreenAction::Click {
                x: 110,
                y: 70,
                button: Button::Left,
                count: 1
            }]
        );
        // The next frame is noted as the first after it; an older one is not.
        c.note_frame(FrameId(3));
        assert_eq!(c.receipt_of(r.action).unwrap().frame_after, None);
        c.note_frame(FrameId(4));
        c.note_frame(FrameId(5));
        assert_eq!(
            c.receipt_of(r.action).unwrap().frame_after,
            Some(FrameId(4))
        );
    }

    #[test]
    fn a_validated_frame_after_updates_only_the_named_receipt_once() {
        let (mut control, mut sink) = (InputControl::new(), sink());
        control.grant(&mut sink, T, MAX_LEASE_NS, at(0)).unwrap();
        let receipt = control.act(
            &mut sink,
            T,
            T.generation,
            &click(10.0, 20.0),
            Some(FrameId(3)),
            at(1),
        );
        let other = control.act(
            &mut sink,
            T,
            T.generation,
            &click(11.0, 21.0),
            Some(FrameId(8)),
            at(2),
        );

        assert!(control.note_frame_after(receipt.action, FrameId(4)));
        assert!(!control.note_frame_after(receipt.action, FrameId(5)));
        assert!(!control.note_frame_after(other.action, FrameId(8)));
        assert_eq!(
            control.receipt_of(receipt.action).unwrap().frame_after,
            Some(FrameId(4))
        );
        assert_eq!(control.receipt_of(other.action).unwrap().frame_after, None);
    }

    #[test]
    fn outside_the_surface_or_a_stale_generation_is_refused() {
        let (mut c, mut s) = (InputControl::new(), sink());
        c.grant(&mut s, T, MAX_LEASE_NS, at(0)).unwrap();
        for p in [(-1.0, 5.0), (300.0, 5.0), (5.0, 200.0), (f64::NAN, 1.0)] {
            let r = c.act(&mut s, T, T.generation, &click(p.0, p.1), None, at(1));
            assert_eq!(refused(&r), ErrorKind::InvalidArgument, "{p:?}");
        }
        // The caller's positions are from an older generation.
        let r = c.act(&mut s, T, Generation(0), &click(1.0, 1.0), None, at(1));
        assert_eq!(refused(&r), ErrorKind::StaleReference);
        // The surface was resized since the lease: the lease is stale too.
        let resized = Target {
            generation: Generation(2),
            ..T
        };
        let r = c.act(
            &mut s,
            resized,
            Generation(2),
            &click(1.0, 1.0),
            None,
            at(1),
        );
        assert_eq!(refused(&r), ErrorKind::StaleReference);
        assert!(s.sent.is_empty());
    }

    #[test]
    fn a_point_outside_the_surface_is_taken_only_on_its_pop_up() {
        let (mut c, mut s) = (InputControl::new(), sink());
        s.origin = (1000, 500);
        // A submenu that opened past the right edge of the 300 px wide window.
        s.popup = Some((1310, 520, 1450, 700));
        c.grant(&mut s, T, MAX_LEASE_NS, at(0)).unwrap();
        let r = c.act(&mut s, T, T.generation, &click(350.0, 40.0), None, at(1));
        assert_eq!(r.delivery, DeliveryStatus::Sent);
        assert!(matches!(
            s.sent.as_slice(),
            [ScreenAction::Click {
                x: 1350,
                y: 540,
                ..
            }]
        ));
        // Outside both the window and the pop-up, and a drag to the pop-up.
        let r = c.act(&mut s, T, T.generation, &click(500.0, 40.0), None, at(1));
        assert_eq!(refused(&r), ErrorKind::InvalidArgument);
        let drag = InputAction::Drag {
            x: 10.0,
            y: 10.0,
            to_x: 350.0,
            to_y: 40.0,
            button: spectrum_contracts::Button::Left,
        };
        let r = c.act(&mut s, T, T.generation, &drag, None, at(1));
        assert_eq!(refused(&r), ErrorKind::InvalidArgument);
        assert_eq!(s.sent.len(), 1);
    }

    #[test]
    fn the_person_moving_the_cursor_ends_the_lease() {
        let (mut c, mut s) = (InputControl::new(), sink());
        c.grant(&mut s, T, MAX_LEASE_NS, at(0)).unwrap();
        assert_eq!(
            c.act(&mut s, T, T.generation, &click(1.0, 1.0), None, at(1))
                .delivery,
            DeliveryStatus::Sent
        );
        // A small jitter is allowed.
        s.cursor = (s.cursor.0 + CURSOR_SLACK, s.cursor.1);
        assert_eq!(
            c.act(&mut s, T, T.generation, &click(1.0, 1.0), None, at(1))
                .delivery,
            DeliveryStatus::Sent
        );
        s.cursor = (s.cursor.0 + 40, s.cursor.1);
        let r = c.act(&mut s, T, T.generation, &click(2.0, 2.0), None, at(2));
        assert_eq!(refused(&r), ErrorKind::CancelledByPerson);
        assert!(c.lease(at(2)).is_none(), "ended");
        // It stays the person's doing until the next grant.
        let r = c.act(&mut s, T, T.generation, &click(2.0, 2.0), None, at(2));
        assert_eq!(refused(&r), ErrorKind::CancelledByPerson);
        assert_eq!(s.sent.len(), 2);
        c.grant(&mut s, T, MAX_LEASE_NS, at(3)).unwrap();
        c.end();
        let r = c.act(&mut s, T, T.generation, &click(2.0, 2.0), None, at(3));
        assert_eq!(refused(&r), ErrorKind::PermissionDenied);
    }

    #[test]
    fn the_person_is_noticed_without_an_action() {
        let (mut c, mut s) = (InputControl::new(), sink());
        assert!(!c.check_person(&mut s, at(0)), "no lease");
        c.grant(&mut s, T, MAX_LEASE_NS, at(0)).unwrap();
        assert!(!c.check_person(&mut s, at(1)));
        s.cursor = (s.cursor.0, s.cursor.1 + 40);
        assert!(c.check_person(&mut s, at(1)));
        assert!(c.lease(at(1)).is_none(), "ended");
        assert!(!c.check_person(&mut s, at(1)), "once");
        let r = c.act(&mut s, T, T.generation, &click(1.0, 1.0), None, at(1));
        assert_eq!(refused(&r), ErrorKind::CancelledByPerson);
        // The keyboard counts too.
        c.grant(&mut s, T, MAX_LEASE_NS, at(2)).unwrap();
        s.person = true;
        assert!(c.check_person(&mut s, at(3)));
        // What the person does after a lease ran out is not taking control back.
        c.grant(&mut s, T, MAX_LEASE_NS, at(10)).unwrap();
        s.cursor = (s.cursor.0 + 40, s.cursor.1);
        assert!(!c.check_person(&mut s, at(10 + 60)));
        assert!(s.sent.is_empty());
    }

    #[test]
    fn the_persons_keyboard_ends_the_lease_but_input_before_the_grant_does_not() {
        let (mut c, mut s) = (InputControl::new(), sink());
        s.person = true;
        c.grant(&mut s, T, MAX_LEASE_NS, at(0)).unwrap();
        let typed = InputAction::Type {
            text: "안녕".into(),
        };
        assert_eq!(
            c.act(&mut s, T, T.generation, &typed, None, at(1)).delivery,
            DeliveryStatus::Sent
        );
        s.person = true;
        let r = c.act(&mut s, T, T.generation, &typed, None, at(1));
        assert_eq!(refused(&r), ErrorKind::CancelledByPerson);
    }

    #[test]
    fn keyboard_input_needs_the_window_in_front() {
        let (mut c, mut s) = (InputControl::new(), sink());
        c.grant(&mut s, T, MAX_LEASE_NS, at(0)).unwrap();
        s.foreground = false;
        let r = c.act(
            &mut s,
            T,
            T.generation,
            &InputAction::Key { key: Key::ENTER },
            None,
            at(1),
        );
        assert_eq!(refused(&r), ErrorKind::NotFocused);
        s.foreground = true;
        let r = c.act(
            &mut s,
            T,
            T.generation,
            &InputAction::Key { key: Key::ENTER },
            None,
            at(1),
        );
        assert_eq!(r.delivery, DeliveryStatus::Sent);
        assert_eq!(s.sent, [ScreenAction::Key { key: Key::ENTER }]);
    }

    #[test]
    fn a_lease_is_short_and_can_be_renewed() {
        let (mut c, mut s) = (InputControl::new(), sink());
        // Asking for longer than the maximum gives the maximum.
        let l = c.grant(&mut s, T, 10 * MAX_LEASE_NS, at(0)).unwrap();
        assert_eq!(l.expires_at, MonotonicNanos(MAX_LEASE_NS));
        let r = c.act(&mut s, T, T.generation, &click(1.0, 1.0), None, at(61));
        assert_eq!(refused(&r), ErrorKind::PermissionDenied);
        assert!(
            c.renew(l.id, MAX_LEASE_NS, at(61)).is_err(),
            "expired leases are gone"
        );

        let l = c.grant(&mut s, T, 10 * 1_000_000_000, at(100)).unwrap();
        c.renew(l.id, 10 * 1_000_000_000, at(105)).unwrap();
        assert!(c.lease(at(114)).is_some());
        c.end();
        assert!(c.lease(at(106)).is_none());
    }

    #[test]
    fn a_covered_point_takes_no_click_or_scroll() {
        let (mut c, mut s) = (InputControl::new(), sink());
        c.grant(&mut s, T, MAX_LEASE_NS, at(0)).unwrap();
        s.covered = true;
        let scroll = InputAction::Scroll {
            x: 1.0,
            y: 1.0,
            dx: 0,
            dy: 1,
        };
        for action in [click(1.0, 1.0), scroll] {
            let r = c.act(&mut s, T, T.generation, &action, None, at(1));
            assert_eq!(refused(&r), ErrorKind::NotFocused);
        }
        assert!(s.sent.is_empty());
        assert!(c.lease(at(1)).is_some(), "the lease stays");
    }

    #[test]
    fn text_is_typed_in_bounded_pieces() {
        let (mut c, mut s) = (InputControl::new(), sink());
        c.grant(&mut s, T, MAX_LEASE_NS, at(0)).unwrap();
        let typed = |text: String| InputAction::Type { text };
        // Counted in UTF-16 units: a character outside the basic plane is two.
        let long = typed("\u{1f600}".repeat(MAX_TYPE_UNITS / 2 + 1));
        let r = c.act(&mut s, T, T.generation, &long, None, at(1));
        assert_eq!(refused(&r), ErrorKind::QuotaExceeded);
        assert!(s.sent.is_empty());
        let most = typed("a".repeat(MAX_TYPE_UNITS));
        let r = c.act(&mut s, T, T.generation, &most, None, at(1));
        assert_eq!(r.delivery, DeliveryStatus::Sent);
    }

    #[test]
    fn a_delivery_stopped_part_way_says_so_and_the_person_ends_the_lease() {
        let (mut c, mut s) = (InputControl::new(), sink());
        c.grant(&mut s, T, MAX_LEASE_NS, at(0)).unwrap();
        let typed = InputAction::Type { text: "abc".into() };
        let stopped = |partly, kind| DeliveryError {
            partly,
            error: SpectrumError::new(kind, "stopped"),
        };
        // Losing the foreground part-way keeps the lease.
        s.fails = Some(stopped(true, ErrorKind::NotFocused));
        let r = c.act(&mut s, T, T.generation, &typed, Some(FrameId(1)), at(1));
        assert!(
            matches!(
                r.delivery,
                DeliveryStatus::Partial {
                    kind: ErrorKind::NotFocused,
                    ..
                }
            ),
            "{r:?}"
        );
        assert!(c.lease(at(1)).is_some());
        // Part of it arrived, so the frames after it matter.
        c.note_frame(FrameId(2));
        assert_eq!(
            c.receipt_of(r.action).unwrap().frame_after,
            Some(FrameId(2))
        );
        // Nothing sent at all is a refusal.
        s.fails = Some(stopped(false, ErrorKind::Busy));
        let r = c.act(&mut s, T, T.generation, &typed, None, at(1));
        assert_eq!(refused(&r), ErrorKind::Busy);
        // The person stepping in part-way ends the lease.
        s.fails = Some(stopped(true, ErrorKind::CancelledByPerson));
        let r = c.act(&mut s, T, T.generation, &typed, None, at(1));
        assert!(
            matches!(r.delivery, DeliveryStatus::Partial { .. }),
            "{r:?}"
        );
        assert!(c.lease(at(1)).is_none(), "ended");
    }

    #[test]
    fn unsafe_input_state_ends_lease_and_refuses_future_grants() {
        let (mut control, mut backend) = (InputControl::new(), sink());
        control.grant(&mut backend, T, MAX_LEASE_NS, at(0)).unwrap();
        backend.fails = Some(DeliveryError {
            partly: true,
            error: SpectrumError::new(ErrorKind::InputStateUnknown, "release failed"),
        });
        let receipt = control.act(
            &mut backend,
            T,
            T.generation,
            &InputAction::Key {
                key: Key::parse("Ctrl+F").unwrap(),
            },
            None,
            at(1),
        );
        assert!(matches!(
            receipt.delivery,
            DeliveryStatus::Partial {
                kind: ErrorKind::InputStateUnknown,
                ..
            }
        ));
        assert!(control.lease(at(1)).is_none());
        assert_eq!(
            control
                .grant(&mut backend, T, MAX_LEASE_NS, at(2))
                .unwrap_err()
                .kind(),
            ErrorKind::InputStateUnknown
        );
    }

    #[test]
    fn typed_text_is_kept_out_of_receipts_and_debug_output() {
        let (mut c, mut s) = (InputControl::new(), sink());
        c.grant(&mut s, T, MAX_LEASE_NS, at(0)).unwrap();
        let secret = InputAction::Type {
            text: "hunter2-비밀".into(),
        };
        let r = c.act(&mut s, T, T.generation, &secret, None, at(1));
        assert_eq!(r.text_len, Some(10));
        let shown = format!("{r:?} {secret:?} {:?}", s.sent);
        assert!(
            !shown.contains("hunter2") && !shown.contains("비밀"),
            "{shown}"
        );
    }
}
