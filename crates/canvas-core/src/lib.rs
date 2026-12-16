//! The Canvas workspace model: who points where, what was said about what, and a
//! revision log that harnesses and the viewer read as "changes since revision N".
//! See `docs/phase2-canvas-design.md`.
//!
//! No I/O and no clock: callers pass the time (Spectrum's monotonic nanoseconds), so the
//! model is deterministic. No host input either: a pointer here is only a position to
//! draw, never a click or a move of the real cursor.
#![forbid(unsafe_code)]

use std::collections::VecDeque;
use std::fmt;

pub mod scene;

use scene::{Applied, ObjectId, Op, Scene, SceneConfig, SceneError};

pub use spectrum_contracts::{FrameId, Generation, MonotonicNanos, ObservationRef, SurfaceId};

/// Monotonic workspace revision. Revision 0 is the empty workspace before any event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Revision(pub u64);

/// Who acted. The first cut has one person and one model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Author {
    Human,
    Assistant,
}

/// The coordinate space a position is in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Space {
    /// Pixel coordinates of an observed surface as Spectrum reports it, for one
    /// generation: after a resize the old positions belong to the old generation.
    Surface {
        surface: SurfaceId,
        generation: Generation,
    },
    /// The blank canvas's own fixed space.
    Blank,
    /// The primary monitor in physical pixels, origin at its top-left corner: the space
    /// the overlay covers, and where the person's real pointer is.
    Screen,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Position {
    pub space: Space,
    pub x: f64,
    pub y: f64,
}

/// What a message is about, captured when it is sent: where the author pointed (for
/// speech, every position over the utterance) and the frame that was current then.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Selection {
    pub positions: Vec<(MonotonicNanos, Position)>,
    pub observation: Option<ObservationRef>,
}

/// The observed surface, or none for a blank canvas.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SurfaceInfo {
    pub surface: SurfaceId,
    pub generation: Generation,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, PartialEq)]
pub enum EventKind {
    PointerMoved {
        author: Author,
        position: Position,
    },
    PointerHidden {
        author: Author,
    },
    Message {
        author: Author,
        text: String,
        selection: Selection,
    },
    Surface {
        surface: Option<SurfaceInfo>,
    },
    /// The authored scene changed: read it again for its content. `revision` is the
    /// scene's own revision, not the workspace's.
    Scene {
        author: Author,
        revision: u64,
        undo: bool,
        objects: Vec<ObjectId>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct Event {
    pub revision: Revision,
    pub at: MonotonicNanos,
    pub kind: EventKind,
}

/// Bounds of the event log. The current state (pointers, surface) is kept separately,
/// so evicting events never loses it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkspaceConfig {
    pub max_events: usize,
    pub max_age_ns: u64,
    /// Longest accepted message, in characters.
    pub max_message_chars: usize,
}

impl Default for WorkspaceConfig {
    fn default() -> Self {
        Self {
            max_events: 4096,
            max_age_ns: 10 * 60 * 1_000_000_000,
            max_message_chars: 16 * 1024,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CanvasError {
    /// The events after this revision are no longer kept; the reader must start over
    /// from the current state.
    RevisionEvicted { oldest_kept: Revision },
    /// The revision has not happened yet.
    FutureRevision { current: Revision },
    /// An empty or too long message.
    InvalidMessage(String),
    /// Time went backwards relative to the newest event.
    TimeWentBackwards,
    /// A change to the authored scene was refused.
    Scene(SceneError),
}

impl fmt::Display for CanvasError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RevisionEvicted { oldest_kept } => write!(
                f,
                "events after that revision were evicted; the oldest kept is {}",
                oldest_kept.0
            ),
            Self::FutureRevision { current } => {
                write!(
                    f,
                    "that revision is in the future; current is {}",
                    current.0
                )
            }
            Self::InvalidMessage(why) => write!(f, "invalid message: {why}"),
            Self::TimeWentBackwards => write!(f, "time went backwards"),
            Self::Scene(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for CanvasError {}

/// The events after a revision, and the revision to ask from next time.
#[derive(Debug, Clone, PartialEq)]
pub struct Changes {
    pub events: Vec<Event>,
    pub current: Revision,
}

pub struct Workspace {
    config: WorkspaceConfig,
    revision: Revision,
    /// Oldest first. Revisions are increasing but not contiguous (coalesced pointer
    /// moves leave gaps).
    events: VecDeque<Event>,
    /// Every event with a revision at or below this has been evicted.
    evicted_through: Revision,
    newest_at: MonotonicNanos,
    human_pointer: Option<Position>,
    assistant_pointer: Option<Position>,
    surface: Option<SurfaceInfo>,
    /// Authored objects. Kept apart from the event log: evicting events never loses
    /// them.
    scene: Scene,
}

impl Workspace {
    /// A workspace whose scene has no artifact id; see `with_artifact_id`.
    pub fn new(config: WorkspaceConfig) -> Self {
        Self {
            config,
            revision: Revision(0),
            events: VecDeque::new(),
            evicted_through: Revision(0),
            newest_at: MonotonicNanos(0),
            human_pointer: None,
            assistant_pointer: None,
            surface: None,
            scene: Scene::new(String::new(), SceneConfig::default()),
        }
    }

    /// Names the scene's artifact. The caller makes the id (the model has no randomness).
    pub fn with_artifact_id(mut self, id: String) -> Self {
        self.scene = Scene::new(id, SceneConfig::default());
        self
    }

    pub fn scene(&self) -> &Scene {
        &self.scene
    }

    /// Applies a batch of scene operations made against scene revision `base`, and
    /// records that the scene changed.
    pub fn edit_scene(
        &mut self,
        author: Author,
        base: u64,
        ops: &[Op],
        at: MonotonicNanos,
    ) -> Result<Applied, CanvasError> {
        self.check_time(at)?;
        let applied = self
            .scene
            .apply(author, base, ops)
            .map_err(CanvasError::Scene)?;
        self.scene_changed(author, &applied, false, at)?;
        Ok(applied)
    }

    /// Undoes the author's newest scene change, as a new scene revision.
    pub fn undo_scene(
        &mut self,
        author: Author,
        base: u64,
        at: MonotonicNanos,
    ) -> Result<Applied, CanvasError> {
        self.check_time(at)?;
        let applied = self.scene.undo(author, base).map_err(CanvasError::Scene)?;
        self.scene_changed(author, &applied, true, at)?;
        Ok(applied)
    }

    /// Moves everything drawn (see `Scene::shift`) and records that the scene changed.
    pub fn shift_scene(
        &mut self,
        dx: f64,
        dy: f64,
        at: MonotonicNanos,
    ) -> Result<Option<Applied>, CanvasError> {
        self.check_time(at)?;
        let Some(applied) = self.scene.shift(dx, dy) else {
            return Ok(None);
        };
        self.scene_changed(Author::Human, &applied, false, at)?;
        Ok(Some(applied))
    }

    /// Replaces the scene with a saved revision the person opened. The scene takes the
    /// saved artifact's id and objects, and continues at a revision above both the saved
    /// one and the one it replaces, so a base read before the opening is refused as
    /// stale. Undo history does not cross the opening. Recorded as the person's change,
    /// touching every object that was or now is in the scene.
    pub fn open_scene(
        &mut self,
        saved: scene::Saved,
        at: MonotonicNanos,
    ) -> Result<Applied, CanvasError> {
        self.check_time(at)?;
        let mut opened =
            Scene::restore(saved, SceneConfig::default()).map_err(CanvasError::Scene)?;
        opened.continue_above(self.scene.revision());
        let mut touched: Vec<ObjectId> = self.scene.objects().iter().map(|o| o.id).collect();
        let mut seen: std::collections::HashSet<ObjectId> = touched.iter().copied().collect();
        for o in opened.objects() {
            if seen.insert(o.id) {
                touched.push(o.id);
            }
        }
        self.scene = opened;
        let applied = Applied {
            revision: self.scene.revision(),
            created: Vec::new(),
            touched,
        };
        self.scene_changed(Author::Human, &applied, false, at)?;
        Ok(applied)
    }

    fn check_time(&self, at: MonotonicNanos) -> Result<(), CanvasError> {
        if at < self.newest_at {
            return Err(CanvasError::TimeWentBackwards);
        }
        Ok(())
    }

    fn scene_changed(
        &mut self,
        author: Author,
        applied: &Applied,
        undo: bool,
        at: MonotonicNanos,
    ) -> Result<Revision, CanvasError> {
        self.append(
            at,
            EventKind::Scene {
                author,
                revision: applied.revision,
                undo,
                objects: applied.touched.clone(),
            },
        )
    }

    pub fn revision(&self) -> Revision {
        self.revision
    }

    pub fn pointer(&self, author: Author) -> Option<Position> {
        match author {
            Author::Human => self.human_pointer,
            Author::Assistant => self.assistant_pointer,
        }
    }

    pub fn surface(&self) -> Option<SurfaceInfo> {
        self.surface
    }

    fn append(&mut self, at: MonotonicNanos, kind: EventKind) -> Result<Revision, CanvasError> {
        if at < self.newest_at {
            return Err(CanvasError::TimeWentBackwards);
        }
        self.newest_at = at;
        // Consecutive moves of the same pointer collapse into the newest one, so a
        // moving mouse cannot fill the log. A reader who saw the old move gets the new
        // one, under its new revision.
        if let EventKind::PointerMoved { author, .. } = &kind
            && let Some(last) = self.events.back()
            && matches!(&last.kind, EventKind::PointerMoved { author: a, .. } if a == author)
        {
            self.events.pop_back();
        }
        self.revision = Revision(self.revision.0 + 1);
        self.events.push_back(Event {
            revision: self.revision,
            at,
            kind,
        });
        self.evict(at);
        Ok(self.revision)
    }

    fn evict(&mut self, now: MonotonicNanos) {
        let oldest_allowed = now.0.saturating_sub(self.config.max_age_ns);
        while let Some(front) = self.events.front() {
            let too_many = self.events.len() > self.config.max_events;
            let too_old = front.at.0 < oldest_allowed;
            if !(too_many || too_old) {
                break;
            }
            self.evicted_through = front.revision;
            self.events.pop_front();
        }
    }

    pub fn move_pointer(
        &mut self,
        author: Author,
        position: Position,
        at: MonotonicNanos,
    ) -> Result<Revision, CanvasError> {
        let revision = self.append(at, EventKind::PointerMoved { author, position })?;
        match author {
            Author::Human => self.human_pointer = Some(position),
            Author::Assistant => self.assistant_pointer = Some(position),
        }
        Ok(revision)
    }

    pub fn hide_pointer(
        &mut self,
        author: Author,
        at: MonotonicNanos,
    ) -> Result<Revision, CanvasError> {
        let revision = self.append(at, EventKind::PointerHidden { author })?;
        match author {
            Author::Human => self.human_pointer = None,
            Author::Assistant => self.assistant_pointer = None,
        }
        Ok(revision)
    }

    pub fn post_message(
        &mut self,
        author: Author,
        text: &str,
        selection: Selection,
        at: MonotonicNanos,
    ) -> Result<Revision, CanvasError> {
        let text = text.trim();
        if text.is_empty() {
            return Err(CanvasError::InvalidMessage("the message is empty".into()));
        }
        let chars = text.chars().count();
        if chars > self.config.max_message_chars {
            return Err(CanvasError::InvalidMessage(format!(
                "{chars} characters, above the limit of {}",
                self.config.max_message_chars
            )));
        }
        self.append(
            at,
            EventKind::Message {
                author,
                text: text.to_owned(),
                selection,
            },
        )
    }

    pub fn set_surface(
        &mut self,
        surface: Option<SurfaceInfo>,
        at: MonotonicNanos,
    ) -> Result<Revision, CanvasError> {
        let revision = self.append(at, EventKind::Surface { surface })?;
        self.surface = surface;
        Ok(revision)
    }

    /// Everything after `since`. Asking at the current revision gives no events.
    pub fn changes_since(&self, since: Revision) -> Result<Changes, CanvasError> {
        if since > self.revision {
            return Err(CanvasError::FutureRevision {
                current: self.revision,
            });
        }
        if since < self.evicted_through {
            let oldest_kept = self
                .events
                .front()
                .map_or(self.revision, |e| Revision(e.revision.0 - 1));
            return Err(CanvasError::RevisionEvicted { oldest_kept });
        }
        Ok(Changes {
            events: self
                .events
                .iter()
                .filter(|e| e.revision > since)
                .cloned()
                .collect(),
            current: self.revision,
        })
    }

    /// The pointer positions an author had between two times, from the retained
    /// events: the selection of a spoken message, whose pointer may move while the
    /// person talks. Includes the position in effect at `from`, if it is known.
    ///
    /// Consecutive moves are coalesced in the log, so only the newest move of an
    /// uninterrupted run is kept; the trail is as fine as the events between moves.
    pub fn pointer_trail(
        &self,
        author: Author,
        from: MonotonicNanos,
        to: MonotonicNanos,
    ) -> Vec<(MonotonicNanos, Position)> {
        let mut before: Option<(MonotonicNanos, Position)> = None;
        let mut trail = Vec::new();
        for e in &self.events {
            let position = match &e.kind {
                EventKind::PointerMoved {
                    author: a,
                    position,
                } if *a == author => Some(*position),
                EventKind::PointerHidden { author: a } if *a == author => None,
                _ => continue,
            };
            if e.at < from {
                before = position.map(|p| (e.at, p));
            } else if e.at <= to
                && let Some(p) = position
            {
                trail.push((e.at, p));
            }
        }
        if let Some(b) = before {
            trail.insert(0, b);
        }
        trail
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: u64 = 1_000_000_000;

    fn t(ns: u64) -> MonotonicNanos {
        MonotonicNanos(ns)
    }

    fn at(x: f64, y: f64) -> Position {
        Position {
            space: Space::Blank,
            x,
            y,
        }
    }

    fn ws() -> Workspace {
        Workspace::new(WorkspaceConfig::default())
    }

    #[test]
    fn every_change_bumps_the_revision_and_is_returned_once() {
        let mut w = ws();
        assert_eq!(w.revision(), Revision(0));
        let r1 = w.move_pointer(Author::Human, at(1.0, 2.0), t(1)).unwrap();
        let r2 = w
            .post_message(Author::Human, "이건 뭐야?", Selection::default(), t(2))
            .unwrap();
        assert_eq!((r1, r2), (Revision(1), Revision(2)));

        let all = w.changes_since(Revision(0)).unwrap();
        assert_eq!(all.current, Revision(2));
        assert_eq!(all.events.len(), 2);
        let after_first = w.changes_since(r1).unwrap();
        assert_eq!(after_first.events.len(), 1);
        assert!(matches!(
            after_first.events[0].kind,
            EventKind::Message { .. }
        ));
        assert!(w.changes_since(r2).unwrap().events.is_empty());
        assert_eq!(
            w.changes_since(Revision(9)),
            Err(CanvasError::FutureRevision { current: r2 })
        );
    }

    #[test]
    fn consecutive_moves_of_one_pointer_collapse_into_the_newest() {
        let mut w = ws();
        for i in 0..100 {
            w.move_pointer(Author::Human, at(f64::from(i), 0.0), t(i as u64))
                .unwrap();
        }
        let c = w.changes_since(Revision(0)).unwrap();
        assert_eq!(c.events.len(), 1);
        assert_eq!(c.current, Revision(100));
        assert_eq!(w.pointer(Author::Human), Some(at(99.0, 0.0)));

        // Another author's move in between keeps both runs apart.
        w.move_pointer(Author::Assistant, at(5.0, 5.0), t(200))
            .unwrap();
        w.move_pointer(Author::Human, at(1.0, 1.0), t(201)).unwrap();
        assert_eq!(w.changes_since(Revision(0)).unwrap().events.len(), 3);
    }

    #[test]
    fn a_reader_who_saw_a_coalesced_move_gets_the_newer_one() {
        let mut w = ws();
        let seen = w.move_pointer(Author::Human, at(1.0, 1.0), t(1)).unwrap();
        w.move_pointer(Author::Human, at(2.0, 2.0), t(2)).unwrap();
        let c = w.changes_since(seen).unwrap();
        assert_eq!(c.events.len(), 1);
        assert!(matches!(
            c.events[0].kind,
            EventKind::PointerMoved { position, .. } if position == at(2.0, 2.0)
        ));
    }

    #[test]
    fn the_log_is_bounded_and_evicted_revisions_are_reported() {
        let mut w = Workspace::new(WorkspaceConfig {
            max_events: 3,
            ..WorkspaceConfig::default()
        });
        for i in 0..5u64 {
            w.post_message(Author::Human, &format!("m{i}"), Selection::default(), t(i))
                .unwrap();
        }
        let c = w.changes_since(Revision(2)).unwrap();
        assert_eq!(c.events.len(), 3);
        assert_eq!(
            w.changes_since(Revision(1)),
            Err(CanvasError::RevisionEvicted {
                oldest_kept: Revision(2)
            })
        );
    }

    #[test]
    fn old_events_expire_but_the_current_state_stays() {
        let mut w = Workspace::new(WorkspaceConfig {
            max_age_ns: 10 * S,
            ..WorkspaceConfig::default()
        });
        w.move_pointer(Author::Assistant, at(7.0, 7.0), t(0))
            .unwrap();
        w.post_message(Author::Human, "later", Selection::default(), t(20 * S))
            .unwrap();
        assert!(w.changes_since(Revision(0)).is_err());
        assert_eq!(w.changes_since(Revision(1)).unwrap().events.len(), 1);
        // The pointer event is gone; where the pointer is, is not.
        assert_eq!(w.pointer(Author::Assistant), Some(at(7.0, 7.0)));
    }

    #[test]
    fn messages_are_validated_and_keep_their_selection() {
        let mut w = Workspace::new(WorkspaceConfig {
            max_message_chars: 5,
            ..WorkspaceConfig::default()
        });
        assert!(matches!(
            w.post_message(Author::Human, "   ", Selection::default(), t(1)),
            Err(CanvasError::InvalidMessage(_))
        ));
        assert!(matches!(
            w.post_message(Author::Human, "이건 너무 길다", Selection::default(), t(1)),
            Err(CanvasError::InvalidMessage(_))
        ));
        let observation = ObservationRef {
            surface: SurfaceId(1),
            frame: FrameId(42),
            generation: Generation(1),
            captured_at: t(9),
        };
        let selection = Selection {
            positions: vec![(t(9), at(3.0, 4.0))],
            observation: Some(observation),
        };
        w.post_message(Author::Human, " 이건? ", selection.clone(), t(10))
            .unwrap();
        let c = w.changes_since(Revision(0)).unwrap();
        assert_eq!(
            c.events[0].kind,
            EventKind::Message {
                author: Author::Human,
                text: "이건?".into(),
                selection
            }
        );
        assert_eq!(
            w.revision(),
            Revision(1),
            "rejected messages change nothing"
        );
    }

    #[test]
    fn time_must_not_go_backwards() {
        let mut w = ws();
        w.move_pointer(Author::Human, at(0.0, 0.0), t(10)).unwrap();
        assert_eq!(
            w.hide_pointer(Author::Human, t(5)),
            Err(CanvasError::TimeWentBackwards)
        );
        assert_eq!(w.revision(), Revision(1));
    }

    #[test]
    fn hiding_and_surfaces_update_the_current_state() {
        let mut w = ws();
        w.move_pointer(Author::Human, at(1.0, 1.0), t(1)).unwrap();
        w.hide_pointer(Author::Human, t(2)).unwrap();
        assert_eq!(w.pointer(Author::Human), None);
        let info = SurfaceInfo {
            surface: SurfaceId(3),
            generation: Generation(2),
            width: 640,
            height: 480,
        };
        w.set_surface(Some(info), t(3)).unwrap();
        assert_eq!(w.surface(), Some(info));
        w.set_surface(None, t(4)).unwrap();
        assert_eq!(w.surface(), None);
    }

    #[test]
    fn scene_changes_are_in_the_log_but_the_scene_outlives_it() {
        use scene::{NewObject, Shape, Style};
        let mut w = Workspace::new(WorkspaceConfig {
            max_events: 1,
            ..WorkspaceConfig::default()
        })
        .with_artifact_id("art".into());
        let op = Op::Create(NewObject {
            shape: Shape::Text { x: 1.0, y: 2.0 },
            style: Style::default(),
            text: "dispatcher".into(),
        });
        let applied = w
            .edit_scene(Author::Assistant, 0, std::slice::from_ref(&op), t(1))
            .unwrap();
        let c = w.changes_since(Revision(0)).unwrap();
        assert_eq!(
            c.events[0].kind,
            EventKind::Scene {
                author: Author::Assistant,
                revision: 1,
                undo: false,
                objects: applied.created.clone(),
            }
        );
        // A refused change appends nothing.
        assert!(matches!(
            w.edit_scene(Author::Human, 0, &[op], t(2)),
            Err(CanvasError::Scene(SceneError::Conflict { current: 1 }))
        ));
        assert_eq!(w.revision(), Revision(1));
        // Messages push the scene event out of the log; the scene stays.
        w.post_message(Author::Human, "a", Selection::default(), t(3))
            .unwrap();
        assert!(w.changes_since(Revision(0)).is_err());
        assert_eq!(w.scene().id(), "art");
        assert_eq!(w.scene().objects().len(), 1);
        w.undo_scene(Author::Assistant, 1, t(4)).unwrap();
        assert!(w.scene().objects().is_empty());
        assert!(matches!(
            w.undo_scene(Author::Assistant, 2, t(1)),
            Err(CanvasError::TimeWentBackwards)
        ));
    }

    #[test]
    fn opening_a_saved_scene_continues_above_both_revisions() {
        use scene::{NewObject, Saved, Shape, Style};
        let mut w = ws().with_artifact_id("now".into());
        let text = |s: &str| {
            Op::Create(NewObject {
                shape: Shape::Text { x: 0.0, y: 0.0 },
                style: Style::default(),
                text: s.into(),
            })
        };
        w.edit_scene(Author::Human, 0, &[text("a"), text("b")], t(1))
            .unwrap();
        let mut other = Scene::new("saved".into(), SceneConfig::default());
        other.apply(Author::Assistant, 0, &[text("c")]).unwrap();
        let saved = Saved {
            id: other.id().into(),
            title: String::new(),
            revision: other.revision(),
            next_id: other.next_id(),
            objects: other.objects().to_vec(),
        };
        let applied = w.open_scene(saved.clone(), t(2)).unwrap();
        assert_eq!(applied.revision, 2, "above the replaced revision 1");
        assert_eq!(applied.touched, [ObjectId(1), ObjectId(2)]);
        assert_eq!(w.scene().id(), "saved");
        assert_eq!(w.scene().objects()[0].text, "c");
        // A base read before the opening is stale; the person's undo has nothing.
        assert!(matches!(
            w.edit_scene(Author::Human, 1, &[text("d")], t(3)),
            Err(CanvasError::Scene(SceneError::Conflict { current: 2 }))
        ));
        assert!(matches!(
            w.undo_scene(Author::Human, 2, t(3)),
            Err(CanvasError::Scene(SceneError::NothingToUndo))
        ));
        // An invalid saved scene leaves the current one as it is.
        let mut bad = saved;
        bad.objects[0].text = " ".into();
        assert!(w.open_scene(bad, t(4)).is_err());
        assert_eq!(w.scene().revision(), 2);
        assert!(matches!(
            w.changes_since(Revision(1)).unwrap().events[0].kind,
            EventKind::Scene { revision: 2, .. }
        ));
    }

    #[test]
    fn the_trail_of_a_spoken_message_covers_the_utterance() {
        let mut w = ws();
        w.move_pointer(Author::Human, at(0.0, 0.0), t(S)).unwrap();
        // Interleave messages so the moves are not coalesced.
        w.post_message(Author::Assistant, "a", Selection::default(), t(2 * S))
            .unwrap();
        w.move_pointer(Author::Human, at(10.0, 0.0), t(3 * S))
            .unwrap();
        w.post_message(Author::Assistant, "b", Selection::default(), t(4 * S))
            .unwrap();
        w.move_pointer(Author::Human, at(20.0, 0.0), t(5 * S))
            .unwrap();
        w.post_message(Author::Assistant, "c", Selection::default(), t(6 * S))
            .unwrap();
        w.move_pointer(Author::Human, at(30.0, 0.0), t(9 * S))
            .unwrap();

        // Speaking from 2.5 s to 6 s: where the pointer was when speech began, then the
        // moves made while speaking; not the move after.
        let trail = w.pointer_trail(Author::Human, t(2_500_000_000), t(6 * S));
        let xs: Vec<f64> = trail.iter().map(|(_, p)| p.x).collect();
        assert_eq!(xs, vec![0.0, 10.0, 20.0]);
        assert!(
            w.pointer_trail(Author::Assistant, t(0), t(9 * S))
                .is_empty()
        );
    }
}
