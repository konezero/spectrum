//! Capture trait and backends. Platform differences are declared as capabilities.
//! See `docs/phase1-design.md`.

pub mod application;
pub mod conformance;
pub mod displays;
pub mod input;
#[cfg(target_os = "linux")]
mod parent_death;
#[cfg(windows)]
pub mod popups;
#[cfg(any(windows, test))]
mod protected;
pub mod scale;
pub mod synthetic;
pub mod targets;
#[cfg(windows)]
pub mod wgc;
#[cfg(windows)]
mod windows_dpi;

/// Run a Windows screen-coordinate operation with a per-monitor-aware thread.
/// The caller's prior context is restored before returning, including on unwind.
#[cfg(windows)]
pub fn with_physical_screen_coordinates<T>(work: impl FnOnce() -> T) -> Result<T, &'static str> {
    let _dpi = windows_dpi::PhysicalDpi::enter()?;
    Ok(work())
}
#[cfg(target_os = "linux")]
pub mod x11;

use spectrum_contracts::{Frame, MonotonicNanos, SpectrumError, Surface, Visibility};

/// Capture-backend loss and retired-callback diagnostics since this source was created.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CaptureDrops {
    /// Frames dropped because count or byte pressure filled the backend queue.
    pub queue_overflow: u64,
    /// Older committed frames evicted to make room; `None` means the backend does not classify overflow.
    pub queue_overflow_evicted: Option<u64>,
    /// Incoming frames rejected when no committed frame remained to evict; `None` means unclassified.
    pub queue_overflow_rejected: Option<u64>,
    /// Frames dropped because their capture age or queue residency exceeded its limit.
    pub queue_expired: u64,
    /// Frames dropped before readback because a frame or staging descriptor exceeded policy.
    pub queue_oversize: u64,
    /// Frames cropped because the frame pool had not yet been resized with the window.
    pub cropped: u64,
    /// Frame-arrived callback invocations discarded after their capture pool was replaced.
    /// This counts callbacks, not frames, and excludes normal source shutdown.
    pub retired_callbacks: u64,
}

/// A source of frames for one surface. Dropping a source releases its capture
/// resources only; it must not close or terminate the observed window or display.
pub trait CaptureSource {
    fn surface(&self) -> &Surface;

    /// Backend-specific loss and lifecycle diagnostics, if supported; absence is unknown.
    fn capture_drops(&self) -> Option<CaptureDrops> {
        None
    }

    /// The current time in the same timebase as frame timestamps. It never goes
    /// backwards and is never earlier than the newest frame this source delivered.
    /// The runtime uses it to expire superseded history while no frames arrive, for
    /// example on a static screen; without it, aged-out frames would stay visible
    /// until the next frame.
    fn now(&self) -> MonotonicNanos;

    /// Non-blocking. `Ok(None)` means no new frame is available now; for a
    /// change-driven source that is normal on a static screen.
    fn poll_frame(&mut self) -> Result<Option<Frame>, SpectrumError>;

    /// Whether the surface can currently be seen, as far as the backend knows. A
    /// backend that cannot tell keeps the default, `Unknown`.
    fn visibility(&self) -> Visibility {
        Visibility::Unknown
    }
}
