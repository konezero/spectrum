//! Shared contract types for Spectrum. Draft; see `docs/contracts.md` and
//! `docs/phase1-design.md`. Types here carry no behavior beyond validation helpers.
#![forbid(unsafe_code)]

mod diff;
mod image;
mod input;

pub use diff::{Rect, TileDiff};
pub use image::Image;
pub use input::{
    ActionId, Button, DeliveryStatus, InputAction, Key, KeyCode, Modifiers, Receipt, Sent,
};

use std::error::Error;
use std::fmt;

/// Identifies an observed surface (a window or display).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SurfaceId(pub u64);

/// Bumped whenever a surface is recreated or resized. References from an older
/// generation are stale.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Generation(pub u64);

impl Generation {
    pub fn next(self) -> Self {
        Generation(self.0 + 1)
    }
}

/// Monotonically increasing per surface; never reused across generations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FrameId(pub u64);

impl FrameId {
    pub fn next(self) -> Self {
        FrameId(self.0 + 1)
    }
}

/// Monotonic nanoseconds from an arbitrary per-process origin. Not wall-clock time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MonotonicNanos(pub u64);

/// Identifies an observed track: a best-effort link between observations in
/// successive frames of one surface, unique within the runtime session that owns it
/// and never reused there. Distinct from an authored Canvas object ID.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TrackId(pub u64);

/// A captured frame reference. Resolution may fail if the frame has expired.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ObservationRef {
    pub surface: SurfaceId,
    pub frame: FrameId,
    pub generation: Generation,
    pub captured_at: MonotonicNanos,
}

/// How a backend delivers frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Delivery {
    /// A frame arrives only when content changes. No frame on a static screen is normal.
    ChangeDriven,
    /// The runtime reads the surface on each poll.
    Polled,
}

/// Where a frame timestamp comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeSource {
    /// Reported by the capture backend.
    Capture,
    /// Taken when the runtime received the frame (less precise).
    Receive,
}

/// Whether the observed surface can be seen, and so produce frames. It tells a hidden
/// surface (paused, no frames) from a static one (no frames because nothing changed).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Visibility {
    Visible,
    /// Minimized, unmapped, hidden or off screen: capture is paused, not ended.
    Hidden,
    /// The backend cannot tell. Never reported as visible by default.
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelFormat {
    Rgba8,
    Bgra8,
}

impl PixelFormat {
    pub fn bytes_per_pixel(self) -> usize {
        4
    }
}

/// Differences between backends are declared here, never hidden.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Capabilities {
    pub delivery: Delivery,
    pub time_source: TimeSource,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Surface {
    pub id: SurfaceId,
    pub generation: Generation,
    pub width: u32,
    pub height: u32,
    pub format: PixelFormat,
    pub capabilities: Capabilities,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameMeta {
    pub id: FrameId,
    pub surface: SurfaceId,
    pub generation: Generation,
    pub captured_at: MonotonicNanos,
    pub time_source: TimeSource,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub meta: FrameMeta,
    pub width: u32,
    pub height: u32,
    pub format: PixelFormat,
    pub pixels: Vec<u8>,
}

impl Frame {
    /// Byte length implied by the dimensions and format, or `None` if it cannot fit
    /// in this target's address space.
    pub fn expected_len(&self) -> Option<usize> {
        (self.width as usize)
            .checked_mul(self.height as usize)?
            .checked_mul(self.format.bytes_per_pixel())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    Unsupported,
    PermissionDenied,
    StaleReference,
    ExpiredFrame,
    QuotaExceeded,
    Busy,
    /// The request itself is malformed, for example an empty or out-of-bounds region.
    InvalidArgument,
    /// Keyboard input for a window that is not in the foreground.
    NotFocused,
    /// Synthetic input could not be safely released; further input is prohibited.
    InputStateUnknown,
    /// Human-input monitoring failed; further input is prohibited in this session.
    InputMonitorUnavailable,
    /// The person took back control (moved the pointer or pressed a key), which ended
    /// the input lease.
    CancelledByPerson,
    /// The caller cancelled this operation; this is distinct from human take-back.
    Cancelled,
}

impl ErrorKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ErrorKind::Unsupported => "unsupported",
            ErrorKind::PermissionDenied => "permission_denied",
            ErrorKind::StaleReference => "stale_reference",
            ErrorKind::ExpiredFrame => "expired_frame",
            ErrorKind::QuotaExceeded => "quota_exceeded",
            ErrorKind::Busy => "busy",
            ErrorKind::InvalidArgument => "invalid_argument",
            ErrorKind::NotFocused => "not_focused",
            ErrorKind::InputStateUnknown => "input_state_unknown",
            ErrorKind::InputMonitorUnavailable => "input_monitor_unavailable",
            ErrorKind::CancelledByPerson => "cancelled_by_person",
            ErrorKind::Cancelled => "cancelled",
        }
    }
}

/// Typed error. A failure or unknown result is never reported as success.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpectrumError {
    kind: ErrorKind,
    detail: String,
}

impl SpectrumError {
    pub fn new(kind: ErrorKind, detail: impl Into<String>) -> Self {
        Self {
            kind,
            detail: detail.into(),
        }
    }

    pub fn kind(&self) -> ErrorKind {
        self.kind
    }

    pub fn detail(&self) -> &str {
        &self.detail
    }
}

impl fmt::Display for SpectrumError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.kind.as_str(), self.detail)
    }
}

impl Error for SpectrumError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_advance() {
        assert_eq!(Generation(1).next(), Generation(2));
        assert_eq!(FrameId(7).next(), FrameId(8));
    }

    #[test]
    fn error_display_uses_kind_name() {
        let e = SpectrumError::new(ErrorKind::StaleReference, "generation 1 < 2");
        assert_eq!(e.kind(), ErrorKind::StaleReference);
        assert_eq!(e.to_string(), "stale_reference: generation 1 < 2");
    }

    #[test]
    fn expected_len_matches_dimensions() {
        let f = Frame {
            meta: FrameMeta {
                id: FrameId(1),
                surface: SurfaceId(1),
                generation: Generation(1),
                captured_at: MonotonicNanos(0),
                time_source: TimeSource::Capture,
            },
            width: 3,
            height: 2,
            format: PixelFormat::Rgba8,
            pixels: vec![0; 24],
        };
        assert_eq!(f.expected_len(), Some(24));
    }

    #[test]
    fn expected_len_reports_dimensions_that_overflow_the_address_space() {
        let f = Frame {
            meta: FrameMeta {
                id: FrameId(1),
                surface: SurfaceId(1),
                generation: Generation(1),
                captured_at: MonotonicNanos(0),
                time_source: TimeSource::Capture,
            },
            width: u32::MAX,
            height: u32::MAX,
            format: PixelFormat::Rgba8,
            pixels: Vec::new(),
        };
        assert_eq!(f.expected_len(), None);
    }
}
