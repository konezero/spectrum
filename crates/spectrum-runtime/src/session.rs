//! One session observes one surface. It owns the capture source, feeds the lease
//! pool and the history, and releases everything on close or drop.
//!
//! Closing releases capture resources only; it never closes the observed window.
//! Concurrent access to the history from other threads arrives with the daemon
//! phase; for now only the lease pool handle can be shared while a session runs.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use spectrum_contracts::{
    ErrorKind, FrameId, Generation, Image, MonotonicNanos, ObservationRef, Rect, SpectrumError,
    Surface, TimeSource, Visibility,
};
use spectrum_horizon::CaptureSource;

use crate::history::{
    Activity, ChangedFrames, Changes, Coverage, History, HistoryConfig, MotionRegionActivity,
    Response, ScopedResponse,
};
use crate::lease::{Lease, LeasePool, Offer, PoolStats};
use crate::track::{ComponentScope, ComponentTracks, FrameTracks};

/// Limits for a session. The defaults are hypotheses until measured.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionConfig {
    pub lease_slots: usize,
    pub history: HistoryConfig,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            lease_slots: 3,
            history: HistoryConfig::default(),
        }
    }
}

/// Cooperative cancellation. Cheap to clone; all clones share one flag.
#[derive(Clone, Default)]
pub struct CancelToken(Arc<AtomicBool>);

impl CancelToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

/// What one [`Session::pump`] step did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pump {
    /// The source had no new frame. Normal for a change-driven source on a static screen.
    Idle,
    /// The frame was recorded in the history; `offer` says what the lease pool did with it.
    Recorded { frame: FrameId, offer: Offer },
    /// The frame was discarded without changing any state. The session keeps running.
    Rejected(SpectrumError),
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SessionStats {
    pub polls: u64,
    pub idle_polls: u64,
    pub frames_recorded: u64,
    pub frames_rejected: u64,
    pub generation_changes: u64,
}

/// How many recent capture-to-available latencies are kept for the percentiles.
pub const LATENCY_WINDOW: usize = 256;

/// Capture-to-available latency: from a frame's capture time to the moment the
/// session recorded it, both on the backend's clock.
///
/// Only frames with a real capture time are measured. A receive-time frame (X11) was
/// stamped when it arrived, so its latency is unknown, not zero; it is counted in
/// `unmeasurable`. Windows timestamps can be ahead of the arrival clock by up to one
/// refresh period (measured on the CI runner), so latencies there are biased low by up
/// to about 16 ms and never negative.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LatencySummary {
    /// Frames measured since the session started.
    pub measured: u64,
    /// Frames recorded without a capture time.
    pub unmeasurable: u64,
    /// How many of the most recent measurements the percentiles cover.
    pub window: usize,
    pub p50_nanos: Option<u64>,
    pub p95_nanos: Option<u64>,
    pub max_nanos: Option<u64>,
}

/// A snapshot for diagnostics. Pool and history share frame buffers, so the two
/// byte counts are reported separately and must not be added together.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Diagnostics {
    pub session: SessionStats,
    pub pool: PoolStats,
    pub pool_bytes: usize,
    pub history: Coverage,
    pub history_bytes: usize,
    pub latency: LatencySummary,
}

/// Whether capture itself is working. This is separate from whether frames arrive:
/// a static or hidden surface delivers none while capture is fine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptureState {
    /// Not polled yet.
    Starting,
    /// The last poll succeeded, with or without a frame.
    Alive,
    /// The last poll failed. The session stays open; a later successful poll makes it
    /// alive again.
    Failed(SpectrumError),
    Closed,
}

/// Frame age and capture liveness, reported separately. Times are on the backend's
/// clock as of `freshness()`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Freshness {
    pub capture: CaptureState,
    /// Whether the surface can be seen. `Hidden` explains an ageing frame as a pause;
    /// `Visible` with an ageing frame means nothing changed.
    pub surface: Visibility,
    /// The newest frame, which is the current content of the surface as far as is known.
    pub newest_frame: Option<FrameId>,
    /// How long ago the newest frame was captured.
    pub newest_frame_age_nanos: Option<u64>,
    /// How long ago capture was last polled successfully. A large value with a live
    /// capture means nobody is pumping the session.
    pub since_last_poll_nanos: Option<u64>,
}

pub struct Session {
    source: Option<Box<dyn CaptureSource + Send>>,
    pool: LeasePool,
    history: History,
    generation: Generation,
    stats: SessionStats,
    capture: CaptureState,
    last_good_poll: Option<MonotonicNanos>,
    latencies: VecDeque<u64>,
    latency_measured: u64,
    latency_unmeasurable: u64,
    component_tracks: ComponentTracks,
}

fn closed_error() -> SpectrumError {
    SpectrumError::new(ErrorKind::StaleReference, "the session is closed")
}

impl Session {
    /// Starts observing the source's surface.
    pub fn attach(source: impl CaptureSource + Send + 'static, config: SessionConfig) -> Self {
        let generation = source.surface().generation;
        Self {
            source: Some(Box::new(source)),
            pool: LeasePool::new(config.lease_slots, generation),
            history: History::new(config.history),
            generation,
            stats: SessionStats::default(),
            capture: CaptureState::Starting,
            last_good_poll: None,
            latencies: VecDeque::with_capacity(LATENCY_WINDOW),
            latency_measured: 0,
            latency_unmeasurable: 0,
            component_tracks: ComponentTracks::default(),
        }
    }

    /// The surface as currently described by the backend.
    pub fn surface(&self) -> Result<Surface, SpectrumError> {
        self.source
            .as_ref()
            .map(|s| s.surface().clone())
            .ok_or_else(closed_error)
    }

    /// Backend-reported cumulative loss and lifecycle diagnostics; `None` means unavailable or closed.
    pub fn capture_drops(&self) -> Option<spectrum_horizon::CaptureDrops> {
        self.source
            .as_ref()
            .and_then(|source| source.capture_drops())
    }

    /// A shareable handle to the lease pool, usable while the session runs on another thread.
    pub fn pool(&self) -> LeasePool {
        self.pool.clone()
    }

    /// Leases the latest frame for the caller-selected, nonzero TTL.
    ///
    /// The pool bounds outstanding lease handles by its slot count. Call
    /// [`Lease::with_frame`] to read; frame pixels are held strongly only for the
    /// duration of that callback. An active read pins its slot until it returns.
    pub fn latest_for(&self, ttl: Duration) -> Result<Option<Lease>, SpectrumError> {
        self.pool.latest_for(ttl)
    }

    /// The history, after applying time-based expiry as of the source's current time.
    /// Time alone expires frames, so a static screen cannot keep an expired frame
    /// visible just because no newer frame has arrived to push it out.
    pub fn history(&mut self) -> &History {
        self.expire();
        &self.history
    }

    /// Reference the newest retained frame, without transferring its pixels.
    pub fn newest_observation(&mut self) -> Option<ObservationRef> {
        self.history().newest().map(|frame| ObservationRef {
            surface: frame.meta.surface,
            frame: frame.meta.id,
            generation: frame.meta.generation,
            captured_at: frame.meta.captured_at,
        })
    }

    /// Drops the pixels of every frame but the newest (see [`History::forget_older`]).
    /// A frame still leased from the pool stays until its lease is released.
    pub fn forget_older(&mut self) {
        self.history.forget_older();
    }

    /// Copies part of a frame, in memory and exactly as captured: no files, no
    /// conversion, no scaling. `frame` defaults to the newest frame, `region` to the
    /// whole frame. The region is in that frame's own pixel coordinates, so for a frame
    /// from before a resize it is in the old surface's coordinates; the image says
    /// which frame it came from.
    ///
    /// Errors: `stale_reference` if the session is closed or the id was never seen,
    /// `expired_frame` if the frame is no longer retained, `busy` if no frame has been
    /// captured yet, `invalid_argument` for an empty or out-of-bounds region, and
    /// `quota_exceeded` if the region has more than `max_pixels` pixels. When the
    /// latest capture poll failed, an implicit current-frame request returns that
    /// failure; an explicitly identified retained frame remains a historical read.
    pub fn image(
        &mut self,
        frame: Option<FrameId>,
        region: Option<Rect>,
        max_pixels: Option<usize>,
    ) -> Result<Image, SpectrumError> {
        if self.is_closed() {
            return Err(closed_error());
        }
        if frame.is_none()
            && let CaptureState::Failed(error) = &self.capture
        {
            return Err(error.clone());
        }
        self.expire();
        let frame = match frame {
            Some(id) => self.history.frame(id)?,
            None => self.history.newest().ok_or_else(|| {
                SpectrumError::new(ErrorKind::Busy, "no frame has been captured yet")
            })?,
        };
        let region = region.unwrap_or_else(|| frame.bounds());
        spectrum_photon::crop(&frame, region, max_pixels)
    }

    /// The held frames in which `region` changed (see [`History::changed_frames`]).
    pub fn changed_frames(
        &mut self,
        since: Option<FrameId>,
        region: Option<Rect>,
    ) -> Result<ChangedFrames, SpectrumError> {
        if self.is_closed() {
            return Err(closed_error());
        }
        self.expire();
        self.history.changed_frames(since, region)
    }

    /// When and where `region` moved (see [`History::motion_since`]), and the source's
    /// time now, to count back from.
    pub fn motion_since(
        &mut self,
        since: Option<FrameId>,
        region: Option<Rect>,
        gap_ns: u64,
    ) -> Result<(Activity, MonotonicNanos), SpectrumError> {
        let now = self.source.as_ref().ok_or_else(closed_error)?.now();
        self.expire();
        Ok((self.history.motion_since(since, region, gap_ns)?, now))
    }

    pub fn motion_until(
        &mut self,
        since: Option<FrameId>,
        until: FrameId,
        region: Option<Rect>,
        gap_ns: u64,
    ) -> Result<(Activity, MonotonicNanos), SpectrumError> {
        let now = self.source.as_ref().ok_or_else(closed_error)?.now();
        self.expire();
        Ok((
            self.history
                .motion_until(since, Some(until), region, gap_ns)?,
            now,
        ))
    }

    /// Query several regions against one expiry and source-clock snapshot.
    ///
    /// The history is expired once before any region is evaluated. In particular, a
    /// default baseline (`since: None`) cannot move between regions if the query crosses
    /// the history's age limit. Each result retains its own motion cursor and unchanged
    /// sample evidence.
    pub fn motion_regions_until(
        &mut self,
        since: Option<FrameId>,
        until: Option<FrameId>,
        regions: &[Option<Rect>],
        gap_ns: u64,
        mut is_cancelled: impl FnMut() -> bool,
    ) -> Result<(Vec<MotionRegionActivity>, MonotonicNanos), SpectrumError> {
        if is_cancelled() {
            return Err(SpectrumError::new(
                ErrorKind::Cancelled,
                "the grouped motion request was cancelled",
            ));
        }
        let now = self.source.as_ref().ok_or_else(closed_error)?.now();
        self.history.evict(now);
        let mut results = Vec::with_capacity(regions.len());
        for region in regions {
            if is_cancelled() {
                return Err(SpectrumError::new(
                    ErrorKind::Cancelled,
                    "the grouped motion request was cancelled",
                ));
            }
            results.push(self.history.motion_until_with_unchanged_samples(
                since,
                until,
                *region,
                gap_ns,
                &mut is_cancelled,
            )?);
        }
        Ok((results, now))
    }

    /// The capture source's time now, the timebase of frames' capture times. `None`
    /// when the session is closed.
    pub fn now(&self) -> Option<MonotonicNanos> {
        self.source.as_ref().map(|s| s.now())
    }

    /// Time of the latest successful capture poll in the source's monotonic timebase.
    pub fn last_successful_poll(&self) -> Option<MonotonicNanos> {
        self.last_good_poll
    }

    /// How `region` answered something sent at `sent` (see [`History::response_to`]),
    /// and the source's time now.
    pub fn response_to(
        &mut self,
        before: FrameId,
        sent: MonotonicNanos,
        region: Option<Rect>,
        gap_ns: u64,
    ) -> Result<(Response, MonotonicNanos), SpectrumError> {
        let now = self.source.as_ref().ok_or_else(closed_error)?.now();
        self.expire();
        let response = self.history.response_to(before, sent, region, gap_ns)?;
        Ok((response, now))
    }

    /// The whole surface's answer outside prior activity (see
    /// [`History::response_outside_prior_activity`]), after the same expiry as
    /// [`Session::response_to`].
    pub fn response_outside_prior_activity(
        &mut self,
        before: FrameId,
        sent: MonotonicNanos,
        gap_ns: u64,
        lookback_ns: u64,
    ) -> Result<Option<ScopedResponse>, SpectrumError> {
        self.source.as_ref().ok_or_else(closed_error)?;
        self.expire();
        self.history
            .response_outside_prior_activity(before, sent, gap_ns, lookback_ns)
    }

    /// What changed in `region` after the frame `since` (see
    /// [`History::changes_since`]), and for how long the region has now been unchanged,
    /// in nanoseconds. A hidden surface delivers no frames, so check
    /// [`Session::freshness`] before taking quiet for stillness.
    pub fn changes_since(
        &mut self,
        since: FrameId,
        region: Option<Rect>,
    ) -> Result<(Changes, u64), SpectrumError> {
        let now = self.source.as_ref().ok_or_else(closed_error)?.now();
        self.expire();
        let changes = self.history.changes_since(since, region)?;
        let quiet = now.0.saturating_sub(changes.unchanged_since.0);
        Ok((changes, quiet))
    }

    /// [`Session::changes_since`] with the distinct changed diff tiles (see
    /// [`History::changed_tiles_since`]).
    pub fn changed_tiles_since(
        &mut self,
        since: FrameId,
        region: Option<Rect>,
    ) -> Result<(Changes, Vec<Rect>), SpectrumError> {
        self.source.as_ref().ok_or_else(closed_error)?;
        self.expire();
        self.history.changed_tiles_since(since, region)
    }

    /// Applies the history's age limits as of the source's `now()`.
    fn expire(&mut self) {
        if let Some(source) = &self.source {
            self.history.evict(source.now());
        }
    }

    pub fn is_closed(&self) -> bool {
        self.source.is_none()
    }

    /// Polls the source once and records what it delivers.
    ///
    /// `Err` means the session cannot continue: the backend failed (for example
    /// permission was revoked) or the session is closed. A bad frame is not an
    /// error; it is reported as [`Pump::Rejected`] and counted.
    pub fn pump(&mut self) -> Result<Pump, SpectrumError> {
        let source = self.source.as_mut().ok_or_else(closed_error)?;
        self.stats.polls += 1;
        let polled = source.poll_frame();
        let now = source.now();
        let polled = match polled {
            Ok(polled) => {
                self.capture = CaptureState::Alive;
                self.last_good_poll = Some(now);
                polled
            }
            Err(e) => {
                self.capture = CaptureState::Failed(e.clone());
                return Err(e);
            }
        };
        let Some(frame) = polled else {
            self.stats.idle_polls += 1;
            // No frame arrived, but time did pass: expire what has aged out.
            self.expire();
            return Ok(Pump::Idle);
        };

        if frame.meta.generation < self.generation {
            self.stats.frames_rejected += 1;
            return Ok(Pump::Rejected(SpectrumError::new(
                ErrorKind::StaleReference,
                format!(
                    "frame is from generation {} but the surface is at {}",
                    frame.meta.generation.0, self.generation.0
                ),
            )));
        }

        let frame = Arc::new(frame);
        let id = frame.meta.id;
        // The history validates ordering and comparability first, so a rejected
        // frame never reaches the lease pool.
        if let Err(e) = self.history.push(Arc::clone(&frame)) {
            self.stats.frames_rejected += 1;
            return Ok(Pump::Rejected(e));
        }
        if frame.meta.generation > self.generation {
            self.generation = frame.meta.generation;
            self.pool.begin_generation(self.generation);
            self.stats.generation_changes += 1;
        }
        self.record_latency(frame.meta.time_source, frame.meta.captured_at, now);
        let offer = self.pool.offer(frame);
        self.stats.frames_recorded += 1;
        self.expire();
        Ok(Pump::Recorded { frame: id, offer })
    }

    /// Pumps every `interval` until cancelled. Returns `Ok` when cancelled and the
    /// first `Err` from [`Session::pump`] otherwise. Cancellation takes effect within
    /// one interval. The session stays open afterwards; call [`Session::close`].
    pub fn run(&mut self, cancel: &CancelToken, interval: Duration) -> Result<(), SpectrumError> {
        while !cancel.is_cancelled() {
            self.pump()?;
            std::thread::sleep(interval);
        }
        Ok(())
    }

    fn record_latency(
        &mut self,
        source: TimeSource,
        captured_at: MonotonicNanos,
        now: MonotonicNanos,
    ) {
        if source != TimeSource::Capture {
            self.latency_unmeasurable += 1;
            return;
        }
        if self.latencies.len() == LATENCY_WINDOW {
            self.latencies.pop_front();
        }
        self.latencies
            .push_back(now.0.saturating_sub(captured_at.0));
        self.latency_measured += 1;
    }

    fn latency(&self) -> LatencySummary {
        let mut sorted: Vec<u64> = self.latencies.iter().copied().collect();
        sorted.sort_unstable();
        let at = |q: f64| {
            (!sorted.is_empty()).then(|| sorted[((sorted.len() - 1) as f64 * q).round() as usize])
        };
        LatencySummary {
            measured: self.latency_measured,
            unmeasurable: self.latency_unmeasurable,
            window: sorted.len(),
            p50_nanos: at(0.5),
            p95_nanos: at(0.95),
            max_nanos: sorted.last().copied(),
        }
    }

    /// Frame age and whether capture is alive, as of the backend's current time.
    pub fn freshness(&self) -> Freshness {
        let Some(source) = &self.source else {
            return Freshness {
                capture: CaptureState::Closed,
                surface: Visibility::Unknown,
                newest_frame: None,
                newest_frame_age_nanos: None,
                since_last_poll_nanos: None,
            };
        };
        let now = source.now();
        let newest = self.history.newest();
        Freshness {
            capture: self.capture.clone(),
            surface: source.visibility(),
            newest_frame: newest.as_ref().map(|f| f.meta.id),
            newest_frame_age_nanos: newest.map(|f| now.0.saturating_sub(f.meta.captured_at.0)),
            since_last_poll_nanos: self.last_good_poll.map(|t| now.0.saturating_sub(t.0)),
        }
    }

    pub fn diagnostics(&self) -> Diagnostics {
        Diagnostics {
            session: self.stats,
            pool: self.pool.stats(),
            pool_bytes: self.pool.bytes_in_use(),
            history: self.history.coverage(),
            history_bytes: self.history.bytes_in_use(),
            latency: self.latency(),
        }
    }

    /// Links contrast components measured in `frame` of this session's surface to the
    /// earlier calls with the same `scope` (see [`ComponentTracks::track`]). The
    /// tracks belong to this session: a new session starts with none, and closing or
    /// dropping the session ends them. A frame of a newer generation ends every
    /// earlier track of its scope with [`crate::LostReason::GenerationChanged`]; an older
    /// generation is `stale_reference`.
    ///
    /// Errors: `stale_reference` if the session is closed or `generation` is older
    /// than the surface's current one, otherwise as [`ComponentTracks::track`].
    pub fn track_components(
        &mut self,
        scope: ComponentScope,
        generation: Generation,
        frame: FrameId,
        bounds: &[Rect],
    ) -> Result<FrameTracks, SpectrumError> {
        let surface = self.surface()?.id;
        if generation < self.generation {
            return Err(SpectrumError::new(
                ErrorKind::StaleReference,
                format!(
                    "components are from generation {} but the surface is at {}",
                    generation.0, self.generation.0
                ),
            ));
        }
        self.component_tracks
            .track(surface, scope, generation, frame, bounds)
    }

    /// This session's component tracks, for diagnostics.
    pub fn component_tracks(&self) -> &ComponentTracks {
        &self.component_tracks
    }

    /// Releases the capture source, the lease pool, the history and the component
    /// tracks. Outstanding leases become stale. Idempotent. Also runs on drop.
    pub fn close(&mut self) {
        // Invalidate every shared pool handle before capture teardown can take time.
        self.pool.close();
        self.source = None;
        self.capture = CaptureState::Closed;
        self.history.clear();
        self.component_tracks.clear();
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use spectrum_contracts::{
        Delivery, Frame, FrameMeta, MonotonicNanos, PixelFormat, SurfaceId, TimeSource, Visibility,
    };
    use spectrum_horizon::synthetic::SyntheticSource;
    use std::collections::VecDeque;
    use std::sync::Mutex;

    const FRAME_BYTES: usize = 8 * 8 * 4;
    const MS: u64 = 1_000_000;
    const LEASE_TTL: Duration = Duration::from_secs(60);

    fn latest(session: &Session) -> Lease {
        session
            .latest_for(LEASE_TTL)
            .unwrap()
            .expect("session has a latest frame")
    }

    struct PoolDropProbe {
        source: SyntheticSource,
        pool: Arc<Mutex<Option<LeasePool>>>,
        pool_was_open_during_drop: Arc<AtomicBool>,
    }

    impl CaptureSource for PoolDropProbe {
        fn surface(&self) -> &Surface {
            self.source.surface()
        }

        fn now(&self) -> MonotonicNanos {
            self.source.now()
        }

        fn poll_frame(&mut self) -> Result<Option<Frame>, SpectrumError> {
            self.source.poll_frame()
        }

        fn visibility(&self) -> Visibility {
            self.source.visibility()
        }
    }

    impl Drop for PoolDropProbe {
        fn drop(&mut self) {
            let pool = self.pool.lock().unwrap().clone();
            if let Some(pool) = pool {
                let reopened = pool.latest_for(LEASE_TTL).unwrap().is_some();
                self.pool_was_open_during_drop
                    .store(reopened, Ordering::SeqCst);
            }
        }
    }

    fn frame(id: u64, generation: u64) -> Frame {
        Frame {
            meta: FrameMeta {
                id: FrameId(id),
                surface: SurfaceId(1),
                generation: Generation(generation),
                captured_at: MonotonicNanos(id * 33 * MS),
                time_source: TimeSource::Capture,
            },
            width: 8,
            height: 8,
            format: PixelFormat::Rgba8,
            pixels: vec![id as u8; FRAME_BYTES],
        }
    }

    /// Replays a fixed script of poll results.
    struct Scripted {
        surface: Surface,
        script: VecDeque<Result<Option<Frame>, SpectrumError>>,
        now: MonotonicNanos,
        visibility: Visibility,
    }

    impl Scripted {
        fn new(script: Vec<Result<Option<Frame>, SpectrumError>>) -> Self {
            Self {
                surface: SyntheticSource::new(8, 8, Delivery::Polled)
                    .surface()
                    .clone(),
                script: script.into(),
                now: MonotonicNanos(0),
                visibility: Visibility::Unknown,
            }
        }

        fn frames(frames: Vec<Frame>) -> Self {
            Self::new(frames.into_iter().map(|f| Ok(Some(f))).collect())
        }
    }

    impl CaptureSource for Scripted {
        fn surface(&self) -> &Surface {
            &self.surface
        }

        fn now(&self) -> MonotonicNanos {
            self.now
        }

        fn visibility(&self) -> Visibility {
            self.visibility
        }

        fn poll_frame(&mut self) -> Result<Option<Frame>, SpectrumError> {
            match self.script.pop_front() {
                None => Ok(None),
                Some(Ok(Some(f))) => {
                    self.surface.generation = self.surface.generation.max(f.meta.generation);
                    self.now = self.now.max(f.meta.captured_at);
                    Ok(Some(f))
                }
                Some(other) => other,
            }
        }
    }

    fn kind<T: std::fmt::Debug>(r: Result<T, SpectrumError>) -> ErrorKind {
        r.unwrap_err().kind()
    }

    #[test]
    fn pump_feeds_the_pool_and_the_history() {
        let mut s = Session::attach(
            SyntheticSource::new(8, 8, Delivery::Polled),
            SessionConfig::default(),
        );
        for _ in 0..3 {
            assert!(matches!(s.pump().unwrap(), Pump::Recorded { .. }));
        }
        let lease = latest(&s);
        assert_eq!(lease.with_frame(|frame| frame.meta.id).unwrap(), FrameId(3));
        assert!(s.history().summary(FrameId(1)).is_ok());
        let d = s.diagnostics();
        assert_eq!(d.session.frames_recorded, 3);
        assert_eq!(d.pool.accepted, 3);
        assert_eq!(d.history.newest, Some(FrameId(3)));
    }

    #[test]
    fn newest_observation_is_bound_to_the_captured_frame_and_closed_session() {
        let mut session = Session::attach(
            SyntheticSource::new(8, 8, Delivery::Polled),
            SessionConfig::default(),
        );
        assert_eq!(session.newest_observation(), None);
        session.pump().unwrap();
        let reference = session.newest_observation().unwrap();
        let image = session.image(Some(reference.frame), None, None).unwrap();
        assert_eq!(reference.surface, image.source.surface);
        assert_eq!(reference.generation, image.source.generation);
        assert_eq!(reference.captured_at, image.source.captured_at);
        session.close();
        assert_eq!(session.newest_observation(), None);
        assert_eq!(
            kind(session.image(Some(reference.frame), None, None)),
            ErrorKind::StaleReference
        );
    }

    #[test]
    fn a_static_change_driven_surface_is_idle_not_an_error() {
        let mut s = Session::attach(
            SyntheticSource::new(8, 8, Delivery::ChangeDriven),
            SessionConfig::default(),
        );
        assert!(matches!(s.pump().unwrap(), Pump::Recorded { .. }));
        assert_eq!(s.pump().unwrap(), Pump::Idle);
        assert_eq!(s.diagnostics().session.idle_polls, 1);
    }

    #[test]
    fn a_new_generation_stales_old_leases_and_starts_a_fresh_diff_chain() {
        let mut s = Session::attach(
            Scripted::frames(vec![frame(1, 1), frame(2, 1), frame(3, 2)]),
            SessionConfig::default(),
        );
        s.pump().unwrap();
        s.pump().unwrap();
        let old = latest(&s);
        s.pump().unwrap();

        assert_eq!(s.diagnostics().session.generation_changes, 1);
        assert_eq!(kind(old.with_frame(|_| ())), ErrorKind::StaleReference);
        assert_eq!(
            latest(&s).with_frame(|frame| frame.meta.id).unwrap(),
            FrameId(3)
        );
        assert!(s.history().summary(FrameId(3)).unwrap().diff.is_none());
        assert_eq!(s.surface().unwrap().generation, Generation(2));
    }

    #[test]
    fn a_frame_from_an_older_generation_is_rejected() {
        let mut s = Session::attach(
            Scripted::frames(vec![frame(1, 2), frame(2, 1)]),
            SessionConfig::default(),
        );
        s.pump().unwrap();
        match s.pump().unwrap() {
            Pump::Rejected(e) => assert_eq!(e.kind(), ErrorKind::StaleReference),
            other => panic!("expected a rejection, got {other:?}"),
        }
        assert_eq!(
            latest(&s).with_frame(|frame| frame.meta.id).unwrap(),
            FrameId(1)
        );
        assert_eq!(s.diagnostics().session.frames_rejected, 1);
    }

    #[test]
    fn an_out_of_order_frame_is_rejected_and_never_reaches_the_pool() {
        let mut s = Session::attach(
            Scripted::frames(vec![frame(2, 1), frame(1, 1)]),
            SessionConfig::default(),
        );
        s.pump().unwrap();
        assert!(matches!(s.pump().unwrap(), Pump::Rejected(_)));
        let d = s.diagnostics();
        assert_eq!(d.pool.accepted, 1);
        assert_eq!(
            latest(&s).with_frame(|frame| frame.meta.id).unwrap(),
            FrameId(2)
        );
        assert_eq!(d.session.frames_recorded, 1);
    }

    #[test]
    fn a_backend_failure_stops_the_session_and_is_reported_not_swallowed() {
        let err = SpectrumError::new(ErrorKind::PermissionDenied, "capture permission revoked");
        let mut s = Session::attach(
            Scripted::new(vec![Ok(Some(frame(1, 1))), Err(err.clone())]),
            SessionConfig::default(),
        );
        s.pump().unwrap();
        assert_eq!(s.pump().unwrap_err(), err);

        let mut running = Session::attach(
            Scripted::new(vec![Err(err.clone())]),
            SessionConfig::default(),
        );
        let out = running.run(&CancelToken::new(), Duration::from_millis(1));
        assert_eq!(out.unwrap_err(), err);
    }

    #[test]
    fn history_keeps_recording_when_every_pool_slot_is_leased() {
        let mut s = Session::attach(
            Scripted::frames(vec![frame(1, 1), frame(2, 1)]),
            SessionConfig {
                lease_slots: 1,
                ..SessionConfig::default()
            },
        );
        s.pump().unwrap();
        let held = latest(&s);
        assert_eq!(
            s.pump().unwrap(),
            Pump::Recorded {
                frame: FrameId(2),
                offer: Offer::DroppedAllLeased
            }
        );
        assert!(s.history().frame(FrameId(2)).is_ok());
        assert_eq!(s.diagnostics().pool.dropped_all_leased, 1);
        drop(held);
    }

    #[test]
    fn close_releases_everything_and_is_idempotent() {
        let mut s = Session::attach(
            SyntheticSource::new(8, 8, Delivery::Polled),
            SessionConfig::default(),
        );
        for _ in 0..4 {
            s.pump().unwrap();
        }
        let held = latest(&s);

        s.close();
        s.close();

        assert!(s.is_closed());
        assert_eq!(kind(held.with_frame(|_| ())), ErrorKind::StaleReference);
        assert_eq!(kind(s.pump()), ErrorKind::StaleReference);
        assert_eq!(kind(s.surface()), ErrorKind::StaleReference);
        assert!(s.latest_for(LEASE_TTL).unwrap().is_none());
        let d = s.diagnostics();
        assert_eq!((d.history.pixel_frames, d.history.summaries), (0, 0));
        assert_eq!(d.history_bytes, 0);
        // Idle lease handles do not retain pixels after the session is closed.
        assert_eq!(d.pool_bytes, 0);
        drop(held);
        assert_eq!(s.diagnostics().pool_bytes, 0);
    }

    #[test]
    fn component_tracks_belong_to_the_session_and_end_when_it_closes() {
        use crate::track::ComponentScope;
        let attach = || {
            let mut s = Session::attach(
                SyntheticSource::new(8, 8, Delivery::Polled),
                SessionConfig::default(),
            );
            s.pump().unwrap();
            s
        };
        let scope = ComponentScope {
            region: Rect {
                x: 0,
                y: 0,
                width: 8,
                height: 8,
            },
            tolerance: 8,
            inset: 0,
        };
        let bounds = [Rect {
            x: 1,
            y: 1,
            width: 2,
            height: 2,
        }];
        let generation = Generation(1);
        let mut s = attach();
        let a = s
            .track_components(scope, generation, FrameId(1), &bounds)
            .unwrap();
        let b = s
            .track_components(scope, generation, FrameId(2), &bounds)
            .unwrap();
        assert_eq!(a.observations[0].track, b.observations[0].track);
        assert_eq!(s.component_tracks().live_tracks(), 1);
        // An older generation than the surface's is refused.
        let old = s.track_components(scope, Generation(0), FrameId(3), &bounds);
        assert_eq!(kind(old), ErrorKind::StaleReference);

        // Another session (for example after a target change) has its own tracks.
        let mut other = attach();
        let c = other
            .track_components(scope, generation, FrameId(3), &bounds)
            .unwrap();
        assert_eq!(c.observations[0].track, a.observations[0].track);
        assert!(matches!(c.observations[0].link, crate::Link::New { .. }));

        s.close();
        assert_eq!(s.component_tracks().live_tracks(), 0);
        assert_eq!(s.component_tracks().scopes(), 0);
        let e = s.track_components(scope, generation, FrameId(3), &bounds);
        assert_eq!(kind(e), ErrorKind::StaleReference);
    }

    #[test]
    fn close_invalidates_shared_pool_before_dropping_the_capture_source() {
        let pool_slot = Arc::new(Mutex::new(None));
        let pool_was_open_during_drop = Arc::new(AtomicBool::new(false));
        let source = PoolDropProbe {
            source: SyntheticSource::new(8, 8, Delivery::Polled),
            pool: Arc::clone(&pool_slot),
            pool_was_open_during_drop: Arc::clone(&pool_was_open_during_drop),
        };
        let mut session = Session::attach(source, SessionConfig::default());
        session.pump().unwrap();
        *pool_slot.lock().unwrap() = Some(session.pool());

        session.close();

        assert!(!pool_was_open_during_drop.load(Ordering::SeqCst));
        assert!(session.pool().latest_for(LEASE_TTL).unwrap().is_none());
    }

    #[test]
    fn dropping_a_session_releases_the_pool() {
        let s = Session::attach(
            SyntheticSource::new(8, 8, Delivery::Polled),
            SessionConfig::default(),
        );
        let pool = s.pool();
        let mut s = s;
        s.pump().unwrap();
        assert_eq!(pool.bytes_in_use(), FRAME_BYTES);
        drop(s);
        assert_eq!(pool.bytes_in_use(), 0);
        assert!(pool.latest_for(LEASE_TTL).unwrap().is_none());
    }

    #[test]
    fn cancelling_a_running_session_stops_it_and_close_releases_resources() {
        let mut session = Session::attach(
            SyntheticSource::new(8, 8, Delivery::Polled),
            SessionConfig::default(),
        );
        let pool = session.pool();
        let cancel = CancelToken::new();
        let worker = {
            let cancel = cancel.clone();
            std::thread::spawn(move || {
                let out = session.run(&cancel, Duration::from_millis(1));
                (session, out)
            })
        };

        // Wait for the worker to deliver a frame, then hold a lease on it.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let lease = loop {
            if let Some(l) = pool.latest_for(LEASE_TTL).unwrap() {
                break l;
            }
            assert!(std::time::Instant::now() < deadline, "no frame arrived");
            std::thread::sleep(Duration::from_millis(1));
        };

        cancel.cancel();
        let (mut session, out) = worker.join().unwrap();
        assert_eq!(out, Ok(()));
        assert!(session.diagnostics().session.frames_recorded > 0);

        session.close();
        assert_eq!(kind(lease.with_frame(|_| ())), ErrorKind::StaleReference);
        drop(lease);
        assert_eq!(pool.bytes_in_use(), 0);
    }

    #[test]
    fn memory_plateaus_over_a_long_session() {
        let history = HistoryConfig {
            max_pixel_bytes: 4 * FRAME_BYTES,
            max_summaries: 50,
            ..HistoryConfig::default()
        };
        let mut s = Session::attach(
            SyntheticSource::new(8, 8, Delivery::Polled),
            SessionConfig {
                lease_slots: 3,
                history,
            },
        );
        let (mut peak_pool, mut peak_history) = (0, 0);
        for _ in 0..5_000 {
            s.pump().unwrap();
            let d = s.diagnostics();
            peak_pool = peak_pool.max(d.pool_bytes);
            peak_history = peak_history.max(d.history_bytes);
        }
        assert!(peak_pool <= 3 * FRAME_BYTES, "pool peak {peak_pool}");
        assert!(
            peak_history <= 4 * FRAME_BYTES,
            "history peak {peak_history}"
        );
        assert!(s.diagnostics().history.summaries <= 50);
    }

    // --- References after the screen stops changing, and after a resize ---

    fn short_lived() -> SessionConfig {
        SessionConfig {
            history: HistoryConfig {
                max_pixel_age_ns: 100 * MS,
                max_summary_age_ns: 100 * MS,
                tile: 8,
                ..HistoryConfig::default()
            },
            ..SessionConfig::default()
        }
    }

    /// Two frames on a change-driven source: frame 1 is superseded, frame 2 is current.
    fn two_frames_then_a_static_screen() -> (Session, spectrum_horizon::synthetic::SyntheticControl)
    {
        let source = SyntheticSource::new(8, 8, Delivery::ChangeDriven);
        let screen = source.control();
        let mut s = Session::attach(source, short_lived());
        assert!(matches!(s.pump().unwrap(), Pump::Recorded { .. }));
        screen.mark_changed();
        assert!(matches!(s.pump().unwrap(), Pump::Recorded { .. }));
        (s, screen)
    }

    #[test]
    fn a_static_screen_keeps_its_current_frame_but_superseded_frames_expire() {
        let (mut s, screen) = two_frames_then_a_static_screen();

        // Within its lifetime the superseded frame is still there.
        screen.advance(20 * MS);
        assert_eq!(s.pump().unwrap(), Pump::Idle);
        assert!(s.history().frame(FrameId(1)).is_ok());

        // The screen then stays static. A change-driven source is silent exactly when
        // nothing changed, so frame 2 is still what is on screen and must stay
        // retrievable. Frame 1 was superseded: time alone expires it.
        screen.advance(1_000 * MS);
        assert_eq!(s.pump().unwrap(), Pump::Idle);
        assert!(s.history().frame(FrameId(2)).is_ok());
        assert!(s.history().summary(FrameId(2)).is_ok());
        assert_eq!(kind(s.history().frame(FrameId(1))), ErrorKind::ExpiredFrame);
        assert_eq!(
            kind(s.history().summary(FrameId(1))),
            ErrorKind::ExpiredFrame
        );
        let c = s.diagnostics().history;
        assert_eq!((c.pixel_frames, c.summaries), (1, 1));
        assert_eq!(c.oldest_pixel, Some(FrameId(2)));
    }

    #[test]
    fn expiry_is_applied_even_when_nobody_pumps() {
        let (mut s, screen) = two_frames_then_a_static_screen();

        // No pump after time passes: a query must still not return the expired frame.
        screen.advance(1_000 * MS);
        assert_eq!(kind(s.history().frame(FrameId(1))), ErrorKind::ExpiredFrame);
        assert!(s.history().frame(FrameId(2)).is_ok());
    }

    #[test]
    fn memory_is_released_on_a_static_screen_even_if_nobody_queries() {
        let (mut s, screen) = two_frames_then_a_static_screen();
        assert_eq!(s.diagnostics().history.pixel_frames, 2);

        // Only idle pumps run; nothing reads the history. The superseded frame must
        // still be released, or a static screen would hold it indefinitely.
        screen.advance(1_000 * MS);
        assert_eq!(s.pump().unwrap(), Pump::Idle);
        let d = s.diagnostics();
        assert_eq!((d.history.pixel_frames, d.history.summaries), (1, 1));
        assert_eq!(
            (d.history.pixels_evicted, d.history.summaries_evicted),
            (1, 1)
        );
        assert_eq!(d.history_bytes, FRAME_BYTES);
    }

    #[test]
    fn after_a_resize_the_original_frame_resolves_until_it_expires() {
        let mut s = Session::attach(
            Scripted::frames(
                (1..=5)
                    .map(|id| frame(id, if id <= 2 { 1 } else { 2 }))
                    .collect(),
            ),
            SessionConfig {
                history: HistoryConfig {
                    max_pixel_bytes: 2 * FRAME_BYTES,
                    tile: 8,
                    ..HistoryConfig::default()
                },
                ..SessionConfig::default()
            },
        );
        s.pump().unwrap();
        s.pump().unwrap();
        let lease = latest(&s); // frame 2, generation 1
        s.pump().unwrap(); // frame 3: the surface is now generation 2

        // The lease belongs to the old surface and is invalid.
        assert_eq!(kind(lease.with_frame(|_| ())), ErrorKind::StaleReference);

        // The frame the user was pointing at is still there, labelled with its own
        // generation so the caller can tell it predates the resize.
        let original = s.history().frame(FrameId(2)).unwrap();
        assert_eq!(original.meta.generation, Generation(1));
        assert!(original.pixels.iter().all(|&b| b == 2));
        assert_ne!(original.meta.generation, s.surface().unwrap().generation);

        // It cannot be compared with a frame of the new surface.
        assert_eq!(
            kind(s.history().diff(FrameId(2), FrameId(3))),
            ErrorKind::StaleReference
        );

        // Once evicted the answer is "expired": never stale, never some other frame.
        s.pump().unwrap();
        s.pump().unwrap();
        assert_eq!(kind(s.history().frame(FrameId(2))), ErrorKind::ExpiredFrame);
        assert!(s.history().summary(FrameId(2)).is_ok());
        // An id the history has never seen is a different error.
        assert_eq!(
            kind(s.history().frame(FrameId(99))),
            ErrorKind::StaleReference
        );
    }

    // --- Images ---

    fn rect(x: u32, y: u32, width: u32, height: u32) -> Rect {
        Rect {
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn image_defaults_to_the_newest_frame_and_the_whole_frame() {
        let mut s = Session::attach(
            Scripted::frames(vec![frame(1, 1), frame(2, 1), frame(3, 1)]),
            SessionConfig::default(),
        );
        // Nothing captured yet: try again later, not a wrong or empty image.
        assert_eq!(kind(s.image(None, None, None)), ErrorKind::Busy);
        for _ in 0..3 {
            s.pump().unwrap();
        }
        let img = s.image(None, None, None).unwrap();
        assert_eq!(img.source.id, FrameId(3));
        assert_eq!((img.width(), img.height()), (8, 8));
        assert!(img.pixels.iter().all(|&b| b == 3));
    }

    #[test]
    fn image_of_a_named_frame_and_region() {
        let mut s = Session::attach(
            Scripted::frames(vec![frame(1, 1), frame(2, 1), frame(3, 1)]),
            SessionConfig::default(),
        );
        for _ in 0..3 {
            s.pump().unwrap();
        }
        let img = s
            .image(Some(FrameId(2)), Some(rect(2, 2, 3, 2)), None)
            .unwrap();
        assert_eq!(img.source.id, FrameId(2));
        assert_eq!(img.region, rect(2, 2, 3, 2));
        assert_eq!(img.pixels.len(), 3 * 2 * 4);
        assert!(img.pixels.iter().all(|&b| b == 2));
    }

    #[test]
    fn an_image_from_before_a_resize_is_the_original_and_says_so() {
        let mut s = Session::attach(
            Scripted::frames(
                (1..=5)
                    .map(|id| frame(id, if id <= 2 { 1 } else { 2 }))
                    .collect(),
            ),
            SessionConfig {
                history: HistoryConfig {
                    max_pixel_bytes: 2 * FRAME_BYTES,
                    tile: 8,
                    ..HistoryConfig::default()
                },
                ..SessionConfig::default()
            },
        );
        for _ in 0..3 {
            s.pump().unwrap();
        }
        // The user pointed at frame 2 before the surface was recreated.
        let img = s
            .image(Some(FrameId(2)), Some(rect(0, 0, 4, 4)), None)
            .unwrap();
        assert_eq!(img.source.generation, Generation(1));
        assert_ne!(img.source.generation, s.surface().unwrap().generation);
        assert!(img.pixels.iter().all(|&b| b == 2));

        // Once evicted: expired, never a different frame's pixels.
        s.pump().unwrap();
        s.pump().unwrap();
        assert_eq!(
            kind(s.image(Some(FrameId(2)), None, None)),
            ErrorKind::ExpiredFrame
        );
        assert_eq!(
            kind(s.image(Some(FrameId(99)), None, None)),
            ErrorKind::StaleReference
        );
    }

    #[test]
    fn image_argument_errors_are_typed() {
        let mut s = Session::attach(
            Scripted::frames(vec![frame(1, 1)]),
            SessionConfig::default(),
        );
        s.pump().unwrap();
        assert_eq!(
            kind(s.image(None, Some(rect(0, 0, 0, 4)), None)),
            ErrorKind::InvalidArgument
        );
        assert_eq!(
            kind(s.image(None, Some(rect(6, 6, 4, 4)), None)),
            ErrorKind::InvalidArgument
        );
        assert_eq!(
            kind(s.image(None, Some(rect(0, 0, 8, 8)), Some(63))),
            ErrorKind::QuotaExceeded
        );
        assert!(s.image(None, Some(rect(0, 0, 8, 8)), Some(64)).is_ok());
    }

    #[test]
    fn the_current_frame_of_a_static_screen_can_be_imaged_long_after_capture() {
        let (mut s, screen) = two_frames_then_a_static_screen();
        screen.advance(10_000 * MS);

        // Frame 2 is still what is on screen; its age is visible from its timestamp.
        let img = s.image(None, None, None).unwrap();
        assert_eq!(img.source.id, FrameId(2));
        assert!(screen.now().0 - img.source.captured_at.0 >= 10_000 * MS);
        // The superseded frame is gone.
        assert_eq!(
            kind(s.image(Some(FrameId(1)), None, None)),
            ErrorKind::ExpiredFrame
        );
    }

    #[test]
    fn an_image_is_an_owned_copy_that_outlives_the_session() {
        let mut s = Session::attach(
            Scripted::frames(vec![frame(1, 1)]),
            SessionConfig::default(),
        );
        s.pump().unwrap();
        let img = s.image(None, None, None).unwrap();
        s.close();
        assert_eq!(kind(s.image(None, None, None)), ErrorKind::StaleReference);
        drop(s);
        assert!(img.pixels.iter().all(|&b| b == 1));
        assert_eq!(img.pixels.len(), FRAME_BYTES);
    }

    // ------------------------------------------------------------ freshness

    #[test]
    fn freshness_before_any_poll_says_starting_and_knows_no_frame() {
        let s = Session::attach(Scripted::frames(vec![]), SessionConfig::default());
        let f = s.freshness();
        assert_eq!(f.capture, CaptureState::Starting);
        assert_eq!(f.newest_frame, None);
        assert_eq!(f.newest_frame_age_nanos, None);
        assert_eq!(f.since_last_poll_nanos, None);
    }

    #[test]
    fn a_static_screen_is_alive_while_its_frame_ages() {
        let source = SyntheticSource::new(8, 8, Delivery::ChangeDriven);
        let screen = source.control();
        let mut s = Session::attach(source, SessionConfig::default());
        screen.mark_changed();
        s.pump().unwrap();
        screen.advance(5_000 * MS);
        assert_eq!(s.pump().unwrap(), Pump::Idle);

        let f = s.freshness();
        // Capture works; the content simply has not changed for 5 s.
        assert_eq!(f.capture, CaptureState::Alive);
        assert_eq!(f.newest_frame, Some(FrameId(1)));
        assert_eq!(f.newest_frame_age_nanos, Some(5_000 * MS));
        assert_eq!(f.since_last_poll_nanos, Some(0));

        // Nobody polls for 2 s: the frame ages and so does the last poll.
        screen.advance(2_000 * MS);
        let f = s.freshness();
        assert_eq!(f.newest_frame_age_nanos, Some(7_000 * MS));
        assert_eq!(f.since_last_poll_nanos, Some(2_000 * MS));
    }

    #[test]
    fn freshness_tells_a_hidden_surface_from_a_static_one() {
        let mut source = Scripted::frames(vec![frame(1, 1)]);
        source.visibility = Visibility::Hidden;
        let mut s = Session::attach(source, SessionConfig::default());
        s.pump().unwrap();
        let f = s.freshness();
        // Capture works, no frames arrive, and the reason is known: the surface is hidden.
        assert_eq!(f.capture, CaptureState::Alive);
        assert_eq!(f.surface, Visibility::Hidden);

        let mut quiet = Session::attach(Scripted::frames(vec![]), SessionConfig::default());
        quiet.pump().unwrap();
        // A backend that cannot tell says so instead of claiming the surface is visible.
        assert_eq!(quiet.freshness().surface, Visibility::Unknown);
        quiet.close();
        assert_eq!(quiet.freshness().surface, Visibility::Unknown);
    }

    #[test]
    fn a_failed_poll_is_reported_until_a_poll_succeeds_again() {
        let denied = SpectrumError::new(ErrorKind::PermissionDenied, "revoked");
        let mut s = Session::attach(
            Scripted::new(vec![Ok(Some(frame(1, 1))), Err(denied.clone()), Ok(None)]),
            SessionConfig::default(),
        );
        s.pump().unwrap();
        assert_eq!(s.pump().unwrap_err(), denied);
        assert_eq!(s.freshness().capture, CaptureState::Failed(denied.clone()));
        // The last frame is still known while capture is failing.
        assert_eq!(s.freshness().newest_frame, Some(FrameId(1)));
        assert_eq!(s.image(None, None, None).unwrap_err(), denied);
        assert_eq!(
            s.image(Some(FrameId(1)), None, None).unwrap().source.id,
            FrameId(1)
        );
        assert_eq!(s.pump().unwrap(), Pump::Idle);
        assert_eq!(s.freshness().capture, CaptureState::Alive);
        assert_eq!(s.image(None, None, None).unwrap().source.id, FrameId(1));
    }

    #[test]
    fn a_closed_session_reports_closed_and_nothing_else() {
        let mut s = Session::attach(
            Scripted::frames(vec![frame(1, 1)]),
            SessionConfig::default(),
        );
        s.pump().unwrap();
        s.close();
        let f = s.freshness();
        assert_eq!(f.capture, CaptureState::Closed);
        assert_eq!(f.newest_frame, None);
        assert_eq!(f.newest_frame_age_nanos, None);
        assert_eq!(f.since_last_poll_nanos, None);
    }

    // ------------------------------------------------------------ latency

    /// Delivers frames that were captured `delay` before the moment they are polled.
    struct Lagging {
        surface: Surface,
        delays: VecDeque<u64>,
        now: u64,
        next: u64,
        time_source: TimeSource,
    }

    impl Lagging {
        fn new(delays: impl IntoIterator<Item = u64>, time_source: TimeSource) -> Self {
            Self {
                surface: SyntheticSource::new(8, 8, Delivery::Polled)
                    .surface()
                    .clone(),
                delays: delays.into_iter().collect(),
                now: 1_000_000 * MS,
                next: 1,
                time_source,
            }
        }
    }

    impl CaptureSource for Lagging {
        fn surface(&self) -> &Surface {
            &self.surface
        }

        fn now(&self) -> MonotonicNanos {
            MonotonicNanos(self.now)
        }

        fn poll_frame(&mut self) -> Result<Option<Frame>, SpectrumError> {
            let Some(delay) = self.delays.pop_front() else {
                return Ok(None);
            };
            self.now += 1_000 * MS;
            let mut f = frame(self.next, 1);
            self.next += 1;
            f.meta.captured_at = MonotonicNanos(self.now - delay);
            f.meta.time_source = self.time_source;
            Ok(Some(f))
        }
    }

    fn pump_all(s: &mut Session) {
        while s.pump().unwrap() != Pump::Idle {}
    }

    #[test]
    fn latency_is_capture_to_available_with_p50_and_p95() {
        // Delays of 1..=100 ms, in a shuffled order so ordering does not matter.
        let delays = (1..=100u64).map(|i| ((i * 37) % 100 + 1) * MS);
        let mut s = Session::attach(
            Lagging::new(delays, TimeSource::Capture),
            SessionConfig::default(),
        );
        pump_all(&mut s);
        let l = s.diagnostics().latency;
        assert_eq!(l.measured, 100);
        assert_eq!(l.unmeasurable, 0);
        assert_eq!(l.window, 100);
        assert_eq!(l.p50_nanos, Some(51 * MS));
        assert_eq!(l.p95_nanos, Some(95 * MS));
        assert_eq!(l.max_nanos, Some(100 * MS));
    }

    #[test]
    fn receive_times_are_not_counted_as_a_latency_of_zero() {
        let mut s = Session::attach(
            Lagging::new([0, 0, 0], TimeSource::Receive),
            SessionConfig::default(),
        );
        pump_all(&mut s);
        let l = s.diagnostics().latency;
        assert_eq!(l.unmeasurable, 3);
        assert_eq!(l.measured, 0);
        assert_eq!(l.p50_nanos, None);
    }

    #[test]
    fn the_latency_window_is_bounded() {
        let mut s = Session::attach(
            Lagging::new((0..300).map(|_| 5 * MS), TimeSource::Capture),
            SessionConfig::default(),
        );
        pump_all(&mut s);
        let l = s.diagnostics().latency;
        assert_eq!(l.measured, 300);
        assert_eq!(l.window, LATENCY_WINDOW);
        assert_eq!(l.p95_nanos, Some(5 * MS));
    }
}
