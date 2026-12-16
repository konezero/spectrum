//! Windows Graphics Capture backend (Windows). One top-level window or one monitor
//! is captured with
//! `Delivery::ChangeDriven` and the capture time WGC reports (`TimeSource::Capture`).
//!
//! The design decisions below come from measurements on a Windows runner, see
//! `docs/probes/windows/ci-runner-build-26100.md`; which windows are accepted was also
//! measured on a Windows 11 PC, see `docs/probes/windows/windows11-build-26300.md`:
//! - Windows refuses some windows, and which ones differs between those two systems:
//!   the runner (Windows Server 2025, build 26100) refuses tool windows, windows that
//!   never take focus, the desktop, shell and taskbar; the PC (Windows 11, build 26300)
//!   captures all of these but the desktop. A refusal is reported as `unsupported`, and
//!   the backend adds no refusal of its own for any of them.
//! - A static window gives one immediate frame, then nothing until it changes.
//! - A minimized, hidden or off-screen window delivers nothing but stays open and
//!   resumes by itself: `poll_frame` returns `Ok(None)`, the session is not ended. It
//!   ends only when the window is gone (`stale_reference`).
//! - While minimized the capture item reports a tiny size. The surface size therefore
//!   comes from frame content sizes, never from the item after start.
//! - When the content outgrows the frame pool, frames are cropped. Such a frame is
//!   dropped, the pool is recreated at the new size, and the new size is a new
//!   generation.
//! - Timestamps are quantized to the display refresh period and can be ahead of the
//!   performance counter at arrival, so `now()` is never earlier than the newest frame.
//! - The cursor is not captured, so observing does not change what is observed. The
//!   capture border is left at its default (changing it may need consent).
//!
//! The default source reads frames back to the CPU as the window content: BGRA, alpha as
//! delivered (255 for the opaque windows tested; transparent windows are untested).
//! This uses a software or hardware Direct3D 11 device chosen at connect time.
//! The optional `wgc-texture` module offers a hardware-only GPU subscription for
//! a trusted fixed-size window. Its raw pixels never enter the CPU frame queue.

use std::collections::VecDeque;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use spectrum_contracts::{
    Capabilities, Delivery, ErrorKind, Frame, FrameId, FrameMeta, Generation, MonotonicNanos,
    PixelFormat, SpectrumError, Surface, SurfaceId, TimeSource, Visibility,
};
use windows::Foundation::{TimeSpan, TypedEventHandler};
use windows::Graphics::Capture::{
    Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{E_POINTER, HMODULE, HWND, POINT};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE, D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, HMONITOR, MONITOR_DEFAULTTONULL, MONITOR_DEFAULTTOPRIMARY, MONITORINFO,
    MonitorFromPoint, MonitorFromRect,
};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::UI::WindowsAndMessaging::{GetWindowRect, IsIconic, IsWindow, IsWindowVisible};
use windows::core::{Error, IInspectable, Interface};

use crate::CaptureSource;

#[cfg(any(test, feature = "test-support"))]
pub mod test_support;

#[cfg(feature = "wgc-texture")]
pub mod texture;

/// Bounds the WGC source's CPU readback queue. This does not include D3D frame-pool,
/// staging-texture, runtime history, lease, or process memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WgcQueueConfig {
    /// Maximum committed plus in-flight raw frames.
    pub max_frames: usize,
    /// Maximum bytes in committed plus reserved raw pixel buffers.
    pub max_bytes: usize,
    /// Maximum bytes in one raw frame and its checked staging-texture descriptor.
    pub max_frame_bytes: usize,
    /// Capture-age and queue-residency eligibility cutoff. Expiry is purged only on
    /// callbacks or polls; this does not guarantee reclamation at the cutoff without either.
    pub max_age: Duration,
}

/// The shortest interval between frames asked of WGC (`MinUpdateInterval`), in 100 ns
/// units: 16 ms. A panel refreshing faster than 60 Hz (240 Hz on the PC of the
/// 2026-12-09 display run) otherwise delivers a frame per refresh while content changes,
/// which outruns the 4-frame queue between two 20 ms pump ticks and is lost as overflow.
/// WGC composes the newest content into the next frame instead, so no captured frame is
/// discarded, but a change shown for less than about 16 ms can be missed. Just under one
/// 60 Hz refresh, so a 60 Hz panel is not slowed. A hypothesis, not a measured optimum.
const MIN_UPDATE_INTERVAL_100NS: i64 = 160_000;

impl Default for WgcQueueConfig {
    fn default() -> Self {
        Self {
            max_frames: 4,
            max_bytes: 128 * 1024 * 1024,
            max_frame_bytes: 128 * 1024 * 1024,
            max_age: Duration::from_secs(1),
        }
    }
}

impl WgcQueueConfig {
    fn validate(self) -> Result<Self, SpectrumError> {
        if self.max_frames == 0
            || self.max_bytes == 0
            || self.max_frame_bytes == 0
            || self.max_frame_bytes > self.max_bytes
            || self.max_age.is_zero()
        {
            return Err(SpectrumError::new(
                ErrorKind::InvalidArgument,
                "WGC queue limits must be nonzero and the per-frame byte limit must not exceed the queue byte limit",
            ));
        }
        Ok(self)
    }

    fn max_age_ns(self) -> u64 {
        self.max_age.as_nanos().min(u128::from(u64::MAX)) as u64
    }
}

const BUFFERS: i32 = 2;
const E_INVALIDARG_CODE: u32 = 0x8007_0057;
const E_ACCESSDENIED_CODE: u32 = 0x8007_0005;

fn unsupported(message: impl Into<String>) -> SpectrumError {
    SpectrumError::new(ErrorKind::Unsupported, message)
}

fn win_error(what: &str, e: &Error) -> SpectrumError {
    unsupported(format!("{what}: 0x{:08X} {e}", e.code().0 as u32))
}

fn oversize_error(required_bytes: u128, max_bytes: usize) -> SpectrumError {
    SpectrumError::new(
        ErrorKind::QuotaExceeded,
        format!(
            "largest checked raw-frame or staging-texture descriptor size is {required_bytes} bytes; WGC per-item limit is {max_bytes} bytes"
        ),
    )
}

/// Maps a failure to create a capture item to the error kinds of the contract.
fn item_error(e: &Error) -> SpectrumError {
    match e.code().0 as u32 {
        E_INVALIDARG_CODE => unsupported(
            "Windows refuses to capture this window (which windows it accepts differs \
             between Windows systems)",
        ),
        E_ACCESSDENIED_CODE => SpectrumError::new(
            ErrorKind::PermissionDenied,
            "Windows denied access to capture this window",
        ),
        _ => win_error("cannot create a capture item for the window", e),
    }
}

// ------------------------------------------------------------------ clock

fn qpc_frequency() -> i64 {
    static FREQ: std::sync::OnceLock<i64> = std::sync::OnceLock::new();
    *FREQ.get_or_init(|| {
        let mut f = 0i64;
        // SAFETY: valid out-pointer; the call cannot fail on supported Windows versions.
        unsafe {
            let _ = QueryPerformanceFrequency(&mut f);
        }
        f.max(1)
    })
}

/// The performance counter in nanoseconds: the timebase of WGC's `SystemRelativeTime`.
fn qpc_nanos() -> u64 {
    let mut t = 0i64;
    // SAFETY: valid out-pointer; the call cannot fail on supported Windows versions.
    unsafe {
        let _ = QueryPerformanceCounter(&mut t);
    }
    (i128::from(t.max(0)) * 1_000_000_000 / i128::from(qpc_frequency())) as u64
}

// ------------------------------------------------------------------ shared state

struct RawFrame {
    captured_at: u64,
    capture_sequence: u64,
    queued_at: u64,
    width: u32,
    height: u32,
    pixels: Vec<u8>,
}

/// Capture time plus callback-observation order for frames with equal timestamps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct CaptureStamp {
    captured_at: u64,
    sequence: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ResizeRequest {
    width: i32,
    height: i32,
    stamp: CaptureStamp,
}

#[derive(Default)]
struct Queue {
    /// Increased before every pool replacement so callbacks from a retired pool can be fenced.
    stream_epoch: u64,
    /// Monotonic callback sequence used to order frames with equal capture timestamps.
    capture_sequence: u64,
    /// Sequence associated with the largest capture timestamp observed so far.
    newest_sequence: u64,
    frames: VecDeque<RawFrame>,
    queued_bytes: usize,
    reserved_bytes: usize,
    reserved_frames: usize,
    dropped_overflow: u64,
    dropped_overflow_evicted: u64,
    dropped_overflow_rejected: u64,
    dropped_expired: u64,
    dropped_oversize: u64,
    dropped_cropped: u64,
    /// Stale frame-arrived callback invocations discarded after a pool replacement.
    retired_callbacks: u64,
    /// Content size the frame pool has to be recreated at.
    resize_to: Option<ResizeRequest>,
    /// A failure on the capture thread; reported by the next poll.
    fault: Option<CaptureFault>,
    /// The newest capture time rejected for exceeding the configured frame limit.
    /// Older in-flight callbacks must not clear that fault after a later callback reports it.
    oversize_barrier: Option<(u64, u64)>,
    /// Newest successfully read-back frame; stale callbacks must not replace newer pixels.
    accepted_newest: Option<u64>,
    accepted_sequence: Option<u64>,
}

struct PendingCapture {
    resize: Option<ResizeRequest>,
    raw: Option<RawFrame>,
    fault: Option<CaptureFault>,
}

impl Queue {
    fn clear_frames(&mut self) {
        self.frames.clear();
        self.queued_bytes = 0;
    }

    fn latch_oversize(
        &mut self,
        captured_at: u64,
        capture_sequence: u64,
        required_bytes: u128,
        max_bytes: usize,
        dimensions: (u32, u32),
    ) {
        self.dropped_oversize = self.dropped_oversize.saturating_add(1);
        let barrier = (captured_at, capture_sequence);
        self.oversize_barrier = Some(
            self.oversize_barrier
                .map_or(barrier, |previous| previous.max(barrier)),
        );
        if matches!(self.fault, Some(CaptureFault::SelectedDisplayChanged)) {
            return;
        }
        let should_replace = match self.fault.as_ref() {
            Some(CaptureFault::Oversize {
                captured_at: previous,
                capture_sequence: previous_sequence,
                ..
            }) => barrier >= (*previous, *previous_sequence),
            _ => true,
        };
        if should_replace {
            self.fault = Some(CaptureFault::Oversize {
                required_bytes,
                max_bytes,
                captured_at,
                capture_sequence,
                width: dimensions.0,
                height: dimensions.1,
            });
        }
    }

    fn evict_oldest_for_capacity(&mut self) -> bool {
        let Some(frame) = self.frames.pop_front() else {
            return false;
        };
        self.queued_bytes = self.queued_bytes.saturating_sub(frame.pixels.len());
        self.dropped_overflow = self.dropped_overflow.saturating_add(1);
        self.dropped_overflow_evicted = self.dropped_overflow_evicted.saturating_add(1);
        true
    }

    fn expire_frames(&mut self, now: u64, max_age_ns: u64) {
        let before = self.frames.len();
        let oversize_barrier = self.oversize_barrier;
        self.frames.retain(|frame| {
            now.saturating_sub(frame.captured_at) < max_age_ns
                && now.saturating_sub(frame.queued_at) < max_age_ns
                && oversize_barrier
                    .is_none_or(|barrier| (frame.captured_at, frame.capture_sequence) > barrier)
        });
        let expired = before.saturating_sub(self.frames.len());
        if expired != 0 {
            self.queued_bytes = self.frames.iter().map(|frame| frame.pixels.len()).sum();
            self.dropped_expired = self.dropped_expired.saturating_add(expired as u64);
        }
    }

    fn insert_frame(&mut self, frame: RawFrame) {
        let bytes = frame.pixels.len();
        let position = self
            .frames
            .iter()
            .position(|queued| queued.captured_at > frame.captured_at)
            .unwrap_or(self.frames.len());
        self.frames.insert(position, frame);
        self.queued_bytes = self.queued_bytes.saturating_add(bytes);
    }

    fn take_pending(&mut self, now: u64, config: WgcQueueConfig) -> PendingCapture {
        self.expire_frames(now, config.max_age_ns());
        if matches!(
            self.fault.as_ref(),
            Some(CaptureFault::SelectedDisplayChanged)
        ) {
            self.clear_frames();
            self.resize_to = None;
            return PendingCapture {
                resize: None,
                raw: None,
                fault: self.fault.take(),
            };
        }
        if matches!(self.fault.as_ref(), Some(CaptureFault::Restart(_))) {
            self.clear_frames();
            self.resize_to = None;
            return PendingCapture {
                resize: None,
                raw: None,
                fault: self.fault.clone(),
            };
        }
        if matches!(self.fault.as_ref(), Some(CaptureFault::Oversize { .. })) {
            return PendingCapture {
                // A newer under-limit crop can restore a pool left too small by the
                // latched oversize frame. Restart the pool while preserving the fault.
                resize: self.resize_to.take(),
                raw: None,
                fault: self.fault.clone(),
            };
        }
        if let (Some(resize), Some(frame)) = (self.resize_to, self.frames.front())
            && (frame.captured_at, frame.capture_sequence)
                < (resize.stamp.captured_at, resize.stamp.sequence)
        {
            let raw = self.frames.pop_front();
            if let Some(frame) = &raw {
                self.queued_bytes = self.queued_bytes.saturating_sub(frame.pixels.len());
            }
            return PendingCapture {
                resize: None,
                raw,
                fault: None,
            };
        }
        let resize = self.resize_to.take();
        let raw = self.frames.pop_front();
        if let Some(frame) = &raw {
            self.queued_bytes = self.queued_bytes.saturating_sub(frame.pixels.len());
        }
        let fault = if raw.is_none() {
            self.fault.take()
        } else {
            None
        };
        PendingCapture { resize, raw, fault }
    }
}

#[derive(Clone)]
enum CaptureFault {
    /// A selected display produced content outside the geometry the caller authorized.
    SelectedDisplayChanged,
    /// A pool restart failed after its previous stream was closed; the source cannot recover.
    Restart(SpectrumError),
    Read(String),
    Oversize {
        required_bytes: u128,
        max_bytes: usize,
        captured_at: u64,
        capture_sequence: u64,
        width: u32,
        height: u32,
    },
}

struct Shared {
    #[cfg(feature = "wgc-texture")]
    texture: Option<texture::Output>,
    #[cfg(feature = "wgc-texture")]
    maps: AtomicU64,
    queue: Mutex<Queue>,
    config: WgcQueueConfig,
    /// The item reported that it closed.
    closed: AtomicBool,
    /// Capture time of the newest frame received, in nanoseconds.
    newest: AtomicU64,
}

impl Shared {
    fn queue(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Provides the queue only while this callback still belongs to the active stream.
    /// A stale callback increments the separate callback diagnostic once per invocation;
    /// source shutdown callbacks are ignored because they are normal lifecycle cleanup.
    fn callback_queue(&self, epoch: u64, discarded: &mut bool) -> Option<MutexGuard<'_, Queue>> {
        let mut queue = self.queue();
        if self.closed.load(Ordering::SeqCst) {
            return None;
        }
        if queue.stream_epoch != epoch {
            if !*discarded {
                queue.retired_callbacks = queue.retired_callbacks.saturating_add(1);
                *discarded = true;
            }
            return None;
        }
        Some(queue)
    }

    fn current_epoch(&self) -> u64 {
        self.queue().stream_epoch
    }

    fn note_capture_time(
        &self,
        epoch: u64,
        discarded: &mut bool,
        captured_at: u64,
    ) -> Option<CaptureStamp> {
        let mut queue = self.callback_queue(epoch, discarded)?;
        queue.capture_sequence = queue.capture_sequence.saturating_add(1);
        let sequence = queue.capture_sequence;
        let newest = self.newest.load(Ordering::SeqCst);
        if captured_at >= newest {
            self.newest.fetch_max(captured_at, Ordering::SeqCst);
            queue.newest_sequence = sequence;
        }
        Some(CaptureStamp {
            captured_at,
            sequence,
        })
    }

    /// Fences callbacks atomically. Frames committed before this transition remain in
    /// the queue and are consumed in FIFO order; only later stale callback commits drop.
    fn advance_epoch(&self) -> Result<u64, SpectrumError> {
        let mut queue = self.queue();
        queue.stream_epoch = queue
            .stream_epoch
            .checked_add(1)
            .ok_or_else(|| SpectrumError::new(ErrorKind::Busy, "capture stream epoch exhausted"))?;
        Ok(queue.stream_epoch)
    }

    /// Invalidates the current stream before its native resources are closed.
    fn close_source(&self) {
        let mut queue = self.queue();
        if !self.closed.swap(true, Ordering::SeqCst) {
            queue.stream_epoch = queue.stream_epoch.saturating_add(1);
            queue.clear_frames();
        }
    }

    fn reserve_frame(
        self: &Arc<Self>,
        epoch: u64,
        stamp: CaptureStamp,
        raw_bytes: u128,
        staging_bytes: u128,
        dimensions: (u32, u32),
        discarded: &mut bool,
    ) -> Result<FrameReservation, ReserveError> {
        let Some(mut queue) = self.callback_queue(epoch, discarded) else {
            return Err(ReserveError::Retired);
        };
        let now = qpc_nanos();
        queue.expire_frames(now, self.config.max_age_ns());
        let oversized = raw_bytes > self.config.max_frame_bytes as u128
            || staging_bytes > self.config.max_frame_bytes as u128;
        let is_stale = now.saturating_sub(stamp.captured_at) >= self.config.max_age_ns()
            || stamp.captured_at < self.newest.load(Ordering::SeqCst)
            || (stamp.captured_at == self.newest.load(Ordering::SeqCst)
                && stamp.sequence < queue.newest_sequence)
            || queue
                .accepted_newest
                .zip(queue.accepted_sequence)
                .is_some_and(|(accepted, accepted_sequence)| {
                    stamp.captured_at < accepted
                        || (stamp.captured_at == accepted && stamp.sequence < accepted_sequence)
                })
            || queue
                .oversize_barrier
                .is_some_and(|barrier| (stamp.captured_at, stamp.sequence) <= barrier);
        if is_stale {
            if oversized {
                queue.dropped_oversize = queue.dropped_oversize.saturating_add(1);
            }
            queue.dropped_expired = queue.dropped_expired.saturating_add(1);
            return Err(ReserveError::Expired);
        }
        if oversized {
            let required_bytes = raw_bytes.max(staging_bytes);
            if raw_bytes <= self.config.max_frame_bytes as u128
                && dimensions.0 > 0
                && dimensions.1 > 0
            {
                // The content itself fits, but the old pool texture is too large.
                // Recreate the pool at this current content size so subsequent
                // callbacks can clear the latched fault.
                queue.resize_to = Some(ResizeRequest {
                    width: dimensions.0 as i32,
                    height: dimensions.1 as i32,
                    stamp,
                });
            }
            queue.latch_oversize(
                stamp.captured_at,
                stamp.sequence,
                required_bytes,
                self.config.max_frame_bytes,
                dimensions,
            );
            self.newest.fetch_max(stamp.captured_at, Ordering::SeqCst);
            return Err(ReserveError::Oversize);
        }
        let raw_bytes = raw_bytes as usize;

        loop {
            let frames_with_reservations = queue.frames.len().saturating_add(queue.reserved_frames);
            let bytes_with_reservation = queue
                .queued_bytes
                .checked_add(queue.reserved_bytes)
                .and_then(|bytes| bytes.checked_add(raw_bytes));
            if frames_with_reservations < self.config.max_frames
                && bytes_with_reservation.is_some_and(|bytes| bytes <= self.config.max_bytes)
            {
                break;
            }
            if !queue.evict_oldest_for_capacity() {
                queue.dropped_overflow = queue.dropped_overflow.saturating_add(1);
                queue.dropped_overflow_rejected = queue.dropped_overflow_rejected.saturating_add(1);
                return Err(ReserveError::Capacity);
            }
        }
        queue.reserved_bytes += raw_bytes;
        queue.reserved_frames += 1;
        Ok(FrameReservation {
            shared: Arc::clone(self),
            epoch,
            bytes: raw_bytes,
            capture_sequence: stamp.sequence,
            active: true,
        })
    }

    /// Enforces selected-monitor geometry before a callback copies pixels. A mismatch
    /// invalidates queued frames too, but only if the callback still belongs to this stream.
    fn accept_content_size(
        &self,
        epoch: u64,
        discarded: &mut bool,
        expected: Option<(u32, u32)>,
        content: SizeInt32,
    ) -> bool {
        let Some(mut queue) = self.callback_queue(epoch, discarded) else {
            return false;
        };
        let Some((width, height)) = expected else {
            return true;
        };
        if matches!(
            queue.fault.as_ref(),
            Some(CaptureFault::SelectedDisplayChanged)
        ) {
            return false;
        }
        if selected_display_size_matches(Some((width, height)), content) {
            return true;
        }
        queue.clear_frames();
        queue.resize_to = None;
        queue.fault = Some(CaptureFault::SelectedDisplayChanged);
        false
    }

    fn commit_read(
        &self,
        epoch: u64,
        discarded: &mut bool,
        stamp: CaptureStamp,
        content: SizeInt32,
        read: Read,
    ) {
        match read {
            Read::Frame {
                pixels,
                reservation,
            } => reservation.commit(
                stamp.captured_at,
                content.Width.max(0) as u32,
                content.Height.max(0) as u32,
                pixels,
                discarded,
            ),
            Read::QueueDropped => {}
            Read::Cropped => {
                let Some(mut queue) = self.callback_queue(epoch, discarded) else {
                    return;
                };
                let now = qpc_nanos();
                if now.saturating_sub(stamp.captured_at) >= self.config.max_age_ns()
                    || stamp.captured_at < self.newest.load(Ordering::SeqCst)
                    || (stamp.captured_at == self.newest.load(Ordering::SeqCst)
                        && stamp.sequence < queue.newest_sequence)
                    || queue
                        .accepted_newest
                        .zip(queue.accepted_sequence)
                        .is_some_and(|(accepted, accepted_sequence)| {
                            stamp.captured_at < accepted
                                || (stamp.captured_at == accepted
                                    && stamp.sequence < accepted_sequence)
                        })
                    || queue
                        .oversize_barrier
                        .is_some_and(|barrier| (stamp.captured_at, stamp.sequence) <= barrier)
                {
                    queue.dropped_expired = queue.dropped_expired.saturating_add(1);
                    return;
                }
                self.newest.fetch_max(stamp.captured_at, Ordering::SeqCst);
                queue.dropped_cropped = queue.dropped_cropped.saturating_add(1);
                let width = content.Width.max(0) as u32;
                let height = content.Height.max(0) as u32;
                let required_bytes = bgra_bytes(width, height);
                if required_bytes > self.config.max_frame_bytes as u128 {
                    queue.latch_oversize(
                        stamp.captured_at,
                        stamp.sequence,
                        required_bytes,
                        self.config.max_frame_bytes,
                        (width, height),
                    );
                    return;
                }
                queue.resize_to = Some(ResizeRequest {
                    width: content.Width,
                    height: content.Height,
                    stamp,
                });
            }
            Read::SelectedDisplayChanged => {
                let Some(mut queue) = self.callback_queue(epoch, discarded) else {
                    return;
                };
                queue.clear_frames();
                queue.resize_to = None;
                queue.fault = Some(CaptureFault::SelectedDisplayChanged);
            }
        }
    }

    fn record_read_fault(&self, epoch: u64, discarded: &mut bool, error: &windows::core::Error) {
        let Some(mut queue) = self.callback_queue(epoch, discarded) else {
            return;
        };
        if !matches!(
            queue.fault.as_ref(),
            Some(CaptureFault::SelectedDisplayChanged | CaptureFault::Oversize { .. })
        ) {
            queue.fault = Some(CaptureFault::Read(format!(
                "reading a frame failed: 0x{:08X} {error}",
                error.code().0 as u32
            )));
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum ReserveError {
    Retired,
    Expired,
    Capacity,
    Oversize,
}

struct FrameReservation {
    shared: Arc<Shared>,
    epoch: u64,
    bytes: usize,
    capture_sequence: u64,
    active: bool,
}

impl FrameReservation {
    fn release_from(&mut self, queue: &mut Queue) {
        if self.active {
            queue.reserved_bytes = queue.reserved_bytes.saturating_sub(self.bytes);
            queue.reserved_frames = queue.reserved_frames.saturating_sub(1);
            self.active = false;
        }
    }

    fn commit(
        mut self,
        captured_at: u64,
        width: u32,
        height: u32,
        pixels: Vec<u8>,
        discarded: &mut bool,
    ) {
        let shared = Arc::clone(&self.shared);
        let mut queue = shared.queue();
        if shared.closed.load(Ordering::SeqCst) {
            self.release_from(&mut queue);
            return;
        }
        if queue.stream_epoch != self.epoch {
            if !*discarded {
                queue.retired_callbacks = queue.retired_callbacks.saturating_add(1);
                *discarded = true;
            }
            self.release_from(&mut queue);
            return;
        }
        self.release_from(&mut queue);
        let now = qpc_nanos();
        queue.expire_frames(now, shared.config.max_age_ns());
        if now.saturating_sub(captured_at) >= shared.config.max_age_ns()
            || captured_at < shared.newest.load(Ordering::SeqCst)
            || (captured_at == shared.newest.load(Ordering::SeqCst)
                && self.capture_sequence < queue.newest_sequence)
            || queue
                .accepted_newest
                .zip(queue.accepted_sequence)
                .is_some_and(|(accepted, accepted_sequence)| {
                    captured_at < accepted
                        || (captured_at == accepted && self.capture_sequence < accepted_sequence)
                })
            || queue
                .oversize_barrier
                .is_some_and(|barrier| (captured_at, self.capture_sequence) <= barrier)
            || matches!(
                queue.fault.as_ref(),
                Some(CaptureFault::SelectedDisplayChanged)
            )
        {
            queue.dropped_expired = queue.dropped_expired.saturating_add(1);
            return;
        }
        if let Some(CaptureFault::Oversize {
            captured_at: barrier,
            capture_sequence: barrier_sequence,
            ..
        }) = queue.fault.as_ref()
            && (captured_at, self.capture_sequence) > (*barrier, *barrier_sequence)
        {
            queue.fault = None;
        }
        if pixels.len() != self.bytes {
            queue.latch_oversize(
                captured_at,
                self.capture_sequence,
                pixels.len() as u128,
                shared.config.max_frame_bytes,
                (width, height),
            );
            return;
        }
        shared.newest.fetch_max(captured_at, Ordering::SeqCst);
        queue.accepted_newest = Some(captured_at);
        queue.accepted_sequence = Some(self.capture_sequence);
        queue.insert_frame(RawFrame {
            captured_at,
            capture_sequence: self.capture_sequence,
            queued_at: now,
            width,
            height,
            pixels,
        });
    }
}

impl Drop for FrameReservation {
    fn drop(&mut self) {
        if self.active {
            let shared = Arc::clone(&self.shared);
            let mut queue = shared.queue();
            self.release_from(&mut queue);
        }
    }
}

// ------------------------------------------------------------------ device

/// The Direct3D 11 device and its immediate context. Both are thread-safe (the context
/// is multithread-protected), which keeps the source `Send`. The WinRT wrapper the frame
/// pool needs is made on demand instead of stored, because the binding does not mark
/// that interface as sendable.
struct Gpu {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
}

impl Gpu {
    fn winrt(&self) -> windows::core::Result<IDirect3DDevice> {
        let dxgi: IDXGIDevice = self.device.cast()?;
        // SAFETY: wraps a valid DXGI device; the result is checked.
        let inspectable: IInspectable = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi)? };
        inspectable.cast()
    }
}

fn create_gpu_with(driver: D3D_DRIVER_TYPE) -> windows::core::Result<Gpu> {
    // SAFETY: D3D11CreateDevice with valid out-pointers; the results are checked.
    unsafe {
        let mut device = None;
        let mut context = None;
        let mut level = D3D_FEATURE_LEVEL::default();
        D3D11CreateDevice(
            None,
            driver,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            Some(&mut level),
            Some(&mut context),
        )?;
        let device: ID3D11Device = device.ok_or_else(|| Error::from(E_POINTER))?;
        let context: ID3D11DeviceContext = context.ok_or_else(|| Error::from(E_POINTER))?;
        // Frames arrive on thread-pool threads; the immediate context must be protected.
        let multithread: ID3D11Multithread = context.cast()?;
        let _ = multithread.SetMultithreadProtected(true);
        let gpu = Gpu { device, context };
        // Fail here, not at the first frame pool, if the WinRT wrapper cannot be made.
        gpu.winrt()?;
        Ok(gpu)
    }
}

/// A hardware device, or the software one where there is no GPU (virtual machines).
fn create_gpu() -> windows::core::Result<Gpu> {
    create_gpu_with(D3D_DRIVER_TYPE_HARDWARE).or_else(|_| create_gpu_with(D3D_DRIVER_TYPE_WARP))
}

struct Staging {
    texture: ID3D11Texture2D,
    width: u32,
    height: u32,
}

struct ReadbackContext<'a> {
    shared: &'a Arc<Shared>,
    stream_epoch: u64,
    stamp: CaptureStamp,
    discarded: &'a mut bool,
    device: &'a ID3D11Device,
    context: &'a ID3D11DeviceContext,
    staging: &'a mut Option<Staging>,
}

fn bgra_bytes(width: u32, height: u32) -> u128 {
    u128::from(width) * u128::from(height) * 4
}

enum Read {
    Frame {
        pixels: Vec<u8>,
        reservation: FrameReservation,
    },
    /// A bounded queue rejected or expired this callback's frame.
    QueueDropped,
    /// The content is larger than the texture: the pool must be recreated.
    Cropped,
    /// A selected display's texture exceeds its authorized physical geometry.
    SelectedDisplayChanged,
}

/// Copies the content region of a frame texture to the CPU.
fn read_content(
    readback: &mut ReadbackContext<'_>,
    texture: &ID3D11Texture2D,
    content: (u32, u32),
    expected_content_size: Option<(u32, u32)>,
) -> windows::core::Result<Read> {
    // SAFETY: the texture is the frame's own; the mapped memory is only read while it is
    // mapped, and only rows and columns inside the texture, at the pitch the driver gave.
    unsafe {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        texture.GetDesc(&mut desc);
        if desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM {
            return Err(Error::new(
                windows::Win32::Foundation::E_FAIL,
                format!("unexpected pixel format {}", desc.Format.0),
            ));
        }
        if staging_exceeds_expected_size(expected_content_size, (desc.Width, desc.Height)) {
            return Ok(Read::SelectedDisplayChanged);
        }
        let (cw, ch) = content;
        if cw > desc.Width || ch > desc.Height {
            return Ok(Read::Cropped);
        }

        let raw_bytes = bgra_bytes(cw, ch);
        let staging_bytes = bgra_bytes(desc.Width, desc.Height);
        let reservation = match readback.shared.reserve_frame(
            readback.stream_epoch,
            readback.stamp,
            raw_bytes,
            staging_bytes,
            (cw, ch),
            readback.discarded,
        ) {
            Ok(reservation) => reservation,
            Err(_) => return Ok(Read::QueueDropped),
        };

        let reuse = readback
            .staging
            .as_ref()
            .is_some_and(|s| s.width == desc.Width && s.height == desc.Height);
        if !reuse {
            let mut d = desc;
            d.Usage = D3D11_USAGE_STAGING;
            d.BindFlags = 0;
            d.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
            d.MiscFlags = 0;
            let mut created = None;
            readback
                .device
                .CreateTexture2D(&d, None, Some(&mut created))?;
            *readback.staging = Some(Staging {
                texture: created.ok_or_else(|| Error::from(E_POINTER))?,
                width: desc.Width,
                height: desc.Height,
            });
        }
        let stage = readback.staging.as_ref().expect("staging was just created");

        readback.context.CopyResource(&stage.texture, texture);
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        readback
            .context
            .Map(&stage.texture, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
        #[cfg(feature = "wgc-texture")]
        readback.shared.maps.fetch_add(1, Ordering::Relaxed);
        let row = (cw as usize) * 4;
        let mut pixels = Vec::with_capacity(reservation.bytes);
        for y in 0..ch as usize {
            let src = std::slice::from_raw_parts(
                (mapped.pData as *const u8).add(y * mapped.RowPitch as usize),
                row,
            );
            pixels.extend_from_slice(src);
        }
        readback.context.Unmap(&stage.texture, 0);
        Ok(Read::Frame {
            pixels,
            reservation,
        })
    }
}

/// A frame pool with its capture session and frame subscription.
struct Stream {
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    frame_token: i64,
}

impl Stream {
    fn close(&self) {
        let _ = self.session.Close();
        let _ = self.pool.RemoveFrameArrived(self.frame_token);
        let _ = self.pool.Close();
    }
}

/// Starts capturing `item` into a new frame pool of `size`. A new session on a static
/// window delivers one frame at once (measured), which is what makes a restart after a
/// resize deliver the window's current content.
fn begin(
    gpu: &Gpu,
    item: &GraphicsCaptureItem,
    size: SizeInt32,
    shared: &Arc<Shared>,
    expected_content_size: Option<(u32, u32)>,
    stream_epoch: u64,
) -> Result<Stream, SpectrumError> {
    let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
        &gpu.winrt()
            .map_err(|e| win_error("cannot wrap the Direct3D device", &e))?,
        DirectXPixelFormat::B8G8R8A8UIntNormalized,
        BUFFERS,
        size,
    )
    .map_err(|e| win_error("cannot create the frame pool", &e))?;

    let sink = Arc::clone(shared);
    let (device, context) = (gpu.device.clone(), gpu.context.clone());
    let staging: Mutex<Option<Staging>> = Mutex::new(None);
    let on_frame =
        TypedEventHandler::<Direct3D11CaptureFramePool, IInspectable>::new(move |pool, _| {
            let mut discarded = false;
            if sink.callback_queue(stream_epoch, &mut discarded).is_none() {
                return Ok(());
            }
            let Some(pool) = pool.as_ref() else {
                let _ = sink.callback_queue(stream_epoch, &mut discarded);
                return Ok(());
            };
            loop {
                let Ok(frame) = pool.TryGetNextFrame() else {
                    break;
                };
                // Do not inspect or allocate for a frame popped after its pool was retired.
                if sink.callback_queue(stream_epoch, &mut discarded).is_none() {
                    break;
                }
                let result = (|| -> windows::core::Result<()> {
                    let content = frame.ContentSize()?;
                    // Selected display geometry is an authorization boundary. Check it
                    // before reading the surface or allocating its staging/pixel buffers.
                    if !sink.accept_content_size(
                        stream_epoch,
                        &mut discarded,
                        expected_content_size,
                        content,
                    ) {
                        return Ok(());
                    }
                    let captured_at =
                        u64::try_from(frame.SystemRelativeTime()?.Duration).unwrap_or(0) * 100;
                    let Some(stamp) =
                        sink.note_capture_time(stream_epoch, &mut discarded, captured_at)
                    else {
                        return Ok(());
                    };
                    let access: IDirect3DDxgiInterfaceAccess = frame.Surface()?.cast()?;
                    // SAFETY: the interface was just obtained from the frame's surface.
                    let texture: ID3D11Texture2D = unsafe { access.GetInterface()? };
                    #[cfg(feature = "wgc-texture")]
                    if let Some(output) = &sink.texture {
                        output.deliver(
                            &sink,
                            stream_epoch,
                            stamp,
                            content,
                            texture::WindowTexture {
                                device: &device,
                                context: &context,
                                source: &texture,
                                meta: output.metadata(stamp),
                            },
                        );
                        return Ok(());
                    }
                    let read = {
                        let mut staging = staging.lock().unwrap_or_else(|e| e.into_inner());
                        let mut readback = ReadbackContext {
                            shared: &sink,
                            stream_epoch,
                            stamp,
                            discarded: &mut discarded,
                            device: &device,
                            context: &context,
                            staging: &mut staging,
                        };
                        read_content(
                            &mut readback,
                            &texture,
                            (content.Width.max(0) as u32, content.Height.max(0) as u32),
                            expected_content_size,
                        )?
                    };
                    sink.commit_read(stream_epoch, &mut discarded, stamp, content, read);
                    Ok(())
                })();
                if let Err(error) = result {
                    #[cfg(feature = "wgc-texture")]
                    if let Some(output) = &sink.texture {
                        output.fail(win_error("cannot acquire a WGC texture", &error));
                        break;
                    }
                    sink.record_read_fault(stream_epoch, &mut discarded, &error);
                }
                if discarded {
                    break;
                }
            }
            // The stream can be retired after the final TryGetNextFrame check, including
            // when that call found no frame. Count a stale callback event exactly once.
            let _ = sink.callback_queue(stream_epoch, &mut discarded);
            Ok(())
        });
    let frame_token = pool
        .FrameArrived(&on_frame)
        .map_err(|e| win_error("cannot subscribe to frames", &e))?;
    let session = pool
        .CreateCaptureSession(item)
        .map_err(|e| win_error("cannot create the capture session", &e))?;
    // Observing must not change what is observed: no cursor in the frames. A failure
    // (old builds) leaves the default and is not fatal.
    let _ = session.SetIsCursorCaptureEnabled(false);
    // Windows 11 24H2 and later; on earlier builds the call fails, the panel's own rate
    // applies, and a queue overflow is still counted and reported as loss.
    let _ = session.SetMinUpdateInterval(TimeSpan {
        Duration: MIN_UPDATE_INTERVAL_100NS,
    });
    session
        .StartCapture()
        .map_err(|e| win_error("cannot start capture", &e))?;
    Ok(Stream {
        pool,
        session,
        frame_token,
    })
}

// ------------------------------------------------------------------ source

/// Captures one top-level window by its `HWND`.
/// What is captured.
#[derive(Clone, Copy)]
enum Target {
    Window(isize),
    /// A whole monitor; it ends only when the monitor goes away.
    Monitor,
    SelectedMonitor(isize, crate::displays::Display),
}

fn expected_content_size(target: Target) -> Option<(u32, u32)> {
    match target {
        Target::SelectedMonitor(_, display) => Some((display.bounds.width, display.bounds.height)),
        Target::Window(_) | Target::Monitor => None,
    }
}

fn selected_display_size_matches(expected: Option<(u32, u32)>, observed: SizeInt32) -> bool {
    expected.is_none_or(|(width, height)| {
        i64::from(observed.Width) == i64::from(width)
            && i64::from(observed.Height) == i64::from(height)
    })
}

fn staging_exceeds_expected_size(expected: Option<(u32, u32)>, staging: (u32, u32)) -> bool {
    expected.is_some_and(|(width, height)| staging.0 > width || staging.1 > height)
}

fn checked_monitor(display: crate::displays::Display) -> Result<HMONITOR, SpectrumError> {
    let _dpi = crate::windows_dpi::PhysicalDpi::enter()
        .map_err(|e| SpectrumError::new(ErrorKind::Busy, e))?;
    let point = POINT {
        x: display.bounds.x,
        y: display.bounds.y,
    };
    // SAFETY: a point query does not mutate system state.
    let monitor = unsafe { MonitorFromPoint(point, MONITOR_DEFAULTTONULL) };
    if monitor.is_invalid() {
        return Err(SpectrumError::new(
            ErrorKind::StaleReference,
            "the selected display is unavailable",
        ));
    }
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: info is a valid output structure with its size initialized.
    if !unsafe { GetMonitorInfoW(monitor, &raw mut info) }.as_bool() {
        return Err(SpectrumError::new(
            ErrorKind::Busy,
            "the selected display could not be checked",
        ));
    }
    let rect = info.rcMonitor;
    if rect.left != display.bounds.x
        || rect.top != display.bounds.y
        || i64::from(rect.right) - i64::from(rect.left) != i64::from(display.bounds.width)
        || i64::from(rect.bottom) - i64::from(rect.top) != i64::from(display.bounds.height)
        || (info.dwFlags & 1 != 0) != display.primary
    {
        return Err(SpectrumError::new(
            ErrorKind::StaleReference,
            "the selected display configuration changed",
        ));
    }
    Ok(monitor)
}

pub struct WgcSource {
    target: Target,
    selected_retired: bool,
    surface: Surface,
    next_id: FrameId,
    shared: Arc<Shared>,
    stream: Stream,
    stream_open: bool,
    item: GraphicsCaptureItem,
    closed_token: i64,
    gpu: Gpu,
}

impl WgcSource {
    /// Captures a freshly discovered display; callers must authorize that display.
    /// Its physical geometry is checked on every poll. This does not establish a
    /// persistent hardware identity when a monitor is replaced at the same geometry.
    pub fn connect_display(display: crate::displays::Display) -> Result<Self, SpectrumError> {
        Self::connect_display_with_config(display, WgcQueueConfig::default())
    }

    /// Captures a freshly discovered display under the caller's explicit readback policy.
    pub fn connect_display_with_config(
        display: crate::displays::Display,
        config: WgcQueueConfig,
    ) -> Result<Self, SpectrumError> {
        let config = config.validate()?;
        if !GraphicsCaptureSession::IsSupported().unwrap_or(false) {
            return Err(unsupported(
                "Windows Graphics Capture is not supported on this system",
            ));
        }
        let monitor = checked_monitor(display)?;
        let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
            .map_err(|e| win_error("cannot reach the capture interop factory", &e))?;
        // SAFETY: the monitor was obtained and checked immediately above.
        let item: GraphicsCaptureItem = unsafe { interop.CreateForMonitor(monitor) }
            .map_err(|e| win_error("cannot create a capture item for the monitor", &e))?;
        let current = checked_monitor(display)?;
        if current != monitor {
            return Err(SpectrumError::new(
                ErrorKind::StaleReference,
                "the selected display changed during attachment",
            ));
        }
        let id = SurfaceId((1 << 63) | (monitor.0 as u64));
        Self::from_item(
            item,
            Target::SelectedMonitor(monitor.0 as isize, display),
            id,
            config,
        )
    }
    /// Captures the window with the given handle (`HWND` as an integer). Only that
    /// window is read; it is never touched or closed.
    pub fn connect_window(hwnd: isize) -> Result<Self, SpectrumError> {
        Self::connect_window_with_config(hwnd, WgcQueueConfig::default())
    }

    /// Captures the window under the caller's explicit readback policy.
    pub fn connect_window_with_config(
        hwnd: isize,
        config: WgcQueueConfig,
    ) -> Result<Self, SpectrumError> {
        let config = config.validate()?;
        let item = Self::window_item(hwnd)?;
        Self::from_item(item, Target::Window(hwnd), SurfaceId(hwnd as u64), config)
    }

    fn window_item(hwnd: isize) -> Result<GraphicsCaptureItem, SpectrumError> {
        if !GraphicsCaptureSession::IsSupported().unwrap_or(false) {
            return Err(unsupported(
                "Windows Graphics Capture is not supported on this system",
            ));
        }
        let handle = HWND(hwnd as *mut c_void);
        // SAFETY: a query on a handle; an invalid handle reports false.
        if !unsafe { IsWindow(Some(handle)) }.as_bool() {
            return Err(SpectrumError::new(
                ErrorKind::StaleReference,
                "the window does not exist",
            ));
        }
        let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
            .map_err(|e| win_error("cannot reach the capture interop factory", &e))?;
        // SAFETY: the handle is passed through; a refused window is an error value.
        unsafe { interop.CreateForWindow(handle) }.map_err(|e| item_error(&e))
    }

    /// Captures the whole primary monitor. Its coordinates are the monitor's own: the
    /// top-left pixel of a frame is the monitor's top-left corner.
    pub fn connect_primary_monitor() -> Result<Self, SpectrumError> {
        Self::connect_primary_monitor_with_config(WgcQueueConfig::default())
    }

    /// Captures the whole primary monitor under the caller's explicit readback policy.
    pub fn connect_primary_monitor_with_config(
        config: WgcQueueConfig,
    ) -> Result<Self, SpectrumError> {
        let config = config.validate()?;
        if !GraphicsCaptureSession::IsSupported().unwrap_or(false) {
            return Err(unsupported(
                "Windows Graphics Capture is not supported on this system",
            ));
        }
        // SAFETY: a plain query; the primary monitor always exists while a desktop does.
        let monitor = unsafe { MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY) };
        if monitor.is_invalid() {
            return Err(unsupported("there is no primary monitor"));
        }
        let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
            .map_err(|e| win_error("cannot reach the capture interop factory", &e))?;
        // SAFETY: the handle comes from the system just above; errors are values.
        let item: GraphicsCaptureItem = unsafe { interop.CreateForMonitor(monitor) }
            .map_err(|e| win_error("cannot create a capture item for the monitor", &e))?;
        // Monitor handles and window handles share no namespace, so monitors get the
        // top bit to keep surface ids from colliding.
        let id = SurfaceId((1 << 63) | (monitor.0 as u64));
        Self::from_item(item, Target::Monitor, id, config)
    }

    fn from_item(
        item: GraphicsCaptureItem,
        target: Target,
        id: SurfaceId,
        config: WgcQueueConfig,
    ) -> Result<Self, SpectrumError> {
        Self::start_item(
            item,
            target,
            id,
            config,
            #[cfg(feature = "wgc-texture")]
            None,
        )
    }

    fn start_item(
        item: GraphicsCaptureItem,
        target: Target,
        id: SurfaceId,
        config: WgcQueueConfig,
        #[cfg(feature = "wgc-texture")] output: Option<Box<dyn texture::WindowTextureSink>>,
    ) -> Result<Self, SpectrumError> {
        let config = config.validate()?;
        let size = item
            .Size()
            .map_err(|e| win_error("cannot read the item size", &e))?;
        let expected_content_size = expected_content_size(target);
        if !selected_display_size_matches(expected_content_size, size) {
            return Err(SpectrumError::new(
                ErrorKind::StaleReference,
                "the selected display dimensions changed during attachment",
            ));
        }
        let item_bytes = bgra_bytes(size.Width.max(0) as u32, size.Height.max(0) as u32);
        if item_bytes > config.max_frame_bytes as u128 {
            return Err(SpectrumError::new(
                ErrorKind::QuotaExceeded,
                format!(
                    "capture item requires {item_bytes} bytes; WGC frame limit is {} bytes",
                    config.max_frame_bytes
                ),
            ));
        }
        #[cfg(feature = "wgc-texture")]
        let gpu = if output.is_some() {
            create_gpu_with(D3D_DRIVER_TYPE_HARDWARE)
        } else {
            create_gpu()
        };
        #[cfg(not(feature = "wgc-texture"))]
        let gpu = create_gpu();
        let gpu = gpu.map_err(|e| win_error("cannot create a Direct3D 11 device", &e))?;
        let shared = Arc::new(Shared {
            #[cfg(feature = "wgc-texture")]
            texture: output.map(|sink| texture::Output::new(sink, id, size)),
            #[cfg(feature = "wgc-texture")]
            maps: AtomicU64::new(0),
            queue: Mutex::new(Queue::default()),
            config,
            closed: AtomicBool::new(false),
            newest: AtomicU64::new(0),
        });
        let stream = begin(
            &gpu,
            &item,
            size,
            &shared,
            expected_content_size,
            shared.current_epoch(),
        )?;
        let closed_flag = Arc::clone(&shared);
        let closed_token = item
            .Closed(
                &TypedEventHandler::<GraphicsCaptureItem, IInspectable>::new(move |_, _| {
                    closed_flag.close_source();
                    Ok(())
                }),
            )
            .map_err(|e| win_error("cannot subscribe to the item closing", &e))?;

        Ok(Self {
            target,
            selected_retired: false,
            surface: Surface {
                id,
                generation: Generation(1),
                width: size.Width.max(0) as u32,
                height: size.Height.max(0) as u32,
                format: PixelFormat::Bgra8,
                capabilities: Capabilities {
                    delivery: Delivery::ChangeDriven,
                    time_source: TimeSource::Capture,
                },
            },
            next_id: FrameId(1),
            shared,
            stream,
            stream_open: true,
            item,
            closed_token,
            gpu,
        })
    }

    /// Frames dropped because the consumer polled too slowly, and frames dropped
    /// because the window grew before the frame pool did. Both are diagnostics.
    pub fn dropped_frames(&self) -> (u64, u64) {
        let q = self.shared.queue();
        (q.dropped_overflow, q.dropped_cropped)
    }

    fn restart(&mut self, width: i32, height: i32) -> Result<(), SpectrumError> {
        let stream_epoch = self.shared.advance_epoch()?;
        self.stream.close();
        self.stream_open = false;
        self.stream = begin(
            &self.gpu,
            &self.item,
            SizeInt32 {
                Width: width,
                Height: height,
            },
            &self.shared,
            expected_content_size(self.target),
            stream_epoch,
        )?;
        self.stream_open = true;
        Ok(())
    }

    fn gone(&self) -> bool {
        if self.shared.closed.load(Ordering::SeqCst) {
            return true;
        }
        match self.target {
            // SAFETY: a query on a handle; an invalid handle reports false.
            Target::Window(hwnd) => !unsafe { IsWindow(Some(HWND(hwnd as *mut c_void))) }.as_bool(),
            Target::Monitor | Target::SelectedMonitor(_, _) => false,
        }
    }

    fn retire_selected(&mut self) {
        if !self.selected_retired {
            self.selected_retired = true;
            self.shared.close_source();
            if self.stream_open {
                self.stream.close();
                self.stream_open = false;
            }
            let mut queue = self.shared.queue();
            queue.frames.clear();
            queue.resize_to = None;
            queue.fault = None;
        }
    }
}

impl CaptureSource for WgcSource {
    fn capture_drops(&self) -> Option<crate::CaptureDrops> {
        let queue = self.shared.queue();
        Some(crate::CaptureDrops {
            queue_overflow: queue.dropped_overflow,
            queue_overflow_evicted: Some(queue.dropped_overflow_evicted),
            queue_overflow_rejected: Some(queue.dropped_overflow_rejected),
            queue_expired: queue.dropped_expired,
            queue_oversize: queue.dropped_oversize,
            cropped: queue.dropped_cropped,
            retired_callbacks: queue.retired_callbacks,
        })
    }

    fn surface(&self) -> &Surface {
        &self.surface
    }

    /// Hidden when minimized, not visible, or entirely off every monitor: the three
    /// states in which the probes saw delivery pause.
    fn visibility(&self) -> Visibility {
        if self.selected_retired {
            return Visibility::Unknown;
        }
        let hwnd = match self.target {
            Target::Window(hwnd) => hwnd,
            // A monitor that is being captured is on; whether its display is powered
            // down is not visible here.
            Target::Monitor | Target::SelectedMonitor(_, _) => return Visibility::Visible,
        };
        let Ok(_dpi) = crate::windows_dpi::PhysicalDpi::enter() else {
            return Visibility::Unknown;
        };
        let handle = HWND(hwnd as *mut c_void);
        // SAFETY: queries on a handle with a valid out-pointer; an invalid handle
        // reports false or an error, which is treated as unknown.
        unsafe {
            if !IsWindow(Some(handle)).as_bool() {
                return Visibility::Unknown;
            }
            if IsIconic(handle).as_bool() || !IsWindowVisible(handle).as_bool() {
                return Visibility::Hidden;
            }
            let mut rect = windows::Win32::Foundation::RECT::default();
            if GetWindowRect(handle, &mut rect).is_err() {
                return Visibility::Unknown;
            }
            if rect.right <= rect.left || rect.bottom <= rect.top {
                return Visibility::Unknown;
            }
            if !MonitorFromRect(&raw const rect, MONITOR_DEFAULTTONULL)
                .0
                .is_null()
            {
                Visibility::Visible
            } else {
                Visibility::Hidden
            }
        }
    }

    fn now(&self) -> MonotonicNanos {
        // A frame's timestamp can be ahead of the counter at arrival, and `now()` may
        // never be behind a frame already received.
        MonotonicNanos(qpc_nanos().max(self.shared.newest.load(Ordering::SeqCst)))
    }

    fn poll_frame(&mut self) -> Result<Option<Frame>, SpectrumError> {
        if self.selected_retired {
            return Err(SpectrumError::new(
                ErrorKind::StaleReference,
                "the selected display was retired",
            ));
        }
        if let Target::SelectedMonitor(handle, display) = self.target {
            let current = match checked_monitor(display) {
                Ok(current) => current,
                Err(error) => {
                    if error.kind() == ErrorKind::StaleReference {
                        self.retire_selected();
                    }
                    return Err(error);
                }
            };
            if current.0 as isize != handle {
                self.retire_selected();
                return Err(SpectrumError::new(
                    ErrorKind::StaleReference,
                    "the selected display identity changed",
                ));
            }
        }
        if self.gone() {
            if matches!(self.target, Target::SelectedMonitor(_, _)) {
                self.retire_selected();
            }
            return Err(SpectrumError::new(
                ErrorKind::StaleReference,
                match self.target {
                    Target::Window(_) => "the observed window no longer exists",
                    Target::Monitor | Target::SelectedMonitor(_, _) => {
                        "the observed monitor is no longer available"
                    }
                },
            ));
        }
        let PendingCapture { resize, raw, fault } = self
            .shared
            .queue()
            .take_pending(qpc_nanos(), self.shared.config);
        if matches!(fault.as_ref(), Some(CaptureFault::SelectedDisplayChanged)) {
            self.retire_selected();
            return Err(SpectrumError::new(
                ErrorKind::StaleReference,
                "the captured display dimensions changed",
            ));
        }
        if let Some(CaptureFault::Restart(error)) = fault.as_ref() {
            return Err(error.clone());
        }
        if let Some(resize) = resize {
            let (width, height) = (resize.width, resize.height);
            if matches!(self.target, Target::SelectedMonitor(_, _)) {
                self.retire_selected();
                return Err(SpectrumError::new(
                    ErrorKind::StaleReference,
                    "the captured display dimensions changed",
                ));
            }
            // WGC delivers only on change; a new session delivers the current content
            // after the pool is recreated at the observed dimensions.
            if let Err(error) = self.restart(width, height) {
                self.shared.queue().fault = Some(CaptureFault::Restart(error.clone()));
                return Err(error);
            }
            let (width, height) = (width.max(0) as u32, height.max(0) as u32);
            if (self.surface.width, self.surface.height) != (width, height) {
                self.surface.width = width;
                self.surface.height = height;
                self.surface.generation = self.surface.generation.next();
            }
        }
        if let Some(CaptureFault::Oversize {
            required_bytes,
            max_bytes,
            width,
            height,
            ..
        }) = fault.as_ref()
        {
            // A newer in-limit crop in this same poll takes precedence over the size
            // that caused the older oversize fault.
            if resize.is_none() && (self.surface.width, self.surface.height) != (*width, *height) {
                self.surface.width = *width;
                self.surface.height = *height;
                self.surface.generation = self.surface.generation.next();
            }
            return Err(oversize_error(*required_bytes, *max_bytes));
        }
        let Some(raw) = raw else {
            return match fault {
                Some(CaptureFault::Read(message)) => Err(unsupported(message)),
                Some(CaptureFault::SelectedDisplayChanged) => {
                    unreachable!("selected display geometry fault was handled before queue reads")
                }
                Some(CaptureFault::Restart(_)) => {
                    unreachable!("restart failure was handled before queue reads")
                }
                Some(CaptureFault::Oversize { .. }) => {
                    unreachable!("oversize fault was handled before queue reads")
                }
                None => Ok(None),
            };
        };
        if let Target::SelectedMonitor(_, display) = self.target
            && (raw.width, raw.height) != (display.bounds.width, display.bounds.height)
        {
            self.retire_selected();
            return Err(SpectrumError::new(
                ErrorKind::StaleReference,
                "the captured display dimensions changed",
            ));
        }
        if (raw.width, raw.height) != (self.surface.width, self.surface.height) {
            self.surface.width = raw.width;
            self.surface.height = raw.height;
            self.surface.generation = self.surface.generation.next();
        }
        let id = self.next_id;
        self.next_id = id.next();
        Ok(Some(Frame {
            meta: FrameMeta {
                id,
                surface: self.surface.id,
                generation: self.surface.generation,
                captured_at: MonotonicNanos(raw.captured_at),
                time_source: TimeSource::Capture,
            },
            width: raw.width,
            height: raw.height,
            format: PixelFormat::Bgra8,
            pixels: raw.pixels,
        }))
    }
}

impl Drop for WgcSource {
    fn drop(&mut self) {
        self.shared.close_source();
        if self.stream_open {
            self.stream.close();
        }
        let _ = self.item.RemoveClosed(self.closed_token);
    }
}

/// A session owns its source on whatever thread runs it, so the source must be `Send`.
/// This fails to compile if a field that cannot be sent is added.
#[allow(dead_code)]
fn assert_send() {
    fn is_send<T: Send>() {}
    is_send::<WgcSource>();
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use windows::Win32::UI::WindowsAndMessaging::{SW_MINIMIZE, SW_RESTORE};

    use super::test_support::{TestWindow, required, rgb};
    use super::*;
    use crate::conformance::check_frames;

    const SLATE: u32 = rgb(0x33, 0x66, 0x99);
    const SLATE_BGRA: [u8; 4] = [0x99, 0x66, 0x33, 0xff];
    const RED: u32 = rgb(0xff, 0, 0);
    const RED_BGRA: [u8; 4] = [0x00, 0x00, 0xff, 0xff];
    const GREEN: u32 = rgb(0, 0xff, 0);
    const GREEN_BGRA: [u8; 4] = [0x00, 0xff, 0x00, 0xff];

    fn connect(window: &TestWindow) -> Option<WgcSource> {
        match WgcSource::connect_window(window.hwnd()) {
            Ok(source) => Some(source),
            Err(e) if !required() => {
                eprintln!("skipped: {e}");
                None
            }
            Err(e) => panic!("cannot capture the test window: {e}"),
        }
    }

    fn test_shared(config: WgcQueueConfig) -> Arc<Shared> {
        Arc::new(Shared {
            #[cfg(feature = "wgc-texture")]
            maps: AtomicU64::new(0),
            #[cfg(feature = "wgc-texture")]
            texture: None,
            queue: Mutex::new(Queue::default()),
            config,
            closed: AtomicBool::new(false),
            newest: AtomicU64::new(0),
        })
    }

    fn limited_queue(max_frames: usize, max_bytes: usize, max_age: Duration) -> WgcQueueConfig {
        WgcQueueConfig {
            max_frames,
            max_bytes,
            max_frame_bytes: max_bytes,
            max_age,
        }
    }

    fn enqueue_test_frame(
        shared: &Arc<Shared>,
        epoch: u64,
        captured_at: u64,
        pixels: Vec<u8>,
        width: u32,
        height: u32,
    ) -> Result<(), ReserveError> {
        let bytes = pixels.len();
        let mut discarded = false;
        let stamp = shared
            .note_capture_time(epoch, &mut discarded, captured_at)
            .expect("active test stream");
        let reservation = shared.reserve_frame(
            epoch,
            stamp,
            bytes as u128,
            bytes as u128,
            (width, height),
            &mut discarded,
        )?;
        shared.commit_read(
            epoch,
            &mut discarded,
            stamp,
            SizeInt32 {
                Width: width as i32,
                Height: height as i32,
            },
            Read::Frame {
                pixels,
                reservation,
            },
        );
        Ok(())
    }

    #[test]
    fn queue_policy_validates_nonzero_consistent_limits() {
        assert!(WgcQueueConfig::default().validate().is_ok());
        assert!(
            limited_queue(0, 8, Duration::from_secs(1))
                .validate()
                .is_err()
        );
        assert!(
            WgcQueueConfig {
                max_frames: 1,
                max_bytes: 8,
                max_frame_bytes: 9,
                max_age: Duration::from_secs(1),
            }
            .validate()
            .is_err()
        );
        assert!(limited_queue(1, 8, Duration::ZERO).validate().is_err());
    }

    #[test]
    fn queue_reservation_bounds_concurrent_inflight_bytes() {
        use std::sync::Barrier;

        let config = limited_queue(4, 8, Duration::from_secs(1));
        let shared = test_shared(config);
        let epoch = shared.current_epoch();
        let captured_at = qpc_nanos();
        let acquired = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let worker_shared = Arc::clone(&shared);
        let worker_acquired = Arc::clone(&acquired);
        let worker_release = Arc::clone(&release);
        let worker = std::thread::spawn(move || {
            let mut discarded = false;
            let stamp = worker_shared
                .note_capture_time(epoch, &mut discarded, captured_at)
                .expect("active test stream");
            let reservation = worker_shared
                .reserve_frame(epoch, stamp, 8, 8, (2, 1), &mut discarded)
                .expect("first reservation fits");
            worker_acquired.wait();
            worker_release.wait();
            drop(reservation);
        });
        acquired.wait();
        {
            let queue = shared.queue();
            assert!(queue.reserved_bytes <= config.max_bytes);
            assert!(queue.reserved_frames <= config.max_frames);
            assert!(queue.reserved_bytes + queue.queued_bytes <= config.max_bytes);
        }
        let mut discarded = false;
        let stamp = shared
            .note_capture_time(epoch, &mut discarded, captured_at)
            .expect("active test stream");
        assert!(matches!(
            shared.reserve_frame(epoch, stamp, 8, 8, (2, 1), &mut discarded,),
            Err(ReserveError::Capacity)
        ));
        release.wait();
        worker.join().unwrap();
        let queue = shared.queue();
        assert_eq!(queue.reserved_bytes, 0);
        assert_eq!(queue.reserved_frames, 0);
        assert_eq!(queue.dropped_overflow, 1);
        assert_eq!(queue.dropped_overflow_evicted, 0);
        assert_eq!(queue.dropped_overflow_rejected, 1);
        assert_eq!(
            queue.dropped_overflow,
            queue.dropped_overflow_evicted + queue.dropped_overflow_rejected
        );
    }

    #[test]
    fn queue_capacity_eviction_is_counted_even_if_readback_then_fails() {
        let config = limited_queue(1, 8, Duration::from_secs(1));
        let shared = test_shared(config);
        let epoch = shared.current_epoch();
        let now = qpc_nanos();
        enqueue_test_frame(&shared, epoch, now, vec![1; 8], 2, 1).unwrap();

        let mut discarded = false;
        let stamp = shared
            .note_capture_time(epoch, &mut discarded, now + 1)
            .expect("active test stream");
        let reservation = shared
            .reserve_frame(epoch, stamp, 8, 8, (2, 1), &mut discarded)
            .unwrap();
        assert_eq!(shared.queue().dropped_overflow, 1);
        drop(reservation); // Models a staging or Map error after capacity was reserved.

        let queue = shared.queue();
        assert!(queue.frames.is_empty());
        assert_eq!(queue.queued_bytes, 0);
        assert_eq!(queue.reserved_bytes, 0);
        assert_eq!(queue.dropped_overflow, 1);
        assert_eq!(queue.dropped_overflow_evicted, 1);
        assert_eq!(queue.dropped_overflow_rejected, 0);
        assert_eq!(
            queue.dropped_overflow,
            queue.dropped_overflow_evicted + queue.dropped_overflow_rejected
        );
    }

    #[test]
    fn queue_age_expires_capture_and_residency_without_an_arrival() {
        let config = limited_queue(4, 16, Duration::from_nanos(10));
        let mut queue = Queue::default();
        queue.insert_frame(RawFrame {
            captured_at: 20,
            capture_sequence: 1,
            queued_at: 25,
            width: 1,
            height: 1,
            pixels: vec![0; 4],
        });

        let pending = queue.take_pending(36, config);
        assert!(pending.raw.is_none());
        assert_eq!(queue.queued_bytes, 0);
        assert_eq!(queue.dropped_expired, 1);
    }

    #[test]
    fn queued_pre_resize_frames_drain_in_fifo_before_resize_is_applied() {
        let config = limited_queue(4, 16, Duration::from_nanos(1_000));
        let mut queue = Queue::default();
        for (captured_at, capture_sequence, pixel) in [(10, 1, 1), (20, 2, 2)] {
            queue.insert_frame(RawFrame {
                captured_at,
                capture_sequence,
                queued_at: captured_at,
                width: 1,
                height: 1,
                pixels: vec![pixel; 4],
            });
        }
        let resize = ResizeRequest {
            width: 2,
            height: 1,
            stamp: CaptureStamp {
                captured_at: 30,
                sequence: 3,
            },
        };
        queue.resize_to = Some(resize);

        for (now, expected_time, expected_pixel) in [(31, 10, 1), (32, 20, 2)] {
            let pending = queue.take_pending(now, config);
            assert_eq!(pending.resize, None);
            let raw = pending.raw.expect("pre-resize frame remains queued");
            assert_eq!(raw.captured_at, expected_time);
            assert_eq!(raw.pixels, vec![expected_pixel; 4]);
            assert_eq!(queue.resize_to, Some(resize));
        }

        let pending = queue.take_pending(33, config);
        assert_eq!(pending.resize, Some(resize));
        assert!(pending.raw.is_none());
        assert!(queue.resize_to.is_none());
    }

    #[test]
    fn restart_failure_remains_typed_and_visible_after_oversize_fault() {
        let config = limited_queue(4, 16, Duration::from_secs(1));
        let mut queue = Queue::default();
        let error = SpectrumError::new(ErrorKind::Busy, "test pool restart failure");
        queue.insert_frame(RawFrame {
            captured_at: 9,
            capture_sequence: 1,
            queued_at: 9,
            width: 1,
            height: 1,
            pixels: vec![0; 4],
        });
        queue.resize_to = Some(ResizeRequest {
            width: 1,
            height: 1,
            stamp: CaptureStamp {
                captured_at: 10,
                sequence: 2,
            },
        });
        queue.oversize_barrier = Some((10, 1));
        queue.fault = Some(CaptureFault::Restart(error.clone()));

        for _ in 0..2 {
            let pending = queue.take_pending(20, config);
            assert_eq!(pending.resize, None);
            assert!(pending.raw.is_none());
            match pending.fault {
                Some(CaptureFault::Restart(observed)) => assert_eq!(observed, error),
                _ => panic!("restart failure must take priority over the quota fault"),
            }
            assert!(queue.frames.is_empty());
            assert_eq!(queue.queued_bytes, 0);
        }
    }

    #[test]
    fn expired_oversize_crop_does_not_latch_quota_or_request_resize() {
        let config = limited_queue(4, 16, Duration::from_nanos(10));
        let shared = test_shared(config);
        let epoch = shared.current_epoch();
        let captured_at = qpc_nanos().saturating_sub(100);
        let mut discarded = false;
        let stamp = shared
            .note_capture_time(epoch, &mut discarded, captured_at)
            .expect("active test stream");

        shared.commit_read(
            epoch,
            &mut discarded,
            stamp,
            SizeInt32 {
                Width: 8,
                Height: 8,
            },
            Read::Cropped,
        );

        let queue = shared.queue();
        assert_eq!(queue.resize_to, None);
        assert!(queue.fault.is_none());
        assert_eq!(queue.dropped_expired, 1);
        assert_eq!(queue.dropped_oversize, 0);
    }

    #[test]
    fn oversized_frame_latches_quota_until_newer_frame_is_accepted() {
        let config = limited_queue(4, 8, Duration::from_secs(1));
        let shared = test_shared(config);
        let epoch = shared.current_epoch();
        let now = qpc_nanos();
        let mut discarded = false;
        let stamp = shared
            .note_capture_time(epoch, &mut discarded, now)
            .expect("active test stream");
        assert!(matches!(
            shared.reserve_frame(epoch, stamp, 16, 16, (2, 2), &mut discarded),
            Err(ReserveError::Oversize)
        ));
        for _ in 0..2 {
            let pending = shared.queue().take_pending(qpc_nanos(), config);
            assert!(matches!(pending.fault, Some(CaptureFault::Oversize { .. })));
            assert!(pending.raw.is_none());
        }
        assert_eq!(shared.queue().dropped_oversize, 1);

        enqueue_test_frame(&shared, epoch, now + 1, vec![0; 4], 1, 1).unwrap();
        let pending = shared.queue().take_pending(qpc_nanos(), config);
        assert!(pending.fault.is_none());
        assert_eq!(pending.raw.unwrap().captured_at, now + 1);
    }

    #[test]
    fn oversize_error_identifies_raw_or_staging_size_and_per_item_limit() {
        let error = oversize_error(64, 16);
        assert_eq!(error.kind(), ErrorKind::QuotaExceeded);
        assert!(
            error
                .detail()
                .contains("raw-frame or staging-texture descriptor")
        );
        assert!(error.detail().contains("64 bytes"));
        assert!(error.detail().contains("per-item limit is 16 bytes"));
    }

    #[test]
    fn oversized_staging_descriptor_requests_in_limit_pool_recovery() {
        let config = limited_queue(4, 16, Duration::from_secs(1));
        let shared = test_shared(config);
        let epoch = shared.current_epoch();
        let captured_at = qpc_nanos();
        let mut discarded = false;
        let stamp = shared
            .note_capture_time(epoch, &mut discarded, captured_at)
            .expect("active test stream");

        assert!(matches!(
            shared.reserve_frame(epoch, stamp, 4, 64, (1, 1), &mut discarded,),
            Err(ReserveError::Oversize)
        ));
        let pending = shared.queue().take_pending(qpc_nanos(), config);
        assert_eq!(
            pending.resize,
            Some(ResizeRequest {
                width: 1,
                height: 1,
                stamp,
            })
        );
        assert!(pending.raw.is_none());
        assert!(matches!(pending.fault, Some(CaptureFault::Oversize { .. })));
    }

    #[test]
    fn newer_in_limit_crop_restarts_pool_while_oversize_fault_stays_latched() {
        let config = limited_queue(4, 16, Duration::from_secs(1));
        let shared = test_shared(config);
        let epoch = shared.current_epoch();
        let older = qpc_nanos();
        let mut discarded = false;
        let oversized_stamp = shared
            .note_capture_time(epoch, &mut discarded, older)
            .expect("active test stream");
        assert!(matches!(
            shared.reserve_frame(epoch, oversized_stamp, 36, 36, (3, 3), &mut discarded,),
            Err(ReserveError::Oversize)
        ));

        let newer = older.saturating_add(1);
        let resize_stamp = shared
            .note_capture_time(epoch, &mut discarded, newer)
            .expect("active test stream");
        shared.commit_read(
            epoch,
            &mut discarded,
            resize_stamp,
            SizeInt32 {
                Width: 2,
                Height: 2,
            },
            Read::Cropped,
        );

        let pending = shared.queue().take_pending(qpc_nanos(), config);
        assert_eq!(
            pending.resize,
            Some(ResizeRequest {
                width: 2,
                height: 2,
                stamp: resize_stamp,
            })
        );
        assert!(pending.raw.is_none());
        assert!(matches!(pending.fault, Some(CaptureFault::Oversize { .. })));
    }

    #[test]
    fn older_equal_timestamp_reservation_cannot_commit_after_newer_observation() {
        let config = limited_queue(4, 16, Duration::from_secs(1));
        let shared = test_shared(config);
        let epoch = shared.current_epoch();
        let captured_at = qpc_nanos();
        let mut discarded = false;
        let older_stamp = shared
            .note_capture_time(epoch, &mut discarded, captured_at)
            .expect("active test stream");
        let older_reservation = shared
            .reserve_frame(epoch, older_stamp, 4, 4, (1, 1), &mut discarded)
            .unwrap();

        let newer_stamp = shared
            .note_capture_time(epoch, &mut discarded, captured_at)
            .expect("active test stream");
        let newer_reservation = shared
            .reserve_frame(epoch, newer_stamp, 4, 4, (1, 1), &mut discarded)
            .unwrap();
        shared.commit_read(
            epoch,
            &mut discarded,
            newer_stamp,
            SizeInt32 {
                Width: 1,
                Height: 1,
            },
            Read::Frame {
                pixels: vec![2; 4],
                reservation: newer_reservation,
            },
        );
        shared.commit_read(
            epoch,
            &mut discarded,
            older_stamp,
            SizeInt32 {
                Width: 1,
                Height: 1,
            },
            Read::Frame {
                pixels: vec![1; 4],
                reservation: older_reservation,
            },
        );

        let queue = shared.queue();
        assert_eq!(queue.frames.len(), 1);
        assert_eq!(
            queue.frames.front().unwrap().capture_sequence,
            newer_stamp.sequence
        );
        assert_eq!(queue.frames.front().unwrap().pixels, vec![2; 4]);
        assert_eq!(queue.dropped_expired, 1);
    }

    #[test]
    fn stale_oversize_callback_cannot_fault_or_evict_a_newer_frame() {
        let config = limited_queue(1, 8, Duration::from_secs(1));
        let shared = test_shared(config);
        let epoch = shared.current_epoch();
        let newer = qpc_nanos();
        enqueue_test_frame(&shared, epoch, newer, vec![0; 8], 2, 1).unwrap();

        let mut discarded = false;
        let stamp = shared
            .note_capture_time(epoch, &mut discarded, newer - 1)
            .expect("active test stream");
        assert!(matches!(
            shared.reserve_frame(epoch, stamp, 16, 16, (2, 2), &mut discarded),
            Err(ReserveError::Expired)
        ));
        let queue = shared.queue();
        assert_eq!(queue.frames.len(), 1);
        assert_eq!(queue.frames.front().unwrap().captured_at, newer);
        assert!(queue.fault.is_none());
        assert_eq!(queue.dropped_oversize, 1);
        assert_eq!(queue.dropped_expired, 1);
    }

    #[test]
    fn older_inflight_frame_cannot_commit_after_newer_cropped_resize() {
        let config = limited_queue(4, 16, Duration::from_secs(1));
        let shared = test_shared(config);
        let epoch = shared.current_epoch();
        let older = qpc_nanos();
        let newer = older.saturating_add(1);
        let mut discarded = false;
        let older_stamp = shared
            .note_capture_time(epoch, &mut discarded, older)
            .expect("active test stream");
        let reservation = shared
            .reserve_frame(epoch, older_stamp, 4, 4, (1, 1), &mut discarded)
            .unwrap();

        let newer_stamp = shared
            .note_capture_time(epoch, &mut discarded, newer)
            .expect("active test stream");
        shared.commit_read(
            epoch,
            &mut discarded,
            newer_stamp,
            SizeInt32 {
                Width: 2,
                Height: 1,
            },
            Read::Cropped,
        );
        shared.commit_read(
            epoch,
            &mut discarded,
            older_stamp,
            SizeInt32 {
                Width: 1,
                Height: 1,
            },
            Read::Frame {
                pixels: vec![0; 4],
                reservation,
            },
        );

        let queue = shared.queue();
        assert!(queue.frames.is_empty());
        assert_eq!(
            queue.resize_to,
            Some(ResizeRequest {
                width: 2,
                height: 1,
                stamp: newer_stamp,
            })
        );
        assert_eq!(queue.dropped_expired, 1);
        assert_eq!(queue.accepted_newest, None);
        assert_eq!(shared.newest.load(Ordering::SeqCst), newer);
    }

    fn pixel(f: &Frame, x: usize, y: usize) -> [u8; 4] {
        let i = (y * f.width as usize + x) * 4;
        [
            f.pixels[i],
            f.pixels[i + 1],
            f.pixels[i + 2],
            f.pixels[i + 3],
        ]
    }

    /// Polls until `accept` is true for a frame, and returns it.
    fn wait_for(source: &mut WgcSource, what: &str, accept: impl Fn(&Frame) -> bool) -> Frame {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(f) = source.poll_frame().expect("poll failed")
                && accept(&f)
            {
                return f;
            }
            assert!(Instant::now() < deadline, "no frame arrived: {what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn drain(source: &mut WgcSource, quiet: Duration) -> usize {
        let mut count = 0;
        let mut last = Instant::now();
        while last.elapsed() < quiet {
            if source.poll_frame().expect("poll failed").is_some() {
                count += 1;
                last = Instant::now();
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        count
    }

    #[test]
    fn captures_window_pixels_as_bgra() {
        let Some(window) = TestWindow::create(20, 20, 64, 48, SLATE) else {
            return;
        };
        let Some(mut source) = connect(&window) else {
            return;
        };
        let caps = source.surface().capabilities;
        assert_eq!(caps.delivery, Delivery::ChangeDriven);
        assert_eq!(caps.time_source, TimeSource::Capture);

        // The first frame can be taken before the window has painted (all zero, alpha 0,
        // seen on the CI runner), so wait for the painted content.
        let frame = wait_for(&mut source, "the painted window", |f| {
            pixel(f, 0, 0) == SLATE_BGRA
        });
        assert_eq!((frame.width, frame.height), (64, 48));
        assert_eq!(frame.format, PixelFormat::Bgra8);
        assert_eq!(frame.meta.time_source, TimeSource::Capture);
        assert_eq!(pixel(&frame, 63, 47), SLATE_BGRA);
        assert_eq!(pixel(&frame, 32, 24), SLATE_BGRA);
        {
            let mut queue = source.shared.queue();
            queue.dropped_overflow += 2;
            queue.dropped_overflow_evicted += 2;
            queue.dropped_cropped += 3;
        }
        let reported = CaptureSource::capture_drops(&source).unwrap();
        assert!(reported.queue_overflow >= 2);
        assert!(
            reported
                .queue_overflow_evicted
                .is_some_and(|count| count >= 2)
        );
        assert!(reported.queue_overflow_rejected.is_some());
        assert!(reported.cropped >= 3);
    }

    #[test]
    #[ignore = "requires an interactive Windows desktop and sustained fixture repaints"]
    fn real_queue_overflow_is_reported_by_capture_source() {
        let Some(window) = TestWindow::create(20, 20, 64, 48, SLATE) else {
            return;
        };
        let Some(mut source) = connect(&window) else {
            return;
        };
        wait_for(&mut source, "the painted window", |f| {
            pixel(f, 0, 0) == SLATE_BGRA
        });
        let initial = CaptureSource::capture_drops(&source)
            .unwrap()
            .queue_overflow;
        for i in 0..100 {
            window.set_color(if i % 2 == 0 { 0x0000ff } else { SLATE });
            std::thread::sleep(Duration::from_millis(30));
            if CaptureSource::capture_drops(&source)
                .unwrap()
                .queue_overflow
                > initial
            {
                return;
            }
        }
        panic!("no queue overflow observed after fixture repaints");
    }

    #[test]
    fn a_change_arrives_as_a_new_frame_with_the_new_pixels() {
        let Some(window) = TestWindow::create(40, 40, 64, 48, SLATE) else {
            return;
        };
        let Some(mut source) = connect(&window) else {
            return;
        };
        let first = wait_for(&mut source, "the first frame", |_| true);
        window.set_color(RED);
        let after = wait_for(&mut source, "the red frame", |f| {
            pixel(f, 32, 24) == RED_BGRA
        });
        assert!(after.meta.id > first.meta.id);
        assert!(after.meta.captured_at >= first.meta.captured_at);
        assert!(source.now() >= after.meta.captured_at);
    }

    #[test]
    fn passes_the_conformance_checks_across_changes() {
        let Some(window) = TestWindow::create(60, 60, 64, 48, SLATE) else {
            return;
        };
        let Some(mut source) = connect(&window) else {
            return;
        };
        let mut checked = 0;
        for color in [RED, GREEN, RED, GREEN] {
            window.set_color(color);
            std::thread::sleep(Duration::from_millis(150));
            checked += check_frames(&mut source, 50).expect("conformance failed");
        }
        assert!(checked >= 2, "only {checked} frames were delivered");
    }

    #[test]
    fn growing_the_window_is_a_new_generation_with_uncropped_pixels() {
        let Some(window) = TestWindow::create(80, 80, 64, 48, SLATE) else {
            return;
        };
        let Some(mut source) = connect(&window) else {
            return;
        };
        // Settle on a painted frame first, then grow the window and leave it alone. WGC
        // delivers only on change, so a frame dropped because it was cropped must be
        // made up for without any further paint (an earlier version waited forever when
        // the cropped frame happened to be the last one).
        window.set_color(GREEN);
        let first = wait_for(&mut source, "the green window", |f| {
            pixel(f, 0, 0) == GREEN_BGRA
        });

        window.resize(96, 72);
        let grown = wait_for(&mut source, "a 96x72 frame", |f| {
            (f.width, f.height) == (96, 72) && pixel(f, 95, 71) == GREEN_BGRA
        });
        assert!(grown.meta.generation > first.meta.generation);
        assert_eq!(source.surface().generation, grown.meta.generation);
        assert_eq!((source.surface().width, source.surface().height), (96, 72));
    }

    #[test]
    fn a_minimized_window_pauses_and_resumes_without_ending() {
        // Restoring this window can activate it while an input test is typing.
        let _desktop = test_support::DESKTOP_TEST
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let Some(window) = TestWindow::create(100, 100, 64, 48, SLATE) else {
            return;
        };
        let Some(mut source) = connect(&window) else {
            return;
        };
        wait_for(&mut source, "the first frame", |_| true);

        use windows::Win32::UI::HiDpi::{
            AreDpiAwarenessContextsEqual, GetThreadDpiAwarenessContext,
        };
        // SAFETY: these functions only query the calling thread's DPI context.
        let before = unsafe { GetThreadDpiAwarenessContext() };
        assert_eq!(source.visibility(), Visibility::Visible);
        let after = unsafe { GetThreadDpiAwarenessContext() };
        assert!(unsafe { AreDpiAwarenessContextsEqual(before, after) }.as_bool());
        window.show(SW_MINIMIZE);
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(source.visibility(), Visibility::Hidden);
        drain(&mut source, Duration::from_millis(300));
        window.set_color(RED);
        std::thread::sleep(Duration::from_millis(500));
        // Nothing new arrives while minimized, and that is not an error.
        assert_eq!(drain(&mut source, Duration::from_millis(500)), 0);

        window.show(SW_RESTORE);
        // A window minimized when painted is not repainted, so the first frame after the
        // restore shows the old content (seen on the CI runner). Delivery has resumed
        // when a frame with a color painted after the restore arrives. Repaint now and
        // then so a paint made before capture resumed cannot hide a working source, and
        // keep a log so a failure says what did arrive.
        let mut log = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut next_paint = Instant::now();
        let mut flip = false;
        let resumed = loop {
            if Instant::now() >= next_paint {
                flip = !flip;
                window.set_color(if flip { GREEN } else { RED });
                next_paint = Instant::now() + Duration::from_millis(500);
            }
            match source.poll_frame() {
                Ok(Some(f)) => {
                    let center = pixel(&f, f.width as usize / 2, f.height as usize / 2);
                    log.push(format!("{}x{} center {center:?}", f.width, f.height));
                    if [GREEN_BGRA, RED_BGRA].contains(&center) {
                        break Some(f);
                    }
                }
                Ok(None) => {}
                Err(e) => {
                    log.push(format!("error: {e}"));
                    break None;
                }
            }
            if Instant::now() > deadline {
                break None;
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        let (overflow, cropped) = source.dropped_frames();
        let resumed = resumed.unwrap_or_else(|| {
            panic!(
                "no frame with the new color after restoring; log {log:?}; dropped (overflow {overflow}, cropped \
                 {cropped}); surface {}x{} generation {:?}",
                source.surface().width,
                source.surface().height,
                source.surface().generation
            )
        });
        assert_eq!((resumed.width, resumed.height), (64, 48));
        assert_eq!(source.visibility(), Visibility::Visible);
    }

    #[test]
    fn a_destroyed_window_is_a_stale_reference() {
        let Some(window) = TestWindow::create(120, 120, 64, 48, SLATE) else {
            return;
        };
        let Some(mut source) = connect(&window) else {
            return;
        };
        wait_for(&mut source, "the first frame", |_| true);
        drop(window);
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match source.poll_frame() {
                Err(e) => {
                    assert_eq!(e.kind(), ErrorKind::StaleReference);
                    break;
                }
                Ok(_) => {
                    assert!(
                        Instant::now() < deadline,
                        "the window's end was not noticed"
                    );
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }
    }

    /// A window that was never shown: refused on both systems this has run on.
    #[test]
    fn a_window_windows_refuses_is_unsupported() {
        let Some(window) = TestWindow::create_never_shown(140, 140, 64, 48, SLATE) else {
            return;
        };
        match WgcSource::connect_window(window.hwnd()) {
            Err(e) => assert_eq!(e.kind(), ErrorKind::Unsupported, "{e}"),
            Ok(_) => panic!("a window that was never shown was captured"),
        }
    }

    /// Whether a tool window is accepted depends on the system (see the module notes), so
    /// neither answer is expected here. It has to be an honest one: refused as
    /// `unsupported`, or captured with the window's own pixels.
    #[test]
    fn a_tool_window_is_unsupported_or_captured_as_it_is() {
        let Some(window) = TestWindow::create_tool_window(160, 160, 64, 48, SLATE) else {
            return;
        };
        match WgcSource::connect_window(window.hwnd()) {
            Err(e) => assert_eq!(e.kind(), ErrorKind::Unsupported, "{e}"),
            Ok(mut source) => {
                let frame = wait_for(&mut source, "the painted tool window", |f| {
                    f.pixels.as_chunks::<4>().0.iter().all(|p| *p == SLATE_BGRA)
                });
                assert_eq!((frame.width, frame.height), (64, 48));
            }
        }
    }

    #[test]
    fn selected_display_validates_configuration_and_captures_primary() {
        let display = crate::displays::list()
            .unwrap()
            .displays
            .into_iter()
            .find(|d| d.primary)
            .expect("primary display");
        let mut changed = display;
        changed.bounds.width += 1;
        let error = match WgcSource::connect_display(changed) {
            Err(error) => error,
            Ok(_) => panic!("changed display geometry must be refused"),
        };
        assert_eq!(error.kind(), ErrorKind::StaleReference);
        let mut source = WgcSource::connect_display(display).expect("selected primary capture");
        let frame = wait_for(&mut source, "selected display frame", |_| true);
        assert_eq!(
            (frame.width, frame.height),
            (display.bounds.width, display.bounds.height)
        );
        let Target::SelectedMonitor(handle, _) = source.target else {
            panic!("selected monitor")
        };
        source.target = Target::SelectedMonitor(handle, changed);
        assert_eq!(
            source.poll_frame().unwrap_err().kind(),
            ErrorKind::StaleReference
        );
        source.target = Target::SelectedMonitor(handle, display);
        assert_eq!(source.visibility(), Visibility::Unknown);
        assert_eq!(
            source.poll_frame().unwrap_err().kind(),
            ErrorKind::StaleReference
        );
        assert!(source.shared.queue().frames.is_empty());

        for _ in 0..8 {
            let mut resized = WgcSource::connect_display(display).expect("selected capture");
            resized.shared.queue().resize_to = Some(ResizeRequest {
                width: 1,
                height: 1,
                stamp: CaptureStamp {
                    captured_at: qpc_nanos(),
                    sequence: 1,
                },
            });
            assert_eq!(
                resized.poll_frame().unwrap_err().kind(),
                ErrorKind::StaleReference
            );
            assert_eq!(
                resized.poll_frame().unwrap_err().kind(),
                ErrorKind::StaleReference
            );
        }
    }

    #[test]
    fn selected_display_size_mismatch_latches_stale_and_clears_pending_frames() {
        let shared = test_shared(WgcQueueConfig::default());
        let now = qpc_nanos();
        {
            let mut queue = shared.queue();
            queue.insert_frame(RawFrame {
                captured_at: now,
                capture_sequence: 1,
                queued_at: now,
                width: 1920,
                height: 1080,
                pixels: vec![0; 4],
            });
            queue.resize_to = Some(ResizeRequest {
                width: 1920,
                height: 1080,
                stamp: CaptureStamp {
                    captured_at: now,
                    sequence: 2,
                },
            });
        }

        let mut discarded = false;
        assert!(!shared.accept_content_size(
            0,
            &mut discarded,
            Some((1920, 1080)),
            SizeInt32 {
                Width: 32768,
                Height: 32768,
            },
        ));

        let pending = shared
            .queue()
            .take_pending(qpc_nanos(), WgcQueueConfig::default());
        assert!(pending.raw.is_none());
        assert_eq!(pending.resize, None);
        assert!(matches!(
            pending.fault.as_ref(),
            Some(CaptureFault::SelectedDisplayChanged)
        ));
    }

    #[test]
    fn selected_display_size_matcher_checks_expected_and_changed_geometry() {
        let shared = test_shared(WgcQueueConfig::default());
        let expected = Some((1920, 1080));
        assert!(selected_display_size_matches(
            expected,
            SizeInt32 {
                Width: 1920,
                Height: 1080,
            },
        ));
        assert!(!selected_display_size_matches(
            expected,
            SizeInt32 {
                Width: 32768,
                Height: 32768,
            },
        ));
        assert!(selected_display_size_matches(
            None,
            SizeInt32 {
                Width: 32768,
                Height: 32768,
            },
        ));
        let mut discarded = false;
        assert!(shared.accept_content_size(
            0,
            &mut discarded,
            expected,
            SizeInt32 {
                Width: 1920,
                Height: 1080,
            },
        ));
        assert!(shared.accept_content_size(
            0,
            &mut discarded,
            None,
            SizeInt32 {
                Width: 32768,
                Height: 32768,
            },
        ));
        assert!(shared.queue().fault.is_none());
    }

    #[test]
    fn retired_callbacks_cannot_change_the_current_queue_or_timestamp() {
        let shared = test_shared(WgcQueueConfig::default());
        let retired_epoch = shared.current_epoch();
        let old_time = qpc_nanos();
        let mut stale_callback_discarded = false;
        let old_stamp = shared
            .note_capture_time(retired_epoch, &mut stale_callback_discarded, old_time)
            .expect("active old stream");
        let stale_reservation = shared
            .reserve_frame(
                retired_epoch,
                old_stamp,
                4,
                4,
                (1, 1),
                &mut stale_callback_discarded,
            )
            .unwrap();
        let current_epoch = shared.advance_epoch().unwrap();
        let mut current_discarded = false;
        let size = SizeInt32 {
            Width: 64,
            Height: 48,
        };
        let current_time = old_time.saturating_add(1);
        let current_stamp = shared
            .note_capture_time(current_epoch, &mut current_discarded, current_time)
            .expect("active new stream");
        let current_reservation = shared
            .reserve_frame(
                current_epoch,
                current_stamp,
                4,
                4,
                (64, 48),
                &mut current_discarded,
            )
            .unwrap();
        shared.commit_read(
            current_epoch,
            &mut current_discarded,
            current_stamp,
            size,
            Read::Frame {
                pixels: vec![0, 1, 2, 3],
                reservation: current_reservation,
            },
        );

        // A retired event is counted once even if several of its guarded paths notice it.
        // This models an event with no frame available as well as a late callback that
        // already popped a frame before the restart.
        shared.commit_read(
            retired_epoch,
            &mut stale_callback_discarded,
            old_stamp,
            SizeInt32 {
                Width: 1,
                Height: 1,
            },
            Read::Frame {
                pixels: vec![9, 9, 9, 9],
                reservation: stale_reservation,
            },
        );
        assert!(
            shared
                .callback_queue(retired_epoch, &mut stale_callback_discarded)
                .is_none()
        );
        assert!(
            shared
                .callback_queue(retired_epoch, &mut stale_callback_discarded)
                .is_none()
        );
        assert!(!shared.accept_content_size(
            retired_epoch,
            &mut stale_callback_discarded,
            Some((64, 48)),
            SizeInt32 {
                Width: 80,
                Height: 60,
            },
        ));
        shared.commit_read(
            retired_epoch,
            &mut stale_callback_discarded,
            CaptureStamp {
                captured_at: old_time.saturating_add(48),
                ..old_stamp
            },
            SizeInt32 {
                Width: 80,
                Height: 60,
            },
            Read::QueueDropped,
        );
        shared.commit_read(
            retired_epoch,
            &mut stale_callback_discarded,
            CaptureStamp {
                captured_at: 99,
                ..old_stamp
            },
            SizeInt32 {
                Width: 80,
                Height: 60,
            },
            Read::Cropped,
        );
        shared.commit_read(
            retired_epoch,
            &mut stale_callback_discarded,
            CaptureStamp {
                captured_at: 100,
                ..old_stamp
            },
            size,
            Read::SelectedDisplayChanged,
        );
        shared.record_read_fault(
            retired_epoch,
            &mut stale_callback_discarded,
            &windows::core::Error::from(windows::Win32::Foundation::E_FAIL),
        );

        let queue = shared.queue();
        assert_eq!(queue.frames.len(), 1);
        assert_eq!(queue.frames.front().unwrap().captured_at, current_time);
        assert_eq!(queue.dropped_overflow, 0);
        assert_eq!(queue.dropped_cropped, 0);
        assert_eq!(queue.resize_to, None);
        assert!(queue.fault.is_none());
        assert_eq!(queue.retired_callbacks, 1);
        assert_eq!(shared.newest.load(Ordering::SeqCst), current_time);
    }

    #[test]
    fn shutdown_callbacks_are_not_counted_as_retired_stream_callbacks() {
        let shared = test_shared(WgcQueueConfig::default());
        let epoch = shared.current_epoch();
        shared.close_source();
        let mut discarded = false;
        assert!(shared.callback_queue(epoch, &mut discarded).is_none());
        assert_eq!(shared.queue().retired_callbacks, 0);
    }

    #[test]
    fn selected_display_staging_size_cannot_exceed_authorized_geometry() {
        assert!(!staging_exceeds_expected_size(
            Some((1920, 1080)),
            (1920, 1080)
        ));
        assert!(staging_exceeds_expected_size(
            Some((1920, 1080)),
            (32768, 1080)
        ));
        assert!(staging_exceeds_expected_size(
            Some((1920, 1080)),
            (1920, 32768)
        ));
        assert!(!staging_exceeds_expected_size(None, (32768, 32768)));
    }

    #[test]
    fn the_primary_monitor_shows_a_window_at_its_screen_position() {
        // Away from the other tests' windows (all within 0..210 on both axes).
        let teal = rgb(0x12, 0xab, 0x34);
        let teal_bgra = [0x34, 0xab, 0x12, 0xff];
        let plum = rgb(0x80, 0x20, 0x60);
        let plum_bgra = [0x60, 0x20, 0x80, 0xff];
        // Topmost: a monitor capture shows what is on screen, and on the CI runner a
        // console window (background 12, 12, 12) covers ordinary new windows there.
        let Some(window) = TestWindow::create_topmost(600, 400, 64, 48, teal) else {
            return;
        };
        let mut source = match WgcSource::connect_primary_monitor() {
            Ok(source) => source,
            Err(e) if !required() => {
                eprintln!("skipped: {e}");
                return;
            }
            Err(e) => panic!("cannot capture the primary monitor: {e}"),
        };
        assert_eq!(source.visibility(), Visibility::Visible);
        assert_eq!(
            source.surface().capabilities.delivery,
            Delivery::ChangeDriven
        );

        // The monitor is change-driven and its first frame can predate the window's
        // first paint, so repaint now and then to make sure frames keep coming. Every
        // frame is logged so a failure says what the monitor frames contained.
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut next_paint = Instant::now();
        let mut flip = false;
        let mut log = Vec::new();
        let (frame, want) = loop {
            if Instant::now() >= next_paint {
                flip = !flip;
                window.set_color(if flip { plum } else { teal });
                next_paint = Instant::now() + Duration::from_millis(300);
            }
            if let Some(f) = source.poll_frame().expect("poll failed") {
                // The window's centre is at screen (632, 424); the primary monitor
                // starts at (0, 0).
                let at = (f.width > 632 && f.height > 424).then(|| pixel(&f, 632, 424));
                // Where the window's colours actually are in the frame, if anywhere.
                let mut found: Option<(u32, u32, u32, u32)> = None;
                for y in 0..f.height {
                    for x in 0..f.width {
                        let px = pixel(&f, x as usize, y as usize);
                        if px == teal_bgra || px == plum_bgra {
                            found = Some(match found {
                                None => (x, y, x, y),
                                Some((x0, y0, x1, y1)) => {
                                    (x0.min(x), y0.min(y), x1.max(x), y1.max(y))
                                }
                            });
                        }
                    }
                }
                // How much of the frame differs from its top-left pixel, to tell a
                // blank monitor image from one that merely lacks this window.
                let base = pixel(&f, 0, 0);
                let mut other: Option<(u32, u32, u32, u32)> = None;
                let mut colours = std::collections::BTreeSet::new();
                for y in (0..f.height).step_by(4) {
                    for x in (0..f.width).step_by(4) {
                        let px = pixel(&f, x as usize, y as usize);
                        if colours.len() < 64 {
                            colours.insert(px);
                        }
                        if px != base {
                            other = Some(match other {
                                None => (x, y, x, y),
                                Some((x0, y0, x1, y1)) => {
                                    (x0.min(x), y0.min(y), x1.max(x), y1.max(y))
                                }
                            });
                        }
                    }
                }
                log.push(format!(
                    "{}x{} at(632,424)={at:?} window colours in {found:?}; base {base:?}, \
                     other pixels in {other:?}, {} colours sampled",
                    f.width,
                    f.height,
                    colours.len()
                ));
                if log.len() > 6 {
                    log.remove(1);
                }
                match at {
                    Some(px) if px == teal_bgra || px == plum_bgra => break (f, px),
                    _ => {}
                }
            }
            assert!(
                Instant::now() < deadline,
                "no monitor frame showed the window; window rect {:?}; frames (first and last 5): {log:?}",
                window.screen_rect()
            );
            std::thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(
            (frame.width, frame.height),
            (source.surface().width, source.surface().height)
        );
        // Just inside the window's corners the colour is the window's; just outside it
        // is not.
        assert_eq!(pixel(&frame, 601, 401), want, "frames: {log:?}");
        assert_eq!(pixel(&frame, 662, 446), want, "frames: {log:?}");
        assert_ne!(
            pixel(&frame, 598, 398),
            want,
            "the window is larger than drawn"
        );
    }

    #[test]
    fn a_missing_window_is_a_stale_reference() {
        match WgcSource::connect_window(0x7fff_fff0) {
            Err(e) => assert_eq!(e.kind(), ErrorKind::StaleReference),
            Ok(_) => panic!("a window that does not exist was captured"),
        }
    }
}
