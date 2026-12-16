//! Authored objects: what the person and the model draw on the blank canvas, with
//! stable IDs, optimistic revisions and undo. A first cut of the Canvas artifact
//! contract (`docs/contracts.md`, "Canvas artifact contract"); see
//! `docs/phase2-canvas-design.md`, "Drawing and authored objects".
//!
//! The scene is authored data, not observation: it holds no frames, no capture buffers
//! and no OS handles, and it is not evicted with the event log. Positions are in canvas
//! units (`Space::Blank`): x to the right, y down, origin at the top left of the blank
//! canvas.

use std::fmt;

use crate::Author;

/// The version of the scene's shape, major.minor (see the contract's versioning rule).
pub const SCHEMA_VERSION: &str = "0.1";

/// A stable object ID. Assigned by the scene, never reused, and kept when the object is
/// changed, reordered or restored by undo.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ObjectId(pub u64);

/// What an object is and where it is, in canvas units.
#[derive(Debug, Clone, PartialEq)]
pub enum Shape {
    Rect {
        x: f64,
        y: f64,
        width: f64,
        height: f64,
    },
    Ellipse {
        x: f64,
        y: f64,
        width: f64,
        height: f64,
    },
    /// A freehand line through these points, in order.
    Stroke { points: Vec<(f64, f64)> },
    /// Text whose top left is at this point; the text is the object's `text`.
    Text { x: f64, y: f64 },
    /// A line from one object to another: its relations. Both must exist.
    Connector { from: ObjectId, to: ObjectId },
}

impl Shape {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Rect { .. } => "rect",
            Self::Ellipse { .. } => "ellipse",
            Self::Stroke { .. } => "stroke",
            Self::Text { .. } => "text",
            Self::Connector { .. } => "connector",
        }
    }

    fn ends(&self) -> Option<(ObjectId, ObjectId)> {
        match self {
            Self::Connector { from, to } => Some((*from, *to)),
            _ => None,
        }
    }
}

/// Colours are `#rrggbb`.
#[derive(Debug, Clone, PartialEq)]
pub struct Style {
    pub stroke: String,
    pub fill: Option<String>,
    pub width: f64,
}

impl Default for Style {
    fn default() -> Self {
        Self {
            stroke: "#202020".into(),
            fill: None,
            width: 2.0,
        }
    }
}

/// An object as it is now. Its place in the scene's list is its order: later is on top.
#[derive(Debug, Clone, PartialEq)]
pub struct VisualObject {
    pub id: ObjectId,
    pub shape: Shape,
    pub style: Style,
    /// A label, or the text of a text object.
    pub text: String,
    /// Who created it.
    pub author: Author,
    /// The scene revision at which it took its current content. Undo puts back the
    /// earlier content with the revision it had then, so a later undo of an earlier
    /// change by the same author still finds the object as that change left it.
    pub revision: u64,
}

/// What a client asks to create.
#[derive(Debug, Clone, PartialEq)]
pub struct NewObject {
    pub shape: Shape,
    pub style: Style,
    pub text: String,
}

/// One change. A batch of them is applied in order, all or nothing.
#[derive(Debug, Clone, PartialEq)]
pub enum Op {
    Create(NewObject),
    /// Fields left `None` stay as they are. A connector stays a connector.
    Update {
        id: ObjectId,
        shape: Option<Shape>,
        style: Option<Style>,
        text: Option<String>,
    },
    /// An object a connector still holds cannot be deleted: delete the connector first,
    /// earlier in the same batch.
    Delete {
        id: ObjectId,
    },
}

/// A saved scene revision, as read back from an artifact: everything needed to edit it
/// again. Undo history is not saved: a reopened scene starts with none.
#[derive(Debug, Clone, PartialEq)]
pub struct Saved {
    pub id: String,
    pub title: String,
    pub revision: u64,
    /// The id the scene would have given next, so ids are not reused after reopening.
    pub next_id: u64,
    /// Bottom first.
    pub objects: Vec<VisualObject>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SceneConfig {
    pub max_objects: usize,
    pub max_points: usize,
    pub max_text_chars: usize,
    pub max_ops: usize,
    /// Changes each author can undo.
    pub undo_depth: usize,
}

impl Default for SceneConfig {
    fn default() -> Self {
        Self {
            max_objects: 10_000,
            max_points: 10_000,
            max_text_chars: 16 * 1024,
            max_ops: 256,
            undo_depth: 100,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SceneError {
    /// The change was made against an older revision; read the scene again.
    Conflict {
        current: u64,
    },
    NotFound(ObjectId),
    /// A connector still holds the object.
    InUse {
        id: ObjectId,
        by: ObjectId,
    },
    Invalid(String),
    /// Too many objects, points or operations.
    TooLarge(String),
    NothingToUndo,
    /// The object was changed or removed after the change being undone; undo would
    /// overwrite that later change, so it is refused and kept on the stack.
    UndoConflict(ObjectId),
}

impl fmt::Display for SceneError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Conflict { current } => write!(
                f,
                "the scene changed; its revision is now {current}, read it again"
            ),
            Self::NotFound(id) => write!(f, "no object {}", id.0),
            Self::InUse { id, by } => write!(f, "object {} is held by connector {}", id.0, by.0),
            Self::Invalid(why) => write!(f, "invalid object: {why}"),
            Self::TooLarge(why) => write!(f, "too large: {why}"),
            Self::NothingToUndo => write!(f, "nothing to undo"),
            Self::UndoConflict(id) => write!(
                f,
                "object {} was changed after that change; undo refused",
                id.0
            ),
        }
    }
}

impl std::error::Error for SceneError {}

/// What a change did: the new revision and the objects it touched, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Applied {
    pub revision: u64,
    pub created: Vec<ObjectId>,
    pub touched: Vec<ObjectId>,
}

/// How to put one step back.
#[derive(Debug, Clone)]
enum Inverse {
    Remove(ObjectId),
    Insert(usize, VisualObject),
    Replace(VisualObject),
}

struct Change {
    revision: u64,
    inverses: Vec<Inverse>,
}

pub struct Scene {
    config: SceneConfig,
    id: String,
    title: String,
    revision: u64,
    next_id: u64,
    objects: Vec<VisualObject>,
    human_undo: Vec<Change>,
    assistant_undo: Vec<Change>,
}

impl Scene {
    pub fn new(id: String, config: SceneConfig) -> Self {
        Self {
            config,
            id,
            title: String::new(),
            revision: 0,
            next_id: 1,
            objects: Vec::new(),
            human_undo: Vec::new(),
            assistant_undo: Vec::new(),
        }
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    /// Brings back a saved revision, checked as strictly as an edit: every object must
    /// be valid, ids unique and not zero, connectors must join objects in the scene, and
    /// no object may be newer than the revision. The undo history starts empty.
    pub fn restore(saved: Saved, config: SceneConfig) -> Result<Self, SceneError> {
        if saved.objects.len() > config.max_objects {
            return Err(SceneError::TooLarge(format!(
                "{} objects, above {}",
                saved.objects.len(),
                config.max_objects
            )));
        }
        let mut ids = std::collections::HashSet::new();
        for o in &saved.objects {
            if o.id.0 == 0 || !ids.insert(o.id) {
                return Err(SceneError::Invalid(format!(
                    "object id {} is zero or used twice",
                    o.id.0
                )));
            }
            if o.revision > saved.revision {
                return Err(SceneError::Invalid(format!(
                    "object {} is newer than the scene revision",
                    o.id.0
                )));
            }
        }
        let highest = saved.objects.iter().map(|o| o.id.0).max().unwrap_or(0);
        let scene = Self {
            config,
            id: saved.id,
            title: saved.title,
            revision: saved.revision,
            next_id: saved.next_id.max(highest + 1).max(1),
            objects: saved.objects,
            human_undo: Vec::new(),
            assistant_undo: Vec::new(),
        };
        for o in &scene.objects {
            scene.validate(&o.shape, &o.style, &o.text, Some(o.id))?;
        }
        Ok(scene)
    }

    /// The id the next created object will get.
    pub fn next_id(&self) -> u64 {
        self.next_id
    }

    /// Moves the revision above `floor`, so that a base read before this scene replaced
    /// another is refused as stale rather than taken for one of this scene's revisions.
    pub(crate) fn continue_above(&mut self, floor: u64) {
        self.revision = self.revision.max(floor) + 1;
    }

    pub fn title(&self) -> &str {
        &self.title
    }

    /// The artifact revision. Starts at 0, the empty scene, and goes up by one with
    /// every applied change and every undo.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Bottom first.
    pub fn objects(&self) -> &[VisualObject] {
        &self.objects
    }

    pub fn object(&self, id: ObjectId) -> Option<&VisualObject> {
        self.objects.iter().find(|o| o.id == id)
    }

    fn index(&self, id: ObjectId) -> Option<usize> {
        self.objects.iter().position(|o| o.id == id)
    }

    fn undo_stack(&mut self, author: Author) -> &mut Vec<Change> {
        match author {
            Author::Human => &mut self.human_undo,
            Author::Assistant => &mut self.assistant_undo,
        }
    }

    /// Applies a batch made against `base`. Refused whole when `base` is not the current
    /// revision or any operation fails; nothing changes then.
    pub fn apply(&mut self, author: Author, base: u64, ops: &[Op]) -> Result<Applied, SceneError> {
        if base != self.revision {
            return Err(SceneError::Conflict {
                current: self.revision,
            });
        }
        if ops.is_empty() {
            return Err(SceneError::Invalid("no operations".into()));
        }
        if ops.len() > self.config.max_ops {
            return Err(SceneError::TooLarge(format!(
                "{} operations, above {}",
                ops.len(),
                self.config.max_ops
            )));
        }
        let revision = self.revision + 1;
        let next_id = self.next_id;
        let mut inverses = Vec::new();
        let mut created = Vec::new();
        let mut touched = Vec::new();
        for op in ops {
            match self.apply_one(author, revision, op) {
                Ok((id, inverse)) => {
                    if matches!(op, Op::Create(_)) {
                        created.push(id);
                    }
                    touched.push(id);
                    inverses.push(inverse);
                }
                Err(e) => {
                    self.roll_back(inverses);
                    self.next_id = next_id;
                    return Err(e);
                }
            }
        }
        self.revision = revision;
        let depth = self.config.undo_depth;
        let stack = self.undo_stack(author);
        stack.push(Change { revision, inverses });
        if stack.len() > depth {
            stack.remove(0);
        }
        Ok(Applied {
            revision,
            created,
            touched,
        })
    }

    /// Undoes the author's newest change still on their stack, as a new revision. Only
    /// that author's own changes are undone, and only while the objects are as that
    /// change left them.
    pub fn undo(&mut self, author: Author, base: u64) -> Result<Applied, SceneError> {
        if base != self.revision {
            return Err(SceneError::Conflict {
                current: self.revision,
            });
        }
        let Some(change) = self.undo_stack(author).pop() else {
            return Err(SceneError::NothingToUndo);
        };
        if let Err(e) = self.check_undo(&change) {
            self.undo_stack(author).push(change);
            return Err(e);
        }
        let revision = self.revision + 1;
        let mut touched = Vec::new();
        for inverse in change.inverses.into_iter().rev() {
            let id = match &inverse {
                Inverse::Remove(id) => *id,
                Inverse::Insert(_, o) | Inverse::Replace(o) => o.id,
            };
            touched.push(id);
            self.put_back(inverse);
        }
        self.revision = revision;
        Ok(Applied {
            revision,
            created: Vec::new(),
            touched,
        })
    }

    /// Moves everything drawn by the same distance, as a new revision: what the drawings
    /// mark has moved under them. Not a change to undo, and what can be undone moves too.
    /// `None` when there is nothing to move.
    pub fn shift(&mut self, dx: f64, dy: f64) -> Option<Applied> {
        if self.objects.is_empty() || !dx.is_finite() || !dy.is_finite() || (dx, dy) == (0.0, 0.0) {
            return None;
        }
        let by = |o: &mut VisualObject| match &mut o.shape {
            Shape::Rect { x, y, .. } | Shape::Ellipse { x, y, .. } | Shape::Text { x, y } => {
                *x += dx;
                *y += dy;
            }
            Shape::Stroke { points } => {
                for (x, y) in points {
                    *x += dx;
                    *y += dy;
                }
            }
            Shape::Connector { .. } => {}
        };
        self.objects.iter_mut().for_each(by);
        for change in self.human_undo.iter_mut().chain(&mut self.assistant_undo) {
            for inverse in &mut change.inverses {
                if let Inverse::Insert(_, o) | Inverse::Replace(o) = inverse {
                    by(o);
                }
            }
        }
        self.revision += 1;
        Some(Applied {
            revision: self.revision,
            created: Vec::new(),
            touched: self.objects.iter().map(|o| o.id).collect(),
        })
    }

    /// Whether every step of the change can be put back without touching a later edit:
    /// each object it changed or created is still as it left it, nothing it deleted is
    /// needed back by a connector whose ends are gone, and no connector created since
    /// holds an object it would remove.
    fn check_undo(&self, change: &Change) -> Result<(), SceneError> {
        let removed: Vec<ObjectId> = change
            .inverses
            .iter()
            .filter_map(|i| match i {
                Inverse::Remove(id) => Some(*id),
                _ => None,
            })
            .collect();
        let restored = |id: ObjectId| {
            change
                .inverses
                .iter()
                .any(|i| matches!(i, Inverse::Insert(_, r) if r.id == id))
        };
        for inverse in &change.inverses {
            let put = match inverse {
                Inverse::Remove(id) => {
                    match self.object(*id) {
                        Some(o) if o.revision == change.revision => {}
                        _ => return Err(SceneError::UndoConflict(*id)),
                    }
                    continue;
                }
                Inverse::Replace(o) => {
                    match self.object(o.id) {
                        Some(now) if now.revision == change.revision => {}
                        _ => return Err(SceneError::UndoConflict(o.id)),
                    }
                    o
                }
                Inverse::Insert(_, o) => o,
            };
            // A connector put back needs its ends.
            if let Some((from, to)) = put.shape.ends() {
                for end in [from, to] {
                    if self.object(end).is_none() && !restored(end) {
                        return Err(SceneError::UndoConflict(end));
                    }
                }
            }
        }
        for id in &removed {
            if let Some(by) = self.objects.iter().find(|o| {
                o.shape.ends().is_some_and(|(a, b)| a == *id || b == *id)
                    && !removed.contains(&o.id)
            }) {
                return Err(SceneError::InUse { id: *id, by: by.id });
            }
        }
        Ok(())
    }

    fn roll_back(&mut self, inverses: Vec<Inverse>) {
        for inverse in inverses.into_iter().rev() {
            self.put_back(inverse);
        }
    }

    /// Puts back an earlier state of one object, with its earlier revision.
    fn put_back(&mut self, inverse: Inverse) {
        match inverse {
            Inverse::Remove(id) => {
                if let Some(i) = self.index(id) {
                    self.objects.remove(i);
                }
            }
            Inverse::Insert(at, o) => {
                let at = at.min(self.objects.len());
                self.objects.insert(at, o);
            }
            Inverse::Replace(o) => {
                if let Some(i) = self.index(o.id) {
                    self.objects[i] = o;
                }
            }
        }
    }

    fn apply_one(
        &mut self,
        author: Author,
        revision: u64,
        op: &Op,
    ) -> Result<(ObjectId, Inverse), SceneError> {
        match op {
            Op::Create(new) => {
                if self.objects.len() >= self.config.max_objects {
                    return Err(SceneError::TooLarge(format!(
                        "the scene holds {} objects already",
                        self.config.max_objects
                    )));
                }
                self.validate(&new.shape, &new.style, &new.text, None)?;
                let id = ObjectId(self.next_id);
                self.next_id += 1;
                self.objects.push(VisualObject {
                    id,
                    shape: new.shape.clone(),
                    style: new.style.clone(),
                    text: new.text.clone(),
                    author,
                    revision,
                });
                Ok((id, Inverse::Remove(id)))
            }
            Op::Update {
                id,
                shape,
                style,
                text,
            } => {
                let i = self.index(*id).ok_or(SceneError::NotFound(*id))?;
                let old = self.objects[i].clone();
                let shape = shape.clone().unwrap_or_else(|| old.shape.clone());
                let style = style.clone().unwrap_or_else(|| old.style.clone());
                let text = text.clone().unwrap_or_else(|| old.text.clone());
                if (old.shape.kind() == "connector") != (shape.kind() == "connector") {
                    return Err(SceneError::Invalid(
                        "a connector stays a connector, and another object cannot become one"
                            .into(),
                    ));
                }
                self.validate(&shape, &style, &text, Some(*id))?;
                let o = &mut self.objects[i];
                o.shape = shape;
                o.style = style;
                o.text = text;
                o.revision = revision;
                Ok((*id, Inverse::Replace(old)))
            }
            Op::Delete { id } => {
                let i = self.index(*id).ok_or(SceneError::NotFound(*id))?;
                if let Some(by) = self.objects.iter().find(|o| {
                    o.id != *id && o.shape.ends().is_some_and(|(a, b)| a == *id || b == *id)
                }) {
                    return Err(SceneError::InUse { id: *id, by: by.id });
                }
                let old = self.objects.remove(i);
                Ok((*id, Inverse::Insert(i, old)))
            }
        }
    }

    fn validate(
        &self,
        shape: &Shape,
        style: &Style,
        text: &str,
        own: Option<ObjectId>,
    ) -> Result<(), SceneError> {
        let invalid = |why: &str| Err(SceneError::Invalid(why.into()));
        let finite = |vs: &[f64]| vs.iter().all(|v| v.is_finite());
        match shape {
            Shape::Rect {
                x,
                y,
                width,
                height,
            }
            | Shape::Ellipse {
                x,
                y,
                width,
                height,
            } => {
                if !finite(&[*x, *y, *width, *height]) || *width < 0.0 || *height < 0.0 {
                    return invalid("a box needs finite numbers and no negative size");
                }
            }
            Shape::Stroke { points } => {
                if points.len() < 2 {
                    return invalid("a stroke needs at least two points");
                }
                if points.len() > self.config.max_points {
                    return Err(SceneError::TooLarge(format!(
                        "{} points, above {}",
                        points.len(),
                        self.config.max_points
                    )));
                }
                if !points.iter().all(|(x, y)| finite(&[*x, *y])) {
                    return invalid("stroke points must be finite numbers");
                }
            }
            Shape::Text { x, y } => {
                if !finite(&[*x, *y]) {
                    return invalid("text needs a finite position");
                }
                if text.trim().is_empty() {
                    return invalid("a text object needs text");
                }
            }
            Shape::Connector { from, to } => {
                if from == to {
                    return invalid("a connector joins two different objects");
                }
                for end in [*from, *to] {
                    if Some(end) == own {
                        return invalid("a connector cannot hold itself");
                    }
                    match self.object(end) {
                        None => return Err(SceneError::NotFound(end)),
                        Some(o) if o.shape.kind() == "connector" => {
                            return invalid("a connector joins objects, not connectors");
                        }
                        Some(_) => {}
                    }
                }
            }
        }
        if !style.width.is_finite() || style.width < 0.0 || style.width > 1000.0 {
            return invalid("the line width must be between 0 and 1000");
        }
        for colour in std::iter::once(&style.stroke).chain(style.fill.as_ref()) {
            let ok = colour.len() == 7
                && colour.starts_with('#')
                && colour[1..].chars().all(|c| c.is_ascii_hexdigit());
            if !ok {
                return invalid("colours are #rrggbb");
            }
        }
        let chars = text.chars().count();
        if chars > self.config.max_text_chars {
            return Err(SceneError::TooLarge(format!(
                "{chars} characters of text, above {}",
                self.config.max_text_chars
            )));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scene() -> Scene {
        Scene::new("a1".into(), SceneConfig::default())
    }

    fn rect(x: f64) -> Op {
        Op::Create(NewObject {
            shape: Shape::Rect {
                x,
                y: 0.0,
                width: 10.0,
                height: 10.0,
            },
            style: Style::default(),
            text: String::new(),
        })
    }

    fn connector(from: u64, to: u64) -> Op {
        Op::Create(NewObject {
            shape: Shape::Connector {
                from: ObjectId(from),
                to: ObjectId(to),
            },
            style: Style::default(),
            text: String::new(),
        })
    }

    fn move_to(id: u64, x: f64) -> Op {
        Op::Update {
            id: ObjectId(id),
            shape: Some(Shape::Rect {
                x,
                y: 0.0,
                width: 10.0,
                height: 10.0,
            }),
            style: None,
            text: None,
        }
    }

    fn ids(s: &Scene) -> Vec<u64> {
        s.objects().iter().map(|o| o.id.0).collect()
    }

    #[test]
    fn objects_get_stable_ids_that_are_never_reused() {
        let mut s = scene();
        let a = s.apply(Author::Human, 0, &[rect(0.0), rect(20.0)]).unwrap();
        assert_eq!(a.revision, 1);
        assert_eq!(a.created, [ObjectId(1), ObjectId(2)]);
        s.apply(Author::Human, 1, &[move_to(1, 5.0)]).unwrap();
        assert_eq!(s.object(ObjectId(1)).unwrap().revision, 2);
        assert_eq!(s.object(ObjectId(2)).unwrap().revision, 1);
        s.apply(Author::Human, 2, &[Op::Delete { id: ObjectId(2) }])
            .unwrap();
        let c = s.apply(Author::Assistant, 3, &[rect(40.0)]).unwrap();
        assert_eq!(
            c.created,
            [ObjectId(3)],
            "a deleted object's id is not reused"
        );
        assert_eq!(ids(&s), [1, 3]);
        assert_eq!(s.object(ObjectId(3)).unwrap().author, Author::Assistant);
    }

    #[test]
    fn a_change_against_an_old_revision_is_refused() {
        let mut s = scene();
        s.apply(Author::Human, 0, &[rect(0.0)]).unwrap();
        // The model read revision 0 and the person changed the scene meanwhile.
        assert_eq!(
            s.apply(Author::Assistant, 0, &[move_to(1, 9.0)]),
            Err(SceneError::Conflict { current: 1 })
        );
        assert_eq!(s.revision(), 1);
        s.apply(Author::Assistant, 1, &[move_to(1, 9.0)]).unwrap();
    }

    #[test]
    fn a_shift_moves_the_objects_and_what_undo_puts_back() {
        let mut s = scene();
        assert_eq!(s.shift(0.0, 5.0), None);
        s.apply(Author::Human, 0, &[rect(0.0)]).unwrap();
        s.apply(Author::Human, 1, &[move_to(1, 30.0)]).unwrap();
        assert_eq!(s.shift(0.0, -40.0).unwrap().revision, 3);
        let at = |s: &Scene| match s.object(ObjectId(1)).unwrap().shape {
            Shape::Rect { x, y, .. } => (x, y),
            _ => unreachable!(),
        };
        assert_eq!(at(&s), (30.0, -40.0));
        // Undo takes back the person's move, not the shift.
        s.undo(Author::Human, 3).unwrap();
        assert_eq!(at(&s), (0.0, -40.0));
    }

    #[test]
    fn a_batch_is_all_or_nothing() {
        let mut s = scene();
        s.apply(Author::Human, 0, &[rect(0.0), rect(20.0)]).unwrap();
        let before: Vec<VisualObject> = s.objects().to_vec();
        let err = s.apply(
            Author::Human,
            1,
            &[
                move_to(1, 50.0),
                Op::Delete { id: ObjectId(2) },
                rect(60.0),
                Op::Delete { id: ObjectId(9) },
            ],
        );
        assert_eq!(err, Err(SceneError::NotFound(ObjectId(9))));
        assert_eq!(
            s.objects(),
            &before[..],
            "order, fields and revisions restored"
        );
        assert_eq!(s.revision(), 1);
        // The id taken by the failed create is given out again: nothing saw it.
        assert_eq!(
            s.apply(Author::Human, 1, &[rect(0.0)]).unwrap().created,
            [ObjectId(3)]
        );
    }

    #[test]
    fn connectors_hold_their_ends() {
        let mut s = scene();
        s.apply(Author::Human, 0, &[rect(0.0), rect(20.0)]).unwrap();
        s.apply(Author::Assistant, 1, &[connector(1, 2)]).unwrap();
        assert_eq!(
            s.apply(Author::Human, 2, &[Op::Delete { id: ObjectId(1) }]),
            Err(SceneError::InUse {
                id: ObjectId(1),
                by: ObjectId(3)
            })
        );
        assert_eq!(
            s.apply(Author::Human, 2, &[connector(1, 9)]),
            Err(SceneError::NotFound(ObjectId(9)))
        );
        assert!(matches!(
            s.apply(Author::Human, 2, &[connector(1, 3)]),
            Err(SceneError::Invalid(_))
        ));
        // The connector first, then its end, in one batch.
        s.apply(
            Author::Human,
            2,
            &[
                Op::Delete { id: ObjectId(3) },
                Op::Delete { id: ObjectId(1) },
            ],
        )
        .unwrap();
        assert_eq!(ids(&s), [2]);
    }

    #[test]
    fn invalid_objects_are_refused() {
        let mut s = scene();
        let bad = [
            Op::Create(NewObject {
                shape: Shape::Stroke {
                    points: vec![(0.0, 0.0)],
                },
                style: Style::default(),
                text: String::new(),
            }),
            Op::Create(NewObject {
                shape: Shape::Text { x: 0.0, y: 0.0 },
                style: Style::default(),
                text: "  ".into(),
            }),
            Op::Create(NewObject {
                shape: Shape::Rect {
                    x: f64::NAN,
                    y: 0.0,
                    width: 1.0,
                    height: 1.0,
                },
                style: Style::default(),
                text: String::new(),
            }),
            Op::Create(NewObject {
                shape: Shape::Ellipse {
                    x: 0.0,
                    y: 0.0,
                    width: -1.0,
                    height: 1.0,
                },
                style: Style::default(),
                text: String::new(),
            }),
            Op::Create(NewObject {
                shape: Shape::Text { x: 0.0, y: 0.0 },
                style: Style {
                    stroke: "red".into(),
                    ..Style::default()
                },
                text: "hi".into(),
            }),
        ];
        for op in bad {
            assert!(
                matches!(
                    s.apply(Author::Human, 0, std::slice::from_ref(&op)),
                    Err(SceneError::Invalid(_))
                ),
                "{op:?}"
            );
        }
        assert!(matches!(
            s.apply(Author::Human, 0, &[]),
            Err(SceneError::Invalid(_))
        ));
        let mut small = Scene::new(
            "a2".into(),
            SceneConfig {
                max_objects: 1,
                ..SceneConfig::default()
            },
        );
        assert!(matches!(
            small.apply(Author::Human, 0, &[rect(0.0), rect(1.0)]),
            Err(SceneError::TooLarge(_))
        ));
        assert!(small.objects().is_empty());
        assert_eq!(s.revision(), 0);
    }

    #[test]
    fn undo_puts_back_the_authors_own_change_as_a_new_revision() {
        let mut s = scene();
        s.apply(Author::Human, 0, &[rect(0.0), rect(20.0)]).unwrap();
        s.apply(Author::Assistant, 1, &[rect(40.0)]).unwrap();
        s.apply(Author::Human, 2, &[move_to(1, 5.0)]).unwrap();
        s.apply(Author::Human, 3, &[Op::Delete { id: ObjectId(2) }])
            .unwrap();

        // The person undoes the delete: object 2 is back, with its id, where it was.
        let u = s.undo(Author::Human, 4).unwrap();
        assert_eq!((u.revision, u.touched.clone()), (5, vec![ObjectId(2)]));
        assert_eq!(ids(&s), [1, 2, 3]);
        assert_eq!(s.object(ObjectId(2)).unwrap().revision, 1, "as it was");
        // Then the move.
        s.undo(Author::Human, 5).unwrap();
        assert!(matches!(
            s.object(ObjectId(1)).unwrap().shape,
            Shape::Rect { x, .. } if x == 0.0
        ));
        // The model's change is the model's to undo, not the person's.
        assert_eq!(
            s.undo(Author::Assistant, 5),
            Err(SceneError::Conflict { current: 6 })
        );
        s.undo(Author::Assistant, 6).unwrap();
        assert_eq!(ids(&s), [1, 2]);
        assert_eq!(s.undo(Author::Assistant, 7), Err(SceneError::NothingToUndo));
        // The person's first change, the two rectangles.
        s.undo(Author::Human, 7).unwrap();
        assert!(s.objects().is_empty());
        assert_eq!(s.undo(Author::Human, 8), Err(SceneError::NothingToUndo));
    }

    #[test]
    fn undo_never_overwrites_a_later_change_by_someone_else() {
        let mut s = scene();
        s.apply(Author::Human, 0, &[rect(0.0), rect(20.0)]).unwrap();
        s.apply(Author::Human, 1, &[move_to(1, 5.0)]).unwrap();
        // The model moves the same object afterwards.
        s.apply(Author::Assistant, 2, &[move_to(1, 9.0)]).unwrap();
        assert_eq!(
            s.undo(Author::Human, 3),
            Err(SceneError::UndoConflict(ObjectId(1)))
        );
        assert_eq!(s.revision(), 3, "a refused undo changes nothing");
        assert!(matches!(
            s.object(ObjectId(1)).unwrap().shape,
            Shape::Rect { x, .. } if x == 9.0
        ));

        // The model connects the person's rectangles: undoing their creation would leave
        // the connector without ends.
        let mut s = scene();
        s.apply(Author::Human, 0, &[rect(0.0), rect(20.0)]).unwrap();
        s.apply(Author::Assistant, 1, &[connector(1, 2)]).unwrap();
        assert_eq!(
            s.undo(Author::Human, 2),
            Err(SceneError::InUse {
                id: ObjectId(1),
                by: ObjectId(3)
            })
        );
        // Once the model undoes its connector, the person's undo goes through.
        s.undo(Author::Assistant, 2).unwrap();
        s.undo(Author::Human, 3).unwrap();
        assert!(s.objects().is_empty());
    }

    #[test]
    fn undo_does_not_restore_a_connector_whose_end_is_gone() {
        let mut s = scene();
        s.apply(
            Author::Human,
            0,
            &[rect(0.0), rect(20.0), rect(40.0), connector(1, 2)],
        )
        .unwrap();
        // The person re-points the connector to object 3, then deletes object 2.
        s.apply(
            Author::Human,
            1,
            &[Op::Update {
                id: ObjectId(4),
                shape: Some(Shape::Connector {
                    from: ObjectId(1),
                    to: ObjectId(3),
                }),
                style: None,
                text: None,
            }],
        )
        .unwrap();
        s.apply(Author::Assistant, 2, &[Op::Delete { id: ObjectId(2) }])
            .unwrap();
        assert_eq!(
            s.undo(Author::Human, 3),
            Err(SceneError::UndoConflict(ObjectId(2)))
        );
    }

    #[test]
    fn undoing_a_delete_of_a_connector_and_its_end_restores_both() {
        let mut s = scene();
        s.apply(Author::Human, 0, &[rect(0.0), rect(20.0), connector(1, 2)])
            .unwrap();
        s.apply(
            Author::Human,
            1,
            &[
                Op::Delete { id: ObjectId(3) },
                Op::Delete { id: ObjectId(1) },
            ],
        )
        .unwrap();
        s.undo(Author::Human, 2).unwrap();
        assert_eq!(ids(&s), [1, 2, 3]);
    }

    #[test]
    fn the_undo_stack_is_bounded() {
        let mut s = Scene::new(
            "a3".into(),
            SceneConfig {
                undo_depth: 2,
                ..SceneConfig::default()
            },
        );
        for r in 0..4 {
            s.apply(Author::Human, r, &[rect(r as f64)]).unwrap();
        }
        s.undo(Author::Human, 4).unwrap();
        s.undo(Author::Human, 5).unwrap();
        assert_eq!(s.undo(Author::Human, 6), Err(SceneError::NothingToUndo));
        assert_eq!(ids(&s), [1, 2]);
    }

    fn saved(objects: Vec<VisualObject>) -> Saved {
        Saved {
            id: "a4".into(),
            title: String::new(),
            revision: 5,
            next_id: 9,
            objects,
        }
    }

    #[test]
    fn a_saved_revision_is_restored_and_edited_without_reusing_ids() {
        let mut s = scene();
        s.apply(Author::Human, 0, &[rect(0.0), rect(20.0), connector(1, 2)])
            .unwrap();
        s.apply(Author::Assistant, 1, &[rect(40.0)]).unwrap();
        s.apply(Author::Assistant, 2, &[Op::Delete { id: ObjectId(4) }])
            .unwrap();
        let mut back = Scene::restore(
            Saved {
                id: s.id().into(),
                title: s.title().into(),
                revision: s.revision(),
                next_id: s.next_id(),
                objects: s.objects().to_vec(),
            },
            SceneConfig::default(),
        )
        .unwrap();
        assert_eq!(back.objects(), s.objects());
        assert_eq!(back.revision(), 3);
        // No undo crosses a reopening.
        assert_eq!(back.undo(Author::Human, 3), Err(SceneError::NothingToUndo));
        // The deleted object's id 4 is not given again.
        let a = back.apply(Author::Human, 3, &[rect(60.0)]).unwrap();
        assert_eq!(a.created, [ObjectId(5)]);
        back.continue_above(10);
        assert_eq!(back.revision(), 11);
    }

    #[test]
    fn a_saved_revision_that_breaks_the_rules_is_refused() {
        let mut s = scene();
        s.apply(Author::Human, 0, &[rect(0.0), rect(20.0), connector(1, 2)])
            .unwrap();
        let objects = s.objects().to_vec();
        let restore = |objects| Scene::restore(saved(objects), SceneConfig::default());
        assert!(restore(objects.clone()).is_ok());
        // A connector whose end is missing.
        assert_eq!(
            restore(vec![objects[0].clone(), objects[2].clone()]).err(),
            Some(SceneError::NotFound(ObjectId(2)))
        );
        // A duplicate id.
        let mut twice = objects.clone();
        twice[1].id = ObjectId(1);
        assert!(matches!(restore(twice), Err(SceneError::Invalid(_))));
        // An object newer than the scene.
        let mut newer = objects.clone();
        newer[0].revision = 6;
        assert!(matches!(restore(newer), Err(SceneError::Invalid(_))));
        // A bad colour.
        let mut colour = objects;
        colour[0].style.stroke = "red".into();
        assert!(matches!(restore(colour), Err(SceneError::Invalid(_))));
        // Too many objects.
        let few = SceneConfig {
            max_objects: 2,
            ..SceneConfig::default()
        };
        assert!(matches!(
            Scene::restore(saved(s.objects().to_vec()), few),
            Err(SceneError::TooLarge(_))
        ));
    }
}
