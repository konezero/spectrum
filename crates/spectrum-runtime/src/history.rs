//! Bounded frame history with two independent limits.
//!
//! Pixel frames are bounded by bytes AND age. Per-frame diff summaries are tiny, so
//! they are bounded separately (age and count) and can outlive the pixels. A request
//! for something no longer retained returns `expired_frame`; nothing is reconstructed.
//! Time is the frame capture time, so behavior is deterministic and needs no wall clock.

use std::collections::VecDeque;
use std::sync::Arc;

use spectrum_contracts::{
    ErrorKind, Frame, FrameId, Generation, MonotonicNanos, Rect, SpectrumError, TileDiff,
    TimeSource,
};
use spectrum_photon::{DEFAULT_TILE, diff_tiles};

const NANOS_PER_SEC: u64 = 1_000_000_000;

/// Observed quiet time and current motion recency, bounded by the last poll.
/// `None` means the observation does not establish that value.
pub fn motion_timing(
    now: u64,
    end: u64,
    poll: Option<u64>,
    gap_ms: u64,
    visible: bool,
) -> (Option<u64>, Option<bool>) {
    let Some(poll) = poll.filter(|poll| visible && *poll >= end && *poll <= now) else {
        return (None, None);
    };
    let quiet_ms = (poll - end) / 1_000_000;
    let gap_ns = gap_ms.saturating_mul(1_000_000);
    let ongoing = (now - poll <= gap_ns).then(|| now - end <= gap_ns);
    (Some(quiet_ms), ongoing)
}

/// Limits. The default is the initial experimental profile (hypotheses, not guarantees).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HistoryConfig {
    pub max_pixel_bytes: usize,
    pub max_pixel_age_ns: u64,
    pub max_summary_age_ns: u64,
    pub max_summaries: usize,
    pub tile: u32,
}

impl Default for HistoryConfig {
    fn default() -> Self {
        Self {
            max_pixel_bytes: 256 * 1024 * 1024,
            max_pixel_age_ns: 10 * NANOS_PER_SEC,
            // Summaries hold no pixels and stay bounded by `max_summaries`. A response
            // baseline needs every later summary, so a 10 s age (equal to the longest
            // wait) expired it whenever a wait or a later request ran past 10 s of a
            // changing surface. 60 s keeps tool-call latency inside the window.
            max_summary_age_ns: 60 * NANOS_PER_SEC,
            max_summaries: 4096,
            tile: DEFAULT_TILE,
        }
    }
}

/// What is kept for a frame after its pixels are gone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrameSummary {
    pub frame: FrameId,
    pub generation: Generation,
    pub captured_at: MonotonicNanos,
    pub time_source: TimeSource,
    /// Change versus the previous frame of the same generation; `None` for the
    /// first frame of a generation.
    pub diff: Option<TileDiff>,
}

/// What changed after a frame, within a region, to the precision of a diff tile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Changes {
    pub newest: FrameId,
    /// Frame ID gaps after the requested baseline in retained summaries.
    pub skipped_frame_ids: u64,
    /// The box around the changed tiles of all later frames, clipped to the region;
    /// `None` when nothing changed. A change that was undone again counts.
    pub area: Option<Rect>,
    /// A new generation began (the surface was resized or recreated): all of the
    /// region counts as changed.
    pub resized: bool,
    /// When the region last changed. When the retained history shows no change, the
    /// capture time of its oldest summary: it has been unchanged at least since then.
    pub unchanged_since: MonotonicNanos,
}

/// One stretch of motion: changes in a region with no pause longer than the gap asked
/// for between one and the next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Motion {
    /// The first and the last frame that changed.
    pub first_frame: FrameId,
    pub last_frame: FrameId,
    /// Retained frame compared with the first changed frame, when known.
    /// This bounds the sampled comparison, not the real-world event onset.
    pub comparison_frame: Option<(FrameId, MonotonicNanos, TimeSource)>,
    /// Their capture times. The comparison interval describes observed samples;
    /// unobserved changes and the real event's onset or end may remain unknown.
    pub started_at: MonotonicNanos,
    pub ended_at: MonotonicNanos,
    pub started_time_source: TimeSource,
    pub ended_time_source: TimeSource,
    /// How many frames changed.
    pub frames: u64,
    /// The box around all that changed, clipped to the region, to a diff tile.
    pub area: Rect,
}

/// The motion in a region over a stretch of the history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Activity {
    pub newest: FrameId,
    /// Capture time of the final included frame.
    pub through: MonotonicNanos,
    /// Baseline frame; only later summaries are included in the motions.
    pub from_frame: FrameId,
    /// The capture time of the frame it is counted from.
    pub from: MonotonicNanos,
    /// At least one summary before the baseline was evicted from this history.
    pub history_evicted_before_start: bool,
    /// Gaps in frame IDs between the retained baseline and newest frame.
    pub skipped_frame_ids: u64,
    pub resized: bool,
    /// Oldest first.
    pub motions: Vec<Motion>,
}

/// A motion query and the retained quiet sample immediately following each stretch.
/// The sample vector aligns with `activity.motions` and is computed from the same
/// retained history snapshot as the activity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MotionRegionActivity {
    pub activity: Activity,
    pub first_unchanged_samples: Vec<Option<MotionUnchangedSample>>,
}

/// Compact metadata for one retained unchanged sample after a motion stretch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MotionUnchangedSample {
    pub frame: FrameId,
    pub generation: Generation,
    pub captured_at: MonotonicNanos,
    pub time_source: TimeSource,
}

/// How a region answered something sent at a moment (see [`History::response_to`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Response {
    pub newest: FrameId,
    /// Frame ID gaps after the pre-input baseline.
    pub skipped_frame_ids: u64,
    /// The first stretch of changes captured at or after the moment, none of them more
    /// than the gap asked for after the one before; `None` when nothing has changed
    /// since. It may still be going on.
    pub motion: Option<Motion>,
    /// The region also changed within the gap before the moment: it was already moving,
    /// so what is counted need not be an answer to what was sent.
    pub moving_before: bool,
    pub resized: bool,
}

/// Minimum number of frames, captured in the lookback before an input, in which a
/// tile must have changed to count as prior activity. Two separate repaints catch a
/// blinking caret, a ticking seconds clock, a spinner or a video, while one repaint
/// (for example the end of an earlier answer) is not excluded. A hypothesis, not a
/// measured threshold.
pub const PRIOR_ACTIVITY_MIN_FRAMES: u32 = 2;

/// The answer to an input on a whole surface, counted only outside the tiles that
/// were already changing just before it was sent. It exists because a whole display
/// rarely stays quiet: a clock, a caret or a video keeps changing elsewhere, so the
/// whole-surface stretch never ends. It is a narrower measurement, not a replacement:
/// a change that falls only in excluded tiles is not seen here, and something
/// unrelated that starts after the input is still counted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScopedResponse {
    /// The span before the input that decided what was prior activity.
    pub lookback_ns: u64,
    /// The retained history covered the whole span with no missing frame id. When
    /// false, fewer tiles may have been excluded than were active.
    pub lookback_complete: bool,
    /// Frames captured in the span.
    pub lookback_frames: u64,
    /// Tiles excluded as prior activity and the box around them.
    pub excluded_tiles: usize,
    pub excluded_area: Option<Rect>,
    /// The first stretch of changes outside the excluded tiles, as in [`Response`].
    pub motion: Option<Motion>,
}

/// Frame size, tile columns and rows, and tile size of a diff.
type TileGrid = ((u32, u32), (u32, u32), u32);

/// Whether `diff` uses the grid seen first (recording it when none was).
fn same_grid(grid: &mut Option<TileGrid>, diff: &TileDiff) -> bool {
    let key = (diff.dimensions(), diff.tiles(), diff.tile_size());
    *grid.get_or_insert(key) == key
}

/// What a frame changed in `region` against the one before it. A first frame of a
/// generation is all new.
fn touched(summary: &FrameSummary, region: Rect, surface: Rect) -> Option<Rect> {
    match &summary.diff {
        None => shared_part(region, surface),
        Some(diff) => diff
            .changed_rects()
            .into_iter()
            .filter_map(|r| shared_part(r, region).and_then(|r| shared_part(r, surface)))
            .fold(None, |all, r| Some(around(all, r))),
    }
}

/// The frames in which a region changed whose pixels are still held.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangedFrames {
    /// Oldest first, with their capture times. The frame before the first change leads
    /// when it is held and no change was lost; without any change, the newest frame.
    pub frames: Vec<(FrameId, MonotonicNanos)>,
    /// Changed frames whose pixels are gone: the oldest part of the motion.
    pub lost: u64,
}

/// The part two rectangles share.
fn shared_part(a: Rect, b: Rect) -> Option<Rect> {
    let (x, y) = (a.x.max(b.x), a.y.max(b.y));
    let right = (a.x.saturating_add(a.width)).min(b.x.saturating_add(b.width));
    let bottom = (a.y.saturating_add(a.height)).min(b.y.saturating_add(b.height));
    (x < right && y < bottom).then(|| Rect {
        x,
        y,
        width: right - x,
        height: bottom - y,
    })
}

/// The smallest rectangle holding both.
fn around(a: Option<Rect>, b: Rect) -> Rect {
    let Some(a) = a else {
        return b;
    };
    let (x, y) = (a.x.min(b.x), a.y.min(b.y));
    Rect {
        x,
        y,
        width: (a.x + a.width).max(b.x + b.width) - x,
        height: (a.y + a.height).max(b.y + b.height) - y,
    }
}

/// What the history currently covers, including what it has lost.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Coverage {
    pub pixel_frames: usize,
    pub pixel_bytes: usize,
    pub oldest_pixel: Option<FrameId>,
    pub summaries: usize,
    pub oldest_summary: Option<FrameId>,
    pub newest: Option<FrameId>,
    /// Frame ids skipped between frames pushed here (dropped before reaching history).
    pub missed_frames: u64,
    pub pixels_evicted: u64,
    pub summaries_evicted: u64,
}

pub struct History {
    cfg: HistoryConfig,
    frames: VecDeque<Arc<Frame>>,
    pixel_bytes: usize,
    summaries: VecDeque<FrameSummary>,
    /// The most recent frame, kept as the diff base even if it was evicted from
    /// `frames` (for example when one frame exceeds the byte budget).
    newest: Option<Arc<Frame>>,
    first_id: Option<FrameId>,
    /// The newest frame whose summary has been evicted.
    evicted_through: Option<FrameId>,
    missed: u64,
    pixels_evicted: u64,
    summaries_evicted: u64,
}

impl History {
    pub fn new(cfg: HistoryConfig) -> Self {
        Self {
            cfg,
            frames: VecDeque::new(),
            pixel_bytes: 0,
            summaries: VecDeque::new(),
            newest: None,
            first_id: None,
            evicted_through: None,
            missed: 0,
            pixels_evicted: 0,
            summaries_evicted: 0,
        }
    }

    /// Records a frame and its diff against the previous frame. On error nothing changes.
    ///
    /// Errors: `stale_reference` if the frame is not newer than the newest recorded
    /// one; `unsupported` if the frame cannot be compared with its predecessor.
    pub fn push(&mut self, frame: impl Into<Arc<Frame>>) -> Result<(), SpectrumError> {
        let frame: Arc<Frame> = frame.into();

        if let Some(newest) = &self.newest
            && (frame.meta.id <= newest.meta.id || frame.meta.captured_at < newest.meta.captured_at)
        {
            return Err(SpectrumError::new(
                ErrorKind::StaleReference,
                format!(
                    "frame {} is not newer than the newest recorded frame {}",
                    frame.meta.id.0, newest.meta.id.0
                ),
            ));
        }

        let diff = match &self.newest {
            Some(prev) if prev.meta.generation == frame.meta.generation => {
                Some(diff_tiles(prev, &frame, self.cfg.tile)?)
            }
            _ => None,
        };

        // Validated; mutate from here on.
        if let Some(prev) = &self.newest {
            self.missed += frame.meta.id.0 - prev.meta.id.0 - 1;
        }
        self.first_id.get_or_insert(frame.meta.id);
        self.pixel_bytes += frame.pixels.len();
        self.frames.push_back(Arc::clone(&frame));
        self.summaries.push_back(FrameSummary {
            frame: frame.meta.id,
            generation: frame.meta.generation,
            captured_at: frame.meta.captured_at,
            time_source: frame.meta.time_source,
            diff,
        });
        let now = frame.meta.captured_at;
        self.newest = Some(frame);
        self.evict(now);
        Ok(())
    }

    /// Applies the limits as of `now`. `push` calls this; call it directly to expire
    /// history while no frames arrive (for example on a static screen).
    pub fn evict(&mut self, now: MonotonicNanos) {
        let newest = self.newest.as_ref().map(|f| f.meta.id);
        while let Some(front) = self.frames.front() {
            // The newest frame is the current content of the surface, however old: a
            // change-driven backend is silent exactly when nothing changed. Age only
            // expires frames that have been superseded. The byte budget still applies.
            let too_old = now.0.saturating_sub(front.meta.captured_at.0)
                > self.cfg.max_pixel_age_ns
                && Some(front.meta.id) != newest;
            if !(too_old || self.pixel_bytes > self.cfg.max_pixel_bytes) {
                break;
            }
            self.pixel_bytes -= front.pixels.len();
            self.frames.pop_front();
            self.pixels_evicted += 1;
        }
        while let Some(front) = self.summaries.front() {
            let too_old = now.0.saturating_sub(front.captured_at.0) > self.cfg.max_summary_age_ns
                && Some(front.frame) != newest;
            if !(too_old || self.summaries.len() > self.cfg.max_summaries) {
                break;
            }
            self.evicted_through = Some(front.frame);
            self.summaries.pop_front();
            self.summaries_evicted += 1;
        }
    }

    /// Drops the pixels of every held frame but the newest, however young, and releases
    /// their memory. The newest stays as the current content of the surface; summaries,
    /// which hold no pixels, stay.
    pub fn forget_older(&mut self) {
        let newest = self.newest.as_ref().map(|f| f.meta.id);
        while let Some(front) = self.frames.front() {
            if Some(front.meta.id) == newest {
                break;
            }
            self.pixel_bytes -= front.pixels.len();
            self.frames.pop_front();
            self.pixels_evicted += 1;
        }
    }

    /// Drops every retained frame and summary and releases their memory. The
    /// eviction and missed-frame counters are kept for diagnostics.
    pub fn clear(&mut self) {
        self.frames.clear();
        self.pixel_bytes = 0;
        self.summaries.clear();
        self.newest = None;
        self.first_id = None;
        self.evicted_through = None;
    }

    /// The pixels of a retained frame, or `expired_frame` / `stale_reference`.
    pub fn frame(&self, id: FrameId) -> Result<Arc<Frame>, SpectrumError> {
        match self.frames.binary_search_by_key(&id, |f| f.meta.id) {
            Ok(i) => Ok(Arc::clone(&self.frames[i])),
            // The newest frame is always held (it is the diff base), even when the
            // byte budget evicted it from the ring, so it stays retrievable.
            Err(_) => match &self.newest {
                Some(n) if n.meta.id == id => Ok(Arc::clone(n)),
                _ => Err(self.not_retained(id)),
            },
        }
    }

    /// The summary of a retained frame, or `expired_frame` / `stale_reference`.
    pub fn summary(&self, id: FrameId) -> Result<&FrameSummary, SpectrumError> {
        match self.summaries.binary_search_by_key(&id, |s| s.frame) {
            Ok(i) => Ok(&self.summaries[i]),
            Err(_) => Err(self.not_retained(id)),
        }
    }

    /// Summaries captured within `[from, to]`, oldest first.
    pub fn summaries_between(
        &self,
        from: MonotonicNanos,
        to: MonotonicNanos,
    ) -> impl Iterator<Item = &FrameSummary> {
        self.summaries
            .iter()
            .filter(move |s| s.captured_at >= from && s.captured_at <= to)
    }

    /// Summaries after a retained baseline, oldest first.
    ///
    /// This refuses when the baseline is no longer retained or any later summary
    /// has been evicted, because the remaining rows could not prove the first one.
    pub fn summaries_after_frame(
        &self,
        after: FrameId,
    ) -> Result<impl Iterator<Item = &FrameSummary>, SpectrumError> {
        let newest = self
            .newest
            .as_ref()
            .ok_or_else(|| SpectrumError::new(ErrorKind::Busy, "no frame has been captured yet"))?;
        if after > newest.meta.id {
            return Err(self.not_retained(after));
        }
        self.summary(after)?;
        if self.evicted_through.is_some_and(|evicted| evicted > after) {
            return Err(SpectrumError::new(
                ErrorKind::ExpiredFrame,
                "a frame summary after the requested baseline was evicted",
            ));
        }
        Ok(self
            .summaries
            .iter()
            .filter(move |summary| summary.frame > after))
    }

    /// Compares two retained frames of the same generation.
    pub fn diff(&self, from: FrameId, to: FrameId) -> Result<TileDiff, SpectrumError> {
        let (a, b) = (self.frame(from)?, self.frame(to)?);
        diff_tiles(&a, &b, self.cfg.tile)
    }

    /// What changed in `region` (default: the whole surface) after the frame `since`,
    /// from the summaries of the later frames; their pixels need not be retained.
    ///
    /// Errors: `busy` before the first frame, `stale_reference` for a frame this
    /// history has not seen, `expired_frame` when a later summary is already gone, and
    /// `invalid_argument` for a region that is empty or outside the surface.
    pub fn changes_since(
        &self,
        since: FrameId,
        region: Option<Rect>,
    ) -> Result<Changes, SpectrumError> {
        self.changes_since_with_cancel(since, region, &mut || false)
    }

    /// [`History::changes_since`], plus each distinct diff tile (clipped to the region
    /// and surface) that changed in a frame after `since`, in first-seen order. A
    /// change that was undone again counts. After a resize the tile list is not
    /// meaningful; check [`Changes::resized`] first.
    pub fn changed_tiles_since(
        &self,
        since: FrameId,
        region: Option<Rect>,
    ) -> Result<(Changes, Vec<Rect>), SpectrumError> {
        let mut tiles = Vec::new();
        let changes =
            self.changes_since_collecting(since, region, &mut || false, Some(&mut tiles))?;
        Ok((changes, tiles))
    }

    fn changes_since_with_cancel(
        &self,
        since: FrameId,
        region: Option<Rect>,
        is_cancelled: &mut impl FnMut() -> bool,
    ) -> Result<Changes, SpectrumError> {
        self.changes_since_collecting(since, region, is_cancelled, None)
    }

    fn changes_since_collecting(
        &self,
        since: FrameId,
        region: Option<Rect>,
        is_cancelled: &mut impl FnMut() -> bool,
        mut tiles: Option<&mut Vec<Rect>>,
    ) -> Result<Changes, SpectrumError> {
        if is_cancelled() {
            return Err(SpectrumError::new(
                ErrorKind::Cancelled,
                "the motion request was cancelled",
            ));
        }
        let newest = self
            .newest
            .as_ref()
            .ok_or_else(|| SpectrumError::new(ErrorKind::Busy, "no frame has been captured yet"))?;
        if since > newest.meta.id || self.first_id.is_none_or(|first| since < first) {
            return Err(self.not_retained(since));
        }
        if self.evicted_through.is_some_and(|gone| gone > since) {
            return Err(SpectrumError::new(
                ErrorKind::ExpiredFrame,
                format!(
                    "what changed after frame {} is no longer fully retained",
                    since.0
                ),
            ));
        }
        let mut resized = false;
        for (index, summary) in self.summaries.iter().enumerate() {
            if index % 64 == 0 && is_cancelled() {
                return Err(SpectrumError::new(
                    ErrorKind::Cancelled,
                    "the motion request was cancelled",
                ));
            }
            if summary.frame > since && summary.diff.is_none() {
                resized = true;
                break;
            }
        }
        let region = region.unwrap_or_else(|| newest.bounds());
        // After a resize the region may no longer fit; it is compared as far as it does.
        let inside = shared_part(region, newest.bounds()) == Some(region);
        let intersects_surface = shared_part(region, newest.bounds()).is_some();
        if region.width == 0 || region.height == 0 || !intersects_surface || !(inside || resized) {
            return Err(SpectrumError::new(
                ErrorKind::InvalidArgument,
                format!(
                    "the region is empty or not inside the {}x{} surface",
                    newest.width, newest.height
                ),
            ));
        }
        let mut area = None;
        let mut unchanged_since = self
            .summaries
            .front()
            .map_or(newest.meta.captured_at, |s| s.captured_at);
        let mut summaries_after_since = 0u64;
        for (index, summary) in self.summaries.iter().enumerate() {
            if index % 64 == 0 && is_cancelled() {
                return Err(SpectrumError::new(
                    ErrorKind::Cancelled,
                    "the motion request was cancelled",
                ));
            }
            if summary.frame > since {
                summaries_after_since += 1;
            }
            let Some(touched) = touched(summary, region, newest.bounds()) else {
                continue;
            };
            unchanged_since = summary.captured_at;
            if summary.frame > since {
                area = Some(around(area, touched));
                if let (Some(tiles), Some(diff)) = (tiles.as_deref_mut(), &summary.diff) {
                    for rect in diff.changed_rects().into_iter().filter_map(|r| {
                        shared_part(r, region).and_then(|r| shared_part(r, newest.bounds()))
                    }) {
                        if !tiles.contains(&rect) {
                            tiles.push(rect);
                        }
                    }
                }
            }
        }
        Ok(Changes {
            newest: newest.meta.id,
            skipped_frame_ids: newest.meta.id.0 - since.0 - summaries_after_since,
            area,
            resized,
            unchanged_since,
        })
    }

    /// When and where `region` moved after the frame `since` (default: the oldest
    /// frame still summarised), as stretches of changes less than `gap_ns` apart.
    ///
    /// Errors: as [`History::changes_since`], and `expired_frame` when `since` itself
    /// is no longer retained, since times are counted from it.
    pub fn motion_since(
        &self,
        since: Option<FrameId>,
        region: Option<Rect>,
        gap_ns: u64,
    ) -> Result<Activity, SpectrumError> {
        self.motion_until(since, None, region, gap_ns)
    }

    /// Bound a motion query to a retained end summary. A bounded query refuses
    /// generation changes because historical surface dimensions may be unavailable.
    pub fn motion_until(
        &self,
        since: Option<FrameId>,
        until: Option<FrameId>,
        region: Option<Rect>,
        gap_ns: u64,
    ) -> Result<Activity, SpectrumError> {
        self.motion_until_with_cancel(since, until, region, gap_ns, &mut || false)
    }

    fn motion_until_with_cancel(
        &self,
        since: Option<FrameId>,
        until: Option<FrameId>,
        region: Option<Rect>,
        gap_ns: u64,
        is_cancelled: &mut impl FnMut() -> bool,
    ) -> Result<Activity, SpectrumError> {
        if is_cancelled() {
            return Err(SpectrumError::new(
                ErrorKind::Cancelled,
                "the motion request was cancelled",
            ));
        }
        let since = match since.or_else(|| self.summaries.front().map(|s| s.frame)) {
            Some(id) => id,
            None => {
                return Err(SpectrumError::new(
                    ErrorKind::Busy,
                    "no frame has been captured yet",
                ));
            }
        };
        let changes = self.changes_since_with_cancel(since, region, is_cancelled)?;
        let from = self.summary(since)?.captured_at;
        let end = until.unwrap_or(changes.newest);
        if end < since {
            return Err(SpectrumError::new(
                ErrorKind::InvalidArgument,
                "until precedes since",
            ));
        }
        if until.is_some() {
            let first = self.summary(since)?;
            let last = self.summary(end)?;
            let current = self.summary(changes.newest)?;
            if first.generation != last.generation || last.generation != current.generation {
                return Err(SpectrumError::new(
                    ErrorKind::StaleReference,
                    "bounded motion crosses a surface generation",
                ));
            }
        }
        let surface =
            self.newest.as_ref().map(|f| f.bounds()).ok_or_else(|| {
                SpectrumError::new(ErrorKind::Busy, "no frame has been captured yet")
            })?;
        let region = region.unwrap_or(surface);
        let mut motions: Vec<Motion> = Vec::new();
        let mut summaries_in_range = 0u64;
        for (index, summary) in self.summaries.iter().enumerate() {
            if index % 64 == 0 && is_cancelled() {
                return Err(SpectrumError::new(
                    ErrorKind::Cancelled,
                    "the motion request was cancelled",
                ));
            }
            if summary.frame <= since || summary.frame > end {
                continue;
            }
            summaries_in_range += 1;
            let Some(area) = touched(summary, region, surface) else {
                continue;
            };
            let at = summary.captured_at;
            match motions.last_mut() {
                Some(m) if at.0.saturating_sub(m.ended_at.0) <= gap_ns => {
                    m.last_frame = summary.frame;
                    m.ended_at = at;
                    m.ended_time_source = summary.time_source;
                    m.frames += 1;
                    m.area = around(Some(m.area), area);
                }
                _ => motions.push(Motion {
                    first_frame: summary.frame,
                    last_frame: summary.frame,
                    comparison_frame: index
                        .checked_sub(1)
                        .and_then(|i| self.summaries.get(i))
                        .filter(|previous| {
                            summary.diff.is_some() && previous.generation == summary.generation
                        })
                        .map(|previous| {
                            (previous.frame, previous.captured_at, previous.time_source)
                        }),
                    started_at: at,
                    ended_at: at,
                    started_time_source: summary.time_source,
                    ended_time_source: summary.time_source,
                    frames: 1,
                    area,
                }),
            }
        }
        if is_cancelled() {
            return Err(SpectrumError::new(
                ErrorKind::Cancelled,
                "the motion request was cancelled",
            ));
        }
        Ok(Activity {
            newest: end,
            through: self.summary(end)?.captured_at,
            from_frame: since,
            from,
            history_evicted_before_start: self.evicted_through.is_some_and(|id| id < since),
            skipped_frame_ids: if until.is_some() {
                end.0 - since.0 - summaries_in_range
            } else {
                changes.skipped_frame_ids
            },
            resized: if until.is_some() {
                false
            } else {
                changes.resized
            },
            motions,
        })
    }

    /// Motion plus the first retained unchanged sample after each stretch, all from
    /// this unchanged history view. A missing sample is unknown; it does not imply
    /// that the observed event ended.
    pub fn motion_until_with_unchanged_samples(
        &self,
        since: Option<FrameId>,
        until: Option<FrameId>,
        region: Option<Rect>,
        gap_ns: u64,
        mut is_cancelled: impl FnMut() -> bool,
    ) -> Result<MotionRegionActivity, SpectrumError> {
        let activity =
            self.motion_until_with_cancel(since, until, region, gap_ns, &mut is_cancelled)?;
        let bounds = self
            .newest
            .as_ref()
            .map(|frame| frame.bounds())
            .ok_or_else(|| SpectrumError::new(ErrorKind::Busy, "no frame has been captured yet"))?;
        let region = region.unwrap_or(bounds);
        let mut first_unchanged_samples = Vec::with_capacity(activity.motions.len());
        let mut summary_index = 0;
        for (index, motion) in activity.motions.iter().enumerate() {
            if index % 64 == 0 && is_cancelled() {
                return Err(SpectrumError::new(
                    ErrorKind::Cancelled,
                    "the motion request was cancelled",
                ));
            }
            while self
                .summaries
                .get(summary_index)
                .is_some_and(|summary| summary.frame <= motion.last_frame)
            {
                summary_index += 1;
                if summary_index % 64 == 0 && is_cancelled() {
                    return Err(SpectrumError::new(
                        ErrorKind::Cancelled,
                        "the motion request was cancelled",
                    ));
                }
            }
            if self
                .evicted_through
                .is_some_and(|evicted| evicted > motion.last_frame)
            {
                first_unchanged_samples.push(None);
                continue;
            }
            let sample = self
                .summary(motion.first_frame)
                .ok()
                .zip(self.summary(motion.last_frame).ok())
                .filter(|(first, last)| first.generation == last.generation)
                .and_then(|(_, last)| {
                    let next_motion = activity.motions.get(index + 1).map(|next| next.first_frame);
                    self.summaries.get(summary_index).filter(|summary| {
                        summary.frame <= activity.newest
                            && !next_motion.is_some_and(|frame| summary.frame >= frame)
                            && summary.generation == last.generation
                            && summary.diff.is_some()
                            && touched(summary, region, bounds).is_none()
                    })
                })
                .map(|summary| MotionUnchangedSample {
                    frame: summary.frame,
                    generation: summary.generation,
                    captured_at: summary.captured_at,
                    time_source: summary.time_source,
                });
            first_unchanged_samples.push(sample);
        }
        if is_cancelled() {
            return Err(SpectrumError::new(
                ErrorKind::Cancelled,
                "the motion request was cancelled",
            ));
        }
        Ok(MotionRegionActivity {
            activity,
            first_unchanged_samples,
        })
    }

    /// How `region` (default: the whole surface) answered something sent at `sent`, in
    /// the capture source's time, when `before` was the newest frame.
    ///
    /// Errors as [`History::changes_since`] for `before` (`expired_frame` once what
    /// changed after it is no longer all retained), and `stale_reference` when this
    /// history's frames up to `before` are later than `sent`: another capture's.
    pub fn response_to(
        &self,
        before: FrameId,
        sent: MonotonicNanos,
        region: Option<Rect>,
        gap_ns: u64,
    ) -> Result<Response, SpectrumError> {
        let changes = self.changes_since(before, region)?;
        if self
            .summaries
            .iter()
            .any(|s| s.frame <= before && s.captured_at > sent)
        {
            return Err(SpectrumError::new(
                ErrorKind::StaleReference,
                "the frame belongs to another capture than the time given",
            ));
        }
        let surface =
            self.newest.as_ref().map(|f| f.bounds()).ok_or_else(|| {
                SpectrumError::new(ErrorKind::Busy, "no frame has been captured yet")
            })?;
        let region = region.unwrap_or(surface);
        let mut motion: Option<Motion> = None;
        let mut moving_before = false;
        // `before` is the response baseline, not merely a consistency check. It
        // cannot become a response motion when its timestamp ties `sent`, but
        // recent changes through the baseline still establish `moving_before`.
        for (index, summary) in self.summaries.iter().enumerate() {
            let Some(area) = touched(summary, region, surface) else {
                continue;
            };
            let at = summary.captured_at;
            if summary.frame <= before {
                moving_before |=
                    at < sent && Some(summary.frame) != self.first_id && sent.0 - at.0 <= gap_ns;
                continue;
            }
            if at < sent {
                // The first frame of all is new, not a change.
                moving_before |= Some(summary.frame) != self.first_id && sent.0 - at.0 <= gap_ns;
                continue;
            }
            match &mut motion {
                None => {
                    motion = Some(Motion {
                        first_frame: summary.frame,
                        last_frame: summary.frame,
                        comparison_frame: index
                            .checked_sub(1)
                            .and_then(|i| self.summaries.get(i))
                            .filter(|previous| {
                                summary.diff.is_some() && previous.generation == summary.generation
                            })
                            .map(|previous| {
                                (previous.frame, previous.captured_at, previous.time_source)
                            }),
                        started_at: at,
                        ended_at: at,
                        started_time_source: summary.time_source,
                        ended_time_source: summary.time_source,
                        frames: 1,
                        area,
                    });
                }
                Some(m) if at.0.saturating_sub(m.ended_at.0) <= gap_ns => {
                    m.last_frame = summary.frame;
                    m.ended_at = at;
                    m.ended_time_source = summary.time_source;
                    m.frames += 1;
                    m.area = around(Some(m.area), area);
                }
                Some(_) => break,
            }
        }
        Ok(Response {
            newest: changes.newest,
            skipped_frame_ids: changes.skipped_frame_ids,
            motion,
            moving_before,
            resized: changes.resized,
        })
    }

    /// How the whole surface answered something sent at `sent`, counting only the
    /// tiles that were not already changing just before it (see
    /// [`ScopedResponse`]). `before` is the response baseline, as in
    /// [`History::response_to`]. A tile is prior activity when it changed in at least
    /// `PRIOR_ACTIVITY_MIN_FRAMES` frames captured in the `lookback_ns` before `sent`.
    ///
    /// `Ok(None)` when no tile was prior activity (the whole-surface answer is the
    /// same) or when the tile grid is not comparable across that span (a generation
    /// change, or diffs of different grids): the scoped answer is then unavailable,
    /// never guessed. Errors as [`History::response_to`].
    pub fn response_outside_prior_activity(
        &self,
        before: FrameId,
        sent: MonotonicNanos,
        gap_ns: u64,
        lookback_ns: u64,
    ) -> Result<Option<ScopedResponse>, SpectrumError> {
        // Same expiry, ordering and surface checks as the whole-surface answer.
        self.response_to(before, sent, None, gap_ns)?;
        let from = sent.0.saturating_sub(lookback_ns);
        // The grid every diff used here must share; a diff-less summary (the first
        // frame of a generation) inside the span makes tiles incomparable.
        let mut grid: Option<TileGrid> = None;
        let mut counts: Vec<u32> = Vec::new();
        let mut lookback_frames = 0u64;
        let mut previous_id: Option<FrameId> = None;
        let mut gaps = false;
        for summary in &self.summaries {
            let at = summary.captured_at.0;
            if at < from {
                previous_id = Some(summary.frame);
                continue;
            }
            if at >= sent.0 {
                break;
            }
            if previous_id.is_some_and(|p| summary.frame.0 != p.0 + 1) {
                gaps = true;
            }
            previous_id = Some(summary.frame);
            lookback_frames += 1;
            let Some(diff) = &summary.diff else {
                if Some(summary.frame) == self.first_id {
                    continue;
                }
                return Ok(None);
            };
            if !same_grid(&mut grid, diff) {
                return Ok(None);
            }
            let (tx, ty) = diff.tiles();
            counts.resize(tx as usize * ty as usize, 0);
            for y in 0..ty {
                for x in 0..tx {
                    if diff.is_changed(x, y) {
                        counts[y as usize * tx as usize + x as usize] += 1;
                    }
                }
            }
        }
        let prior: Vec<bool> = counts
            .iter()
            .map(|&n| n >= PRIOR_ACTIVITY_MIN_FRAMES)
            .collect();
        let excluded_tiles = prior.iter().filter(|&&p| p).count();
        if excluded_tiles == 0 {
            return Ok(None);
        }
        let Some(((width, height), (tiles_x, _), tile)) = grid else {
            return Ok(None);
        };
        let excluded_area = prior
            .iter()
            .enumerate()
            .filter(|(_, p)| **p)
            .map(|(i, _)| {
                let (x, y) = ((i as u32 % tiles_x) * tile, (i as u32 / tiles_x) * tile);
                Rect {
                    x,
                    y,
                    width: tile.min(width - x),
                    height: tile.min(height - y),
                }
            })
            .fold(None, |all, r| Some(around(all, r)));
        // The history covers the whole lookback only if a summary captured at or
        // before its start is still held and no frame id is missing inside it.
        let covered = self
            .summaries
            .front()
            .is_some_and(|s| s.captured_at.0 <= from);
        let mut motion: Option<Motion> = None;
        for (index, summary) in self.summaries.iter().enumerate() {
            if summary.frame <= before || summary.captured_at < sent {
                continue;
            }
            let Some(diff) = &summary.diff else {
                return Ok(None);
            };
            if !same_grid(&mut grid, diff) {
                return Ok(None);
            }
            let Some(area) = diff
                .changed_rects()
                .into_iter()
                .filter(|r| {
                    let i = (r.y / tile) as usize * tiles_x as usize + (r.x / tile) as usize;
                    !prior.get(i).copied().unwrap_or(false)
                })
                .fold(None, |all, r| Some(around(all, r)))
            else {
                continue;
            };
            let at = summary.captured_at;
            match &mut motion {
                None => {
                    motion = Some(Motion {
                        first_frame: summary.frame,
                        last_frame: summary.frame,
                        comparison_frame: index
                            .checked_sub(1)
                            .and_then(|i| self.summaries.get(i))
                            .filter(|previous| previous.generation == summary.generation)
                            .map(|previous| {
                                (previous.frame, previous.captured_at, previous.time_source)
                            }),
                        started_at: at,
                        ended_at: at,
                        started_time_source: summary.time_source,
                        ended_time_source: summary.time_source,
                        frames: 1,
                        area,
                    });
                }
                Some(m) if at.0.saturating_sub(m.ended_at.0) <= gap_ns => {
                    m.last_frame = summary.frame;
                    m.ended_at = at;
                    m.ended_time_source = summary.time_source;
                    m.frames += 1;
                    m.area = around(Some(m.area), area);
                }
                Some(_) => break,
            }
        }
        Ok(Some(ScopedResponse {
            lookback_ns,
            lookback_complete: covered && !gaps,
            lookback_frames,
            excluded_tiles,
            excluded_area,
            motion,
        }))
    }

    /// The held frames in which `region` changed after the frame `since` (default: the
    /// oldest still summarised). Errors as [`History::changes_since`].
    pub fn changed_frames(
        &self,
        since: Option<FrameId>,
        region: Option<Rect>,
    ) -> Result<ChangedFrames, SpectrumError> {
        let busy = || SpectrumError::new(ErrorKind::Busy, "no frame has been captured yet");
        let since = since
            .or_else(|| self.summaries.front().map(|s| s.frame))
            .ok_or_else(busy)?;
        self.changes_since(since, region)?;
        let newest = self.newest.as_ref().ok_or_else(busy)?;
        let surface = newest.bounds();
        let region = region.unwrap_or(surface);
        let mut frames = Vec::new();
        let mut lost = 0;
        for summary in self.summaries.iter().filter(|s| s.frame > since) {
            if touched(summary, region, surface).is_none() {
                continue;
            }
            match self.frame(summary.frame) {
                Ok(_) => frames.push((summary.frame, summary.captured_at)),
                Err(_) => lost += 1,
            }
        }
        match frames.first() {
            None => frames.push((newest.meta.id, newest.meta.captured_at)),
            Some(&(first, _)) if lost == 0 => {
                let before = self.frames.iter().rev().find(|f| f.meta.id < first);
                if let Some(f) = before {
                    frames.insert(0, (f.meta.id, f.meta.captured_at));
                }
            }
            Some(_) => {}
        }
        Ok(ChangedFrames { frames, lost })
    }

    /// The most recent frame, which is the current content of the surface however
    /// old it is. `None` before the first frame and after [`History::clear`].
    pub fn newest(&self) -> Option<Arc<Frame>> {
        self.newest.clone()
    }

    /// Bytes held: the pixel ring plus the diff base if it is not already in the ring.
    pub fn bytes_in_use(&self) -> usize {
        let base_outside_ring = match (&self.newest, self.frames.back()) {
            (Some(n), Some(b)) if n.meta.id == b.meta.id => 0,
            (Some(n), _) => n.pixels.len(),
            (None, _) => 0,
        };
        self.pixel_bytes + base_outside_ring
    }

    pub fn coverage(&self) -> Coverage {
        Coverage {
            pixel_frames: self.frames.len(),
            pixel_bytes: self.pixel_bytes,
            oldest_pixel: self.frames.front().map(|f| f.meta.id),
            summaries: self.summaries.len(),
            oldest_summary: self.summaries.front().map(|s| s.frame),
            newest: self.newest.as_ref().map(|f| f.meta.id),
            missed_frames: self.missed,
            pixels_evicted: self.pixels_evicted,
            summaries_evicted: self.summaries_evicted,
        }
    }

    fn not_retained(&self, id: FrameId) -> SpectrumError {
        match (self.first_id, &self.newest) {
            (Some(first), Some(newest)) if id >= first && id <= newest.meta.id => {
                SpectrumError::new(
                    ErrorKind::ExpiredFrame,
                    format!(
                        "frame {} is no longer retained (expired, or dropped before reaching history)",
                        id.0
                    ),
                )
            }
            _ => SpectrumError::new(
                ErrorKind::StaleReference,
                format!("frame {} is outside the range this history has seen", id.0),
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use spectrum_contracts::{FrameMeta, PixelFormat, SurfaceId, TimeSource};

    const MS: u64 = 1_000_000;

    fn frame(id: u64, gen_: u64, t_ms: u64, w: u32, h: u32, fill: u8) -> Frame {
        Frame {
            meta: FrameMeta {
                id: FrameId(id),
                surface: SurfaceId(1),
                generation: Generation(gen_),
                captured_at: MonotonicNanos(t_ms * MS),
                time_source: TimeSource::Capture,
            },
            width: w,
            height: h,
            format: PixelFormat::Rgba8,
            pixels: vec![fill; (w * h * 4) as usize],
        }
    }

    /// 8x8 RGBA = 256 bytes per frame.
    const FRAME_BYTES: usize = 8 * 8 * 4;

    fn cfg() -> HistoryConfig {
        HistoryConfig {
            max_pixel_bytes: usize::MAX,
            max_pixel_age_ns: u64::MAX,
            max_summary_age_ns: u64::MAX,
            max_summaries: usize::MAX,
            tile: 8,
        }
    }

    fn kind<T: std::fmt::Debug>(r: Result<T, SpectrumError>) -> ErrorKind {
        r.unwrap_err().kind()
    }

    #[test]
    fn default_profile_keeps_a_response_baseline_past_the_longest_wait() {
        let mut h = History::new(HistoryConfig {
            tile: 8,
            ..HistoryConfig::default()
        });
        // A continuously changing 30 fps surface: frame 1 is the input baseline.
        let mut id = 0;
        let mut push_until = |h: &mut History, end_ms: u64| {
            while id * 33 < end_ms {
                id += 1;
                h.push(frame(id, 1, (id - 1) * 33, 8, 8, (id % 2) as u8))
                    .unwrap();
            }
        };
        push_until(&mut h, 25_000);
        // A 10 s wait asked for some seconds after the action is still answered,
        // while superseded pixels have expired on their own 10 s limit.
        assert!(
            h.response_to(FrameId(1), MonotonicNanos(1), None, 300 * MS)
                .is_ok()
        );
        assert_eq!(kind(h.frame(FrameId(2))), ErrorKind::ExpiredFrame);
        // Expiry stays an explicit outcome once the summaries are gone.
        push_until(&mut h, 62_000);
        assert_eq!(
            kind(h.response_to(FrameId(1), MonotonicNanos(1), None, 300 * MS)),
            ErrorKind::ExpiredFrame
        );
    }

    #[test]
    fn summaries_carry_the_diff_against_the_previous_frame() {
        let mut h = History::new(cfg());
        h.push(frame(1, 1, 0, 16, 16, 0)).unwrap();
        h.push(frame(2, 1, 33, 16, 16, 0)).unwrap();
        let mut changed = frame(3, 1, 66, 16, 16, 0);
        changed.pixels[(9 * 16 + 9) * 4] = 9; // pixel (9, 9) -> tile (1, 1)
        h.push(changed).unwrap();

        assert!(h.summary(FrameId(1)).unwrap().diff.is_none());
        assert!(
            h.summary(FrameId(2))
                .unwrap()
                .diff
                .as_ref()
                .unwrap()
                .is_identical()
        );
        let d = h.summary(FrameId(3)).unwrap().diff.as_ref().unwrap();
        assert_eq!(d.changed_count(), 1);
        assert!(d.is_changed(1, 1));
    }

    #[test]
    fn motion_identifies_retained_comparison_without_inventing_one_across_generations() {
        let mut h = History::new(cfg());
        h.push(frame(1, 1, 0, 8, 8, 0)).unwrap();
        let mut received = frame(3, 1, 30, 8, 8, 1);
        received.meta.time_source = TimeSource::Receive;
        h.push(received).unwrap();
        h.push(frame(4, 2, 60, 8, 8, 2)).unwrap();
        let activity = h.motion_since(Some(FrameId(1)), None, 10 * MS).unwrap();
        assert_eq!(activity.motions.len(), 2);
        assert_eq!(
            activity.motions[0].comparison_frame,
            Some((FrameId(1), MonotonicNanos(0), TimeSource::Capture))
        );
        assert_eq!(activity.motions[1].comparison_frame, None);
        assert_eq!(activity.motions[0].started_time_source, TimeSource::Receive);
        assert_eq!(activity.motions[1].started_time_source, TimeSource::Capture);
        assert_eq!(activity.skipped_frame_ids, 1);
    }

    #[test]
    fn byte_budget_evicts_pixels_but_keeps_summaries() {
        let mut h = History::new(HistoryConfig {
            max_pixel_bytes: 2 * FRAME_BYTES,
            ..cfg()
        });
        for i in 1..=5 {
            h.push(frame(i, 1, i * 33, 8, 8, i as u8)).unwrap();
        }
        assert_eq!(kind(h.frame(FrameId(1))), ErrorKind::ExpiredFrame);
        assert!(h.summary(FrameId(1)).is_ok());
        assert!(h.frame(FrameId(4)).is_ok() && h.frame(FrameId(5)).is_ok());
        let c = h.coverage();
        assert_eq!((c.pixel_frames, c.pixels_evicted), (2, 3));
        assert_eq!(c.oldest_pixel, Some(FrameId(4)));
        assert_eq!(c.oldest_summary, Some(FrameId(1)));
    }

    #[test]
    fn pixel_age_is_measured_from_the_newest_capture_time() {
        let mut h = History::new(HistoryConfig {
            max_pixel_age_ns: 100 * MS,
            ..cfg()
        });
        h.push(frame(1, 1, 0, 8, 8, 0)).unwrap();
        h.push(frame(2, 1, 50, 8, 8, 0)).unwrap();
        h.push(frame(3, 1, 200, 8, 8, 0)).unwrap();
        assert_eq!(kind(h.frame(FrameId(1))), ErrorKind::ExpiredFrame);
        assert_eq!(kind(h.frame(FrameId(2))), ErrorKind::ExpiredFrame);
        assert!(h.frame(FrameId(3)).is_ok());
    }

    #[test]
    fn summaries_expire_by_age_and_by_count() {
        let mut by_age = History::new(HistoryConfig {
            max_summary_age_ns: 100 * MS,
            ..cfg()
        });
        by_age.push(frame(1, 1, 0, 8, 8, 0)).unwrap();
        by_age.push(frame(2, 1, 500, 8, 8, 0)).unwrap();
        assert_eq!(kind(by_age.summary(FrameId(1))), ErrorKind::ExpiredFrame);
        assert!(by_age.summary(FrameId(2)).is_ok());

        let mut by_count = History::new(HistoryConfig {
            max_summaries: 2,
            ..cfg()
        });
        for i in 1..=4 {
            by_count.push(frame(i, 1, i * 10, 8, 8, 0)).unwrap();
        }
        assert_eq!(by_count.coverage().summaries, 2);
        assert_eq!(by_count.coverage().summaries_evicted, 2);
    }

    #[test]
    fn ids_outside_the_seen_range_are_stale_not_expired() {
        let mut h = History::new(cfg());
        assert_eq!(kind(h.frame(FrameId(1))), ErrorKind::StaleReference);
        h.push(frame(5, 1, 0, 8, 8, 0)).unwrap();
        h.push(frame(6, 1, 33, 8, 8, 0)).unwrap();
        assert_eq!(kind(h.frame(FrameId(4))), ErrorKind::StaleReference);
        assert_eq!(kind(h.frame(FrameId(99))), ErrorKind::StaleReference);
    }

    #[test]
    fn skipped_ids_are_reported_as_missed_frames() {
        let mut h = History::new(cfg());
        for (id, t) in [(1, 0), (2, 33), (5, 66)] {
            h.push(frame(id, 1, t, 8, 8, 0)).unwrap();
        }
        assert_eq!(h.coverage().missed_frames, 2);
        // A dropped id inside the range is reported as not retained, not invented.
        assert_eq!(kind(h.frame(FrameId(3))), ErrorKind::ExpiredFrame);
    }

    #[test]
    fn a_new_generation_starts_without_a_diff_and_cannot_be_compared_across() {
        let mut h = History::new(cfg());
        h.push(frame(1, 1, 0, 8, 8, 0)).unwrap();
        h.push(frame(2, 1, 33, 8, 8, 0)).unwrap();
        h.push(frame(3, 2, 66, 16, 16, 0)).unwrap(); // resized
        assert!(h.summary(FrameId(3)).unwrap().diff.is_none());
        assert_eq!(
            kind(h.diff(FrameId(2), FrameId(3))),
            ErrorKind::StaleReference
        );
        assert_eq!(h.coverage().missed_frames, 0);
    }

    #[test]
    fn out_of_order_frames_are_rejected_without_changing_state() {
        let mut h = History::new(cfg());
        h.push(frame(1, 1, 0, 8, 8, 0)).unwrap();
        h.push(frame(2, 1, 33, 8, 8, 0)).unwrap();
        let before = h.coverage();
        assert_eq!(
            kind(h.push(frame(2, 1, 40, 8, 8, 0))),
            ErrorKind::StaleReference
        );
        assert_eq!(
            kind(h.push(frame(3, 1, 10, 8, 8, 0))),
            ErrorKind::StaleReference
        );
        assert_eq!(h.coverage(), before);
    }

    #[test]
    fn an_incomparable_frame_is_rejected_without_changing_state() {
        let mut h = History::new(cfg());
        h.push(frame(1, 1, 0, 8, 8, 0)).unwrap();
        let before = (h.coverage(), h.bytes_in_use());
        // Same generation but a different size: a backend bug, reported, not recorded.
        assert_eq!(
            kind(h.push(frame(2, 1, 33, 16, 16, 0))),
            ErrorKind::Unsupported
        );
        assert_eq!((h.coverage(), h.bytes_in_use()), before);
    }

    #[test]
    fn evict_expires_superseded_history_but_never_the_current_frame() {
        let aging = HistoryConfig {
            max_pixel_age_ns: 100 * MS,
            max_summary_age_ns: 100 * MS,
            ..cfg()
        };
        let mut h = History::new(aging);
        h.push(frame(1, 1, 0, 8, 8, 0)).unwrap();
        h.push(frame(2, 1, 33, 8, 8, 0)).unwrap();

        // No frames arrive for a long time (a static screen on a change-driven backend).
        h.evict(MonotonicNanos(1000 * MS));

        let c = h.coverage();
        assert_eq!((c.pixel_frames, c.summaries), (1, 1));
        assert_eq!(kind(h.frame(FrameId(1))), ErrorKind::ExpiredFrame);
        assert_eq!(kind(h.summary(FrameId(1))), ErrorKind::ExpiredFrame);
        assert!(h.frame(FrameId(2)).is_ok());
        assert!(h.summary(FrameId(2)).is_ok());
        assert_eq!(h.bytes_in_use(), FRAME_BYTES);

        // A lone frame, however old, is still the current content of the surface.
        let mut lone = History::new(aging);
        lone.push(frame(1, 1, 0, 8, 8, 0)).unwrap();
        lone.evict(MonotonicNanos(1_000_000 * MS));
        assert!(lone.frame(FrameId(1)).is_ok());
        assert!(lone.summary(FrameId(1)).is_ok());
    }

    #[test]
    fn forgetting_older_frames_keeps_the_newest_and_the_summaries() {
        let mut h = History::new(cfg());
        h.forget_older(); // nothing yet
        for i in 1..=3 {
            h.push(frame(i, 1, i * 33, 8, 8, i as u8)).unwrap();
        }
        h.forget_older();
        assert_eq!(kind(h.frame(FrameId(1))), ErrorKind::ExpiredFrame);
        assert_eq!(kind(h.frame(FrameId(2))), ErrorKind::ExpiredFrame);
        assert!(h.frame(FrameId(3)).is_ok());
        assert_eq!(h.bytes_in_use(), FRAME_BYTES);
        let c = h.coverage();
        assert_eq!((c.pixel_frames, c.pixels_evicted, c.summaries), (1, 2, 3));
        assert!(h.changes_since(FrameId(1), None).unwrap().area.is_some());
        // Later frames are held as before, compared with the one that stayed.
        h.push(frame(4, 1, 132, 8, 8, 4)).unwrap();
        assert!(h.frame(FrameId(3)).is_ok() && h.frame(FrameId(4)).is_ok());
        assert!(h.summary(FrameId(4)).unwrap().diff.is_some());

        // A newest frame over the budget is not in the ring; it stays all the same.
        let mut big = History::new(HistoryConfig {
            max_pixel_bytes: FRAME_BYTES / 2,
            ..cfg()
        });
        big.push(frame(1, 1, 0, 8, 8, 0)).unwrap();
        big.forget_older();
        assert!(big.frame(FrameId(1)).is_ok());
    }

    #[test]
    fn a_frame_larger_than_the_budget_is_held_only_as_the_current_frame() {
        let mut h = History::new(HistoryConfig {
            max_pixel_bytes: FRAME_BYTES / 2,
            ..cfg()
        });
        h.push(frame(1, 1, 0, 8, 8, 0)).unwrap();
        h.push(frame(2, 1, 33, 8, 8, 1)).unwrap();

        // The ring cannot hold it, but the newest frame is always held as the diff
        // base, so it stays retrievable; the superseded frame does not.
        assert_eq!(h.coverage().pixel_frames, 0);
        assert_eq!(kind(h.frame(FrameId(1))), ErrorKind::ExpiredFrame);
        assert!(h.frame(FrameId(2)).is_ok());
        assert!(h.summary(FrameId(2)).unwrap().diff.is_some());
        assert_eq!(h.bytes_in_use(), FRAME_BYTES);

        // Once superseded it is gone like any other frame.
        h.push(frame(3, 1, 66, 8, 8, 2)).unwrap();
        assert_eq!(kind(h.frame(FrameId(2))), ErrorKind::ExpiredFrame);
        assert!(h.frame(FrameId(3)).is_ok());
    }

    #[test]
    fn on_demand_diff_matches_the_stored_summary_and_needs_retained_pixels() {
        let mut h = History::new(HistoryConfig {
            max_pixel_bytes: 2 * FRAME_BYTES,
            ..cfg()
        });
        h.push(frame(1, 1, 0, 8, 8, 0)).unwrap();
        h.push(frame(2, 1, 33, 8, 8, 7)).unwrap();
        let stored = h.summary(FrameId(2)).unwrap().diff.clone().unwrap();
        assert_eq!(h.diff(FrameId(1), FrameId(2)).unwrap(), stored);

        h.push(frame(3, 1, 66, 8, 8, 8)).unwrap();
        assert_eq!(
            kind(h.diff(FrameId(1), FrameId(3))),
            ErrorKind::ExpiredFrame
        );
    }

    #[test]
    fn bounded_motion_rejects_expired_and_cross_generation_endpoints() {
        let mut h = History::new(HistoryConfig {
            max_summaries: 3,
            ..cfg()
        });
        for id in 1..=3 {
            h.push(frame(id, 1, id * 100, 8, 8, id as u8)).unwrap();
        }
        let bounded = h
            .motion_until(Some(FrameId(1)), Some(FrameId(2)), None, MS)
            .unwrap();
        assert_eq!(bounded.newest, FrameId(2));
        assert_eq!(bounded.through, MonotonicNanos(200 * MS));
        assert_eq!(bounded.motions.last().unwrap().last_frame, FrameId(2));
        assert_eq!(
            kind(h.motion_until(Some(FrameId(2)), Some(FrameId(1)), None, MS)),
            ErrorKind::InvalidArgument
        );
        h.push(frame(4, 2, 400, 16, 16, 4)).unwrap();
        assert_eq!(
            kind(h.motion_until(Some(FrameId(2)), Some(FrameId(3)), None, MS)),
            ErrorKind::StaleReference
        );
        assert_eq!(
            kind(h.motion_until(Some(FrameId(1)), Some(FrameId(2)), None, MS)),
            ErrorKind::ExpiredFrame
        );
    }

    #[test]
    fn summaries_between_selects_a_time_range() {
        let mut h = History::new(cfg());
        for i in 1..=5 {
            h.push(frame(i, 1, i * 100, 8, 8, 0)).unwrap();
        }
        let ids: Vec<u64> = h
            .summaries_between(MonotonicNanos(200 * MS), MonotonicNanos(400 * MS))
            .map(|s| s.frame.0)
            .collect();
        assert_eq!(ids, vec![2, 3, 4]);
    }

    #[test]
    fn summaries_after_frame_requires_a_retained_baseline_and_returns_fifo_successors() {
        let mut history = History::new(HistoryConfig::default());
        for id in 1..=3 {
            history.push(frame(id, 1, id * 10, 2, 2, id as u8)).unwrap();
        }

        let successors = history
            .summaries_after_frame(FrameId(1))
            .unwrap()
            .map(|summary| summary.frame)
            .collect::<Vec<_>>();
        assert_eq!(successors, [FrameId(2), FrameId(3)]);
        assert!(
            history
                .summaries_after_frame(FrameId(3))
                .unwrap()
                .next()
                .is_none()
        );
    }

    #[test]
    fn summaries_after_frame_does_not_return_a_partial_set_after_eviction() {
        let mut history = History::new(HistoryConfig {
            max_summaries: 2,
            ..HistoryConfig::default()
        });
        for id in 1..=3 {
            history.push(frame(id, 1, id * 10, 2, 2, id as u8)).unwrap();
        }

        let error = history.summaries_after_frame(FrameId(1)).err().unwrap();
        assert_eq!(error.kind(), ErrorKind::ExpiredFrame);
    }

    #[test]
    fn memory_plateaus_under_a_long_run() {
        let mut h = History::new(HistoryConfig {
            max_pixel_bytes: 4 * FRAME_BYTES,
            max_summaries: 50,
            ..cfg()
        });
        let mut peak = 0;
        for i in 1..=10_000u64 {
            h.push(frame(i, 1, i * 33, 8, 8, i as u8)).unwrap();
            peak = peak.max(h.bytes_in_use());
        }
        let c = h.coverage();
        assert!(peak <= 4 * FRAME_BYTES, "peak {peak}");
        assert!(c.pixel_frames <= 4 && c.summaries <= 50);
        assert_eq!(c.pixels_evicted, 10_000 - c.pixel_frames as u64);
    }

    fn rect(x: u32, y: u32, width: u32, height: u32) -> Rect {
        Rect {
            x,
            y,
            width,
            height,
        }
    }

    /// A 32x16 frame (tiles of 8) with the pixels at `marks` set.
    fn marked(id: u64, t_ms: u64, marks: &[(u32, u32)]) -> Frame {
        let mut f = frame(id, 1, t_ms, 32, 16, 0);
        for &(x, y) in marks {
            f.pixels[((y * 32 + x) * 4) as usize] = 9;
        }
        f
    }

    #[test]
    fn changed_tiles_since_lists_each_distinct_tile_not_only_the_box_around_them() {
        let mut h = History::new(cfg());
        h.push(marked(1, 100, &[])).unwrap();
        // Two separate tiles change (a blinking caret and a far panel); the first one
        // twice, as a blink that is undone again.
        h.push(marked(2, 200, &[(1, 1)])).unwrap();
        h.push(marked(3, 300, &[(25, 9)])).unwrap();
        h.push(marked(4, 400, &[(1, 1), (25, 9)])).unwrap();

        let (changes, tiles) = h.changed_tiles_since(FrameId(1), None).unwrap();
        assert_eq!(changes.area, Some(rect(0, 0, 32, 16)));
        assert_eq!(tiles, vec![rect(0, 0, 8, 8), rect(24, 8, 8, 8)]);
        // Clipped to a region; the box around both is not reported as a tile.
        let (_, left) = h
            .changed_tiles_since(FrameId(1), Some(rect(0, 0, 4, 4)))
            .unwrap();
        assert_eq!(left, vec![rect(0, 0, 4, 4)]);
        let (quiet, none) = h
            .changed_tiles_since(FrameId(1), Some(rect(8, 0, 8, 8)))
            .unwrap();
        assert_eq!((quiet.area, none), (None, Vec::new()));
    }

    #[test]
    fn changes_since_a_frame_are_gathered_within_a_region() {
        let mut h = History::new(cfg());
        assert_eq!(kind(h.changes_since(FrameId(1), None)), ErrorKind::Busy);
        h.push(marked(1, 100, &[])).unwrap();
        h.push(marked(2, 200, &[(1, 1)])).unwrap();
        // A change that is undone again still counts.
        h.push(marked(3, 300, &[(1, 1), (25, 9)])).unwrap();
        h.push(marked(4, 400, &[(1, 1)])).unwrap();
        // The same pixels once more: nothing changed.
        h.push(marked(5, 500, &[(1, 1)])).unwrap();

        let all = h.changes_since(FrameId(1), None).unwrap();
        assert_eq!(all.newest, FrameId(5));
        assert_eq!(all.area, Some(rect(0, 0, 32, 16)));
        assert_eq!(all.unchanged_since, MonotonicNanos(400 * MS));
        assert!(!all.resized);
        // Nothing after frame 4.
        let none = h.changes_since(FrameId(4), None).unwrap();
        assert_eq!(none.area, None);
        assert_eq!(none.unchanged_since, MonotonicNanos(400 * MS));
        // In a region: clipped to it, and quiet since its own last change.
        let left = h.changes_since(FrameId(1), Some(rect(0, 0, 4, 4))).unwrap();
        assert_eq!(left.area, Some(rect(0, 0, 4, 4)));
        assert_eq!(left.unchanged_since, MonotonicNanos(200 * MS));
        let elsewhere = h.changes_since(FrameId(2), Some(rect(0, 8, 8, 8))).unwrap();
        assert_eq!(elsewhere.area, None);

        for bad in [rect(0, 0, 0, 4), rect(30, 0, 4, 4)] {
            assert_eq!(
                kind(h.changes_since(FrameId(1), Some(bad))),
                ErrorKind::InvalidArgument
            );
        }
        assert_eq!(
            kind(h.changes_since(FrameId(9), None)),
            ErrorKind::StaleReference
        );
    }

    #[test]
    fn a_resize_changes_everything_and_lost_summaries_are_not_guessed() {
        let mut h = History::new(HistoryConfig {
            max_summaries: 2,
            ..cfg()
        });
        h.push(marked(1, 100, &[])).unwrap();
        h.push(frame(2, 2, 200, 16, 16, 0)).unwrap();
        // A region of the old size, no longer inside: compared as far as it fits.
        let c = h
            .changes_since(FrameId(1), Some(rect(8, 0, 24, 8)))
            .unwrap();
        assert!(c.resized);
        assert_eq!(c.area, Some(rect(8, 0, 8, 8)));
        h.push(frame(3, 2, 300, 16, 16, 1)).unwrap();
        h.push(frame(4, 2, 400, 16, 16, 1)).unwrap();
        // The summaries of frames 1 and 2 are gone. Frame 2's own is not needed.
        assert!(h.changes_since(FrameId(2), None).is_ok());
        assert_eq!(
            kind(h.changes_since(FrameId(1), None)),
            ErrorKind::ExpiredFrame
        );
        // No change in what is retained: unchanged at least since its oldest summary.
        let quiet = h.changes_since(FrameId(4), None).unwrap();
        assert_eq!(quiet.unchanged_since, MonotonicNanos(300 * MS));
    }

    #[test]
    fn resized_region_history_is_clipped_to_current_surface() {
        let mut h = History::new(cfg());
        h.push(marked(1, 100, &[])).unwrap();
        // This change lies outside the smaller surface recorded next.
        h.push(marked(2, 200, &[(25, 9)])).unwrap();
        h.push(frame(3, 2, 300, 16, 16, 0)).unwrap();

        let region = rect(8, 0, 24, 16);
        let changes = h.changes_since(FrameId(1), Some(region)).unwrap();
        assert!(changes.resized);
        assert_eq!(changes.area, Some(rect(8, 0, 8, 16)));

        let motion = h
            .motion_since(Some(FrameId(1)), Some(region), 200 * MS)
            .unwrap();
        assert_eq!(motion.motions.len(), 1);
        assert_eq!(motion.motions[0].area, rect(8, 0, 8, 16));

        // A resize may clip an old region, but a region with no current pixels
        // cannot establish changes or stillness.
        assert_eq!(
            kind(h.changes_since(FrameId(1), Some(rect(24, 8, 8, 8)))),
            ErrorKind::InvalidArgument
        );
    }

    #[test]
    fn motion_scan_checks_cancellation_while_scanning_summaries() {
        use std::cell::Cell;

        let mut history = History::new(HistoryConfig {
            max_summaries: 256,
            ..cfg()
        });
        for id in 1..=130 {
            history.push(frame(id, 1, id * 33, 8, 8, id as u8)).unwrap();
        }

        let checks = Cell::new(0usize);
        let error = history
            .motion_until_with_unchanged_samples(
                Some(FrameId(1)),
                Some(FrameId(130)),
                None,
                0,
                || {
                    let next = checks.get() + 1;
                    checks.set(next);
                    // The first three checks occur before the resize scan starts;
                    // this trips at its second 64-summary checkpoint.
                    next >= 4
                },
            )
            .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Cancelled);
        assert_eq!(checks.get(), 4);
    }

    #[test]
    fn motion_is_grouped_into_stretches_with_their_times_and_places() {
        let mut h = History::new(cfg());
        assert_eq!(kind(h.motion_since(None, None, MS)), ErrorKind::Busy);
        // Something moves from 200 to 400 ms, rests, and moves again at 900 ms.
        for (id, t, marks) in [
            (1, 100, vec![]),
            (2, 200, vec![(1, 1)]),
            (3, 300, vec![(9, 1)]),
            (4, 400, vec![(17, 1)]),
            // The same pixels again: no motion.
            (5, 600, vec![(17, 1)]),
            (6, 900, vec![(25, 9)]),
        ] {
            h.push(marked(id, t, &marks)).unwrap();
        }
        let all = h.motion_since(None, None, 150 * MS).unwrap();
        assert_eq!(all.from_frame, FrameId(1));
        assert!(!all.history_evicted_before_start);
        assert_eq!(
            (all.newest, all.from),
            (FrameId(6), MonotonicNanos(100 * MS))
        );
        let spans: Vec<(u64, u64, u64)> = all
            .motions
            .iter()
            .map(|m| (m.started_at.0 / MS, m.ended_at.0 / MS, m.frames))
            .collect();
        assert_eq!(spans, [(200, 400, 3), (900, 900, 1)]);
        assert_eq!(all.motions[0].first_frame, FrameId(2));
        assert_eq!(all.motions[0].last_frame, FrameId(4));
        assert_eq!(all.motions[0].area, rect(0, 0, 24, 8));
        // A longer gap joins them; a shorter one splits every frame.
        let joined = h.motion_since(None, None, 500 * MS).unwrap();
        assert_eq!(joined.motions.len(), 1);
        assert_eq!(joined.motions[0].frames, 4);
        assert_eq!(h.motion_since(None, None, MS).unwrap().motions.len(), 4);
        // In a region only its own changes count, from the frame asked.
        let right = h
            .motion_since(Some(FrameId(3)), Some(rect(24, 8, 8, 8)), 150 * MS)
            .unwrap();
        assert_eq!(right.from, MonotonicNanos(300 * MS));
        assert_eq!(right.from_frame, FrameId(3));
        assert_eq!(right.motions.len(), 1);
        assert_eq!(right.motions[0].started_at, MonotonicNanos(900 * MS));
        let still = h.motion_since(Some(FrameId(6)), None, MS).unwrap();
        assert!(still.motions.is_empty() && !still.resized);
    }

    #[test]
    fn motion_reports_the_baseline_and_evicted_earlier_summaries() {
        let mut h = History::new(HistoryConfig {
            max_summaries: 2,
            ..cfg()
        });
        h.push(marked(1, 100, &[])).unwrap();
        h.push(marked(2, 200, &[(1, 1)])).unwrap();
        h.push(marked(3, 300, &[(9, 1)])).unwrap();
        let activity = h.motion_since(None, None, 200 * MS).unwrap();
        assert_eq!(activity.from_frame, FrameId(2));
        assert!(activity.history_evicted_before_start);
        assert_eq!(activity.motions[0].first_frame, FrameId(3));
        assert_eq!(
            kind(h.motion_since(Some(FrameId(1)), None, 200 * MS)),
            ErrorKind::ExpiredFrame
        );
    }

    #[test]
    fn motion_counts_frame_id_gaps_only_in_the_requested_interval() {
        let mut h = History::new(cfg());
        h.push(marked(1, 100, &[])).unwrap();
        h.push(marked(4, 200, &[(1, 1)])).unwrap();
        h.push(marked(6, 300, &[])).unwrap();
        assert_eq!(h.motion_since(None, None, MS).unwrap().skipped_frame_ids, 3);
        assert_eq!(
            h.motion_since(Some(FrameId(4)), None, MS)
                .unwrap()
                .skipped_frame_ids,
            1
        );
        assert_eq!(
            h.motion_since(Some(FrameId(6)), None, MS)
                .unwrap()
                .skipped_frame_ids,
            0
        );
    }

    #[test]
    fn a_response_is_the_first_stretch_from_the_moment_it_was_sent() {
        let mut h = History::new(cfg());
        // Still; something sent at 250 ms; an answer from 300 to 500 ms; a later,
        // separate change at 900 ms.
        for (id, t, marks) in [
            (1, 100, vec![]),
            (2, 200, vec![]),
            (3, 300, vec![(1, 1)]),
            (4, 400, vec![(9, 1)]),
            (5, 500, vec![(17, 1)]),
            (6, 900, vec![(25, 9)]),
        ] {
            h.push(marked(id, t, &marks)).unwrap();
        }
        let sent = MonotonicNanos(250 * MS);
        let r = h.response_to(FrameId(2), sent, None, 150 * MS).unwrap();
        let m = r.motion.unwrap();
        assert_eq!(
            (m.started_at.0 / MS, m.ended_at.0 / MS, m.frames),
            (300, 500, 3)
        );
        assert_eq!((r.newest, r.moving_before), (FrameId(6), false));
        // A longer gap takes the later change into the same answer.
        let long = h.response_to(FrameId(2), sent, None, 500 * MS).unwrap();
        assert_eq!(long.motion.unwrap().frames, 4);
        // In a region only its own changes count.
        let corner = h
            .response_to(FrameId(2), sent, Some(rect(24, 8, 8, 8)), 150 * MS)
            .unwrap();
        assert_eq!(corner.motion.unwrap().started_at.0 / MS, 900);
        // Nothing changed after it was sent.
        let none = h
            .response_to(FrameId(6), MonotonicNanos(950 * MS), None, MS)
            .unwrap();
        assert_eq!((none.motion, none.moving_before), (None, false));
        // Sent while something was moving: counted from then on, and said.
        let during = h
            .response_to(FrameId(4), MonotonicNanos(450 * MS), None, 150 * MS)
            .unwrap();
        assert!(during.moving_before);
        assert_eq!(during.motion.unwrap().started_at.0 / MS, 500);
        // A frame later than the moment it was the newest at is another capture's.
        assert_eq!(
            kind(h.response_to(FrameId(5), sent, None, MS)),
            ErrorKind::StaleReference
        );
        assert_eq!(
            kind(h.response_to(FrameId(9), sent, None, MS)),
            ErrorKind::StaleReference
        );
    }

    #[test]
    fn response_excludes_the_baseline_when_its_timestamp_ties_the_send_time() {
        let mut h = History::new(cfg());
        h.push(marked(1, 100, &[])).unwrap();
        h.push(marked(2, 200, &[(1, 1)])).unwrap();
        h.push(marked(3, 200, &[(9, 1)])).unwrap();

        let response = h
            .response_to(FrameId(2), MonotonicNanos(200 * MS), None, 100 * MS)
            .unwrap();
        let motion = response.motion.unwrap();
        assert_eq!(motion.first_frame, FrameId(3));
        assert_eq!(motion.comparison_frame.unwrap().0, FrameId(2));

        let mut baseline_only = History::new(cfg());
        baseline_only.push(marked(1, 100, &[])).unwrap();
        baseline_only.push(marked(2, 200, &[(1, 1)])).unwrap();
        let empty = baseline_only
            .response_to(FrameId(2), MonotonicNanos(200 * MS), None, 100 * MS)
            .unwrap();
        assert_eq!(empty.motion, None);
        assert!(!empty.moving_before);

        let mut already_changed = History::new(cfg());
        already_changed.push(marked(1, 50, &[])).unwrap();
        already_changed.push(marked(2, 100, &[(1, 1)])).unwrap();
        already_changed.push(marked(3, 202, &[(9, 1)])).unwrap();
        let preexisting = already_changed
            .response_to(FrameId(3), MonotonicNanos(203 * MS), None, 10 * MS)
            .unwrap();
        assert_eq!(preexisting.motion, None);
        assert!(preexisting.moving_before);
    }

    #[test]
    fn a_response_outside_prior_activity_skips_tiles_that_kept_changing() {
        // 32x16 in 8 px tiles. Tile (0, 0) blinks every 100 ms from the start; tile
        // (2, 1) answers at 1,300 and 1,350 ms; something sent at 1,250 ms.
        let mut h = History::new(cfg());
        h.push(marked(1, 0, &[])).unwrap();
        let mut id = 1;
        for t in (100..=1_200).step_by(100) {
            id += 1;
            let blink: &[(u32, u32)] = if (t / 100) % 2 == 0 { &[(1, 1)] } else { &[] };
            h.push(marked(id, t, blink)).unwrap();
        }
        let before = FrameId(id);
        let sent = MonotonicNanos(1_250 * MS);
        for (t, marks) in [
            (1_300, vec![(1, 1), (17, 9)]),
            (1_350, vec![(17, 9), (18, 9)]),
            (1_400, vec![(1, 1), (18, 9)]),
            (1_500, vec![(18, 9)]),
            (1_600, vec![(1, 1), (18, 9)]),
        ] {
            id += 1;
            h.push(marked(id, t, &marks)).unwrap();
        }
        let whole = h.response_to(before, sent, None, 150 * MS).unwrap();
        assert_eq!(whole.motion.unwrap().ended_at.0 / MS, 1_600);
        let scoped = h
            .response_outside_prior_activity(before, sent, 150 * MS, 1_000 * MS)
            .unwrap()
            .unwrap();
        assert_eq!(scoped.excluded_tiles, 1);
        assert_eq!(scoped.excluded_area, Some(rect(0, 0, 8, 8)));
        assert!(scoped.lookback_complete);
        assert_eq!(scoped.lookback_frames, 10);
        let m = scoped.motion.unwrap();
        assert_eq!(
            (m.started_at.0 / MS, m.ended_at.0 / MS, m.frames),
            (1_300, 1_400, 3)
        );
        assert_eq!(m.area, rect(16, 8, 8, 8));
        assert_eq!(m.comparison_frame.unwrap().0, before);
        // Marks are pixel states: the answer tile last changes when (17, 9) is
        // cleared at 1,400 ms; the later blinks do not extend it.
        let long = h
            .response_outside_prior_activity(before, sent, 500 * MS, 1_000 * MS)
            .unwrap()
            .unwrap();
        assert_eq!(long.motion.unwrap().ended_at.0 / MS, 1_400);
    }

    #[test]
    fn prior_activity_needs_repeated_changes_and_a_comparable_grid() {
        // One repaint before the input (the end of an earlier answer) is not
        // excluded: the scoped answer is the same as the whole one and not given.
        let mut once = History::new(cfg());
        once.push(marked(1, 0, &[])).unwrap();
        once.push(marked(2, 900, &[(1, 1)])).unwrap();
        once.push(marked(3, 1_300, &[(1, 1), (9, 1)])).unwrap();
        assert_eq!(
            once.response_outside_prior_activity(
                FrameId(2),
                MonotonicNanos(1_000 * MS),
                MS,
                1_000 * MS
            )
            .unwrap(),
            None
        );

        // A history that began inside the lookback cannot show the whole of it.
        let mut young = History::new(cfg());
        young.push(marked(1, 500, &[])).unwrap();
        young.push(marked(2, 600, &[(1, 1)])).unwrap();
        young.push(marked(3, 700, &[])).unwrap();
        young.push(marked(4, 1_300, &[(1, 1), (9, 1)])).unwrap();
        let scoped = young
            .response_outside_prior_activity(FrameId(3), MonotonicNanos(1_000 * MS), MS, 1_000 * MS)
            .unwrap()
            .unwrap();
        assert!(!scoped.lookback_complete);
        assert_eq!(scoped.motion.unwrap().area, rect(8, 0, 8, 8));

        // A new generation after the input makes tiles incomparable: no answer.
        young.push(frame(5, 2, 1_400, 16, 16, 0)).unwrap();
        assert_eq!(
            young
                .response_outside_prior_activity(
                    FrameId(3),
                    MonotonicNanos(1_000 * MS),
                    MS,
                    1_000 * MS
                )
                .unwrap(),
            None
        );
    }

    #[test]
    fn changed_frames_are_the_held_ones_led_by_the_one_before() {
        let mut h = History::new(cfg());
        assert_eq!(kind(h.changed_frames(None, None)), ErrorKind::Busy);
        h.push(marked(1, 100, &[])).unwrap();
        h.push(marked(2, 200, &[])).unwrap();
        // Nothing has changed: the newest frame is what there is to show.
        let still = h.changed_frames(None, None).unwrap();
        assert_eq!(still.frames, [(FrameId(2), MonotonicNanos(200 * MS))]);
        h.push(marked(3, 300, &[(1, 1)])).unwrap();
        h.push(marked(4, 400, &[(1, 1)])).unwrap();
        h.push(marked(5, 500, &[(25, 9)])).unwrap();
        let ids = |c: &ChangedFrames| c.frames.iter().map(|f| f.0.0).collect::<Vec<_>>();
        let all = h.changed_frames(None, None).unwrap();
        assert_eq!((ids(&all), all.lost), (vec![2, 3, 5], 0));
        // In a region, and after a frame.
        let right = h.changed_frames(None, Some(rect(24, 8, 8, 8))).unwrap();
        assert_eq!(ids(&right), [4, 5]);
        let later = h.changed_frames(Some(FrameId(3)), None).unwrap();
        assert_eq!(ids(&later), [4, 5]);

        // Pixels gone, summaries kept: the lost changes are counted, not made up.
        let mut small = History::new(HistoryConfig {
            max_pixel_bytes: 32 * 16 * 4 * 2,
            ..cfg()
        });
        for id in 1..=5u32 {
            small
                .push(marked(u64::from(id), u64::from(id) * 100, &[(id, 1)]))
                .unwrap();
        }
        let held = small.changed_frames(None, None).unwrap();
        assert_eq!((ids(&held), held.lost), (vec![4, 5], 2));
    }
}
