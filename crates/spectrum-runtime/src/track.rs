//! Best-effort observed object tracking across frames of one surface generation,
//! and the per-session store of component tracks that [`crate::Session`] owns.
//! See `docs/phase3-perception-design.md#observed-object-tracking`.
//!
//! Callers pass the observations of each frame (for example measured contrast
//! components or OCR lines) as physical-pixel bounds with an optional key such as the
//! OCR text. The tracker links each observation to an earlier one by greedy
//! intersection-over-union matching and reports the result explicitly: continued,
//! new, lost, and possible splits and merges. A `TrackId` says only that two
//! observations were linked by this rule; it is not an identity of an application
//! element and is never an authored Canvas object ID.
//!
//! The match score is the intersection over union of the two bounds. It is not a
//! calibrated probability, so results report `confidence_method: not_calibrated`.

use spectrum_contracts::{ErrorKind, FrameId, Generation, Rect, SpectrumError, SurfaceId, TrackId};

/// Most observations accepted in one frame. Matching is quadratic in this.
pub const MOST_OBSERVATIONS: usize = 1024;

/// Most bytes in one observation key.
pub const MOST_KEY_BYTES: usize = 1024;

/// Name of the matching rule, reported with every result.
pub const TRACK_METHOD: &str = "greedy_iou";

/// One observation in a frame, in surface physical pixels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Observed {
    pub bounds: Rect,
    /// When both observations carry a key, they match only if the keys are equal (for
    /// OCR lines, a changed text starts a new track). `None` matches by bounds alone.
    pub key: Option<String>,
}

/// How one current observation relates to the previous frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Link {
    /// Linked to the track's observation in `from_frame` with this IoU score.
    Continued { from_frame: FrameId, iou: f64 },
    /// Not linked. `possible_split_of` names an already continued track whose previous
    /// bounds overlapped this observation by at least the threshold.
    New { possible_split_of: Option<TrackId> },
    /// The same frame was tracked again (for example a pinned frame measured twice);
    /// the earlier result is repeated without linking a frame to itself. Only
    /// [`ComponentTracks`] reports this.
    SameFrame,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TrackedObservation {
    /// Index into the observations passed for this frame.
    pub index: usize,
    pub track: TrackId,
    pub link: Link,
}

/// Why a track ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LostReason {
    /// No observation in the new frame matched it.
    Unmatched,
    /// The surface generation changed; old bounds are in a different coordinate space.
    GenerationChanged,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LostTrack {
    pub track: TrackId,
    pub last_frame: FrameId,
    pub last_bounds: Rect,
    pub reason: LostReason,
    /// A continued track whose new bounds overlapped this track's last bounds by at
    /// least the threshold: the two may have merged.
    pub possible_merge_into: Option<TrackId>,
}

/// The tracker's report for one frame.
#[derive(Debug, Clone, PartialEq)]
pub struct FrameTracks {
    pub surface: SurfaceId,
    pub generation: Generation,
    pub frame: FrameId,
    /// One entry per observation, in input order.
    pub observations: Vec<TrackedObservation>,
    /// Tracks present in the previous frame and absent now.
    pub lost: Vec<LostTrack>,
}

#[derive(Debug, Clone)]
struct Live {
    track: TrackId,
    bounds: Rect,
    key: Option<String>,
}

/// Tracks observations of one surface. Holds only the previous frame's observations.
#[derive(Debug, Clone)]
pub struct Tracker {
    surface: SurfaceId,
    min_iou: f64,
    next_track: u64,
    last: Option<(Generation, FrameId)>,
    live: Vec<Live>,
}

/// Intersection over union of two rectangles; 0 when either is empty.
pub fn iou(a: Rect, b: Rect) -> f64 {
    let ax1 = u64::from(a.x) + u64::from(a.width);
    let ay1 = u64::from(a.y) + u64::from(a.height);
    let bx1 = u64::from(b.x) + u64::from(b.width);
    let by1 = u64::from(b.y) + u64::from(b.height);
    let iw = ax1.min(bx1).saturating_sub(u64::from(a.x.max(b.x)));
    let ih = ay1.min(by1).saturating_sub(u64::from(a.y.max(b.y)));
    let inter = (iw as f64) * (ih as f64);
    let area = |r: Rect| f64::from(r.width) * f64::from(r.height);
    let union = area(a) + area(b) - inter;
    if union <= 0.0 { 0.0 } else { inter / union }
}

impl Tracker {
    /// `min_iou` is the least overlap that links two observations; it must lie in
    /// (0, 1]. 0.3 is a common starting point, not a measured optimum.
    pub fn new(surface: SurfaceId, min_iou: f64) -> Result<Self, SpectrumError> {
        if !(min_iou > 0.0 && min_iou <= 1.0) {
            return Err(SpectrumError::new(
                ErrorKind::InvalidArgument,
                "min_iou must be in (0, 1]",
            ));
        }
        Ok(Self {
            surface,
            min_iou,
            next_track: 1,
            last: None,
            live: Vec::new(),
        })
    }

    pub fn min_iou(&self) -> f64 {
        self.min_iou
    }

    /// Links `observations` from `frame` to the previous frame. Frames must advance
    /// within a generation; an earlier or repeated frame is `stale_reference`. A new
    /// generation ends every live track with `GenerationChanged` and starts fresh. On
    /// error the tracker is unchanged.
    pub fn update(
        &mut self,
        generation: Generation,
        frame: FrameId,
        observations: &[Observed],
    ) -> Result<FrameTracks, SpectrumError> {
        let mut next = self.next_track;
        let report = self.update_with_ids(generation, frame, observations, &mut next)?;
        self.next_track = next;
        Ok(report)
    }

    /// Like [`Tracker::update`], but new track IDs come from `next_id`, so several
    /// trackers can share one ID space. `next_id` is advanced only on success.
    pub(crate) fn update_with_ids(
        &mut self,
        generation: Generation,
        frame: FrameId,
        observations: &[Observed],
        next_id: &mut u64,
    ) -> Result<FrameTracks, SpectrumError> {
        if observations.len() > MOST_OBSERVATIONS {
            return Err(SpectrumError::new(
                ErrorKind::QuotaExceeded,
                format!("at most {MOST_OBSERVATIONS} observations per frame"),
            ));
        }
        if observations
            .iter()
            .any(|o| o.key.as_ref().is_some_and(|k| k.len() > MOST_KEY_BYTES))
        {
            return Err(SpectrumError::new(
                ErrorKind::QuotaExceeded,
                format!("an observation key exceeds {MOST_KEY_BYTES} bytes"),
            ));
        }
        let mut lost = Vec::new();
        let mut previous_frame = None;
        match self.last {
            Some((g, f)) if g == generation => {
                if frame <= f {
                    return Err(SpectrumError::new(
                        ErrorKind::StaleReference,
                        format!(
                            "frame {} is not after the last tracked frame {}",
                            frame.0, f.0
                        ),
                    ));
                }
                previous_frame = Some(f);
            }
            Some((g, _)) if generation < g => {
                return Err(SpectrumError::new(
                    ErrorKind::StaleReference,
                    format!(
                        "generation {} is older than the tracked generation {}",
                        generation.0, g.0
                    ),
                ));
            }
            Some((_, f)) => {
                for l in self.live.drain(..) {
                    lost.push(LostTrack {
                        track: l.track,
                        last_frame: f,
                        last_bounds: l.bounds,
                        reason: LostReason::GenerationChanged,
                        possible_merge_into: None,
                    });
                }
            }
            None => {}
        }

        // Every eligible pair at or above the threshold, best first. Ties break by
        // input order so results are deterministic.
        let mut pairs = Vec::new();
        for (ci, c) in observations.iter().enumerate() {
            for (pi, p) in self.live.iter().enumerate() {
                if let (Some(a), Some(b)) = (&c.key, &p.key)
                    && a != b
                {
                    continue;
                }
                let score = iou(c.bounds, p.bounds);
                if score >= self.min_iou {
                    pairs.push((score, ci, pi));
                }
            }
        }
        pairs.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));

        let mut current_of: Vec<Option<(usize, f64)>> = vec![None; observations.len()];
        let mut previous_taken = vec![false; self.live.len()];
        for (score, ci, pi) in pairs {
            if current_of[ci].is_none() && !previous_taken[pi] {
                current_of[ci] = Some((pi, score));
                previous_taken[pi] = true;
            }
        }

        // Possible splits: an unmatched observation that overlaps a previous track
        // which was continued by another observation.
        let min_iou = self.min_iou;
        let overlap = |a: Rect, b: Rect| iou(a, b) >= min_iou;
        let mut report = Vec::with_capacity(observations.len());
        let mut next_live = Vec::with_capacity(observations.len());
        for (ci, c) in observations.iter().enumerate() {
            let (track, link) = match current_of[ci] {
                Some((pi, score)) => (
                    self.live[pi].track,
                    Link::Continued {
                        from_frame: previous_frame.expect("live tracks imply a previous frame"),
                        iou: score,
                    },
                ),
                None => {
                    let split = self
                        .live
                        .iter()
                        .enumerate()
                        .filter(|(pi, p)| previous_taken[*pi] && overlap(c.bounds, p.bounds))
                        .max_by(|a, b| {
                            iou(c.bounds, a.1.bounds).total_cmp(&iou(c.bounds, b.1.bounds))
                        })
                        .map(|(_, p)| p.track);
                    let id = TrackId(*next_id);
                    *next_id += 1;
                    (
                        id,
                        Link::New {
                            possible_split_of: split,
                        },
                    )
                }
            };
            report.push(TrackedObservation {
                index: ci,
                track,
                link,
            });
            next_live.push(Live {
                track,
                bounds: c.bounds,
                key: c.key.clone(),
            });
        }

        // Unmatched previous tracks are lost; note a possible merge into a continued
        // track whose new bounds overlap the lost track's last bounds.
        if let Some(f) = previous_frame {
            for (pi, p) in self.live.iter().enumerate() {
                if previous_taken[pi] {
                    continue;
                }
                let merge = report
                    .iter()
                    .filter(|r| matches!(r.link, Link::Continued { .. }))
                    .filter(|r| overlap(observations[r.index].bounds, p.bounds))
                    .max_by(|a, b| {
                        iou(observations[a.index].bounds, p.bounds)
                            .total_cmp(&iou(observations[b.index].bounds, p.bounds))
                    })
                    .map(|r| r.track);
                lost.push(LostTrack {
                    track: p.track,
                    last_frame: f,
                    last_bounds: p.bounds,
                    reason: LostReason::Unmatched,
                    possible_merge_into: merge,
                });
            }
        }

        self.live = next_live;
        self.last = Some((generation, frame));
        Ok(FrameTracks {
            surface: self.surface,
            generation,
            frame,
            observations: report,
            lost,
        })
    }
}

/// IoU threshold for linking measured contrast components between calls. A common
/// starting point, not a measured optimum.
pub const COMPONENT_MIN_IOU: f64 = 0.3;

/// Most component scopes a session keeps; past this the least recently used scope is
/// dropped and its tracks end without a report.
pub const MOST_COMPONENT_SCOPES: usize = 16;

/// What component tracks are keyed by. Components depend on the measured region,
/// colour tolerance and inset, so each combination is tracked separately.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ComponentScope {
    pub region: Rect,
    pub tolerance: u8,
    pub inset: u32,
}

#[derive(Debug)]
struct ScopeTracks {
    scope: ComponentScope,
    tracker: Tracker,
    last: Option<FrameTracks>,
    last_bounds: Vec<Rect>,
    used: u64,
}

/// Contrast-component tracks of one runtime session, owned by [`crate::Session`].
/// Track IDs are unique within the session across all scopes and are never reused,
/// including after [`ComponentTracks::clear`]. Holds at most
/// [`MOST_COMPONENT_SCOPES`] trackers, each with only its previous frame.
#[derive(Debug)]
pub struct ComponentTracks {
    next_id: u64,
    clock: u64,
    scopes: Vec<ScopeTracks>,
}

impl Default for ComponentTracks {
    fn default() -> Self {
        Self {
            next_id: 1,
            clock: 0,
            scopes: Vec::new(),
        }
    }
}

impl ComponentTracks {
    /// Links the component `bounds` measured in `frame` to the scope's previous call.
    /// The same frame again repeats the earlier IDs with [`Link::SameFrame`]. Errors
    /// (`stale_reference` for an older frame or generation, `invalid_argument` when
    /// the same frame yields different components, `quota_exceeded` for too many
    /// components) leave the tracks unchanged.
    pub fn track(
        &mut self,
        surface: SurfaceId,
        scope: ComponentScope,
        generation: Generation,
        frame: FrameId,
        bounds: &[Rect],
    ) -> Result<FrameTracks, SpectrumError> {
        self.clock += 1;
        let clock = self.clock;
        let index = match self.scopes.iter().position(|s| s.scope == scope) {
            Some(i) => i,
            None => {
                if self.scopes.len() >= MOST_COMPONENT_SCOPES
                    && let Some(oldest) = self
                        .scopes
                        .iter()
                        .enumerate()
                        .min_by_key(|(_, s)| s.used)
                        .map(|(i, _)| i)
                {
                    self.scopes.swap_remove(oldest);
                }
                self.scopes.push(ScopeTracks {
                    scope,
                    tracker: Tracker::new(surface, COMPONENT_MIN_IOU)?,
                    last: None,
                    last_bounds: Vec::new(),
                    used: clock,
                });
                self.scopes.len() - 1
            }
        };
        let tracks = &mut self.scopes[index];
        tracks.used = clock;
        if let Some(last) = &tracks.last
            && last.generation == generation
            && last.frame == frame
        {
            if tracks.last_bounds != bounds {
                return Err(SpectrumError::new(
                    ErrorKind::InvalidArgument,
                    "the same frame produced different components",
                ));
            }
            let mut repeated = last.clone();
            for o in &mut repeated.observations {
                o.link = Link::SameFrame;
            }
            repeated.lost.clear();
            return Ok(repeated);
        }
        let observed = bounds
            .iter()
            .map(|&bounds| Observed { bounds, key: None })
            .collect::<Vec<_>>();
        let report =
            tracks
                .tracker
                .update_with_ids(generation, frame, &observed, &mut self.next_id)?;
        tracks.last = Some(report.clone());
        tracks.last_bounds = bounds.to_vec();
        Ok(report)
    }

    /// Live tracks across all scopes.
    pub fn live_tracks(&self) -> usize {
        self.scopes.iter().map(|s| s.tracker.live.len()).sum()
    }

    /// Scopes currently tracked.
    pub fn scopes(&self) -> usize {
        self.scopes.len()
    }

    /// Ends every track. Later IDs continue from where they were, so no ID is reused.
    pub fn clear(&mut self) {
        self.scopes.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(x: u32, y: u32, width: u32, height: u32) -> Rect {
        Rect {
            x,
            y,
            width,
            height,
        }
    }

    fn obs(bounds: Rect) -> Observed {
        Observed { bounds, key: None }
    }

    fn keyed(bounds: Rect, key: &str) -> Observed {
        Observed {
            bounds,
            key: Some(key.to_owned()),
        }
    }

    fn tracker() -> Tracker {
        Tracker::new(SurfaceId(1), 0.3).unwrap()
    }

    #[test]
    fn iou_of_known_rectangles() {
        assert_eq!(iou(r(0, 0, 10, 10), r(0, 0, 10, 10)), 1.0);
        assert_eq!(iou(r(0, 0, 10, 10), r(10, 0, 10, 10)), 0.0);
        assert!((iou(r(0, 0, 10, 10), r(5, 0, 10, 10)) - 50.0 / 150.0).abs() < 1e-12);
        assert_eq!(iou(r(0, 0, 0, 0), r(0, 0, 0, 0)), 0.0);
        // No overflow at the edge of the coordinate range.
        assert_eq!(iou(r(u32::MAX - 1, 0, 1, 1), r(u32::MAX - 1, 0, 1, 1)), 1.0);
    }

    #[test]
    fn moving_objects_keep_their_ids_and_new_ones_get_fresh_ids() {
        let mut t = tracker();
        let a = t
            .update(
                Generation(1),
                FrameId(1),
                &[obs(r(0, 0, 20, 10)), obs(r(100, 0, 20, 10))],
            )
            .unwrap();
        assert!(a.observations.iter().all(|o| matches!(
            o.link,
            Link::New {
                possible_split_of: None
            }
        )));
        let (t1, t2) = (a.observations[0].track, a.observations[1].track);
        assert_ne!(t1, t2);

        // Reordered input, each moved 3 px, plus a new object.
        let b = t
            .update(
                Generation(1),
                FrameId(4),
                &[
                    obs(r(103, 0, 20, 10)),
                    obs(r(300, 0, 5, 5)),
                    obs(r(3, 0, 20, 10)),
                ],
            )
            .unwrap();
        assert_eq!(b.observations[0].track, t2);
        assert_eq!(b.observations[2].track, t1);
        match b.observations[0].link {
            Link::Continued { from_frame, iou } => {
                assert_eq!(from_frame, FrameId(1));
                assert!((iou - 170.0 / 230.0).abs() < 1e-12);
            }
            other => panic!("{other:?}"),
        }
        let fresh = b.observations[1].track;
        assert!(fresh != t1 && fresh != t2);
        assert!(b.lost.is_empty());
    }

    #[test]
    fn a_disappeared_object_is_reported_lost_and_its_id_is_not_reused() {
        let mut t = tracker();
        let a = t
            .update(Generation(1), FrameId(1), &[obs(r(0, 0, 10, 10))])
            .unwrap();
        let old = a.observations[0].track;
        let b = t.update(Generation(1), FrameId(2), &[]).unwrap();
        assert_eq!(b.lost.len(), 1);
        assert_eq!(b.lost[0].track, old);
        assert_eq!(b.lost[0].reason, LostReason::Unmatched);
        assert_eq!(b.lost[0].last_frame, FrameId(1));
        let c = t
            .update(Generation(1), FrameId(3), &[obs(r(0, 0, 10, 10))])
            .unwrap();
        assert_ne!(c.observations[0].track, old);
    }

    #[test]
    fn keys_must_agree_when_both_are_present() {
        let mut t = tracker();
        let a = t
            .update(Generation(1), FrameId(1), &[keyed(r(0, 0, 50, 10), "Save")])
            .unwrap();
        let b = t
            .update(
                Generation(1),
                FrameId(2),
                &[keyed(r(0, 0, 50, 10), "Saved")],
            )
            .unwrap();
        assert_ne!(b.observations[0].track, a.observations[0].track);
        assert_eq!(b.lost.len(), 1);
        // A key on one side only does not block the match.
        let c = t
            .update(Generation(1), FrameId(3), &[obs(r(0, 0, 50, 10))])
            .unwrap();
        assert_eq!(c.observations[0].track, b.observations[0].track);
    }

    #[test]
    fn splits_and_merges_are_flagged_not_hidden() {
        let mut t = tracker();
        let a = t
            .update(Generation(1), FrameId(1), &[obs(r(0, 0, 100, 10))])
            .unwrap();
        let whole = a.observations[0].track;
        // Split into a 60 px and a 40 px piece: the larger continues, the smaller is new
        // and points at the original.
        let b = t
            .update(
                Generation(1),
                FrameId(2),
                &[obs(r(0, 0, 60, 10)), obs(r(60, 0, 40, 10))],
            )
            .unwrap();
        assert_eq!(b.observations[0].track, whole);
        assert_eq!(
            b.observations[1].link,
            Link::New {
                possible_split_of: Some(whole)
            }
        );
        let piece = b.observations[1].track;
        // Merge back: one track continues and the other is lost with a merge hint.
        let c = t
            .update(Generation(1), FrameId(3), &[obs(r(0, 0, 100, 10))])
            .unwrap();
        assert_eq!(c.observations[0].track, whole);
        assert_eq!(c.lost.len(), 1);
        assert_eq!(c.lost[0].track, piece);
        assert_eq!(c.lost[0].possible_merge_into, Some(whole));
    }

    #[test]
    fn generation_change_ends_all_tracks_and_old_frames_are_stale() {
        let mut t = tracker();
        let a = t
            .update(Generation(1), FrameId(5), &[obs(r(0, 0, 10, 10))])
            .unwrap();
        let e = t.update(Generation(1), FrameId(5), &[]).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::StaleReference);
        let e = t.update(Generation(1), FrameId(4), &[]).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::StaleReference);

        // Same bounds after a resize are not linked: the coordinate space changed.
        let b = t
            .update(Generation(2), FrameId(1), &[obs(r(0, 0, 10, 10))])
            .unwrap();
        assert_ne!(b.observations[0].track, a.observations[0].track);
        assert_eq!(b.lost.len(), 1);
        assert_eq!(b.lost[0].reason, LostReason::GenerationChanged);
        let e = t.update(Generation(1), FrameId(9), &[]).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::StaleReference);
    }

    #[test]
    fn bounds_and_arguments_are_checked_without_changing_state() {
        assert!(Tracker::new(SurfaceId(1), 0.0).is_err());
        assert!(Tracker::new(SurfaceId(1), 1.5).is_err());
        assert!(Tracker::new(SurfaceId(1), f64::NAN).is_err());
        let mut t = tracker();
        let a = t
            .update(Generation(1), FrameId(1), &[obs(r(0, 0, 10, 10))])
            .unwrap();
        let many = vec![obs(r(0, 0, 1, 1)); MOST_OBSERVATIONS + 1];
        let e = t.update(Generation(1), FrameId(2), &many).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::QuotaExceeded);
        let long = [keyed(r(0, 0, 10, 10), &"x".repeat(MOST_KEY_BYTES + 1))];
        let e = t.update(Generation(1), FrameId(2), &long).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::QuotaExceeded);
        // The failed updates left the tracker as it was: frame 2 is still accepted and
        // the object is still linked.
        let b = t
            .update(Generation(1), FrameId(2), &[obs(r(0, 0, 10, 10))])
            .unwrap();
        assert_eq!(b.observations[0].track, a.observations[0].track);
    }

    const SCOPE: ComponentScope = ComponentScope {
        region: Rect {
            x: 0,
            y: 0,
            width: 64,
            height: 64,
        },
        tolerance: 8,
        inset: 0,
    };

    fn ids(report: &FrameTracks) -> Vec<u64> {
        report.observations.iter().map(|o| o.track.0).collect()
    }

    #[test]
    fn component_tracks_persist_repeat_the_same_frame_and_end_with_the_generation() {
        let mut c = ComponentTracks::default();
        let s = SurfaceId(1);
        let g1 = Generation(1);
        let a = c
            .track(
                s,
                SCOPE,
                g1,
                FrameId(10),
                &[r(0, 0, 10, 10), r(30, 0, 10, 10)],
            )
            .unwrap();
        assert_eq!(ids(&a), vec![1, 2]);
        let moved = [r(2, 0, 10, 10), r(32, 0, 10, 10), r(50, 50, 5, 5)];
        let b = c.track(s, SCOPE, g1, FrameId(11), &moved).unwrap();
        assert_eq!(ids(&b), vec![1, 2, 3]);
        assert!(matches!(
            b.observations[0].link,
            Link::Continued {
                from_frame: FrameId(10),
                ..
            }
        ));

        // The same frame again: same IDs, no re-link; different components are refused.
        let again = c.track(s, SCOPE, g1, FrameId(11), &moved).unwrap();
        assert_eq!(ids(&again), vec![1, 2, 3]);
        assert!(again.observations.iter().all(|o| o.link == Link::SameFrame));
        let e = c.track(s, SCOPE, g1, FrameId(11), &moved[..1]).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::InvalidArgument);

        // A removed component is lost.
        let d = c.track(s, SCOPE, g1, FrameId(12), &moved[..2]).unwrap();
        assert_eq!(d.lost[0].track, TrackId(3));
        assert_eq!(c.live_tracks(), 2);

        // A newer generation ends every track; IDs are not reused; older is stale.
        let e = c
            .track(s, SCOPE, Generation(2), FrameId(13), &moved[..1])
            .unwrap();
        assert_eq!(ids(&e), vec![4]);
        assert_eq!(e.lost.len(), 2);
        assert!(
            e.lost
                .iter()
                .all(|l| l.reason == LostReason::GenerationChanged)
        );
        let stale = c.track(s, SCOPE, g1, FrameId(14), &moved[..1]).unwrap_err();
        assert_eq!(stale.kind(), ErrorKind::StaleReference);
    }

    #[test]
    fn component_scopes_share_one_id_space_and_are_capped() {
        let mut c = ComponentTracks::default();
        let s = SurfaceId(1);
        let other = ComponentScope {
            tolerance: 9,
            ..SCOPE
        };
        let one = [r(0, 0, 10, 10)];
        let a = c.track(s, SCOPE, Generation(1), FrameId(1), &one).unwrap();
        let b = c.track(s, other, Generation(1), FrameId(1), &one).unwrap();
        assert_eq!((ids(&a), ids(&b)), (vec![1], vec![2]));
        for tolerance in 10..(10 + MOST_COMPONENT_SCOPES as u8) {
            let scope = ComponentScope { tolerance, ..SCOPE };
            c.track(s, scope, Generation(1), FrameId(1), &one).unwrap();
        }
        assert_eq!(c.scopes(), MOST_COMPONENT_SCOPES);

        // Clearing ends every track but does not reuse IDs.
        c.clear();
        assert_eq!((c.scopes(), c.live_tracks()), (0, 0));
        let fresh = c.track(s, SCOPE, Generation(1), FrameId(2), &one).unwrap();
        assert!(ids(&fresh)[0] > 2 + MOST_COMPONENT_SCOPES as u64);
    }
}
