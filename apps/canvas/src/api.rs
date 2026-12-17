//! The local API harnesses use (through the `canvas` CLI), and the state it shares with
//! the app's windows.
//!
//! Listens on 127.0.0.1 only. Every request must carry the token written to the
//! discovery file, which only the user can read. Requests are small and handled one at
//! a time; this is a local control channel, not a web server.

use std::collections::BTreeSet;
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use canvas_core::{
    Author, CanvasError, Event, EventKind, MonotonicNanos, Position, Revision, Selection, Space,
    Workspace, WorkspaceConfig,
};
use serde_json::{Value, json};
use spectrum_contracts::{DeliveryStatus, ErrorKind, Image, Rect, Sent, SpectrumError};

use crate::control::{self, Control, InputPolicy};
use crate::filmstrip;
use crate::mask::Mask;
use crate::observe::{Observer, Target};
use crate::outgoing::{self, LookPolicy, LookRequest, Outbox, OutboxEntry};
use crate::redact;
use crate::{ocr, past};

/// How long a `look` request waits for the person before it counts as declined.
const LOOK_WAIT: Duration = Duration::from_secs(60);

const MAX_BODY: usize = 64 * 1024;
/// Requests served at once; more get `503 busy` instead of waiting behind a slow one.
const MAX_CONNECTIONS: usize = 8;

/// One response: JSON, or the PNG of a frame with the frame it came from in headers.
pub struct Reply {
    pub status: u16,
    pub content_type: &'static str,
    pub headers: Vec<(&'static str, String)>,
    pub body: Vec<u8>,
}

impl Reply {
    fn json(status: u16, value: Value) -> Self {
        Self {
            status,
            content_type: "application/json",
            headers: Vec::new(),
            body: value.to_string().into_bytes(),
        }
    }
}

/// Where the overlay last said it drew the LLM pointer: the end-to-end check that a
/// pointer request reached the screen.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rendered {
    pub x: f64,
    pub y: f64,
    pub revision: u64,
}

/// State shared by the API thread, the pointer thread and the windows.
pub struct Shared {
    workspace: Mutex<Workspace>,
    start: Instant,
    rendered: Mutex<Option<Rendered>>,
    /// What is observed now; the person can change it while the app runs.
    observer: Mutex<Option<Arc<Observer>>>,
    /// The primary monitor's size in physical pixels, once known.
    screen_size: Mutex<Option<(u32, u32)>>,
    /// What the provider connector is doing, if one runs (never the key).
    provider: Mutex<Option<Value>>,
    /// What the voice connector is doing, if one runs.
    voice: Mutex<Option<Value>>,
    /// Voice was turned off: what its ending thread still says is not shown.
    voice_off: std::sync::atomic::AtomicBool,
    /// Whether text is masked before it is sent. Only the person changes it, in the
    /// canvas window; the local API has no way to.
    masking: AtomicBool,
    /// Whether older frames that cannot be verified are given while masking is on (see
    /// `past`). Only the person changes it, in the canvas window.
    unverified_past: AtomicBool,
    /// The last older frame given with areas painted because they changed since (see
    /// `past`): which frames, against which newest frame, and where.
    past_changed: Mutex<Option<Value>>,
    /// Everything sent to a provider, for the person's review. In memory only.
    outbox: Mutex<Outbox>,
    look_policy: Mutex<LookPolicy>,
    /// The `look` request waiting for the person, and its answer. At most one waits at
    /// a time; requests now arrive concurrently, and a second one is refused as busy.
    look: Mutex<Option<LookRequest>>,
    look_answered: Condvar,
    /// The last `look` id handed out; ids are never reused, so a late answer to an
    /// earlier prompt cannot be taken as consent to a newer one.
    look_ids: AtomicU64,
    /// Tells the windows that something changed (set once the app runs).
    notifier: OnceLock<Box<dyn Fn() + Send + Sync>>,
    /// Input to the designated window: leases and actions.
    control: Mutex<Control>,
    interactions: Mutex<spectrum_runtime::Interactions>,
    /// The messages of a Desktop chat (see `partner`), by revision: Canvas's own
    /// connector and voice are not given them.
    desktop_messages: Mutex<BTreeSet<u64>>,
    /// The captured image the canvas window shows under the drawing, if any.
    board: Mutex<Option<Board>>,
    /// The picture last given to the canvas window to draw on, as it was given: masked.
    /// It is what the person sees while the board shows it, whatever the window does since.
    picture: Mutex<Held>,
    /// While the person's cursor is over Canvas's own windows: where it last rested
    /// outside them, if anywhere. `None` while it is elsewhere.
    pointer_in_canvas: Mutex<Option<Option<Position>>>,
    /// Set while the drawing layer lies over the observed window (see `layer`).
    over: Mutex<Option<Over>>,
}

/// The drawing layer over the window: its top left in screen pixels, how many screen pixels
/// one canvas unit is, and its size in canvas units.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Over {
    pub screen: (f64, f64),
    pub scale: f64,
    pub width: f64,
    pub height: f64,
}

/// Why a position in the window's pixels was not taken.
pub enum Refusal {
    Stale(&'static str),
    Outside(u32, u32),
}

/// The picture kept for the drawing area, and what each model was last shown of the
/// window, so that a position read off one picture is never put on another.
#[derive(Default)]
pub struct Held {
    picture: Option<crate::picture::Picture>,
    /// Counts the pictures that have been kept, taken away included.
    revision: u64,
    /// The window has said it shows this picture.
    shown: bool,
    given: [Given; 2],
}

#[derive(Clone, Copy, Default)]
enum Given {
    #[default]
    Nothing,
    Live,
    Picture(u64),
}

/// Who an image of the window is given to.
#[derive(Clone, Copy)]
pub enum Viewer {
    /// A program on the local API, as the MCP server.
    Api,
    /// The model Canvas talks to itself.
    Model,
}

const STALE_LIVE: &str = "a picture of the window was put on the drawing area after you \
     looked; look at it before pointing";
const STALE_PICTURE: &str = "the picture you looked at was replaced, taken away or hidden; \
     look again before pointing";

/// The picture on the drawing area. Its own size is in canvas units, with its top left
/// at the origin; `image` is its size in captured pixels.
#[derive(Debug, Clone, Copy)]
pub struct Board {
    pub width: f64,
    pub height: f64,
    pub image: (u32, u32),
    /// Where the person last pointed on it, in canvas units.
    pub person: Option<(f64, f64)>,
}

impl Shared {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            workspace: Mutex::new(
                Workspace::new(WorkspaceConfig::default()).with_artifact_id(artifact_id()),
            ),
            start: Instant::now(),
            rendered: Mutex::new(None),
            observer: Mutex::new(None),
            screen_size: Mutex::new(None),
            provider: Mutex::new(None),
            voice: Mutex::new(None),
            voice_off: Default::default(),
            masking: AtomicBool::new(true),
            unverified_past: AtomicBool::new(false),
            past_changed: Mutex::new(None),
            outbox: Mutex::new(Outbox::default()),
            look_policy: Mutex::new(LookPolicy::Ask),
            look: Mutex::new(None),
            look_answered: Condvar::new(),
            look_ids: AtomicU64::new(0),
            notifier: OnceLock::new(),
            control: Mutex::new(Control::new(InputPolicy::Ask)),
            interactions: Mutex::new(spectrum_runtime::Interactions::default()),
            desktop_messages: Mutex::new(BTreeSet::new()),
            board: Mutex::new(None),
            picture: Mutex::new(Held::default()),
            pointer_in_canvas: Mutex::new(None),
            over: Mutex::new(None),
        })
    }

    /// The newest frame of what Canvas observes, masked as any image it gives, for the
    /// canvas window to draw on. Nothing is sent or written.
    pub fn base_image(&self) -> Result<String, String> {
        let (picture, url) = self.take_image()?;
        self.set_picture(Some(picture));
        Ok(url)
    }

    /// The same image for something else to show: the drawing area's picture stays.
    pub fn window_image(&self) -> Result<String, String> {
        Ok(self.take_image()?.1)
    }

    fn take_image(&self) -> Result<(crate::picture::Picture, String), String> {
        let checked = checked_image(self, "").map_err(|reply| {
            serde_json::from_slice::<Value>(&reply.body)
                .ok()
                .and_then(|v| v["error"]["detail"].as_str().map(str::to_owned))
                .unwrap_or_else(|| "the image could not be taken".into())
        })?;
        let png = spectrum_photon::encode_png(&checked.image).map_err(|e| e.to_string())?;
        let picture = crate::picture::Picture {
            image: checked.image,
            masking: checked.masking,
            painted: checked.painted,
            unverified_past: checked.unverified_past,
        };
        Ok((
            picture,
            format!("data:image/png;base64,{}", outgoing::base64(&png)),
        ))
    }

    fn held(&self) -> MutexGuard<'_, Held> {
        self.picture.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn set_picture(&self, picture: Option<crate::picture::Picture>) {
        {
            let mut held = self.held();
            if held.picture.is_none() && picture.is_none() {
                return;
            }
            held.picture = picture;
            held.revision += 1;
            held.shown = false;
        }
        // Where the model pointed was on the picture that is gone.
        let now = self.now();
        let hidden = {
            let mut workspace = self.workspace();
            matches!(
                workspace.pointer(Author::Assistant),
                Some(Position {
                    space: Space::Blank,
                    ..
                })
            ) && workspace.hide_pointer(Author::Assistant, now).is_ok()
        };
        if hidden {
            self.notify_windows();
        }
    }

    /// Records what `viewer` was just shown of the window: the picture of that
    /// revision, or with `None` the window itself. A look at the window while a picture
    /// is shown is a look aside, and positions stay the picture's.
    pub fn note_given(&self, viewer: Viewer, picture: Option<u64>) {
        let board = *self.board();
        let mut held = self.held();
        let shown = held.shown && board.is_some() && held.picture.is_some();
        match picture {
            Some(revision) => held.given[viewer as usize] = Given::Picture(revision),
            None if !shown => held.given[viewer as usize] = Given::Live,
            None => {}
        }
    }

    /// Puts the model's pointer at (`x`, `y`) of what `viewer` calls the window: pixels
    /// of the picture while one is shown, else `live` places it. Refused when that is
    /// no longer what `viewer` was shown. The picture cannot change in between.
    pub fn point_at_window<T>(
        &self,
        viewer: Viewer,
        (x, y): (f64, f64),
        live: impl FnOnce() -> Result<Position, T>,
        refuse: impl FnOnce(Refusal) -> T,
    ) -> Result<Result<Revision, CanvasError>, T> {
        let board = *self.board();
        let held = self.held();
        let shown = board.zip(held.picture.as_ref()).filter(|(b, p)| {
            held.shown && (p.image.region.width, p.image.region.height) == b.image
        });
        let position = match (held.given[viewer as usize], shown) {
            (Given::Picture(seen), Some(_)) if seen != held.revision => {
                return Err(refuse(Refusal::Stale(STALE_PICTURE)));
            }
            (Given::Picture(_), None) => return Err(refuse(Refusal::Stale(STALE_PICTURE))),
            (Given::Live, Some(_)) => return Err(refuse(Refusal::Stale(STALE_LIVE))),
            (_, Some((b, _))) => {
                let (w, h) = b.image;
                let inside = (0.0..=f64::from(w)).contains(&x) && (0.0..=f64::from(h)).contains(&y);
                if matches!(viewer, Viewer::Model) && !inside {
                    return Err(refuse(Refusal::Outside(w, h)));
                }
                Position {
                    space: Space::Blank,
                    x: x * b.width / f64::from(w),
                    y: y * b.height / f64::from(h),
                }
            }
            (_, None) => live()?,
        };
        let now = self.now();
        Ok(self
            .workspace()
            .move_pointer(Author::Assistant, position, now))
    }

    /// The picture the board shows, with what is drawn on it, and how many canvas units
    /// wide and high it is shown. `None` while the board shows no picture.
    #[cfg(test)]
    pub fn board_picture(&self) -> Option<(crate::picture::Picture, (f64, f64))> {
        self.numbered_picture().map(|(p, size, _)| (p, size))
    }

    /// The same, with the picture's revision, for [`Shared::note_given`].
    pub fn numbered_picture(&self) -> Option<(crate::picture::Picture, (f64, f64), u64)> {
        let board = (*self.board())?;
        let held = self.held();
        let mut picture = held
            .picture
            .as_ref()
            .filter(|_| held.shown)
            .filter(|p| (p.image.region.width, p.image.region.height) == board.image)?
            .clone();
        let revision = held.revision;
        drop(held);
        let scale = f64::from(board.image.0) / board.width;
        crate::picture::draw(
            &mut picture.image,
            self.workspace().scene().objects(),
            scale,
        );
        Some((picture, (board.width, board.height), revision))
    }

    /// Told by the pointer thread: the cursor is over Canvas's own windows (with where it
    /// last rested outside them), or it is not.
    pub fn set_pointer_in_canvas(&self, inside: Option<Option<Position>>) {
        *self
            .pointer_in_canvas
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = inside;
    }

    /// What the person is pointing at as they send a message. Their cursor is on the
    /// message box by then: over Canvas, it is where they rested before coming, and
    /// nowhere while they talk about the picture on the board.
    fn pointed_at(&self, current: Option<Position>) -> Option<Position> {
        let inside = *self
            .pointer_in_canvas
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        match inside {
            None => current,
            Some(_) if self.board().is_some() => None,
            Some(rested) => rested,
        }
    }

    fn board(&self) -> MutexGuard<'_, Option<Board>> {
        self.board.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn set_board(&self, board: Option<Board>) {
        if let Some(b) = board {
            let mut held = self.held();
            let is_it = held
                .picture
                .as_ref()
                .is_some_and(|p| (p.image.region.width, p.image.region.height) == b.image);
            held.shown |= is_it;
        }
        *self.board() = board;
        self.notify_windows();
    }

    fn over(&self) -> MutexGuard<'_, Option<Over>> {
        self.over.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn set_over_if_changed(&self, over: Option<Over>) {
        {
            let mut held = self.over();
            if *held == over {
                return;
            }
            *held = over;
        }
        self.notify_windows();
    }

    /// The drawing layer's width in canvas units, while it is over a window.
    pub fn over_width(&self) -> Option<f64> {
        self.over().map(|o| o.width)
    }

    /// The drawing layer's size in canvas units, while it is over a window.
    pub fn over_size(&self) -> Option<(f64, f64)> {
        self.over().map(|o| (o.width, o.height))
    }

    /// The window under the drawings scrolled: they go with it.
    pub fn shift_scene(&self, dx: f64, dy: f64) {
        let now = self.now();
        let moved = self.workspace().shift_scene(dx, dy, now);
        if matches!(moved, Ok(Some(_))) {
            self.notify_windows();
        }
    }

    /// Whether an input lease is held now, by anyone.
    pub fn lease_active(&self) -> bool {
        let now = self.now();
        self.control().holder(now).is_some()
    }

    /// The person points at a place on the picture.
    pub fn point_on_board(&self, x: f64, y: f64) {
        if let Some(board) = self.board().as_mut()
            && (0.0..=board.width).contains(&x)
            && (0.0..=board.height).contains(&y)
        {
            board.person = Some((x, y));
        }
        self.notify_windows();
    }

    /// Where the model's pointer is on the drawing area: a position given there, or a
    /// screen position inside the window the picture was taken of.
    fn board_pointer(&self) -> Option<(f64, f64)> {
        let at = self.workspace().pointer(Author::Assistant)?;
        match at.space {
            Space::Blank => Some((at.x, at.y)),
            Space::Screen => {
                let board = (*self.board())?;
                let shown = self.observer()?.status_json();
                let window = &shown["window"]["bounds"];
                on_board(
                    board,
                    (
                        window["x"].as_f64()?,
                        window["y"].as_f64()?,
                        window["width"].as_f64()?,
                        window["height"].as_f64()?,
                    ),
                    (at.x, at.y),
                )
            }
            Space::Surface { .. } => None,
        }
    }

    /// The picture and both pointers on it, for the windows and a harness.
    pub fn board_json(&self) -> Value {
        let point = |(x, y): (f64, f64)| json!({"x": x.round(), "y": y.round()});
        let board = *self.board();
        json!({
            "picture": board.map(|b| json!({
                "width": b.width.round(), "height": b.height.round(),
                "image_width": b.image.0, "image_height": b.image.1,
            })),
            "over_window": self.over().map(|o| json!({
                "screen_x": o.screen.0.round(), "screen_y": o.screen.1.round(),
                "pixels_per_unit": o.scale,
                "width": o.width.round(), "height": o.height.round(),
            })),
            "person_pointer": board.and_then(|b| b.person).map(point),
            "assistant_pointer": self.board_pointer().map(point),
        })
    }

    /// What a message says about the picture, when there is one.
    pub fn board_note(&self) -> Option<String> {
        let drawn = self.workspace().scene().objects().len();
        if let Some(o) = *self.over() {
            return Some(format!(
                "the drawing area is a see-through layer over the window: its (0, 0) is screen \
                 ({:.0}, {:.0}), one unit is {} screen pixels, {drawn} drawn objects",
                o.screen.0, o.screen.1, o.scale
            ));
        }
        let board = (*self.board())?;
        let scale = f64::from(board.image.0) / board.width;
        let marks =
            crate::picture::describe(self.workspace().scene().objects(), scale, board.image)
                .map_or_else(String::new, |d| format!("; {d}"));
        let person = board.person.map_or_else(String::new, |(x, y)| {
            format!(" and the person points at ({x:.0}, {y:.0}) on it")
        });
        Some(format!(
            "the board shows a {:.0}x{:.0} picture of the window with {drawn} drawn objects{person}{marks}. \
             canvas_image without a frame gives this {}x{} picture with the drawings on it",
            board.width, board.height, board.image.0, board.image.1
        ))
    }

    /// Attaches the Spectrum session Canvas observes. Without one the canvas is blank.
    /// Attaches (or with `None`, detaches) what Canvas observes.
    pub fn set_observer(&self, observer: Option<Arc<Observer>>) {
        // A web view turns accessibility on only when first asked: ask as soon as a
        // window is designated, so that its fields are found when an image is made.
        if let Some(Target::Window { id, .. }) = observer.as_ref().map(|o| &o.target) {
            let id = *id;
            std::thread::spawn(move || {
                let _ = crate::access::input_fields(id);
            });
        }
        *self.observer.lock().unwrap_or_else(|e| e.into_inner()) = observer;
    }

    pub fn observer(&self) -> Option<Arc<Observer>> {
        self.observer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn set_screen_size(&self, size: (u32, u32)) {
        *self.screen_size.lock().unwrap_or_else(|e| e.into_inner()) = Some(size);
    }

    pub fn screen_size(&self) -> Option<(u32, u32)> {
        *self.screen_size.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Monotonic time since the app started. (When a Spectrum session is attached the
    /// workspace moves to Spectrum's clock, so selections and frames share a timebase.)
    pub fn now(&self) -> MonotonicNanos {
        MonotonicNanos(u64::try_from(self.start.elapsed().as_nanos()).unwrap_or(u64::MAX))
    }

    pub fn workspace(&self) -> MutexGuard<'_, Workspace> {
        self.workspace.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn set_rendered(&self, r: Rendered) {
        *self.rendered.lock().unwrap_or_else(|e| e.into_inner()) = Some(r);
    }

    pub fn set_provider_status(&self, status: Value) {
        *self.provider.lock().unwrap_or_else(|e| e.into_inner()) = Some(status);
    }

    /// Voice is starting or was turned off. Off, there is nothing to say about it, and
    /// statuses are dropped until it starts again.
    pub fn set_voice_on(&self, on: bool) {
        let mut voice = self.voice.lock().unwrap_or_else(|e| e.into_inner());
        self.voice_off
            .store(!on, std::sync::atomic::Ordering::Relaxed);
        if !on {
            *voice = None;
        }
    }

    /// What the voice connector is doing. A change is shown at once: the overlay's
    /// microphone indicator follows it.
    pub fn set_voice_status(&self, status: Value) {
        let changed = {
            let mut voice = self.voice.lock().unwrap_or_else(|e| e.into_inner());
            if self.voice_off.load(std::sync::atomic::Ordering::Relaxed) {
                return;
            }
            let changed = voice.as_ref() != Some(&status);
            *voice = Some(status);
            changed
        };
        if changed {
            self.notify_windows();
        }
    }

    pub fn set_notifier(&self, notify: impl Fn() + Send + Sync + 'static) {
        let _ = self.notifier.set(Box::new(notify));
    }

    pub fn notify_windows(&self) {
        if let Some(notify) = self.notifier.get() {
            notify();
        }
    }

    pub fn masking(&self) -> bool {
        self.masking.load(Ordering::Acquire)
    }

    /// For the canvas window only: the person's toggle. A change forgets the older
    /// frames, so that what was on the screen before it cannot be asked for.
    pub fn set_masking(&self, on: bool) {
        // Forgotten before the new setting applies, so that no request made under it
        // finds an older frame.
        if self.masking() != on {
            self.forget_past();
        }
        self.masking.store(on, Ordering::Release);
        self.notify_windows();
    }

    /// Drops every held frame of what is observed but the newest. For the canvas window
    /// only. What was already sent stays in the outbox.
    pub fn forget_past(&self) {
        if let Some(observer) = self.observer() {
            observer.forget_past();
        }
    }

    pub fn unverified_past(&self) -> bool {
        self.unverified_past.load(Ordering::Relaxed)
    }

    /// For the canvas window only: the person's setting.
    pub fn set_unverified_past(&self, on: bool) {
        self.unverified_past.store(on, Ordering::Relaxed);
        self.notify_windows();
    }

    /// Text as it may be sent: masked when masking is on.
    pub fn prepare_text(&self, text: &str) -> (String, Vec<Mask>) {
        if self.masking() {
            crate::mask::mask(text)
        } else {
            (text.to_owned(), Vec::new())
        }
    }

    /// Records what was sent, for the person's review.
    pub fn record(&self, mut entry: OutboxEntry) {
        entry.at_ms = u64::try_from(self.start.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.outbox
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(entry);
        self.notify_windows();
    }

    /// The outbox. `reveal` includes masked originals: the canvas window only.
    pub fn outbox_json(&self, reveal: bool) -> Value {
        self.outbox
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .json(reveal)
    }

    pub fn set_look_policy(&self, policy: LookPolicy) {
        *self.look_policy.lock().unwrap_or_else(|e| e.into_inner()) = policy;
    }

    /// Whether the model may see `region` now: by the policy, or by asking the person
    /// in the canvas window (declined if they do not answer within a minute).
    /// A look at the whole screen (`screen`) is always asked, whatever the policy,
    /// unless images are turned off.
    pub fn request_look(&self, region: Rect, screen: bool) -> Result<(), String> {
        let policy = *self.look_policy.lock().unwrap_or_else(|e| e.into_inner());
        match policy {
            LookPolicy::Never => return Err("images are turned off (--look never)".into()),
            LookPolicy::Always if !screen => return Ok(()),
            LookPolicy::Always | LookPolicy::Ask => {}
        }
        let mut pending = self.look.lock().unwrap_or_else(|e| e.into_inner());
        if pending.is_some() {
            return Err(
                "busy: another look is waiting for the person; ask again after it is answered"
                    .into(),
            );
        }
        let id = self.look_ids.fetch_add(1, Ordering::SeqCst) + 1;
        *pending = Some(LookRequest {
            id,
            region,
            screen,
            answer: None,
        });
        drop(pending);
        self.notify_windows();
        let pending = self.look.lock().unwrap_or_else(|e| e.into_inner());
        let (mut pending, _) = self
            .look_answered
            .wait_timeout_while(pending, LOOK_WAIT, |p| {
                p.is_some_and(|r| r.id == id && r.answer.is_none())
            })
            .unwrap_or_else(|e| e.into_inner());
        let answer = pending.and_then(|r| (r.id == id).then_some(r.answer).flatten());
        // Only this request's own entry is cleared, never a later one's.
        if pending.is_some_and(|r| r.id == id) {
            *pending = None;
        }
        drop(pending);
        self.notify_windows();
        match answer {
            Some(true) => Ok(()),
            Some(false) => Err("the person declined to show this region".into()),
            None => Err("the person did not answer".into()),
        }
    }

    /// For the canvas window only: the person's answer to a `look` request.
    pub fn answer_look(&self, id: u64, allow: bool) {
        let mut pending = self.look.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(r) = pending.as_mut()
            && r.id == id
        {
            r.answer = Some(allow);
        }
        drop(pending);
        self.look_answered.notify_all();
    }

    fn control(&self) -> MutexGuard<'_, Control> {
        self.control.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn set_input_policy(&self, policy: InputPolicy) {
        self.control().policy = policy;
    }

    /// The designated window and the surface as it is now, for input.
    fn input_target(&self) -> Result<(u64, spectrum_runtime::Target), SpectrumError> {
        let observer = self.observer();
        let window = control::window_of(observer.as_ref().map(|o| &o.target))?;
        let surface = self.workspace().surface().ok_or_else(|| {
            SpectrumError::new(ErrorKind::Busy, "the window has not delivered a frame yet")
        })?;
        Ok((
            window,
            spectrum_runtime::Target {
                surface: surface.surface,
                generation: surface.generation,
                width: surface.width,
                height: surface.height,
            },
        ))
    }

    /// A harness or the model asks for an input lease. With `--input always` it is
    /// granted at once; otherwise the person answers in the canvas window.
    pub fn ask_lease(&self, seconds: u64, by: &'static str) -> Result<Value, SpectrumError> {
        let (window, target) = self.input_target()?;
        let now = self.now();
        let granted = self.control().ask(window, target, seconds, by, now)?;
        self.notify_windows();
        Ok(self.control().state_json(now))
            .map(|state| json!({"granted": granted.is_some(), "input": state}))
    }

    /// For the canvas window only: the person answers a lease request.
    pub fn answer_lease(&self, id: u64, allow: bool) -> Result<(), SpectrumError> {
        let target = self.input_target();
        let (window, target) = match target {
            Ok((w, t)) => (Ok(w), Some(t)),
            Err(e) => (Err(e), None),
        };
        let now = self.now();
        let answered = self.control().answer(id, allow, window, target, now);
        self.notify_windows();
        answered
    }

    /// For the canvas window only: the person lets the model act for a while.
    pub fn grant_model_lease(&self, seconds: u64) -> Result<(), SpectrumError> {
        let (window, target) = self.input_target()?;
        let now = self.now();
        let granted = self.control().grant(window, target, seconds, "model", now);
        self.notify_windows();
        granted.map(|_| ())
    }

    /// Ends the lease. From the local API only the harness's own lease can be ended
    /// (`holder`); the canvas window ends any (`None`).
    pub fn end_lease(&self, holder: Option<&'static str>) {
        let now = self.now();
        let mut c = self.control();
        match holder {
            Some(by) => c.release(by, now),
            None => c.take_back(),
        }
        drop(c);
        self.notify_windows();
    }

    /// Called often: ends a lease as soon as the person uses the mouse or keyboard.
    pub fn watch_input(&self) {
        let now = self.now();
        let ended = self.control().watch(now);
        if ended {
            self.notify_windows();
        }
    }

    /// Whether `by` holds a lease now (for offering the model its input tools).
    pub fn holds_lease(&self, by: &'static str) -> bool {
        let now = self.now();
        self.control().holder(now) == Some(by)
    }

    /// One action by `by` ("harness" or "model"). `args` holds the action's fields and,
    /// optionally, the `generation` its positions refer to (default: the current one).
    /// Always a receipt when the request is well formed.
    pub fn act(&self, kind: &str, args: &Value, by: &'static str) -> Result<Value, String> {
        let action = control::action_from(kind, args)?;
        let interaction_id = match args.get("interaction") {
            None => None,
            Some(value) => Some(value.as_u64().ok_or("interaction must be an id")?),
        };
        let mut interactions = self.interactions.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(id) = interaction_id {
            interactions.validate(id)?;
        }
        let (window, target) = self.input_target().map_err(|e| e.to_string())?;
        let generation = args["generation"]
            .as_u64()
            .map(spectrum_contracts::Generation);
        let now = self.now();
        let observer = self.observer();
        let (before, capture_drops) = observer
            .as_ref()
            .map_or((None, None), |o| o.response_baseline());
        let frame_before = before.map(|r| r.frame);
        // In the capture's time, to count the window's answer from. Never asked while
        // the input control is held: each has its own lock.
        let from = observer.as_ref().and_then(|o| o.now());
        let mut c = self.control();
        if c.lease(now).is_some() && c.holder(now) != Some(by) {
            return Err(format!(
                "the input lease is held by the {}",
                c.holder(now).unwrap_or("other party")
            ));
        }
        let receipt = c.act(window, target, generation, &action, frame_before, now);
        drop(c);
        let until = observer.as_ref().and_then(|o| o.now());
        if let (Some(from), Some(until)) = (from, until) {
            let mut c = self.control();
            c.note_sent(receipt.action.0, Sent { from, until });
            if !matches!(receipt.delivery, DeliveryStatus::Refused { .. }) {
                c.follow(
                    receipt.action.0,
                    receipt.surface,
                    frame_before,
                    from,
                    capture_drops,
                );
            }
        }
        self.notify_windows();
        if let Some(id) = interaction_id {
            interactions
                .record(id, receipt.clone())
                .expect("validated while locked");
        }
        Ok(control::receipt_json(&receipt))
    }

    fn interaction_frame(&self) -> Option<spectrum_runtime::InteractionFrame> {
        self.observer()
            .and_then(|o| o.newest())
            .map(|f| spectrum_runtime::InteractionFrame {
                surface: f.surface,
                generation: f.generation,
                frame: f.frame,
            })
    }

    fn interaction_frame_json(frame: Option<spectrum_runtime::InteractionFrame>) -> Value {
        frame.map_or(
            Value::Null,
            |f| json!({"surface": f.surface.0, "generation": f.generation.0, "frame": f.frame.0}),
        )
    }

    fn interaction_now_ms(&self) -> u64 {
        u64::try_from(self.start.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    fn start_interaction(&self) -> Result<Value, &'static str> {
        let frame = self.interaction_frame();
        let mut state = self.interactions.lock().unwrap_or_else(|e| e.into_inner());
        let mut bytes = [0u8; 8];
        getrandom::fill(&mut bytes).map_err(|_| "cannot generate interaction id")?;
        let id = u64::from_le_bytes(bytes) & ((1u64 << 53) - 1);
        state.start(id, self.interaction_now_ms(), frame)?;
        Ok(
            json!({"interaction": id, "status": "active", "start_frame": Self::interaction_frame_json(frame)}),
        )
    }

    fn finish_interaction(&self, id: u64, status: &str) -> Option<Value> {
        let mut state = self.interactions.lock().unwrap_or_else(|e| e.into_inner());
        let result = state.finish(
            id,
            status == "cancelled",
            self.interaction_now_ms(),
            self.interaction_frame(),
        )?;
        Some(
            json!({"interaction": result.id, "status": if result.cancelled { "cancelled" } else { "completed" }, "elapsed_ms": result.elapsed_ms, "start_frame": Self::interaction_frame_json(result.start_frame), "end_frame": Self::interaction_frame_json(result.end_frame), "receipts": result.receipts.iter().map(control::receipt_json).collect::<Vec<_>>()}),
        )
    }

    /// A kept receipt, with its first frame after once one arrived, and how the window
    /// answered it as far as that is recorded.
    pub fn receipt(&self, action: u64) -> Option<Value> {
        let c = self.control();
        let mut json = control::receipt_json(&c.receipt(action)?);
        if let Some(answer) = c.recorded(action) {
            json["response"] = answer;
        }
        Some(json)
    }

    /// Works out, for each action whose answer is still followed, what the whole
    /// window has done so far, while the history still holds it. Called as frames
    /// arrive.
    pub fn record_responses(&self) {
        let pending = self.control().following();
        if pending.is_empty() {
            return;
        }
        let Some(observer) = self.observer() else {
            return;
        };
        for (action, surface, before, from, capture_drops) in pending {
            let answer =
                observer.response(surface, before, from, None, DEFAULT_QUIET_MS, capture_drops);
            self.control().record(action, answer);
        }
    }

    /// How the window answered the action `action` in `region` (see
    /// [`Observer::response`]), or the refusal to say.
    fn response_of(
        &self,
        action: u64,
        region: Option<Rect>,
        quiet_ms: u64,
    ) -> Result<Value, Reply> {
        let Some(receipt) = self.control().receipt(action) else {
            return Err(error(
                404,
                "stale_reference",
                "no such receipt (unknown or no longer kept)",
            ));
        };
        let (Some(sent), Some(before)) = (receipt.sent, receipt.frame_before) else {
            return Err(error(
                409,
                "not_sent",
                "nothing to count from: the action was refused, or sent before a frame",
            ));
        };
        let Some(observer) = self.observer() else {
            return Err(error(
                409,
                "no_surface",
                "this canvas observes nothing (blank canvas)",
            ));
        };
        let capture_drops = self.control().response_drops(action).ok_or_else(|| {
            error(
                409,
                "stale_reference",
                "response baseline is no longer retained",
            )
        })?;
        let live = observer.response(
            receipt.surface,
            before,
            sent.from,
            region,
            quiet_ms,
            capture_drops,
        );
        let mut answer = match live {
            Ok(answer) => answer,
            // The history has gone: the whole window's answer was recorded as it came.
            Err(e) if e.kind() == ErrorKind::ExpiredFrame && region.is_none() => {
                match self.control().recorded(action) {
                    Some(mut recorded) => {
                        recorded["recorded"] = json!(true);
                        recorded["quiet_ms"] = json!(DEFAULT_QUIET_MS);
                        recorded
                    }
                    None => return Err(spectrum_error(&e)),
                }
            }
            Err(e) => return Err(spectrum_error(&e)),
        };
        answer["action"] = json!(action);
        answer["kind"] = json!(receipt.kind);
        // How long the sending itself took; times above include it.
        answer["send_ms"] = json!(sent.until.0.saturating_sub(sent.from.0) / 1_000_000);
        Ok(answer)
    }

    /// Called as frames arrive, so receipts learn their first frame after.
    pub fn note_input_frame(&self, frame: spectrum_contracts::FrameId) {
        self.control().note_frame(frame);
    }

    /// Remembers, for the state, where older frames `frames` were painted (see `past`).
    pub fn note_past(&self, frames: &[u64], past: &past::Past) {
        let Some(newest) = past.compared_with else {
            return;
        };
        *self.past_changed.lock().unwrap_or_else(|e| e.into_inner()) = Some(json!({
            "frames": frames,
            "compared_with": newest,
            "areas": past.changed_json(),
        }));
    }

    pub fn state_json(&self) -> Value {
        let input = self.control().state_json(self.now());
        // Taken first: it locks the workspace itself.
        let board = self.board_json();
        let ws = self.workspace();
        let rendered = *self.rendered.lock().unwrap_or_else(|e| e.into_inner());
        json!({
            "revision": ws.revision().0,
            "pointers": {
                "human": ws.pointer(Author::Human).map(|p| position_json(&p)),
                "assistant": ws.pointer(Author::Assistant).map(|p| position_json(&p)),
            },
            "surface": ws.surface().map(|s| json!({
                "surface": s.surface.0, "generation": s.generation.0,
                "width": s.width, "height": s.height,
            })),
            "board": board,
            "overlay_rendered": rendered.map(|r| json!({"x": r.x, "y": r.y, "revision": r.revision})),
            "observation": self.observer().map(|o| o.status_json()),
            "screen_size": self.screen_size().map(|(w, h)| json!({"width": w, "height": h})),
            "provider": self.provider.lock().unwrap_or_else(|e| e.into_inner()).clone(),
            "voice": self.voice.lock().unwrap_or_else(|e| e.into_inner()).clone(),
            "masking": self.masking(),
            "unverified_past": self.unverified_past(),
            "past_changed": self.past_changed.lock().unwrap_or_else(|e| e.into_inner()).clone(),
            "look_policy": self.look_policy.lock().unwrap_or_else(|e| e.into_inner()).as_str(),
            "look_request": self.look.lock().unwrap_or_else(|e| e.into_inner())
                .filter(|r| r.answer.is_none())
                .map(|r| json!({"id": r.id, "screen": r.screen, "region": {
                    "x": r.region.x, "y": r.region.y,
                    "width": r.region.width, "height": r.region.height,
                }})),
            "input": input,
        })
    }

    pub fn changes_json(&self, since: u64) -> Result<Value, CanvasError> {
        let changes = self.workspace().changes_since(Revision(since))?;
        Ok(json!({
            "current": changes.current.0,
            "events": changes.events.iter().map(event_json).collect::<Vec<_>>(),
        }))
    }

    /// A message from the person, about where their pointer is now.
    pub fn human_message(&self, text: &str) -> Result<u64, CanvasError> {
        self.post_human(text, false).map(|(r, _)| r)
    }

    /// The person's message to the Desktop chat session, with what they pointed at.
    pub fn desktop_message(&self, text: &str) -> Result<(u64, Selection), CanvasError> {
        self.post_human(text, true)
    }

    fn post_human(&self, text: &str, desktop: bool) -> Result<(u64, Selection), CanvasError> {
        // The frame on screen when the question was sent: the answer is about what the
        // person saw, even if the screen changes before the answer comes.
        let observation = self.observer().and_then(|o| o.newest());
        let now = self.now();
        let current = self.workspace().pointer(Author::Human);
        let at = self.pointed_at(current);
        let mut ws = self.workspace();
        let selection = Selection {
            positions: at.map(|p| vec![(now, p)]).unwrap_or_default(),
            observation,
        };
        let revision = ws
            .post_message(Author::Human, text, selection.clone(), now)?
            .0;
        // Marked before the workspace is released, so that no reader sees it unmarked.
        if desktop {
            self.mark_desktop(revision);
        }
        Ok((revision, selection))
    }

    /// The Desktop session's reply, posted as the assistant's.
    pub fn desktop_reply(&self, text: &str) -> Result<u64, CanvasError> {
        let now = self.now();
        let mut ws = self.workspace();
        let revision = ws
            .post_message(Author::Assistant, text, Selection::default(), now)?
            .0;
        self.mark_desktop(revision);
        Ok(revision)
    }

    fn mark_desktop(&self, revision: u64) {
        let mut held = self
            .desktop_messages
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        held.insert(revision);
        // No more than the workspace can still hold.
        while held.len() > WorkspaceConfig::default().max_events {
            held.pop_first();
        }
    }

    /// Whether this message belongs to a Desktop chat.
    pub fn is_desktop_message(&self, revision: Revision) -> bool {
        self.desktop_messages
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&revision.0)
    }

    /// A change to the authored scene, `{"base": N, "ops": [...]}`, or with `undo` the
    /// author's undo, `{"base": N}`. The same path for a harness (as the model, through
    /// the API) and for the person (through the canvas window). The reply is the new
    /// revision, the ids created and the ids touched; a refusal is a status and a typed
    /// error, `stale_reference` with the `current` revision.
    pub fn change_scene(
        &self,
        author: Author,
        body: &Value,
        undo: bool,
    ) -> Result<Value, (u16, Value)> {
        let Some(base) = body["base"].as_u64() else {
            return Err((
                400,
                error_json("invalid_argument", "base must be the scene revision read"),
            ));
        };
        let now = self.now();
        let applied = if undo {
            self.workspace().undo_scene(author, base, now)
        } else {
            let ops =
                crate::draw::ops(body).map_err(|e| (400, error_json("invalid_argument", &e)))?;
            self.workspace().edit_scene(author, base, &ops, now)
        };
        let a = applied.map_err(|e| canvas_error_json(&e))?;
        let mut reply = json!({
            "revision": a.revision,
            "created": a.created.iter().map(|o| o.0).collect::<Vec<_>>(),
            "objects": a.touched.iter().map(|o| o.0).collect::<Vec<_>>(),
        });
        if author == Author::Assistant
            && let Some(warning) = self.outside_warning(&a.touched)
        {
            reply["warning"] = json!(warning);
        }
        Ok(reply)
    }

    /// Says which of `touched` lie wholly outside what the drawing area shows.
    fn outside_warning(&self, touched: &[canvas_core::scene::ObjectId]) -> Option<String> {
        let (width, height) = self
            .over_size()
            .or_else(|| (*self.board()).map(|b| (b.width, b.height)))?;
        let ws = self.workspace();
        let outside: Vec<String> = ws
            .scene()
            .objects()
            .iter()
            .filter(|o| touched.contains(&o.id))
            .filter(|o| {
                crate::picture::bounds(o)
                    .is_some_and(|(l, t, r, b)| r < 0.0 || b < 0.0 || l > width || t > height)
            })
            .map(|o| o.id.0.to_string())
            .collect();
        (!outside.is_empty()).then(|| {
            format!(
                "the person cannot see object {}: outside the {width:.0}x{height:.0} drawing area",
                outside.join(", ")
            )
        })
    }

    /// Saves the current scene revision to the file the person chose.
    pub fn save_scene(&self, path: &str) -> Result<Value, String> {
        let (scene, revision) = {
            let ws = self.workspace();
            (crate::draw::saved_json(ws.scene()), ws.scene().revision())
        };
        let written = crate::draw::write_file(path, &scene)?;
        Ok(json!({"path": written.display().to_string(), "revision": revision}))
    }

    /// Opens a scene file the person chose in place of the current scene (see
    /// `Workspace::open_scene`).
    pub fn open_scene(&self, path: &str) -> Result<Value, String> {
        let saved = crate::draw::read_file(path)?;
        let now = self.now();
        let a = self
            .workspace()
            .open_scene(saved, now)
            .map_err(|e| e.to_string())?;
        Ok(json!({"revision": a.revision}))
    }
}

/// A random id for the scene's artifact, so that a handed-off revision can be told
/// apart from another app run's.
fn artifact_id() -> String {
    let mut bytes = [0u8; 16];
    match getrandom::fill(&mut bytes) {
        Ok(()) => bytes.iter().map(|b| format!("{b:02x}")).collect(),
        // Not expected; the id then says it is not random rather than pretending.
        Err(_) => format!("unrandomized-{}", std::process::id()),
    }
}

fn author_name(a: Author) -> &'static str {
    match a {
        Author::Human => "human",
        Author::Assistant => "assistant",
    }
}

fn position_json(p: &Position) -> Value {
    let space = match p.space {
        Space::Screen => json!("screen"),
        Space::Blank => json!("blank"),
        Space::Surface {
            surface,
            generation,
        } => json!({"surface": surface.0, "generation": generation.0}),
    };
    json!({"space": space, "x": p.x, "y": p.y})
}

fn event_json(e: &Event) -> Value {
    let mut v = match &e.kind {
        EventKind::PointerMoved { author, position } => json!({
            "type": "pointer_moved", "author": author_name(*author),
            "position": position_json(position),
        }),
        EventKind::PointerHidden { author } => {
            json!({"type": "pointer_hidden", "author": author_name(*author)})
        }
        EventKind::Message {
            author,
            text,
            selection,
        } => json!({
            "type": "message", "author": author_name(*author), "text": text,
            "selection": {
                "positions": selection.positions.iter()
                    .map(|(t, p)| json!({"at_ns": t.0, "position": position_json(p)}))
                    .collect::<Vec<_>>(),
                "observation": selection.observation.map(|o| json!({
                    "surface": o.surface.0, "frame": o.frame.0,
                    "generation": o.generation.0, "captured_at_ns": o.captured_at.0,
                })),
            },
        }),
        EventKind::Scene {
            author,
            revision,
            undo,
            objects,
        } => json!({
            "type": "scene", "author": author_name(*author), "scene_revision": revision,
            "undo": undo, "objects": objects.iter().map(|o| o.0).collect::<Vec<_>>(),
        }),
        EventKind::Surface { surface } => json!({
            "type": "surface",
            "surface": surface.map(|s| json!({
                "surface": s.surface.0, "generation": s.generation.0,
                "width": s.width, "height": s.height,
            })),
        }),
    };
    v["revision"] = json!(e.revision.0);
    v["at_ns"] = json!(e.at.0);
    v
}

fn canvas_error_status(e: &CanvasError) -> Reply {
    let (status, v) = canvas_error_json(e);
    Reply::json(status, v)
}

fn canvas_error_json(e: &CanvasError) -> (u16, Value) {
    let (status, kind) = match e {
        CanvasError::RevisionEvicted { .. } => (410, "revision_evicted"),
        CanvasError::FutureRevision { .. } => (400, "future_revision"),
        CanvasError::InvalidMessage(_) => (400, "invalid_message"),
        CanvasError::TimeWentBackwards => (500, "time_went_backwards"),
        CanvasError::Scene(scene) => {
            let (status, kind) = crate::draw::error_kind(scene);
            let mut reply = json!({"error": {"kind": kind, "detail": e.to_string()}});
            if let canvas_core::scene::SceneError::Conflict { current } = scene {
                reply["error"]["current"] = json!(current);
            }
            return (status, reply);
        }
    };
    (status, error_json(kind, &e.to_string()))
}

fn error_json(kind: &str, detail: &str) -> Value {
    json!({"error": {"kind": kind, "detail": detail}})
}

fn error(status: u16, kind: &str, detail: &str) -> Reply {
    Reply::json(status, json!({"error": {"kind": kind, "detail": detail}}))
}

/// A screen position as a place on the picture of `window` (x, y, width, height).
fn on_board(board: Board, window: (f64, f64, f64, f64), at: (f64, f64)) -> Option<(f64, f64)> {
    let (left, top, width, height) = window;
    let (x, y) = (at.0 - left, at.1 - top);
    ((0.0..=width).contains(&x) && (0.0..=height).contains(&y) && width > 0.0 && height > 0.0)
        .then(|| (x * board.width / width, y * board.height / height))
}

/// Spectrum's typed errors keep their kind; the status says what the client can do.
fn spectrum_error(e: &SpectrumError) -> Reply {
    let status = match e.kind() {
        ErrorKind::ExpiredFrame => 410,
        ErrorKind::StaleReference => 404,
        ErrorKind::Busy => 503,
        ErrorKind::InvalidArgument => 400,
        ErrorKind::QuotaExceeded => 413,
        ErrorKind::PermissionDenied => 403,
        ErrorKind::Unsupported => 501,
        ErrorKind::NotFocused
        | ErrorKind::CancelledByPerson
        | ErrorKind::Cancelled
        | ErrorKind::InputStateUnknown
        | ErrorKind::InputMonitorUnavailable => 409,
    };
    error(status, e.kind().as_str(), e.detail())
}

fn query_value<'a>(query: &'a str, key: &str) -> Option<&'a str> {
    query
        .split('&')
        .find_map(|kv| kv.strip_prefix(key)?.strip_prefix('='))
}

/// The `region=x,y,width,height` of a query, if it has one.
fn query_region(query: &str) -> Result<Option<Rect>, Reply> {
    let Some(r) = query_value(query, "region") else {
        return Ok(None);
    };
    let parts: Vec<Option<u32>> = r.split(',').map(|p| p.parse().ok()).collect();
    match parts.as_slice() {
        [Some(x), Some(y), Some(width), Some(height)] => Ok(Some(Rect {
            x: *x,
            y: *y,
            width: *width,
            height: *height,
        })),
        _ => Err(error(
            400,
            "invalid_argument",
            "region must be x,y,width,height",
        )),
    }
}

/// When and where the observed surface moved (`since=`, default as far back as the
/// history goes; `gap=` the pause in ms that ends a stretch).
fn motion(shared: &Shared, query: &str) -> Reply {
    let Some(observer) = shared.observer() else {
        return error(
            409,
            "no_surface",
            "this canvas observes nothing (blank canvas)",
        );
    };
    let number = |key: &str| query_value(query, key).map(str::parse::<u64>).transpose();
    let Ok(since) = number("since") else {
        return error(400, "invalid_argument", "since must be a frame id");
    };
    let gap = match number("gap") {
        Ok(None) => DEFAULT_GAP_MS,
        Ok(Some(g)) if (1..=MOST_GAP_MS).contains(&g) => g,
        _ => return error(400, "invalid_argument", "gap must be 1 to 10000 ms"),
    };
    let region = match query_region(query) {
        Ok(r) => r,
        Err(reply) => return reply,
    };
    match observer.motion(since, region, gap) {
        Ok(v) => Reply::json(200, v),
        Err(e) => spectrum_error(&e),
    }
}

/// How the window answered an input (`action=`, in `region=`, a pause of `quiet=` ms
/// ending the answer). Answers at once; a client that waits asks again.
fn response(shared: &Shared, query: &str) -> Reply {
    let Some(action) = query_value(query, "action").and_then(|v| v.parse().ok()) else {
        return error(400, "invalid_argument", "action must be an action id");
    };
    let quiet = match query_value(query, "quiet").map(str::parse::<u64>) {
        None => DEFAULT_QUIET_MS,
        // Frames are fetched about every 33 ms: a shorter pause would say nothing.
        Some(Ok(q)) if (LEAST_QUIET_MS..=MOST_GAP_MS).contains(&q) => q,
        _ => return error(400, "invalid_argument", "quiet must be 100 to 10000 ms"),
    };
    let region = match query_region(query) {
        Ok(r) => r,
        Err(reply) => return reply,
    };
    match shared.response_of(action, region, quiet) {
        Ok(v) => Reply::json(200, v),
        Err(reply) => reply,
    }
}

/// The pause that ends an answer to an input, unless asked otherwise, and the shortest.
const DEFAULT_QUIET_MS: u64 = 500;
const LEAST_QUIET_MS: u64 = 100;

/// The pause that ends a stretch of motion, unless asked otherwise, and the longest.
const DEFAULT_GAP_MS: u64 = 200;
const MOST_GAP_MS: u64 = 10_000;

/// What changed since a frame (`since=`, default the newest). Answers at once; a
/// client that waits asks again.
fn diff(shared: &Shared, query: &str) -> Reply {
    let Some(observer) = shared.observer() else {
        return error(
            409,
            "no_surface",
            "this canvas observes nothing (blank canvas)",
        );
    };
    let since = match query_value(query, "since").map(str::parse::<u64>) {
        None => None,
        Some(Ok(f)) => Some(f),
        Some(Err(_)) => return error(400, "invalid_argument", "since must be a frame id"),
    };
    let region = match query_region(query) {
        Ok(r) => r,
        Err(reply) => return reply,
    };
    match observer.changes(since, region) {
        Ok(v) => Reply::json(200, v),
        Err(e) => spectrum_error(&e),
    }
}

/// What a frame of `observer` is checked against: its window, or the screen.
fn redaction_target(observer: &Observer) -> (Option<redact::Window>, bool) {
    match &observer.target {
        Target::Window { id, .. } => {
            let origin = crate::targets::bounds(*id).map(|b| (b.x, b.y));
            (Some((*id, origin)), false)
        }
        Target::Screen => (None, true),
    }
}

/// How an image was masked, for its answer, or the refusal to give it. Where the
/// platform can check (Windows), an image that was not checked is not given while
/// masking is on.
fn masking_state(masking: bool, failures: &[String]) -> Result<&'static str, Reply> {
    match (masking, failures.is_empty()) {
        (false, _) => Ok("off"),
        (true, true) => Ok("on"),
        (true, false) if cfg!(windows) => Err(error(
            503,
            "not_masked",
            &format!(
                "the image could not be masked, so it is not given: {}",
                failures.join("; ")
            ),
        )),
        (true, false) => Ok("unsupported"),
    }
}

fn screen_checked(failures: &[String]) -> Result<(), Reply> {
    if failures.is_empty() {
        Ok(())
    } else {
        Err(error(
            503,
            "not_masked",
            &format!("the image could not be checked: {}", failures.join("; ")),
        ))
    }
}

/// How the frames `frames` are given (see `past`), or the refusal.
fn past_frames(
    shared: &Shared,
    observer: &Observer,
    masking: bool,
    frames: &[u64],
) -> Result<past::Past, Reply> {
    let past =
        past::check(observer, masking, shared.unverified_past(), frames).map_err(|e| match e {
            past::Refused::ScreenHistory => error(
                409,
                "past_not_masked",
                "an older screen frame cannot be checked against the current window inventory",
            ),
            past::Refused::Unverified => error(
                409,
                "past_not_masked",
                "an older window frame may contain a password or secret input that is no \
             longer visible. The newest frame is given (image without --frame); the person \
             can allow unverified older window frames in the Canvas window",
            ),
            past::Refused::NotChecked(why) => error(
                503,
                "not_masked",
                &format!("the image could not be masked, so it is not given: {why}"),
            ),
        })?;
    shared.note_past(frames, &past);
    Ok(past)
}

/// Frames masked at the same time.
const MASKED_TOGETHER: usize = 4;

/// A contact sheet of a motion (`since=`, `region=`, `frames=`): see `filmstrip`.
fn film(shared: &Shared, query: &str) -> Reply {
    let Some(observer) = shared.observer() else {
        return error(
            409,
            "no_surface",
            "this canvas observes nothing (blank canvas)",
        );
    };
    let number = |key: &str| query_value(query, key).map(str::parse::<u64>).transpose();
    let Ok(since) = number("since") else {
        return error(400, "invalid_argument", "since must be a frame id");
    };
    let count = match number("frames") {
        Ok(None) => filmstrip::DEFAULT_FRAMES,
        Ok(Some(n)) if (2..=filmstrip::MOST_FRAMES as u64).contains(&n) => n as usize,
        _ => return error(400, "invalid_argument", "frames must be 2 to 12"),
    };
    let region = match query_region(query) {
        Ok(r) => r,
        Err(reply) => return reply,
    };
    let mut taken = match observer.motion_frames(since, region, |t| filmstrip::select(t, count)) {
        Ok(t) => t,
        Err(e) => return spectrum_error(&e),
    };
    let (window, screen) = redaction_target(&observer);
    let masking = shared.masking();
    let chosen: Vec<u64> = taken.frames.iter().map(|f| f.0.source.id.0).collect();
    let past = match past_frames(shared, &observer, masking, &chosen) {
        Ok(past) => past,
        Err(reply) => return reply,
    };
    for (image, _) in &mut taken.frames {
        ocr::paint(image, &past.paint);
    }
    // Every frame is checked whole; a few at a time.
    let mut painted = 0;
    let mut failures = Vec::new();
    let mut screen_failures = Vec::new();
    for group in taken.frames.chunks_mut(MASKED_TOGETHER) {
        let reports = std::thread::scope(|scope| {
            let running: Vec<_> = group
                .iter_mut()
                .map(|(image, _)| {
                    scope.spawn(move || redact::redact(image, masking, window, screen))
                })
                .collect();
            running
                .into_iter()
                .map(|r| r.join().ok())
                .collect::<Vec<_>>()
        });
        for report in reports {
            match report {
                Some(report) => {
                    painted += report.painted;
                    failures.extend(report.failures);
                    screen_failures.extend(report.mandatory_failures);
                }
                None if screen => {
                    screen_failures.push("a screen frame could not be checked".into())
                }
                None => failures.push("a frame could not be checked".into()),
            }
        }
    }
    failures.dedup();
    if let Err(reply) = screen_checked(&screen_failures) {
        return reply;
    }
    let state = match masking_state(masking, &failures) {
        Ok(state) => state,
        Err(reply) => return reply,
    };
    let first = taken.frames.first().map_or(0, |f| f.1);
    let mut shown = Vec::new();
    let mut pictures = Vec::new();
    for (whole, at) in taken.frames {
        // A frame from before a resize may not hold the region.
        let picture = match region.map_or(Ok(whole.clone()), |r| redact::crop(&whole, r)) {
            Ok(p) => p,
            Err(e) => return spectrum_error(&e),
        };
        let at_ms = at.saturating_sub(first) / 1_000_000;
        shown.push(json!({"frame": whole.source.id.0, "at_ms": at_ms}));
        pictures.push((picture, at_ms));
    }
    let Some(sheet) = filmstrip::sheet(&pictures) else {
        return error(503, "busy", "no frame to show");
    };
    let frames = json!({
        "frames": shown, "changed_frames": taken.changed, "lost_frames": taken.lost,
    });
    match spectrum_photon::encode_png(&sheet) {
        Ok(png) => Reply {
            status: 200,
            content_type: "image/png",
            headers: vec![
                ("X-Frame-Id", sheet.source.id.0.to_string()),
                ("X-Frame-Generation", sheet.source.generation.0.to_string()),
                ("X-Captured-At-Ns", sheet.source.captured_at.0.to_string()),
                ("X-Overlay-In-Frame", observer.overlay_in_frames.to_string()),
                ("X-Masking", state.to_owned()),
                ("X-Painted", painted.to_string()),
                ("X-Filmstrip", frames.to_string()),
                ("X-Unverified-Past", past.unverified.to_string()),
                ("X-Past-Changed", past.changed_json().to_string()),
            ],
            body: png,
        },
        Err(e) => spectrum_error(&e),
    }
}

/// Part of a retained frame as it may be given: masked, with what was done to it.
struct Checked {
    image: Image,
    /// Whether painting changed any pixel of the part given.
    painted_in_part: bool,
    masking: &'static str,
    painted: usize,
    unverified_past: bool,
    /// Areas painted because they changed since the frame (see `past`).
    past_changed: Value,
    overlay_in_frame: bool,
}

/// The frame asked for (`frame=`, else the newest), whole or its `region=`, masked.
/// An expired frame is reported as expired, never replaced by a newer one.
fn checked_image(shared: &Shared, query: &str) -> Result<Checked, Reply> {
    let Some(observer) = shared.observer() else {
        return Err(error(
            409,
            "no_surface",
            "this canvas observes nothing (blank canvas)",
        ));
    };
    let frame = match query_value(query, "frame").map(str::parse::<u64>) {
        None => None,
        Some(Ok(f)) => Some(f),
        Some(Err(_)) => return Err(error(400, "invalid_argument", "frame must be a frame id")),
    };
    let region = query_region(query)?;
    // The whole frame is masked, and the region cut out of it afterwards.
    let mut whole = observer
        .image(frame, None)
        .map_err(|e| spectrum_error(&e))?;
    if let Some(r) = region {
        redact::check_region(&whole, r).map_err(|e| spectrum_error(&e))?;
    }
    let part = |whole: &Image| {
        region
            .map_or(Ok(whole.clone()), |r| redact::crop(whole, r))
            .map_err(|e| spectrum_error(&e))
    };
    let unpainted = part(&whole)?;
    let (window, screen) = redaction_target(&observer);
    let masking = shared.masking();
    // Without `frame` the newest was asked for, however soon a newer one followed.
    let asked: Vec<u64> = frame.into_iter().collect();
    let past = past_frames(shared, &observer, masking, &asked)?;
    ocr::paint(&mut whole, &past.paint);
    let report = redact::redact(&mut whole, masking, window, screen);
    screen_checked(&report.mandatory_failures)?;
    let state = masking_state(masking, &report.failures)?;
    let image = part(&whole)?;
    Ok(Checked {
        painted_in_part: image.pixels != unpainted.pixels,
        image,
        masking: state,
        painted: report.painted,
        unverified_past: past.unverified,
        past_changed: past.changed_json(),
        overlay_in_frame: observer.overlay_in_frames,
    })
}

/// The board's picture, or the `region=` of it, as an image that may be given.
fn picture_part(picture: crate::picture::Picture, query: &str) -> Result<Checked, Reply> {
    let image = match query_region(query)? {
        None => picture.image,
        Some(r) => {
            redact::check_region(&picture.image, r).map_err(|e| spectrum_error(&e))?;
            redact::crop(&picture.image, r).map_err(|e| spectrum_error(&e))?
        }
    };
    Ok(Checked {
        image,
        painted_in_part: picture.painted > 0,
        masking: picture.masking,
        painted: picture.painted,
        unverified_past: picture.unverified_past,
        past_changed: Value::Null,
        overlay_in_frame: false,
    })
}

/// The smallest an image can be asked for, in percent of its size.
const SMALLEST_SCALE: u32 = 10;

/// A retained frame as PNG: the one a message referenced (`frame=`), or the newest;
/// whole or its `region=`, at full size or at `scale=` percent of it.
fn image(shared: &Shared, query: &str) -> Reply {
    let scale = match query_value(query, "scale").map(str::parse::<u32>) {
        None => 100,
        Some(Ok(s)) if (SMALLEST_SCALE..=100).contains(&s) => s,
        Some(_) => return error(400, "invalid_argument", "scale must be 10 to 100 (percent)"),
    };
    // While the board shows a picture, that is what the person means by the window; a
    // frame asked for by id is still that frame.
    let board = match query_value(query, "frame") {
        None => shared.numbered_picture(),
        Some(_) => None,
    };
    let from_board = board.as_ref().map(|(_, _, revision)| *revision);
    let checked = match board {
        Some((picture, _, _)) => match picture_part(picture, query) {
            Ok(c) => c,
            Err(reply) => return reply,
        },
        None => match checked_image(shared, query) {
            Ok(c) => c,
            Err(reply) => return reply,
        },
    };
    let (source, area) = (checked.image.source, checked.image.region);
    // Made smaller only after masking, so that what was painted stays painted.
    let smaller = (scale < 100).then(|| {
        let side = |full: u32| ((full * scale + 50) / 100).max(1);
        outgoing::downscale(&checked.image, side(area.width), side(area.height))
    });
    match spectrum_photon::encode_png(smaller.as_ref().unwrap_or(&checked.image)) {
        Ok(png) => {
            let mut headers = vec![
                ("X-Frame-Id", source.id.0.to_string()),
                ("X-Frame-Generation", source.generation.0.to_string()),
                ("X-Captured-At-Ns", source.captured_at.0.to_string()),
                ("X-Overlay-In-Frame", checked.overlay_in_frame.to_string()),
                ("X-Masking", checked.masking.to_owned()),
                ("X-Painted", checked.painted.to_string()),
                ("X-Unverified-Past", checked.unverified_past.to_string()),
                ("X-Past-Changed", checked.past_changed.to_string()),
            ];
            shared.note_given(Viewer::Api, from_board);
            if from_board.is_some() {
                headers.push(("X-Picture", "board".to_owned()));
            }
            if scale < 100 {
                // What the smaller image shows, to turn its positions back.
                headers.push(("X-Scale", scale.to_string()));
                let shown = [area.x, area.y, area.width, area.height].map(|v| v.to_string());
                headers.push(("X-Window-Region", shown.join(",")));
            }
            Reply {
                status: 200,
                content_type: "image/png",
                headers,
                body: png,
            }
        }
        Err(e) => spectrum_error(&e),
    }
}

/// How far a colour may be from the background and still be it, by default.
const TOLERANCE: u8 = 8;

/// The colours and extents measured in `region=` of a frame (`frame=`, else the
/// newest), with `tolerance=` and `inset=`. Measured on the image as it would be given, masked, so
/// that nothing painted over can be measured.
fn measure(shared: &Shared, query: &str) -> Reply {
    if query_value(query, "region").is_none() {
        return error(400, "invalid_argument", "measure needs region=X,Y,W,H");
    }
    let tolerance = match query_value(query, "tolerance").map(str::parse::<u8>) {
        None => TOLERANCE,
        Some(Ok(t)) => t,
        Some(Err(_)) => return error(400, "invalid_argument", "tolerance must be 0 to 255"),
    };
    let inset = match query_value(query, "inset").map(str::parse::<u32>) {
        None => 0,
        Some(Ok(n)) => n,
        Some(Err(_)) => return error(400, "invalid_argument", "inset must be 0 or more"),
    };
    let checked = match checked_image(shared, query) {
        Ok(c) => c,
        Err(reply) => return reply,
    };
    let found = match spectrum_photon::measure::measure(&checked.image, tolerance, inset) {
        Ok(m) => m,
        Err(e) => return spectrum_error(&e),
    };
    let (source, area) = (checked.image.source, checked.image.region);
    let hex = |[r, g, b]: [u8; 3]| format!("#{r:02x}{g:02x}{b:02x}");
    let pixels = f64::from(area.width) * f64::from(area.height);
    let colors: Vec<Value> = found
        .colors
        .iter()
        .map(|&(color, n)| {
            // To four places: a share, not an exact count.
            let share = (n as f64 / pixels * 10_000.0).round() / 10_000.0;
            json!({"color": hex(color), "pixels": n, "share": share})
        })
        .collect();
    let rect = |r: Rect| json!({"x": r.x, "y": r.y, "width": r.width, "height": r.height});
    // From each edge of the region to the content.
    let margins = found.content.map(|c| {
        json!({
            "left": c.x - area.x,
            "top": c.y - area.y,
            "right": area.x + area.width - (c.x + c.width),
            "bottom": area.y + area.height - (c.y + c.height),
        })
    });
    let spans = |s: &[spectrum_photon::measure::Span]| -> Vec<Value> {
        s.iter()
            .map(|s| json!({"from": s.from, "to": s.to}))
            .collect()
    };
    Reply::json(
        200,
        json!({
            "provenance": "measured",
            "frame": source.id.0,
            "generation": source.generation.0,
            "captured_at_ns": source.captured_at.0,
            "region": rect(area),
            "colors": colors,
            "distinct_colors": found.distinct,
            "background": hex(found.background),
            "tolerance": tolerance,
            "inset": inset,
            "content": found.content.map(rect),
            // From the edges of `region`, whatever was inset from them.
            "margins_in_region": margins,
            "reaches_edge": found.reaches_edge,
            "x_spans": spans(&found.x_spans),
            "y_spans": spans(&found.y_spans),
            "spans_truncated": found.spans_truncated,
            "masking": checked.masking,
            "painted_in_region": checked.painted_in_part,
            "unverified_past": checked.unverified_past,
            "past_changed": checked.past_changed,
            "overlay_in_frame": checked.overlay_in_frame,
        }),
    )
}

/// Handles one parsed request. Split out from the socket code so it can be tested
/// directly.
pub fn route(shared: &Shared, method: &str, target: &str, body: &[u8]) -> Reply {
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let body: Value = if body.is_empty() {
        Value::Null
    } else {
        match serde_json::from_slice(body) {
            Ok(v) => v,
            Err(e) => return error(400, "invalid_json", &e.to_string()),
        }
    };
    let revision = |r: Result<Revision, CanvasError>, status: u16| match r {
        Ok(r) => Reply::json(status, json!({"revision": r.0})),
        Err(e) => canvas_error_status(&e),
    };
    match (method, path) {
        ("GET", "/v1/state") => Reply::json(200, shared.state_json()),
        ("GET", "/v1/image") => image(shared, query),
        ("GET", "/v1/measure") => measure(shared, query),
        ("GET", "/v1/diff") => diff(shared, query),
        ("GET", "/v1/motion") => motion(shared, query),
        ("GET", "/v1/response") => response(shared, query),
        ("GET", "/v1/filmstrip") => film(shared, query),
        // Values of the designated window; the body says how much is needed.
        ("POST", "/v1/elements") => match crate::values::elements(shared, &body) {
            Ok(v) => Reply::json(200, v),
            Err(e) => spectrum_error(&e),
        },
        ("POST", "/v1/text") => match crate::values::text(shared, &body) {
            Ok(v) => Reply::json(200, v),
            Err(e) => spectrum_error(&e),
        },
        ("GET", "/v1/changes") => {
            let Ok(since) = query_value(query, "since").unwrap_or("0").parse() else {
                return error(400, "invalid_argument", "since must be a revision number");
            };
            match shared.changes_json(since) {
                Ok(v) => Reply::json(200, v),
                Err(e) => canvas_error_status(&e),
            }
        }
        ("POST", "/v1/pointer") => {
            let (Some(x), Some(y)) = (body["x"].as_f64(), body["y"].as_f64()) else {
                return error(400, "invalid_argument", "x and y must be numbers");
            };
            let (space, x, y) = match body["on"].as_str() {
                None | Some("screen") => (Space::Screen, x, y),
                Some("board") => (Space::Blank, x, y),
                // Pixels of an image of the observed window, as `/v1/image` gives it.
                Some("window") => {
                    let live = || {
                        let shown = shared.observer().map(|o| o.status_json());
                        let at = shown.as_ref().and_then(|s| {
                            let window = &s["window"]["bounds"];
                            Some((window["x"].as_f64()?, window["y"].as_f64()?))
                        });
                        let Some((left, top)) = at else {
                            return Err(error(409, "no_surface", "no window is observed"));
                        };
                        Ok(Position {
                            space: Space::Screen,
                            x: left + x,
                            y: top + y,
                        })
                    };
                    let refuse = |refusal| match refusal {
                        Refusal::Stale(why) => error(409, "stale_picture", why),
                        Refusal::Outside(w, h) => error(
                            400,
                            "invalid_argument",
                            &format!("outside the {w}x{h} pixels of the picture"),
                        ),
                    };
                    return match shared.point_at_window(Viewer::Api, (x, y), live, refuse) {
                        Ok(r) => revision(r, 200),
                        Err(reply) => reply,
                    };
                }
                Some(_) => {
                    return error(
                        400,
                        "invalid_argument",
                        "on must be screen, window or board",
                    );
                }
            };
            let position = Position { space, x, y };
            let now = shared.now();
            let r = shared
                .workspace()
                .move_pointer(Author::Assistant, position, now);
            revision(r, 200)
        }
        // The authored scene: a harness reads it and edits it as the model.
        ("GET", "/v1/scene") => {
            let board = shared.board_json();
            let mut scene = crate::draw::scene_json(shared.workspace().scene());
            scene["board"] = board;
            Reply::json(200, scene)
        }
        ("POST", "/v1/scene" | "/v1/scene/undo") => {
            match shared.change_scene(Author::Assistant, &body, path == "/v1/scene/undo") {
                Ok(v) => Reply::json(200, v),
                Err((status, v)) => Reply::json(status, v),
            }
        }
        ("POST", "/v1/pointer/hide") => {
            let now = shared.now();
            let r = shared.workspace().hide_pointer(Author::Assistant, now);
            revision(r, 200)
        }
        ("POST", "/v1/messages") => {
            let Some(text) = body["text"].as_str() else {
                return error(400, "invalid_argument", "text must be a string");
            };
            let now = shared.now();
            let r =
                shared
                    .workspace()
                    .post_message(Author::Assistant, text, Selection::default(), now);
            revision(r, 201)
        }
        ("POST", "/v1/interaction/start") => match shared.start_interaction() {
            Ok(v) => Reply::json(201, v),
            Err("too many active interactions") => {
                error(429, "quota_exceeded", "too many active interactions")
            }
            Err(e) => error(500, "internal_error", e),
        },
        ("POST", "/v1/interaction/finish" | "/v1/interaction/cancel") => {
            let Some(id) = body["interaction"].as_u64() else {
                return error(400, "invalid_argument", "interaction must be an id");
            };
            let status = if path.ends_with("/cancel") {
                "cancelled"
            } else {
                "completed"
            };
            match shared.finish_interaction(id, status) {
                Some(v) => Reply::json(200, v),
                None => error(404, "stale_reference", "unknown or completed interaction"),
            }
        }
        ("POST", "/v1/input/lease") => {
            let seconds = body["seconds"].as_u64().unwrap_or(60);
            match shared.ask_lease(seconds, "harness") {
                Ok(v) => Reply::json(200, v),
                Err(e) => spectrum_error(&e),
            }
        }
        ("GET", "/v1/input/lease") => Reply::json(200, shared.state_json()["input"].clone()),
        ("POST", "/v1/input/release") => {
            shared.end_lease(Some("harness"));
            Reply::json(200, shared.state_json()["input"].clone())
        }
        (
            "POST",
            "/v1/input/click" | "/v1/input/type" | "/v1/input/key" | "/v1/input/scroll"
            | "/v1/input/hover" | "/v1/input/drag",
        ) => {
            let kind = path.rsplit('/').next().unwrap_or("");
            match shared.act(kind, &body, "harness") {
                Ok(receipt) => Reply::json(200, receipt),
                Err(e) if e == "unknown or completed interaction" => {
                    error(404, "stale_reference", &e)
                }
                Err(e) if e == "interaction receipt limit reached; finish it first" => {
                    error(429, "quota_exceeded", &e)
                }
                Err(e) => error(400, "invalid_argument", &e),
            }
        }
        ("GET", "/v1/input/receipt") => {
            let Some(action) = query_value(query, "action").and_then(|v| v.parse().ok()) else {
                return error(400, "invalid_argument", "action must be an action id");
            };
            match shared.receipt(action) {
                Some(r) => Reply::json(200, r),
                None => error(
                    404,
                    "stale_reference",
                    "no such receipt (unknown or no longer kept)",
                ),
            }
        }
        _ => error(404, "not_found", "no such endpoint"),
    }
}

/// Handles one request. `notify` runs before the reply is written when the request
/// changed the workspace, so a client that has its reply knows the windows were told.
/// The shared checks (loopback peer and Host, no browser Origin, a fresh unreplayed
/// proof before the body, bounded head, body and arrival time) live in
/// `spectrum_local_ipc::read_request`; the reply is signed for the request's nonce.
fn handle(
    stream: TcpStream,
    auth: &canvas_client::ServerAuth,
    shared: &Shared,
    notify: &dyn Fn(),
) -> std::io::Result<()> {
    stream.set_write_timeout(Some(Duration::from_secs(30)))?;
    let limits = canvas_client::Limits {
        max_body: MAX_BODY,
        ..canvas_client::Limits::default()
    };
    let (reply, changed, nonce) = match canvas_client::read_request(&stream, auth, limits) {
        Err(rejection) => (
            error(rejection.status, rejection.kind, rejection.detail),
            false,
            rejection.nonce,
        ),
        Ok(request) => {
            // Requests run concurrently, so another request's change can show here too;
            // that only costs an extra redraw, and a changing request always notifies.
            let before = shared.workspace().revision();
            let reply = route(shared, &request.method, &request.target, &request.body);
            let after = shared.workspace().revision();
            (reply, after != before, Some(request.nonce))
        }
    };
    if changed {
        notify();
    }
    let mut stream = stream;
    canvas_client::write_response(
        &mut stream,
        auth,
        nonce.as_ref(),
        reply.status,
        reply.content_type,
        &reply.headers,
        &reply.body,
    )
}

/// Serve exactly one local fixture request and join its handler.
#[cfg(all(test, windows))]
pub(crate) fn fixture_request(shared: Arc<Shared>, path: &str) -> canvas_client::Response {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = canvas_client::Endpoint {
        port: listener.local_addr().unwrap().port(),
        token: "fixture".into(),
    };
    let worker = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        handle(
            stream,
            &canvas_client::ServerAuth::new("fixture"),
            &shared,
            &|| {},
        )
        .unwrap();
    });
    let response = canvas_client::request(&endpoint, "GET", path, None).unwrap();
    worker.join().unwrap();
    response
}

/// One isolated unified-MCP request against the fixture's actual Canvas handler.
#[cfg(all(test, windows))]
pub(crate) fn fixture_mcp_picture(shared: Arc<Shared>, name: &str, arguments: Value) -> Value {
    use std::io::{BufRead, BufReader, Write};
    use std::process::{Command, Stdio};
    let executable = std::env::var_os("SPECTRUM_TEST_MCP_BINARY")
        .expect("fixture needs the worktree Spectrum executable");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let discovery = std::env::temp_dir().join(format!(
        "spectrum-canvas-fixture-{}-{unique}",
        std::process::id()
    ));
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    let cleanup = Cleanup(discovery);
    std::fs::write(&cleanup.0, format!("port={port}\ntoken=fixture\n")).unwrap();
    let mut child = Command::new(executable)
        .arg("mcp")
        .env_remove("SPECTRUM_OBSERVE")
        .env("SPECTRUM_CANVAS_API", &cleanup.0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let worker = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        handle(
            stream,
            &canvas_client::ServerAuth::new("fixture"),
            &shared,
            &|| {},
        )
        .unwrap();
    });
    writeln!(input, "{}", json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":name,"arguments":arguments}})).unwrap();
    input.flush().unwrap();
    let mut line = String::new();
    output.read_line(&mut line).unwrap();
    let reply = serde_json::from_str(&line).unwrap();
    drop(input);
    assert!(child.wait().unwrap().success());
    worker.join().unwrap();
    reply
}

/// Serves the API on `listener` until the process ends, up to `MAX_CONNECTIONS`
/// requests at once. `notify` runs after every request that changed the workspace, so
/// the windows can redraw.
pub fn serve(
    listener: TcpListener,
    token: String,
    shared: Arc<Shared>,
    notify: impl Fn() + Send + Sync + 'static,
) {
    let auth = canvas_client::ServerAuth::new(token);
    std::thread::spawn(move || {
        canvas_client::serve_connections(listener, MAX_CONNECTIONS, move |stream| {
            let _ = handle(stream, &auth, &shared, &notify);
        });
    });
}

/// A random token for the discovery file.
pub fn new_token() -> Result<String, String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|e| e.to_string())?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use canvas_client::{Endpoint, request};
    use spectrum_contracts::Delivery;
    use spectrum_horizon::synthetic::SyntheticSource;

    #[test]
    fn response_api_refuses_loss_and_does_not_reuse_old_record() {
        use spectrum_contracts::{Frame, MonotonicNanos, Surface, Visibility};
        use spectrum_horizon::{CaptureDrops, CaptureSource};
        use std::sync::atomic::{AtomicU64, Ordering};
        struct Source(SyntheticSource, Arc<AtomicU64>);
        impl CaptureSource for Source {
            fn surface(&self) -> &Surface {
                self.0.surface()
            }
            fn now(&self) -> MonotonicNanos {
                self.0.now()
            }
            fn poll_frame(&mut self) -> Result<Option<Frame>, SpectrumError> {
                self.0.poll_frame()
            }
            fn visibility(&self) -> Visibility {
                Visibility::Visible
            }
            fn capture_drops(&self) -> Option<CaptureDrops> {
                Some(CaptureDrops {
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
        struct Sink;
        impl spectrum_runtime::InputSink for Sink {
            fn origin(&mut self) -> Result<(i32, i32), SpectrumError> {
                Ok((0, 0))
            }
            fn cursor(&mut self) -> Result<(i32, i32), SpectrumError> {
                Ok((0, 0))
            }
            fn is_foreground(&mut self) -> Result<bool, SpectrumError> {
                Ok(true)
            }
            fn person_input_since_last_check(&mut self) -> bool {
                false
            }
            fn is_at(&mut self, _: i32, _: i32) -> Result<bool, SpectrumError> {
                Ok(true)
            }
            fn deliver(
                &mut self,
                _: &spectrum_runtime::ScreenAction,
            ) -> Result<(), spectrum_runtime::DeliveryError> {
                Ok(())
            }
        }
        let drops = Arc::new(AtomicU64::new(0));
        let observer = Observer::start(
            Source(
                SyntheticSource::new(64, 48, Delivery::ChangeDriven),
                Arc::clone(&drops),
            ),
            crate::observe::Target::Window {
                id: 42,
                title: "fixture".into(),
                process: "fixture".into(),
                pid: None,
            },
            false,
        );
        let surface = observer.pump().unwrap().unwrap();
        let shared = Shared::new();
        shared
            .workspace()
            .set_surface(Some(surface), shared.now())
            .unwrap();
        shared.set_observer(Some(observer));
        shared.set_input_policy(InputPolicy::Always);
        shared.control().set_test_sink(42, Box::new(Sink));
        shared.ask_lease(30, "harness").unwrap();
        let receipt = shared
            .act("click", &json!({"x":1,"y":1}), "harness")
            .unwrap();
        assert_eq!(receipt["delivery"], "sent", "{receipt}");
        let action = receipt["action"].as_u64().unwrap();
        let (ep, _) = start(Arc::clone(&shared));
        let path = format!("/v1/response?action={action}");
        let before = request(&ep, "GET", &path, None).unwrap();
        assert_eq!(before.status, 200, "{}", before.text());
        shared.record_responses();
        assert!(shared.control().recorded(action).is_some());
        drops.store(1, Ordering::SeqCst);
        let after = request(&ep, "GET", &path, None).unwrap();
        assert_eq!(after.status, 503, "{}", after.text());
        assert_eq!(json_of(&after)["error"]["kind"], "busy");
        shared.record_responses();
        assert!(shared.control().recorded(action).is_none());
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "requires the worktree Spectrum executable through SPECTRUM_TEST_MCP_BINARY"]
    fn unified_mcp_reports_canvas_filmstrip_quota() {
        let source = SyntheticSource::new(2500, 2250, Delivery::ChangeDriven);
        let control = source.control();
        let observer = Observer::start(source, crate::observe::Target::Screen, false);
        observer.pump().unwrap();
        for _ in 0..2 {
            control.mark_changed();
            observer.pump().unwrap();
        }
        let shared = Shared::new();
        shared.set_observer(Some(observer));
        let reply = fixture_mcp_picture(shared, "canvas_filmstrip", json!({"frames":3}));
        assert_eq!(reply["result"]["isError"], true);
        let content = reply["result"]["content"].as_array().unwrap();
        assert!(
            content[0]["text"]
                .as_str()
                .unwrap()
                .starts_with("quota_exceeded:")
        );
        assert!(content.iter().all(|part| part["type"] != "image"));
    }

    #[test]
    fn screen_enumeration_failure_refuses_even_when_optional_masking_is_off() {
        let failures = vec!["enumeration failed".to_owned()];
        assert!(screen_checked(&failures).is_err());
        assert!(screen_checked(&[]).is_ok());
        assert!(matches!(masking_state(false, &[]), Ok("off")));
    }

    fn start(shared: Arc<Shared>) -> (Endpoint, Arc<Mutex<u32>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let notified = Arc::new(Mutex::new(0u32));
        let n = Arc::clone(&notified);
        serve(listener, "tok".into(), shared, move || {
            *n.lock().unwrap() += 1;
        });
        (
            Endpoint {
                port,
                token: "tok".into(),
            },
            notified,
        )
    }

    fn json_of(r: &canvas_client::Response) -> Value {
        serde_json::from_slice(&r.body).unwrap()
    }

    #[test]
    fn interactions_end_only_on_request_and_are_bounded() {
        let shared = Shared::new();
        let start = shared.start_interaction().unwrap();
        let id = start["interaction"].as_u64().unwrap();
        assert_eq!(start["status"], "active");
        assert!(
            shared
                .act(
                    "key",
                    &json!({"key":"enter","interaction":id + 1}),
                    "harness"
                )
                .unwrap_err()
                .contains("unknown or completed")
        );
        let result = shared.finish_interaction(id, "completed").unwrap();
        assert_eq!(result["status"], "completed");
        assert_eq!(result["receipts"], json!([]));
        assert_eq!(shared.finish_interaction(id, "cancelled"), Some(result));
        assert!(
            shared
                .act("key", &json!({"key":"enter","interaction":id}), "harness")
                .unwrap_err()
                .contains("unknown or completed")
        );
        for _ in 0..16 {
            shared.start_interaction().unwrap();
        }
        assert!(shared.start_interaction().is_err());
    }

    #[test]
    fn a_harness_draws_edits_and_undoes_against_the_revision_it_read() {
        let shared = Shared::new();
        let (ep, notified) = start(Arc::clone(&shared));
        let scene = json_of(&request(&ep, "GET", "/v1/scene", None).unwrap());
        assert_eq!(scene["revision"], 0);
        assert_eq!(scene["id"].as_str().unwrap().len(), 32);
        let draw = r##"{"base":0,"ops":[
            {"op":"create","kind":"rect","geometry":{"x":10,"y":10,"width":100,"height":40},"text":"dispatcher"},
            {"op":"create","kind":"rect","geometry":{"x":10,"y":100,"width":100,"height":40},"text":"worker"}]}"##;
        let r = request(&ep, "POST", "/v1/scene", Some(draw)).unwrap();
        assert_eq!(r.status, 200, "{}", r.text());
        assert_eq!(json_of(&r)["created"], json!([1, 2]));
        let connect = r#"{"base":1,"ops":[{"op":"create","kind":"connector","relations":{"from":1,"to":2}}]}"#;
        assert_eq!(
            request(&ep, "POST", "/v1/scene", Some(connect))
                .unwrap()
                .status,
            200
        );

        // The person's change, made meanwhile, wins: a change against revision 2 is refused.
        let now = shared.now();
        shared
            .workspace()
            .edit_scene(
                Author::Human,
                2,
                &[canvas_core::scene::Op::Delete {
                    id: canvas_core::scene::ObjectId(3),
                }],
                now,
            )
            .unwrap();
        let stale = r#"{"base":2,"ops":[{"op":"update","id":1,"text":"router"}]}"#;
        let r = request(&ep, "POST", "/v1/scene", Some(stale)).unwrap();
        assert_eq!(r.status, 409);
        assert_eq!(json_of(&r)["error"]["kind"], "stale_reference");
        assert_eq!(json_of(&r)["error"]["current"], 3);

        // The model's own undo cannot bring back the connector the person deleted.
        let r = request(&ep, "POST", "/v1/scene/undo", Some(r#"{"base":3}"#)).unwrap();
        assert_eq!(r.status, 409, "{}", r.text());
        assert_eq!(json_of(&r)["error"]["kind"], "undo_conflict");
        // Malformed operations and unknown objects are refused without a change.
        for (body, status) in [
            (r#"{"ops":[]}"#, 400),
            (r#"{"base":3,"ops":[{"op":"create","kind":"blob"}]}"#, 400),
            (r#"{"base":3,"ops":[{"op":"delete","id":42}]}"#, 404),
        ] {
            assert_eq!(
                request(&ep, "POST", "/v1/scene", Some(body))
                    .unwrap()
                    .status,
                status
            );
        }

        let changes = json_of(&request(&ep, "GET", "/v1/changes", None).unwrap());
        let kinds: Vec<_> = changes["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| (e["author"].clone(), e["scene_revision"].clone()))
            .collect();
        assert_eq!(
            kinds,
            [
                (json!("assistant"), json!(1)),
                (json!("assistant"), json!(2)),
                (json!("human"), json!(3))
            ]
        );
        assert_eq!(
            *notified.lock().unwrap(),
            2,
            "only accepted API changes notify"
        );
        let scene = json_of(&request(&ep, "GET", "/v1/scene", None).unwrap());
        assert_eq!(scene["revision"], 3);
        assert_eq!(scene["objects"][1]["text"], "worker");
        assert_eq!(scene["objects"].as_array().unwrap().len(), 2);
    }

    /// A board showing a 1142x841 picture at 868x639, as in the report this came from.
    fn with_picture() -> Arc<Shared> {
        let shared = Shared::new();
        shared.set_picture(Some(crate::picture::Picture {
            image: Image {
                source: spectrum_contracts::FrameMeta {
                    id: spectrum_contracts::FrameId(7),
                    surface: spectrum_contracts::SurfaceId(1),
                    generation: spectrum_contracts::Generation(1),
                    captured_at: spectrum_contracts::MonotonicNanos(0),
                    time_source: spectrum_contracts::TimeSource::Capture,
                },
                region: Rect {
                    x: 0,
                    y: 0,
                    width: 1142,
                    height: 841,
                },
                format: spectrum_contracts::PixelFormat::Rgba8,
                pixels: vec![0; 1142 * 841 * 4],
            },
            masking: "on",
            painted: 0,
            unverified_past: false,
        }));
        shared.set_board(Some(Board {
            width: 868.0,
            height: 639.0,
            image: (1142, 841),
            person: None,
        }));
        shared
    }

    fn circled(shared: &Shared) {
        let stroke = json!({"base": 0, "ops": [{"op": "create", "kind": "stroke",
            "geometry": {"points": [[10, 420], [210, 420], [210, 590], [10, 590], [10, 420]]},
            "style": {"stroke": "#ef4444", "width": 3}}]});
        shared.change_scene(Author::Human, &stroke, false).unwrap();
    }

    #[test]
    fn the_model_is_given_the_picture_the_person_sees_with_their_drawing_on_it() {
        let shared = with_picture();
        circled(&shared);
        let (picture, shown) = shared.board_picture().unwrap();
        assert_eq!(shown, (868.0, 639.0));
        // The top of the circle: (110, 420) on the board is (145, 553) in the picture.
        let at = (553 * 1142 + 145) * 4;
        assert_eq!(picture.image.pixels[at..at + 4], [0xef, 0x44, 0x44, 255]);
        // Nothing is observed here: the image can only have come from the board.
        let reply = route(&shared, "GET", "/v1/image", b"");
        assert_eq!(reply.status, 200);
        assert!(reply.headers.contains(&("X-Picture", "board".to_owned())));
        let part = route(&shared, "GET", "/v1/image?region=0,500,300,300", b"");
        assert_eq!(part.status, 200);
        // A frame asked for by id is that frame, never the picture.
        assert_ne!(route(&shared, "GET", "/v1/image?frame=7", b"").status, 200);
        // With the board put away, there is no picture to give.
        shared.set_board(None);
        assert_ne!(route(&shared, "GET", "/v1/image", b"").status, 200);
    }

    fn point(shared: &Shared) -> Reply {
        route(
            shared,
            "POST",
            "/v1/pointer",
            br#"{"on":"window","x":80.5,"y":70.5}"#,
        )
    }

    fn kind(reply: &Reply) -> Value {
        serde_json::from_slice::<Value>(&reply.body).unwrap()["error"]["kind"].clone()
    }

    /// Puts another picture of the same size where the last one was.
    fn retake(shared: &Shared) {
        let picture = shared.board_picture().unwrap().0;
        let board = *shared.board();
        shared.set_picture(Some(picture));
        shared.set_board(board);
    }

    #[test]
    fn a_position_read_off_one_picture_is_not_put_on_another_of_the_same_size() {
        let shared = with_picture();
        assert_eq!(route(&shared, "GET", "/v1/image", b"").status, 200);
        assert_eq!(point(&shared).status, 200);
        retake(&shared);
        let reply = point(&shared);
        assert_eq!(reply.status, 409);
        assert_eq!(kind(&reply), "stale_picture");
        assert_eq!(shared.board_json()["assistant_pointer"], Value::Null);
        assert_eq!(route(&shared, "GET", "/v1/image", b"").status, 200);
        assert_eq!(point(&shared).status, 200);
    }

    #[test]
    fn a_position_read_off_a_picture_is_not_put_on_the_window_when_it_is_gone() {
        for gone in [
            (|s: &Shared| s.set_board(None)) as fn(&Shared),
            |s: &Shared| {
                s.set_picture(None);
                s.set_board(None);
            },
        ] {
            let shared = with_picture();
            assert_eq!(route(&shared, "GET", "/v1/image", b"").status, 200);
            gone(&shared);
            assert_eq!(kind(&point(&shared)), "stale_picture");
        }
    }

    #[test]
    fn a_position_read_off_the_window_is_not_put_on_a_picture_taken_since() {
        let shared = with_picture();
        // A look at the window beside a shown picture changes nothing.
        shared.note_given(Viewer::Api, None);
        assert_eq!(point(&shared).status, 200);
        let board = *shared.board();
        shared.set_board(None);
        shared.note_given(Viewer::Api, None);
        shared.set_board(board);
        assert_eq!(kind(&point(&shared)), "stale_picture");
        // What one viewer was shown says nothing of the other.
        shared.note_given(Viewer::Model, Some(0));
        assert_eq!(route(&shared, "GET", "/v1/image", b"").status, 200);
        assert_eq!(point(&shared).status, 200);
    }

    #[test]
    fn the_models_arrow_leaves_with_the_picture_it_was_on() {
        let shared = with_picture();
        assert_eq!(point(&shared).status, 200);
        assert_ne!(shared.board_json()["assistant_pointer"], Value::Null);
        retake(&shared);
        assert_eq!(shared.board_json()["assistant_pointer"], Value::Null);
    }

    #[test]
    fn a_picture_the_window_has_not_shown_yet_is_not_given() {
        let shared = with_picture();
        let picture = shared.board_picture().unwrap().0;
        shared.set_picture(Some(picture));
        assert!(shared.board_picture().is_none());
        let board = *shared.board();
        shared.set_board(board);
        assert!(shared.board_picture().is_some());
    }

    #[test]
    fn a_picture_that_was_dropped_or_is_not_the_one_shown_is_not_given() {
        let shared = with_picture();
        shared.set_board(Some(Board {
            width: 400.0,
            height: 300.0,
            image: (800, 600),
            person: None,
        }));
        assert!(shared.board_picture().is_none());
        let shared = with_picture();
        shared.set_picture(None);
        assert!(shared.board_picture().is_none());
    }

    #[test]
    fn pointing_in_the_pictures_pixels_lands_on_the_picture() {
        let shared = with_picture();
        let body = json!({"x": 571.0, "y": 420.5, "on": "window"}).to_string();
        let reply = route(&shared, "POST", "/v1/pointer", body.as_bytes());
        assert_eq!(reply.status, 200);
        let at = shared.board_json()["assistant_pointer"].clone();
        assert_eq!(at, json!({"x": 434.0, "y": 320.0}));
    }

    #[test]
    fn a_message_about_a_picture_says_where_the_person_drew() {
        let shared = with_picture();
        circled(&shared);
        let note = shared.board_note().unwrap();
        assert!(
            note.contains("a #ef4444 stroke covering (13, 553) to (276, 776)"),
            "{note}"
        );
        assert!(note.contains("canvas_image without a frame"), "{note}");
    }

    #[test]
    fn a_message_is_not_about_the_message_box() {
        let shared = Shared::new();
        let screen = |x, y| Position {
            space: Space::Screen,
            x,
            y,
        };
        let sent = |shared: &Shared| {
            let (_, selection) = shared.post_human("this one", false).unwrap();
            selection.positions.first().map(|(_, p)| (p.x, p.y))
        };
        let now = shared.now();
        shared
            .workspace()
            .move_pointer(Author::Human, screen(1748.0, 969.0), now)
            .unwrap();
        assert_eq!(sent(&shared), Some((1748.0, 969.0)));
        // Over Canvas: where they rested before they came.
        shared.set_pointer_in_canvas(Some(Some(screen(300.0, 700.0))));
        assert_eq!(sent(&shared), Some((300.0, 700.0)));
        shared.set_pointer_in_canvas(Some(None));
        assert_eq!(sent(&shared), None);
        // Over Canvas with a picture up, the talk is about the picture.
        let shared = with_picture();
        let now = shared.now();
        shared
            .workspace()
            .move_pointer(Author::Human, screen(1748.0, 969.0), now)
            .unwrap();
        shared.set_pointer_in_canvas(Some(Some(screen(300.0, 700.0))));
        assert_eq!(sent(&shared), None);
    }

    #[test]
    fn the_model_is_told_when_it_drew_where_nobody_can_see() {
        let shared = with_picture();
        let off = json!({"base": 0, "ops": [{"op": "create", "kind": "rect",
            "geometry": {"x": 799, "y": 770, "width": 10, "height": 10}}]});
        let reply = shared.change_scene(Author::Assistant, &off, false).unwrap();
        assert_eq!(
            reply["warning"],
            "the person cannot see object 1: outside the 868x639 drawing area"
        );
        let on = json!({"base": 1, "ops": [{"op": "create", "kind": "rect",
            "geometry": {"x": 8, "y": 35, "width": 96, "height": 30}}]});
        let reply = shared.change_scene(Author::Assistant, &on, false).unwrap();
        assert!(reply.get("warning").is_none());
    }

    #[test]
    fn the_person_draws_saves_and_reopens_a_scene_through_the_window_path() {
        let shared = Shared::new();
        let rect = json!({"base": 0, "ops": [
            {"op": "create", "kind": "rect", "geometry": {"x": 0, "y": 0, "width": 50, "height": 20}}]});
        let r = shared.change_scene(Author::Human, &rect, false).unwrap();
        assert_eq!(r["created"], json!([1]));
        // The model draws meanwhile; the person's next edit on revision 1 is stale and
        // names the revision to read.
        shared
            .change_scene(
                Author::Assistant,
                &json!({"base": 1, "ops": [{"op": "create", "kind": "text", "geometry": {"x": 0, "y": 40}, "text": "hi"}]}),
                false,
            )
            .unwrap();
        let moved = json!({"base": 1, "ops": [{"op": "update", "id": 1, "kind": "rect",
            "geometry": {"x": 10, "y": 10, "width": 50, "height": 20}}]});
        let (status, e) = shared
            .change_scene(Author::Human, &moved, false)
            .unwrap_err();
        assert_eq!(
            (status, &e["error"]["kind"]),
            (409, &json!("stale_reference"))
        );
        assert_eq!(e["error"]["current"], 2);
        let mut again = moved.clone();
        again["base"] = json!(2);
        shared.change_scene(Author::Human, &again, false).unwrap();
        // The person's undo undoes their move only.
        let r = shared
            .change_scene(Author::Human, &json!({"base": 3}), true)
            .unwrap();
        assert_eq!(r["revision"], 4);
        assert_eq!(shared.workspace().scene().objects()[0].shape.kind(), "rect");

        let dir = std::env::temp_dir().join(format!("spectrum-canvas-api-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("scene.json");
        let file = file.to_str().unwrap();
        assert_eq!(shared.save_scene(file).unwrap()["revision"], 4);
        let saved_id = shared.workspace().scene().id().to_owned();

        // Another run opens it; the opening replaces its scene and continues above.
        let other = Shared::new();
        other.change_scene(Author::Assistant, &rect, false).unwrap();
        assert_eq!(other.open_scene(file).unwrap()["revision"], 5);
        {
            let ws = other.workspace();
            assert_eq!(ws.scene().id(), saved_id);
            assert_eq!(ws.scene().objects().len(), 2);
        }
        let (status, _) = other
            .change_scene(
                Author::Assistant,
                &json!({"base": 4, "ops": [{"op": "delete", "id": 1}]}),
                false,
            )
            .unwrap_err();
        assert_eq!(status, 409, "a base from before the opening is stale");
        assert!(other.open_scene("relative.json").is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_harness_points_and_speaks_and_reads_the_changes() {
        let shared = Shared::new();
        let (ep, notified) = start(Arc::clone(&shared));
        let r = request(&ep, "POST", "/v1/pointer", Some(r#"{"x":300,"y":200}"#)).unwrap();
        assert_eq!(r.status, 200, "{}", r.text());
        let r = request(
            &ep,
            "POST",
            "/v1/messages",
            Some(r#"{"text":"저건 저장 버튼입니다"}"#),
        )
        .unwrap();
        assert_eq!(r.status, 201);
        assert_eq!(*notified.lock().unwrap(), 2);

        let state = json_of(&request(&ep, "GET", "/v1/state", None).unwrap());
        assert_eq!(state["pointers"]["assistant"]["x"], 300.0);
        assert_eq!(state["pointers"]["assistant"]["space"], "screen");
        assert_eq!(state["observation"], Value::Null);

        shared.human_message("이건 뭐야?").unwrap();
        let changes = json_of(&request(&ep, "GET", "/v1/changes?since=2", None).unwrap());
        assert_eq!(changes["current"], 3);
        assert_eq!(changes["events"][0]["author"], "human");
        assert_eq!(changes["events"][0]["text"], "이건 뭐야?");
        // A blank canvas has nothing to observe, so no frame is referenced or served.
        assert_eq!(
            changes["events"][0]["selection"]["observation"],
            Value::Null
        );
        assert_eq!(request(&ep, "GET", "/v1/image", None).unwrap().status, 409);
    }

    #[test]
    fn a_harness_message_is_never_the_persons_even_when_it_claims_to_be() {
        let shared = Shared::new();
        let (ep, _notified) = start(Arc::clone(&shared));
        for body in [
            r#"{"text":"as the model"}"#,
            r#"{"text":"as the person","author":"human"}"#,
        ] {
            let r = request(&ep, "POST", "/v1/messages", Some(body)).unwrap();
            assert_eq!(r.status, 201, "{}", r.text());
        }
        let changes = json_of(&request(&ep, "GET", "/v1/changes", None).unwrap());
        let authors: Vec<_> = changes["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["author"].clone())
            .collect();
        // `canvas_wait_message` wakes only on `human`, so none of these can wake it.
        assert_eq!(authors, ["assistant", "assistant"]);
    }

    #[test]
    fn the_past_is_forgotten_when_the_person_asks_or_changes_masking() {
        let shared = Shared::new();
        shared.forget_past(); // nothing observed
        let observer = Observer::start(
            SyntheticSource::new(64, 48, Delivery::Polled),
            crate::observe::Target::Screen,
            false,
        );
        shared.set_observer(Some(Arc::clone(&observer)));
        let next = || {
            observer.pump().unwrap();
            observer.newest().unwrap().frame.0
        };
        let held = |frame| observer.image(Some(frame), None).is_ok();

        let (first, second) = (next(), next());
        shared.set_masking(true); // as it was
        assert!(held(first) && held(second));
        shared.set_masking(false);
        assert!(!held(first) && held(second));

        let third = next();
        assert!(held(second));
        shared.set_masking(true);
        assert!(!held(second) && held(third));

        let fourth = next();
        shared.forget_past();
        assert!(!held(third) && held(fourth));
    }

    #[test]
    fn a_question_pins_the_frame_and_the_frame_can_be_fetched() {
        let shared = Shared::new();
        let observer = Observer::start(
            SyntheticSource::new(64, 48, Delivery::ChangeDriven),
            crate::observe::Target::Screen,
            false,
        );
        observer.pump().unwrap();
        shared.set_observer(Some(observer));
        let (ep, _) = start(Arc::clone(&shared));

        shared.human_message("이건 뭐야?").unwrap();
        let changes = json_of(&request(&ep, "GET", "/v1/changes", None).unwrap());
        let frame = &changes["events"][0]["selection"]["observation"]["frame"];
        assert_eq!(frame, 1, "{changes}");

        // OCR cannot read this synthetic frame (it is not BGRA), so it cannot be
        // checked: where images are checked (Windows) it is not given while masking is
        // on; elsewhere the answer says it was not checked.
        let checked = request(&ep, "GET", "/v1/image?frame=1", None).unwrap();
        if cfg!(windows) {
            assert_eq!(checked.status, 503, "{}", checked.text());
            assert!(checked.text().contains("not_masked"), "{}", checked.text());
        } else {
            assert_eq!(checked.header("x-masking"), Some("unsupported"));
        }
        shared.set_masking(false);
        let r = request(&ep, "GET", "/v1/image?frame=1", None).unwrap();
        assert_eq!(r.status, 200, "{}", r.text());
        assert_eq!(&r.body[..4], b"\x89PNG");
        assert_eq!(r.header("x-frame-id"), Some("1"));
        assert_eq!(r.header("x-overlay-in-frame"), Some("false"));
        assert_eq!(r.header("x-masking"), Some("off"));
        assert_eq!(r.header("x-unverified-past"), Some("false"));
        // The person's setting is reported; nothing here can change it.
        assert_eq!(shared.state_json()["unverified_past"], json!(false));
        shared.set_unverified_past(true);
        assert_eq!(shared.state_json()["unverified_past"], json!(true));
        let film = request(&ep, "GET", "/v1/filmstrip", None).unwrap();
        assert_eq!(film.status, 200, "{}", film.text());
        assert_eq!(&film.body[..4], b"\x89PNG");
        let frames: Value = serde_json::from_str(film.header("x-filmstrip").unwrap()).unwrap();
        assert_eq!(frames["frames"], json!([{"frame": 1, "at_ms": 0}]));
        for (query, status) in [("frames=1", 400), ("frames=13", 400), ("since=77", 404)] {
            let r = request(&ep, "GET", &format!("/v1/filmstrip?{query}"), None).unwrap();
            assert_eq!(r.status, status, "{query}: {}", r.text());
        }

        let measured =
            json_of(&request(&ep, "GET", "/v1/measure?region=2,3,8,4&tolerance=0", None).unwrap());
        assert_eq!(measured["provenance"], "measured");
        assert_eq!(
            measured["region"],
            json!({"x": 2, "y": 3, "width": 8, "height": 4})
        );
        let counted: u64 = measured["colors"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["pixels"].as_u64().unwrap())
            .sum();
        assert!(counted <= 32 && measured["distinct_colors"].as_u64().unwrap() > 0);
        // This synthetic source is designated as a screen, so mandatory screen
        // redaction can paint over it even when optional masking is disabled.
        // Desktop windows vary between test runs; the result must report whether
        // painting occurred, but cannot assume the screen inventory is empty.
        assert!(measured["painted_in_region"].is_boolean());
        assert_eq!(measured["inset"], 0);
        assert!(measured["reaches_edge"].is_boolean());
        let inner =
            json_of(&request(&ep, "GET", "/v1/measure?region=0,0,8,8&inset=2", None).unwrap());
        assert_eq!(inner["inset"], 2);
        assert_eq!(measured["masking"], "off");
        for (query, status) in [
            ("", 400),
            ("region=0,0,0,4", 400),
            ("region=0,0,8,8&tolerance=256", 400),
            ("region=0,0,8,8&inset=4", 400),
            ("region=0,0,8,8&inset=-1", 400),
            ("region=0,0,8,8&frame=77", 404),
        ] {
            let r = request(&ep, "GET", &format!("/v1/measure?{query}"), None).unwrap();
            assert_eq!(r.status, status, "{query}: {}", r.text());
        }

        let part = request(&ep, "GET", "/v1/image?region=0,0,8,8", None).unwrap();
        assert_eq!(part.status, 200);
        assert!(part.body.len() < r.body.len());

        // The size in a PNG's header.
        let size = |png: &[u8]| {
            let side = |at: usize| u32::from_be_bytes(png[at..at + 4].try_into().unwrap());
            (side(16), side(20))
        };
        assert_eq!(size(&r.body), (64, 48));
        assert_eq!(r.header("x-scale"), None);
        for (query, shown, area) in [
            ("scale=50", (32, 24), "0,0,64,48"),
            ("scale=25&region=2,3,10,6", (3, 2), "2,3,10,6"),
            // Never smaller than one pixel.
            ("scale=10&region=1,1,2,2", (1, 1), "1,1,2,2"),
        ] {
            let small = request(&ep, "GET", &format!("/v1/image?{query}"), None).unwrap();
            assert_eq!(small.status, 200, "{query}: {}", small.text());
            assert_eq!(size(&small.body), shown, "{query}");
            assert_eq!(small.header("x-window-region"), Some(area), "{query}");
            assert!(small.header("x-scale").is_some(), "{query}");
        }
        let full = request(&ep, "GET", "/v1/image?scale=100", None).unwrap();
        assert_eq!((size(&full.body), full.header("x-scale")), ((64, 48), None));
        for query in ["scale=9", "scale=101", "scale=0", "scale=0.5", "scale="] {
            let refused = request(&ep, "GET", &format!("/v1/image?{query}"), None).unwrap();
            assert_eq!(refused.status, 400, "{query}: {}", refused.text());
        }

        assert_eq!(
            request(&ep, "GET", "/v1/image?frame=77", None)
                .unwrap()
                .status,
            404
        );
        assert_eq!(
            request(&ep, "GET", "/v1/image?region=1,2", None)
                .unwrap()
                .status,
            400
        );
        let now = json_of(&request(&ep, "GET", "/v1/diff", None).unwrap());
        assert_eq!(
            (now["since"].as_u64(), now["changed"].as_bool()),
            (Some(1), Some(false))
        );
        assert_eq!(now["capture"], "alive");
        assert!(now["quiet_ms"].is_null() && now["area"].is_null(), "{now}");
        for (query, status) in [
            ("since=77", 404),
            ("since=x", 400),
            ("region=0,0,99,8", 400),
        ] {
            let r = request(&ep, "GET", &format!("/v1/diff?{query}"), None).unwrap();
            assert_eq!(r.status, status, "{query}: {}", r.text());
        }
        let moved = json_of(&request(&ep, "GET", "/v1/motion", None).unwrap());
        assert_eq!(moved["motions"], json!([]), "one frame, nothing moved");
        assert_eq!(
            (moved["frame"].as_u64(), moved["gap_ms"].as_u64()),
            (Some(1), Some(200))
        );
        assert!(
            moved["quiet_ms"].is_null() && moved["since"].is_null(),
            "{moved}"
        );
        for (query, status) in [
            ("", 400),
            ("action=1", 404),
            ("action=x", 400),
            ("action=1&quiet=99", 400),
            ("action=1&quiet=10001", 400),
            ("action=1&region=1,2", 400),
        ] {
            let r = request(&ep, "GET", &format!("/v1/response?{query}"), None).unwrap();
            assert_eq!(r.status, status, "{query}: {}", r.text());
        }
        for (query, status) in [("since=77", 404), ("gap=0", 400), ("gap=x", 400)] {
            let r = request(&ep, "GET", &format!("/v1/motion?{query}"), None).unwrap();
            assert_eq!(r.status, status, "{query}: {}", r.text());
        }
        let state = json_of(&request(&ep, "GET", "/v1/state", None).unwrap());
        assert_eq!(state["observation"]["capture"], "alive");
        assert_eq!(state["observation"]["newest_frame"], 1);
    }

    #[test]
    fn a_second_look_is_busy_and_a_late_answer_never_reaches_a_newer_look() {
        let shared = Shared::new();
        shared.set_look_policy(LookPolicy::Ask);
        let region = Rect {
            x: 0,
            y: 0,
            width: 10,
            height: 10,
        };
        let waiting_id = |shared: &Shared| loop {
            if let Some(id) = shared.state_json()["look_request"]["id"].as_u64() {
                break id;
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        let ask = |shared: &Arc<Shared>| {
            let shared = Arc::clone(shared);
            std::thread::spawn(move || shared.request_look(region, false))
        };

        let first = ask(&shared);
        let first_id = waiting_id(&shared);
        // A concurrent request neither replaces nor clears the waiting one.
        let second = shared.request_look(region, false).unwrap_err();
        assert!(second.starts_with("busy:"), "{second}");
        assert_eq!(shared.state_json()["look_request"]["id"], first_id);
        shared.answer_look(first_id, true);
        assert_eq!(first.join().unwrap(), Ok(()));
        assert!(shared.state_json()["look_request"].is_null());

        // A new request gets a new id, so a late click on the old prompt is ignored.
        let third = ask(&shared);
        let third_id = waiting_id(&shared);
        assert_ne!(third_id, first_id);
        shared.answer_look(first_id, true);
        assert_eq!(shared.state_json()["look_request"]["id"], third_id);
        shared.answer_look(third_id, false);
        assert_eq!(
            third.join().unwrap(),
            Err("the person declined to show this region".into())
        );
        assert!(shared.state_json()["look_request"].is_null());
    }

    #[test]
    fn requests_without_the_token_are_refused_and_change_nothing() {
        let shared = Shared::new();
        let (ep, notified) = start(Arc::clone(&shared));
        let wrong = Endpoint {
            port: ep.port,
            token: "nope".into(),
        };
        let e = request(&wrong, "POST", "/v1/pointer", Some(r#"{"x":1,"y":1}"#)).unwrap_err();
        // The refusal is unsigned, so the client reports it as unverified.
        assert_eq!(e.kind, canvas_client::IpcErrorKind::Unverified, "{e}");
        assert_eq!(shared.workspace().revision(), Revision(0));
        assert_eq!(*notified.lock().unwrap(), 0);
    }

    #[test]
    fn bad_requests_get_typed_errors() {
        let shared = Shared::new();
        let status = |m: &str, t: &str, b: &[u8]| route(&shared, m, t, b).status;
        assert_eq!(status("POST", "/v1/pointer", b"{\"x\":1}"), 400);
        assert_eq!(status("POST", "/v1/messages", b"{\"text\":\"  \"}"), 400);
        assert_eq!(status("POST", "/v1/messages", b"not json"), 400);
        assert_eq!(status("GET", "/v1/changes?since=9", b""), 400);
        assert_eq!(status("GET", "/v1/nothing", b""), 404);
        // No window is designated, so there are no values to read.
        for path in ["/v1/elements", "/v1/text"] {
            let status = status("POST", path, b"{}");
            assert!(
                (400..600).contains(&status) && status != 404,
                "{path} {status}"
            );
        }
    }

    #[test]
    fn tokens_are_random_and_long() {
        let (a, b) = (new_token().unwrap(), new_token().unwrap());
        assert_eq!(a.len(), 64);
        assert_ne!(a, b);
    }
}
