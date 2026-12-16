//! Input backends: deliver an action at a point of the screen, and tell where the
//! surface and the cursor are. The runtime's `InputControl` decides whether an action
//! may be sent (lease, bounds, the person); a backend only delivers it. See
//! `docs/phase4-input-design.md`.
//!
//! - Windows: `SendInput`, see `windows`.
//! - X11: the XTEST extension, see `x11`.

use spectrum_contracts::{Button, Key, SpectrumError};

#[cfg(windows)]
pub mod windows;
#[cfg(target_os = "linux")]
pub mod x11;

/// An action in screen pixels, as a backend delivers it.
#[derive(Clone, PartialEq)]
pub enum ScreenAction {
    Focus,
    Click {
        x: i32,
        y: i32,
        button: Button,
        count: u8,
    },
    Type {
        text: String,
    },
    Key {
        key: Key,
    },
    Scroll {
        x: i32,
        y: i32,
        dx: i32,
        dy: i32,
    },
    Hover {
        x: i32,
        y: i32,
    },
    /// Pressed at (`x`, `y`), moved to (`to_x`, `to_y`) and released there. A backend
    /// that stops part-way may return the pointer to the start before releasing, and
    /// reports a partial delivery. Backends can avoid moving it on external input.
    Drag {
        x: i32,
        y: i32,
        to_x: i32,
        to_y: i32,
        button: Button,
    },
}

/// Between the moves of a drag, so that the application sees the pointer travel.
pub(crate) const DRAG_PACE: std::time::Duration = std::time::Duration::from_millis(15);
/// How long a drag rests at its end before the release, for what it is dropped on.
pub(crate) const DROP_PAUSE: std::time::Duration = std::time::Duration::from_millis(100);

/// The points a drag moves through after the start, ending at `to`: at least 10, so
/// that a drag is seen as one, and at most 60, about 20 pixels apart.
pub(crate) fn drag_path(from: (i32, i32), to: (i32, i32)) -> Vec<(i32, i32)> {
    let (dx, dy) = (i64::from(to.0 - from.0), i64::from(to.1 - from.1));
    let moves = dx
        .abs()
        .max(dy.abs())
        .unsigned_abs()
        .div_ceil(20)
        .clamp(10, 60) as i64;
    (1..=moves)
        .map(|i| {
            (
                from.0 + (dx * i / moves) as i32,
                from.1 + (dy * i / moves) as i32,
            )
        })
        .collect()
}

impl std::fmt::Debug for ScreenAction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ScreenAction::Focus => write!(f, "Focus"),
            ScreenAction::Type { text } => write!(f, "Type({} chars)", text.chars().count()),
            ScreenAction::Click {
                x,
                y,
                button,
                count,
            } => write!(f, "Click({x}, {y}, {button:?}, {count})"),
            ScreenAction::Key { key } => write!(f, "Key({key:?})"),
            ScreenAction::Scroll { x, y, dx, dy } => write!(f, "Scroll({x}, {y}, {dx}, {dy})"),
            ScreenAction::Hover { x, y } => write!(f, "Hover({x}, {y})"),
            ScreenAction::Drag {
                x,
                y,
                to_x,
                to_y,
                button,
            } => write!(f, "Drag({x}, {y}, {to_x}, {to_y}, {button:?})"),
        }
    }
}

/// A delivery that did not complete.
#[derive(Debug, Clone)]
pub struct DeliveryError {
    /// Whether part of the action had already been handed to the system.
    pub partly: bool,
    pub error: SpectrumError,
}

pub(super) fn cancellation_error(partly: bool, message: impl Into<String>) -> DeliveryError {
    DeliveryError {
        partly,
        error: SpectrumError::new(spectrum_contracts::ErrorKind::Cancelled, message),
    }
}

pub(super) fn check_cancelled(
    cancelled: &std::sync::atomic::AtomicBool,
    partly: bool,
    message: impl Into<String>,
) -> Result<(), DeliveryError> {
    if cancelled.load(std::sync::atomic::Ordering::Acquire) {
        Err(cancellation_error(partly, message))
    } else {
        Ok(())
    }
}

pub(super) fn drag_continue_after_person_check(
    person_check: Result<(), SpectrumError>,
    cancelled: bool,
    completed_moves: usize,
    total_moves: usize,
) -> Result<(), SpectrumError> {
    person_check?;
    if cancelled {
        Err(SpectrumError::new(
            spectrum_contracts::ErrorKind::Cancelled,
            format!("input request cancelled after {completed_moves} of {total_moves} drag moves"),
        ))
    } else {
        Ok(())
    }
}

impl From<SpectrumError> for DeliveryError {
    /// Nothing was handed to the system.
    fn from(error: SpectrumError) -> Self {
        Self {
            partly: false,
            error,
        }
    }
}

/// Identity of the foreground top-level window: a handle for comparison only (never
/// reported) and the owning process id. No title is read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ForegroundWindow {
    pub id: u64,
    pub pid: Option<u32>,
}

/// The platform's input backend for one surface.
pub trait InputSink {
    /// Whether the backend provides a supported observer for keyboard and pointer
    /// takeback activity. Cursor movement is checked separately. This capability
    /// permits lease auto-renewal; it does not make observation atomic or guarantee
    /// that every human event is detected. Unknown backends fail closed by default.
    fn supports_person_takeback_monitoring(&self) -> bool {
        false
    }
    /// Deadline for this delivery. Backends that cannot stop an ongoing action
    /// do not promise enforcement between its individual OS events.
    fn set_delivery_deadline(&mut self, _deadline: Option<std::time::Instant>) {}
    /// Check whether the backend can currently monitor the person's input.
    /// Backends with weaker monitoring must document their limitations separately.
    fn check_input_monitor(&mut self) -> Result<(), SpectrumError> {
        Ok(())
    }
    /// Establish a fresh baseline when granting a lease. Earlier input is not
    /// an intervention in that lease; failure must prevent the grant.
    fn reset_input_monitor(&mut self) -> Result<(), SpectrumError> {
        self.check_input_monitor()?;
        self.person_input_since_last_check();
        Ok(())
    }
    /// Where the surface's top-left pixel is on the screen now.
    fn origin(&mut self) -> Result<(i32, i32), SpectrumError>;
    /// Where the real cursor is now, in screen pixels.
    fn cursor(&mut self) -> Result<(i32, i32), SpectrumError>;
    /// Whether the surface is the foreground window (receives keyboard input).
    fn is_foreground(&mut self) -> Result<bool, SpectrumError>;
    /// Which top-level window is in the foreground now, for comparing before and after an
    /// action. `None` when the backend cannot read it; callers must report that as
    /// unknown, never as unchanged.
    fn foreground_window(&mut self) -> Option<ForegroundWindow> {
        None
    }
    /// Whether the person used the keyboard or mouse since the last call, as far as
    /// the backend can tell its own injected input apart. `false` when it cannot tell.
    fn person_input_since_last_check(&mut self) -> bool;
    /// Fallible input observation; an error is not evidence of person input.
    fn observe_person_input(&mut self) -> Result<bool, SpectrumError> {
        Ok(self.person_input_since_last_check())
    }
    /// Whether a click or scroll at this screen point would reach the surface, with no
    /// other window over it. A backend that cannot tell says `true` and documents it.
    fn is_at(&mut self, x: i32, y: i32) -> Result<bool, SpectrumError>;
    /// Whether a menu or other pop-up of the surface's window is what is at this screen
    /// point. It may reach outside the window, where a click is otherwise refused. A
    /// backend that cannot tell says `false`.
    fn is_popup_at(&mut self, _x: i32, _y: i32) -> Result<bool, SpectrumError> {
        Ok(false)
    }
    /// The text of the field that has the keyboard focus in the surface, to compare with
    /// what was typed. `None` when it cannot be read or must not be (a password field).
    /// It is never reported to a caller.
    fn focused_text(&mut self) -> Option<String> {
        None
    }
    /// Hands the action to the system.
    fn deliver(&mut self, action: &ScreenAction) -> Result<(), DeliveryError>;

    /// Delivers an action while observing request cancellation between native events.
    /// A backend must still release any input state it has acquired before returning.
    /// The default can only check before the OS call; it cannot interrupt that call.
    fn deliver_cancellable(
        &mut self,
        action: &ScreenAction,
        cancelled: &std::sync::atomic::AtomicBool,
    ) -> Result<(), DeliveryError> {
        if cancelled.load(std::sync::atomic::Ordering::Acquire) {
            return Err(SpectrumError::new(
                spectrum_contracts::ErrorKind::Cancelled,
                "the input request was cancelled before delivery",
            )
            .into());
        }
        self.deliver(action)
    }
}

#[cfg(test)]
mod tests {
    use super::{drag_continue_after_person_check, drag_path};
    use spectrum_contracts::{ErrorKind, SpectrumError};

    #[test]
    fn a_drag_travels_to_its_end_in_small_moves() {
        let short = drag_path((10, 10), (15, 10));
        assert_eq!((short.len(), short.last()), (10, Some(&(15, 10))));
        let long = drag_path((0, 0), (-400, 100));
        assert_eq!((long.len(), long[0], long[19]), (20, (-20, 5), (-400, 100)));
        let far = drag_path((0, 0), (5000, 3));
        assert_eq!((far.len(), far.last()), (60, Some(&(5000, 3))));
    }

    #[test]
    fn drag_takeback_wins_over_request_cancellation() {
        let person = Err(SpectrumError::new(
            ErrorKind::CancelledByPerson,
            "cursor moved by the person",
        ));
        let result = drag_continue_after_person_check(person, true, 2, 10).unwrap_err();
        assert_eq!(result.kind(), ErrorKind::CancelledByPerson);

        let request = drag_continue_after_person_check(Ok(()), true, 2, 10).unwrap_err();
        assert_eq!(request.kind(), ErrorKind::Cancelled);
    }
}
