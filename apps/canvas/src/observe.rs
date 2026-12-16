//! The Spectrum session inside the app: what Canvas observes, so a question can point at
//! the frame that was on screen when it was asked.
//!
//! By default nothing is observed until the person designates a window (see `targets`);
//! the whole screen is observed only when asked for (`--observe screen`), and a single
//! screen image can be taken for `look` with the person's approval (`screen_image`).
//!
//! One session, pumped on its own thread. Messages carry an `ObservationRef` to the
//! newest frame at send time; `image` returns that frame (or the newest) as PNG, or says
//! it expired. Nothing here sends input to the host.

use std::sync::{Arc, Mutex, MutexGuard};

use canvas_core::{ObservationRef, SurfaceInfo};
use serde_json::{Value, json};
use spectrum_contracts::{
    ErrorKind, FrameId, Image, MonotonicNanos, Rect, SpectrumError, SurfaceId, Visibility,
};
use spectrum_horizon::CaptureSource;
use spectrum_runtime::{CaptureState, Freshness, Session, SessionConfig, motion_timing};

fn capture_loss_changed(
    before: Option<spectrum_horizon::CaptureDrops>,
    after: Option<spectrum_horizon::CaptureDrops>,
) -> bool {
    match (before, after) {
        (Some(before), Some(after)) => {
            before.queue_overflow != after.queue_overflow || before.cropped != after.cropped
        }
        (Some(_), None) => true,
        (None, _) => false,
    }
}

/// The newest frame's id and size, and the boxes where older frames differ from it.
pub type ChangedSince = (u64, (u32, u32), Vec<Rect>);

/// Stretches of motion in one answer.
const MOST_MOTIONS: usize = 100;

/// The largest image handed out, in pixels (a hard limit, never a silent downscale).
const MAX_IMAGE_PIXELS: usize = 16 * 1024 * 1024;

/// How long a frame's pixels stay. A message refers to the frame that was on screen when
/// it was sent, and a chat session reads it only after its turn has started and the
/// person has answered its requests: the usual 10 s had always passed. The byte limit
/// is unchanged.
const PIXELS_KEPT_NS: u64 = 120_000_000_000;

fn watched() -> SessionConfig {
    let mut config = SessionConfig::default();
    config.history.max_pixel_age_ns = PIXELS_KEPT_NS;
    config
}

/// Whole frames must be checked before cropping; cap their aggregate copy size.
const MAX_FILMSTRIP_PIXELS: u64 = 16 * 1024 * 1024;

fn check_filmstrip_pixels(
    sizes: impl IntoIterator<Item = (u32, u32)>,
) -> Result<(), SpectrumError> {
    let mut total = 0u64;
    for (width, height) in sizes {
        total = total
            .checked_add(u64::from(width) * u64::from(height))
            .ok_or_else(|| {
                SpectrumError::new(ErrorKind::QuotaExceeded, "filmstrip pixel count overflow")
            })?;
        if total > MAX_FILMSTRIP_PIXELS {
            return Err(SpectrumError::new(
                ErrorKind::QuotaExceeded,
                "too many full-frame filmstrip pixels",
            ));
        }
    }
    Ok(())
}

/// What Canvas observes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// The primary monitor (Windows) or the X11 screen.
    Screen,
    /// One window the person designated, by its platform id.
    Window {
        id: u64,
        title: String,
        process: String,
        /// The id of the owning process, when the platform says: what tells apart
        /// windows with the same title.
        pid: Option<u32>,
    },
}

/// Frames chosen to show a motion.
pub struct MotionFrames {
    /// Whole frames with their capture times in nanoseconds, oldest first.
    pub frames: Vec<(Image, u64)>,
    /// How many held frames they were chosen from.
    pub changed: usize,
    /// Changed frames whose pixels were already gone.
    pub lost: u64,
}

pub struct Observer {
    session: Mutex<Session>,
    pub target: Target,
    /// True when the overlay can appear in the frames: X11 capture, where the overlay
    /// cannot be excluded. Frames are then marked as polluted.
    pub overlay_in_frames: bool,
}

impl Observer {
    pub fn start<S: CaptureSource + Send + 'static>(
        source: S,
        target: Target,
        overlay_in_frames: bool,
    ) -> Arc<Self> {
        Arc::new(Self {
            session: Mutex::new(Session::attach(source, watched())),
            target,
            overlay_in_frames,
        })
    }

    /// Opens a capture of `target`. `overlay_excluded`: whether the overlay was kept out
    /// of capture (Windows); window capture on Windows never includes it.
    pub fn open(target: Target, overlay_excluded: bool) -> Result<Arc<Self>, String> {
        match &target {
            Target::Screen => {
                let source = screen_source().map_err(|e| e.to_string())?;
                Ok(Self::start(source, target, !overlay_excluded))
            }
            Target::Window { id, .. } => {
                #[cfg(windows)]
                {
                    let source = spectrum_horizon::wgc::WgcSource::connect_window(*id as isize)
                        .map_err(|e| e.to_string())?;
                    Ok(Self::start(source, target, false))
                }
                #[cfg(target_os = "linux")]
                {
                    let window = u32::try_from(*id).map_err(|_| "not an X11 window id")?;
                    let source = spectrum_horizon::x11::X11Source::connect_window(None, window)
                        .map_err(|e| e.to_string())?;
                    // X11 reads the window's area of the screen, overlay included.
                    Ok(Self::start(source, target, true))
                }
                #[cfg(not(any(windows, target_os = "linux")))]
                {
                    let _ = id;
                    Err("window capture is not supported on this platform".into())
                }
            }
        }
    }

    /// What is observed, for reports.
    pub fn label(&self) -> String {
        match &self.target {
            Target::Screen => "screen".into(),
            Target::Window { title, .. } => format!("window: {title}"),
        }
    }

    fn session(&self) -> MutexGuard<'_, Session> {
        self.session.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Polls the source once. Returns the surface as it is now, for the workspace.
    pub fn pump(&self) -> Result<Option<SurfaceInfo>, SpectrumError> {
        let mut session = self.session();
        session.pump()?;
        Ok(session.surface().ok().map(|s| SurfaceInfo {
            surface: s.id,
            generation: s.generation,
            width: s.width,
            height: s.height,
        }))
    }

    /// The newest frame, as a reference a message can carry.
    pub fn newest(&self) -> Option<ObservationRef> {
        self.session().newest_observation()
    }

    /// Capture-loss counters are read before the frame to avoid missing a concurrent loss.
    pub fn response_baseline(
        &self,
    ) -> (
        Option<ObservationRef>,
        Option<spectrum_horizon::CaptureDrops>,
    ) {
        let mut session = self.session();
        let drops = session.capture_drops();
        (session.newest_observation(), drops)
    }

    /// The size of a frame still held, or why it is not (expired, unknown).
    pub fn frame_size(&self, frame: u64) -> Result<(u32, u32), SpectrumError> {
        let mut session = self.session();
        let f = session.history().frame(FrameId(frame))?;
        Ok((f.width, f.height))
    }

    /// Where the held frames `frames` differ from the newest frame (see
    /// `spectrum_photon::changed_boxes`; the boxes of every frame together), with the
    /// newest frame's id and size; an error when one cannot be compared (expired,
    /// resized, recreated). Taken at once, against one newest frame.
    pub fn changed_since(&self, frames: &[u64]) -> Result<ChangedSince, SpectrumError> {
        let mut session = self.session();
        let history = session.history();
        let newest = history
            .newest()
            .ok_or_else(|| SpectrumError::new(ErrorKind::Busy, "no frame has been captured yet"))?;
        let mut boxes = Vec::new();
        for &frame in frames {
            let old = history.frame(FrameId(frame))?;
            for b in spectrum_photon::changed_boxes(&old, &newest, spectrum_photon::DEFAULT_TILE)? {
                if !boxes.contains(&b) {
                    boxes.push(b);
                }
            }
        }
        Ok((newest.meta.id.0, (newest.width, newest.height), boxes))
    }

    /// Drops every held frame but the newest: no earlier image can be given after this.
    pub fn forget_past(&self) {
        self.session().forget_older();
    }

    /// A frame (default: the newest) or part of it.
    pub fn image(&self, frame: Option<u64>, region: Option<Rect>) -> Result<Image, SpectrumError> {
        self.session()
            .image(frame.map(FrameId), region, Some(MAX_IMAGE_PIXELS))
    }

    /// Whole frames to show a motion in `region` after the frame `since`: those
    /// `choose` picks, by their capture times, from the held frames in which the region
    /// changed. Taken at once, so that none expires in between.
    pub fn motion_frames(
        &self,
        since: Option<u64>,
        region: Option<Rect>,
        choose: impl Fn(&[u64]) -> Vec<usize>,
    ) -> Result<MotionFrames, SpectrumError> {
        let mut session = self.session();
        let changed = session.changed_frames(since.map(FrameId), region)?;
        let times: Vec<u64> = changed.frames.iter().map(|f| f.1.0).collect();
        let chosen = choose(&times);
        let sizes = chosen
            .iter()
            .map(|&i| {
                let (frame, _) = changed.frames.get(i).ok_or_else(|| {
                    SpectrumError::new(ErrorKind::InvalidArgument, "invalid filmstrip selection")
                })?;
                let frame = session.history().frame(*frame)?;
                Ok((frame.width, frame.height))
            })
            .collect::<Result<Vec<_>, SpectrumError>>()?;
        check_filmstrip_pixels(sizes)?;
        let frames = chosen
            .into_iter()
            .map(|i| {
                let image =
                    session.image(Some(changed.frames[i].0), None, Some(MAX_IMAGE_PIXELS))?;
                Ok((image, times[i]))
            })
            .collect::<Result<_, SpectrumError>>()?;
        Ok(MotionFrames {
            frames,
            changed: times.len(),
            lost: changed.lost,
        })
    }

    /// Whether a visible capture polled after `after` and the retained changes in
    /// `areas` show no change after `since`. This cannot prove continuous capture.
    pub fn unchanged_since(&self, since: u64, areas: &[Rect], after: MonotonicNanos) -> bool {
        let mut session = self.session();
        let f = session.freshness();
        matches!(f.capture, CaptureState::Alive)
            && f.surface == Visibility::Visible
            && session.last_successful_poll().is_some_and(|poll| {
                poll.0 > after.0 && session.now().is_some_and(|now| poll.0 <= now.0)
            })
            && areas.iter().all(|area| {
                matches!(
                    session.changes_since(FrameId(since), Some(*area)),
                    Ok((changes, _)) if changes.area.is_none()
                )
            })
    }

    /// What changed in `region` after the frame `since` (default: the newest, so
    /// nothing yet), and for how long the region has been unchanged.
    pub fn changes(
        &self,
        since: Option<u64>,
        region: Option<Rect>,
    ) -> Result<Value, SpectrumError> {
        let mut session = self.session();
        let since = match since {
            Some(id) => FrameId(id),
            None => session
                .history()
                .newest()
                .map(|f| f.meta.id)
                .ok_or_else(|| {
                    SpectrumError::new(
                        spectrum_contracts::ErrorKind::Busy,
                        "no frame has been captured yet",
                    )
                })?,
        };
        let (changes, _) = session.changes_since(since, region)?;
        let freshness = session.freshness();
        let (capture, visibility) = freshness_words(&freshness);
        let quiet_ms = if matches!(freshness.capture, CaptureState::Alive)
            && freshness.surface == Visibility::Visible
        {
            session
                .last_successful_poll()
                .filter(|poll| session.now().is_some_and(|now| poll.0 <= now.0))
                .and_then(|poll| poll.0.checked_sub(changes.unchanged_since.0))
                .map(|nanos| nanos / 1_000_000)
        } else {
            None
        };
        Ok(json!({
            "since": since.0,
            "frame": changes.newest.0,
            "changed": changes.area.is_some(),
            "area": changes.area.map(|r| json!({
                "x": r.x, "y": r.y, "width": r.width, "height": r.height,
            })),
            "resized": changes.resized,
            "quiet_ms": quiet_ms,
            "since_last_poll_nanos": freshness.since_last_poll_nanos,
            "capture": capture,
            "visibility": visibility,
        }))
    }

    /// When and where `region` moved after the frame `since` (default: as far back as
    /// the history goes), in stretches of changes less than `gap_ms` apart.
    pub fn motion(
        &self,
        since: Option<u64>,
        region: Option<Rect>,
        gap_ms: u64,
    ) -> Result<Value, SpectrumError> {
        let mut session = self.session();
        let (activity, now) =
            session.motion_since(since.map(FrameId), region, gap_ms * 1_000_000)?;
        let freshness = session.freshness();
        let (capture, visibility) = freshness_words(&freshness);
        let poll = session.last_successful_poll().map(|time| time.0);
        let visible = matches!(freshness.capture, CaptureState::Alive)
            && freshness.surface == Visibility::Visible;
        let ms = |nanos: u64| nanos / 1_000_000;
        let ago = |at: MonotonicNanos| ms(now.0.saturating_sub(at.0));
        // The newest stretches, when there are more than are given.
        let skipped = activity.motions.len().saturating_sub(MOST_MOTIONS);
        let motions: Vec<Value> = activity.motions[skipped..]
            .iter()
            .map(|m| {
                json!({
                    "start_ago_ms": ago(m.started_at),
                    "end_ago_ms": ago(m.ended_at),
                    "duration_ms": ms(m.ended_at.0.saturating_sub(m.started_at.0)),
                    "frames": m.frames,
                    "first_frame": m.first_frame.0,
                    "last_frame": m.last_frame.0,
                    "area": {
                        "x": m.area.x, "y": m.area.y,
                        "width": m.area.width, "height": m.area.height,
                    },
                    "ongoing": motion_timing(now.0, m.ended_at.0, poll, gap_ms, visible).1,
                })
            })
            .collect();
        let quiet = activity
            .motions
            .last()
            .map_or(activity.from, |m| m.ended_at);
        Ok(json!({
            "since": since,
            "from_frame": activity.from_frame.0,
            "history_evicted_before_start": activity.history_evicted_before_start,
            "skipped_frame_ids": activity.skipped_frame_ids,
            "capture_drops_since_attach": session.capture_drops().map(|d| json!({"queue_overflow":d.queue_overflow,"cropped":d.cropped,"retired_callbacks":d.retired_callbacks})),
            "frame": activity.newest.0,
            "span_ms": ago(activity.from),
            "quiet_ms": motion_timing(now.0, quiet.0, poll, gap_ms, visible).0,
            "since_last_poll_nanos": freshness.since_last_poll_nanos,
            "gap_ms": gap_ms,
            "motions": motions,
            "truncated": skipped > 0,
            "resized": activity.resized,
            "capture": capture,
            "visibility": visibility,
        }))
    }

    /// The capture's time now, which frames' capture times share.
    pub fn now(&self) -> Option<MonotonicNanos> {
        self.session().now()
    }

    /// How `region` answered an action sent to `surface` at `sent`, when `before` was
    /// the newest frame: the first change from then on and the last of the stretch it
    /// began, in ms from the start of the sending. `quiet_ms` without a change ends it.
    pub fn response(
        &self,
        surface: SurfaceId,
        before: FrameId,
        sent: MonotonicNanos,
        region: Option<Rect>,
        quiet_ms: u64,
        capture_drops: Option<spectrum_horizon::CaptureDrops>,
    ) -> Result<Value, SpectrumError> {
        let mut session = self.session();
        if session.surface()?.id != surface {
            return Err(SpectrumError::new(
                ErrorKind::StaleReference,
                "the action was sent to another surface than the one observed now",
            ));
        }
        let quiet = quiet_ms * 1_000_000;
        let (response, now) = session.response_to(before, sent, region, quiet)?;
        if response.skipped_frame_ids > 0
            || capture_loss_changed(capture_drops, session.capture_drops())
        {
            return Err(SpectrumError::new(
                ErrorKind::Busy,
                "capture lost frames after input; inspect current state before taking further action",
            ));
        }
        let freshness = session.freshness();
        let (capture, visibility) = freshness_words(&freshness);
        let after = |at: MonotonicNanos| at.0.saturating_sub(sent.0) / 1_000_000;
        let motion = response.motion;
        let settled = matches!(freshness.capture, CaptureState::Alive)
            && freshness.surface == Visibility::Visible
            && motion.is_some_and(|m| {
                session
                    .last_successful_poll()
                    .filter(|poll| poll.0 <= now.0)
                    .and_then(|poll| poll.0.checked_sub(m.ended_at.0))
                    .is_some_and(|observed| observed > quiet)
            });
        Ok(json!({
            "changed": motion.is_some(),
            "first_change_ms": motion.map(|m| after(m.started_at)),
            "last_change_ms": motion.map(|m| after(m.ended_at)),
            "settled": settled,
            "frames": motion.map_or(0, |m| m.frames),
            "area": motion.map(|m| json!({
                "x": m.area.x, "y": m.area.y,
                "width": m.area.width, "height": m.area.height,
            })),
            "moving_before": response.moving_before,
            "quiet_ms": quiet_ms,
            "since_last_poll_nanos": freshness.since_last_poll_nanos,
            "since_sent_ms": after(now),
            "frame": response.newest.0,
            "resized": response.resized,
            "capture": capture,
            "visibility": visibility,
        }))
    }

    /// Whether the surface can be seen, as reports say it.
    pub fn visibility(&self) -> &'static str {
        freshness_words(&self.session().freshness()).1
    }

    pub fn status_json(&self) -> Value {
        let session = self.session();
        let f = session.freshness();
        let (capture, visibility) = freshness_words(&f);
        json!({
            "source": self.label(),
            "window": match &self.target {
                Target::Screen => Value::Null,
                Target::Window {
                    id,
                    title,
                    process,
                    pid,
                } => json!({
                    "title": title,
                    "process": process,
                    "pid": pid,
                    "bounds": crate::targets::bounds(*id).map(|b| json!({
                        "x": b.x, "y": b.y, "width": b.width, "height": b.height,
                    })),
                }),
            },
            "capture": capture,
            "surface_visibility": visibility,
            "newest_frame": f.newest_frame.map(|id| id.0),
            "newest_frame_age_ms": f.newest_frame_age_nanos.map(|n| n as f64 / 1e6),
            "since_last_poll_nanos": f.since_last_poll_nanos,
            "overlay_in_frames": self.overlay_in_frames,
        })
    }
}

/// The capture state and the surface's visibility, as reports say them.
fn freshness_words(f: &Freshness) -> (Value, &'static str) {
    let capture = match &f.capture {
        CaptureState::Starting => json!("starting"),
        CaptureState::Alive => json!("alive"),
        CaptureState::Closed => json!("closed"),
        CaptureState::Failed(e) => {
            json!({"failed": {"kind": e.kind().as_str(), "detail": e.detail()}})
        }
    };
    let visibility = match f.surface {
        Visibility::Visible => "visible",
        Visibility::Hidden => "hidden",
        Visibility::Unknown => "unknown",
    };
    (capture, visibility)
}

#[cfg(windows)]
fn screen_source() -> Result<impl CaptureSource + Send + 'static, SpectrumError> {
    spectrum_horizon::wgc::WgcSource::connect_primary_monitor()
}

#[cfg(target_os = "linux")]
fn screen_source() -> Result<impl CaptureSource + Send + 'static, SpectrumError> {
    spectrum_horizon::x11::X11Source::connect_screen(None)
}

#[cfg(not(any(windows, target_os = "linux")))]
fn screen_source() -> Result<spectrum_horizon::synthetic::SyntheticSource, SpectrumError> {
    Err(SpectrumError::new(
        spectrum_contracts::ErrorKind::Unsupported,
        "no screen capture on this platform",
    ))
}

/// One image of the screen as it is now, or part of it: for `look` at the screen when
/// only a window is observed. The capture is opened and closed for this one image.
pub fn screen_image(region: Option<Rect>) -> Result<Image, String> {
    let source = screen_source().map_err(|e| e.to_string())?;
    let mut session = Session::attach(source, SessionConfig::default());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    loop {
        session.pump().map_err(|e| e.to_string())?;
        if session.history().newest().is_some() {
            break;
        }
        if std::time::Instant::now() > deadline {
            return Err("no screen frame within 3 s".into());
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    session
        .image(None, region, Some(MAX_IMAGE_PIXELS))
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use spectrum_contracts::{Delivery, ErrorKind};
    use spectrum_horizon::synthetic::SyntheticSource;

    #[test]
    fn filmstrip_pixel_limit_counts_every_full_frame() {
        assert!(check_filmstrip_pixels([(3840, 2160), (3840, 2160)]).is_ok());
        assert_eq!(
            check_filmstrip_pixels([(3840, 2160); 3])
                .unwrap_err()
                .kind(),
            ErrorKind::QuotaExceeded
        );
        assert_eq!(
            check_filmstrip_pixels([(u32::MAX, u32::MAX); 2])
                .unwrap_err()
                .kind(),
            ErrorKind::QuotaExceeded
        );
    }

    struct VisibleSynthetic(SyntheticSource);
    impl CaptureSource for VisibleSynthetic {
        fn surface(&self) -> &spectrum_contracts::Surface {
            self.0.surface()
        }
        fn now(&self) -> MonotonicNanos {
            self.0.now()
        }
        fn poll_frame(&mut self) -> Result<Option<spectrum_contracts::Frame>, SpectrumError> {
            self.0.poll_frame()
        }
        fn visibility(&self) -> Visibility {
            Visibility::Visible
        }
    }

    #[test]
    fn response_refuses_a_reported_capture_loss() {
        use std::sync::{
            Arc,
            atomic::{AtomicU64, Ordering},
        };
        struct Source(SyntheticSource, Arc<AtomicU64>);
        impl CaptureSource for Source {
            fn surface(&self) -> &spectrum_contracts::Surface {
                self.0.surface()
            }
            fn now(&self) -> MonotonicNanos {
                self.0.now()
            }
            fn poll_frame(&mut self) -> Result<Option<spectrum_contracts::Frame>, SpectrumError> {
                self.0.poll_frame()
            }
            fn visibility(&self) -> Visibility {
                Visibility::Visible
            }
            fn capture_drops(&self) -> Option<spectrum_horizon::CaptureDrops> {
                Some(spectrum_horizon::CaptureDrops {
                    queue_overflow: self.1.load(Ordering::SeqCst),
                    queue_overflow_evicted: None,
                    queue_overflow_rejected: None,
                    queue_expired: 0,
                    queue_oversize: 0,
                    cropped: 0,
                    retired_callbacks: 0,
                })
            }
        }
        let drops = Arc::new(AtomicU64::new(0));
        let source = SyntheticSource::new(16, 16, Delivery::ChangeDriven);
        let observer = Observer::start(Source(source, Arc::clone(&drops)), Target::Screen, false);
        observer.pump().unwrap();
        let (baseline, initial) = observer.response_baseline();
        let baseline = baseline.unwrap();
        drops.store(1, Ordering::SeqCst);
        let error = observer
            .response(
                baseline.surface,
                baseline.frame,
                baseline.captured_at,
                None,
                500,
                initial,
            )
            .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Busy);
    }

    #[test]
    fn retired_callback_diagnostic_alone_is_not_frame_loss() {
        let before = Some(spectrum_horizon::CaptureDrops {
            queue_overflow: 0,
            queue_overflow_evicted: None,
            queue_overflow_rejected: None,
            queue_expired: 0,
            queue_oversize: 0,
            cropped: 0,
            retired_callbacks: 0,
        });
        let after = Some(spectrum_horizon::CaptureDrops {
            queue_overflow: 0,
            queue_overflow_evicted: None,
            queue_overflow_rejected: None,
            queue_expired: 0,
            queue_oversize: 0,
            cropped: 0,
            retired_callbacks: 1,
        });
        assert!(!super::capture_loss_changed(before, after));
    }

    #[test]
    fn a_frame_is_referenced_and_its_pixels_returned() {
        let observer = Observer::start(
            SyntheticSource::new(64, 48, Delivery::ChangeDriven),
            Target::Screen,
            false,
        );
        assert!(observer.newest().is_none());
        let surface = observer.pump().unwrap().unwrap();
        assert_eq!((surface.width, surface.height), (64, 48));

        let r = observer.newest().unwrap();
        let whole = observer.image(Some(r.frame.0), None).unwrap();
        assert_eq!((whole.width(), whole.height()), (64, 48));
        assert_eq!(whole.source.id, r.frame);

        let part = observer
            .image(
                None,
                Some(Rect {
                    x: 0,
                    y: 0,
                    width: 8,
                    height: 8,
                }),
            )
            .unwrap();
        assert_eq!(part.source.id, r.frame);
        assert_eq!(
            observer.image(Some(99), None).unwrap_err().kind(),
            ErrorKind::StaleReference
        );
        assert_eq!(observer.status_json()["capture"], "alive");
    }

    #[test]
    fn motion_does_not_claim_quiet_for_unknown_visibility() {
        let source = SyntheticSource::new(64, 48, Delivery::ChangeDriven);
        let control = source.control();
        let observer = Observer::start(source, Target::Screen, false);
        assert!(observer.status_json()["since_last_poll_nanos"].is_null());
        observer.pump().unwrap();
        control.advance(2_000_000_000);
        let motion = observer.motion(None, None, 200).unwrap();
        assert!(motion["from_frame"].as_u64().is_some());
        assert_eq!(motion["history_evicted_before_start"], false);
        assert_eq!(motion["skipped_frame_ids"], 0);
        assert!(motion["capture_drops_since_attach"].is_null());
        assert_eq!(motion["visibility"], "unknown");
        assert!(motion["quiet_ms"].is_null());
        assert_eq!(motion["since_last_poll_nanos"], 2_000_000_000u64);
        let diff = observer.changes(None, None).unwrap();
        assert!(diff["quiet_ms"].is_null());
        assert_eq!(diff["since_last_poll_nanos"], 2_000_000_000u64);
        assert_eq!(
            observer.status_json()["since_last_poll_nanos"],
            2_000_000_000u64
        );
    }

    #[test]
    fn filmstrip_rejects_aggregate_before_copying_selected_frames() {
        let source = SyntheticSource::new(2500, 2250, Delivery::ChangeDriven);
        let control = source.control();
        let observer = Observer::start(source, Target::Screen, false);
        observer.pump().unwrap();
        for _ in 0..2 {
            control.mark_changed();
            observer.pump().unwrap();
        }
        let error = observer
            .motion_frames(None, None, |times| (0..times.len()).collect())
            .err()
            .expect("three full frames exceed the aggregate limit");
        assert_eq!(error.kind(), ErrorKind::QuotaExceeded);
    }

    #[test]
    fn diff_quiet_stops_at_last_successful_poll() {
        let source = SyntheticSource::new(64, 48, Delivery::ChangeDriven);
        let control = source.control();
        let observer = Observer::start(VisibleSynthetic(source), Target::Screen, false);
        observer.pump().unwrap();
        control.advance(2_000_000_000);
        observer.pump().unwrap();
        control.advance(5_000_000_000);
        let diff = observer.changes(None, None).unwrap();
        assert_eq!(diff["quiet_ms"], 2_000);
        assert_eq!(diff["since_last_poll_nanos"], 5_000_000_000u64);
    }

    #[test]
    fn response_does_not_settle_during_a_poll_stall() {
        let source = SyntheticSource::new(64, 48, Delivery::ChangeDriven);
        let control = source.control();
        let observer = Observer::start(VisibleSynthetic(source), Target::Screen, false);
        observer.pump().unwrap();
        let sent = observer.now().unwrap();
        control.mark_changed();
        observer.pump().unwrap();
        control.advance(2_000_000_000);
        let stalled = observer
            .response(SurfaceId(1), FrameId(1), sent, None, 500, None)
            .unwrap();
        assert_eq!(stalled["changed"], true);
        assert_eq!(stalled["settled"], false);
        assert_eq!(stalled["since_last_poll_nanos"], 2_000_000_000u64);
        observer.pump().unwrap();
        let resumed = observer
            .response(SurfaceId(1), FrameId(1), sent, None, 500, None)
            .unwrap();
        assert_eq!(resumed["settled"], true);
    }

    #[test]
    fn past_field_stability_requires_a_later_visible_poll() {
        let source = SyntheticSource::new(64, 48, Delivery::ChangeDriven);
        let control = source.control();
        let observer = Observer::start(VisibleSynthetic(source), Target::Screen, false);
        observer.pump().unwrap();
        let marker = observer.now().unwrap();
        let area = Rect {
            x: 0,
            y: 0,
            width: 8,
            height: 8,
        };
        control.advance(200_000_000);
        assert!(!observer.unchanged_since(1, &[area], marker));
        observer.pump().unwrap();
        assert!(observer.unchanged_since(1, &[area], marker));
        let unknown = SyntheticSource::new(64, 48, Delivery::ChangeDriven);
        let unknown_control = unknown.control();
        let observer = Observer::start(unknown, Target::Screen, false);
        observer.pump().unwrap();
        let marker = observer.now().unwrap();
        unknown_control.advance(200_000_000);
        observer.pump().unwrap();
        assert!(!observer.unchanged_since(1, &[area], marker));
    }
}
