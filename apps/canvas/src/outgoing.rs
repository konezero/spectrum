//! What goes to the provider about the screen, for text and voice alike. See
//! docs/phase2-canvas-design.md, "Observation and privacy".
//!
//! By default a question carries values, not pixels:
//! - where the person pointed;
//! - the size of the observed frame;
//! - which frame the question is pinned to.
//!
//! The model sees pixels only by asking with the `look` tool, which crops a region of
//! the pinned frame. The person allows each such request, or chose to always or never
//! allow it.
//!
//! Text is masked locally (see `mask`) when masking is on. Everything sent is recorded
//! in the outbox, in memory only, for the person's review.

use std::collections::VecDeque;

use canvas_core::{Author, Position, Selection, Space};
use serde_json::{Value, json};
use spectrum_contracts::Rect;

use std::sync::Arc;

use crate::access;
use crate::api::{Refusal, Shared, Viewer};
use crate::mask::Mask;
use crate::observe::{Observer, Target};
use crate::ocr;
use crate::past;
use crate::redact;
use crate::targets;

/// The size an image is sent at: within 2048x2048, shortest side at most 768.
const FIT_BOX: f64 = 2048.0;
const FIT_SHORT: f64 = 768.0;
/// The smallest region `look` accepts, in screen pixels per side.
const MIN_LOOK: u32 = 16;
/// Outbox bounds: entries kept, and of those, how many keep their image.
const OUTBOX_ENTRIES: usize = 50;
const OUTBOX_IMAGES: usize = 10;

/// Whether the model may see pixels when it asks (`--look`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LookPolicy {
    /// The person allows or refuses each request in the canvas window (the default).
    Ask,
    Always,
    Never,
}

impl LookPolicy {
    pub fn parse(s: &str) -> Result<Self, String> {
        match s {
            "ask" => Ok(Self::Ask),
            "always" => Ok(Self::Always),
            "never" => Ok(Self::Never),
            other => Err(format!(
                "unknown --look value: {other} (use ask, always or never)"
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::Always => "always",
            Self::Never => "never",
        }
    }
}

/// One thing sent to the provider, as sent (masked), with what was masked.
pub struct OutboxEntry {
    pub id: u64,
    pub at_ms: u64,
    pub channel: &'static str,
    pub masking: bool,
    pub text: String,
    /// The image as sent (a PNG data URL); dropped from older entries to bound memory.
    pub image: Option<String>,
    pub masks: Vec<Mask>,
    pub note: Option<String>,
}

#[derive(Default)]
pub struct Outbox {
    entries: VecDeque<OutboxEntry>,
    next: u64,
}

impl Outbox {
    pub fn push(&mut self, mut entry: OutboxEntry) {
        self.next += 1;
        entry.id = self.next;
        self.entries.push_back(entry);
        while self.entries.len() > OUTBOX_ENTRIES {
            self.entries.pop_front();
        }
        let mut images = 0;
        for e in self.entries.iter_mut().rev() {
            if e.image.is_some() {
                images += 1;
                if images > OUTBOX_IMAGES {
                    e.image = None;
                    e.note = Some("image dropped from the review to bound memory".into());
                }
            }
        }
    }

    /// The entries for the person's review in the canvas window. `reveal` includes the
    /// masked originals; that is for the canvas window only, never the local API.
    pub fn json(&self, reveal: bool) -> Value {
        Value::Array(
            self.entries
                .iter()
                .map(|e| {
                    json!({
                        "id": e.id,
                        "at_ms": e.at_ms,
                        "channel": e.channel,
                        "masking": e.masking,
                        "text": e.text,
                        "image": e.image,
                        "note": e.note,
                        "masks": e.masks.iter().map(|m| json!({
                            "rule": m.rule,
                            "original": reveal.then_some(&m.original),
                        })).collect::<Vec<_>>(),
                    })
                })
                .collect(),
        )
    }
}

/// A `look` request waiting for the person.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LookRequest {
    pub id: u64,
    pub region: Rect,
    /// A look at the whole screen rather than the observed window.
    pub screen: bool,
    pub answer: Option<bool>,
}

/// What is observed, as the model is told about it: the pinned frame's size and where
/// its top-left pixel is on the screen now.
struct View {
    observer: Arc<Observer>,
    /// The frame the question is pinned to.
    frame: u64,
    size: (u32, u32),
    /// Screen position of the frame's (0, 0): the window's place now, or the origin.
    origin: Option<(i32, i32)>,
}

/// The view of the observed surface for this question, `None` when nothing is
/// observed, or an error to tell the model (frame expired).
fn view(shared: &Shared, selection: &Selection) -> Option<Result<View, String>> {
    let observer = shared.observer()?;
    let frame = selection.observation?.frame.0;
    let size = match observer.frame_size(frame) {
        Ok(size) => size,
        Err(e) => return Some(Err(format!("the frame of this moment has expired: {e}"))),
    };
    let origin = match &observer.target {
        Target::Screen => Some((0, 0)),
        Target::Window { id, .. } => targets::bounds(*id).map(|b| (b.x, b.y)),
    };
    Some(Ok(View {
        observer,
        frame,
        size,
        origin,
    }))
}

/// The note sent with a question: what is observed, its size, and where the person
/// pointed (the whole trail for speech) in its pixels; that pixels come only through
/// `look`. Or why there is nothing to look at. With it, what the person's review should
/// say about the note, if anything.
pub fn context(shared: &Shared, selection: &Selection) -> (String, Option<&'static str>) {
    let v = match view(shared, selection) {
        None => {
            let note = "[Nothing is observed: the person has not designated a window.]";
            return (note.into(), None);
        }
        Some(Err(e)) => return (format!("[{e}]"), None),
        Some(Ok(v)) => v,
    };
    let mut review = None;
    let (w, h) = v.size;
    let mut note = match &v.observer.target {
        Target::Screen => format!("[The screen, {w}x{h} pixels."),
        Target::Window { title, process, .. } => {
            format!("[The window \"{title}\" ({process}), {w}x{h} pixels.")
        }
    };
    let Some((ox, oy)) = v.origin else {
        note.push_str(" The window has closed.]");
        return (note, None);
    };
    let mut inside = Vec::new();
    let mut outside = 0;
    let mut last_inside = None;
    for (_, p) in selection
        .positions
        .iter()
        .filter(|(_, p)| p.space == Space::Screen)
    {
        let (x, y) = (p.x - f64::from(ox), p.y - f64::from(oy));
        if (0.0..f64::from(w)).contains(&x) && (0.0..f64::from(h)).contains(&y) {
            inside.push(format!("({x:.0}, {y:.0})"));
            last_inside = Some((p.x, p.y));
        } else {
            outside += 1;
        }
    }
    match (inside.as_slice(), outside) {
        ([], 0) => note.push_str(" Pointer position unknown."),
        ([], _) => note.push_str(" The pointer was outside it."),
        ([one], 0) => note.push_str(&format!(" Pointer at {one}.")),
        (many, 0) => note.push_str(&format!(
            " Pointer moved through {} while speaking.",
            many.join(", ")
        )),
        (some, _) => note.push_str(&format!(
            " Pointer moved through {} and outside it while speaking.",
            some.join(", ")
        )),
    }
    note.push_str(" Positions are in its pixels.");
    // What the window itself says is there, where the pointer last was inside it.
    if let (Target::Window { id, .. }, Some((x, y))) = (&v.observer.target, last_inside) {
        match access::under_pointer(*id, x as i32, y as i32) {
            Ok(under) => {
                note.push(' ');
                note.push_str(&under.describe((ox, oy), shared.masking()));
            }
            // Why nothing was read goes to the app's log only.
            Err(e) => eprintln!("canvas: accessibility: {e}"),
        }
    }
    // The text near the pointer, read locally from the pinned frame.
    if let Some((x, y)) = last_inside {
        let at = (x - f64::from(ox), y - f64::from(oy));
        let region = around(at, v.size, OCR_AREA);
        let window = match &v.observer.target {
            Target::Window { id, .. } => Some((*id, v.origin)),
            Target::Screen => None,
        };
        // The whole frame is read, so that no secret is cut at the area's edge.
        let masking = shared.masking();
        let read = v
            .observer
            .image(Some(v.frame), None)
            .map_err(|e| e.to_string())
            .and_then(|mut image| {
                let past = past::check(&v.observer, masking, shared.unverified_past(), &[v.frame])
                    .map_err(|e| {
                        if e == past::Refused::Unverified {
                            note.push(' ');
                            note.push_str(PAST_TEXT);
                        }
                        format!("older frame: {e:?}")
                    })?;
                shared.note_past(&[v.frame], &past);
                note.push_str(&past.describe_changed());
                ocr::paint(&mut image, &past.paint);
                let lines = if matches!(v.observer.target, Target::Screen) {
                    redact::read_screen_text(&mut image, masking)
                } else {
                    redact::read_text(&mut image, masking, window)
                }?;
                Ok((lines, past.unverified))
            });
        match read {
            Ok((mut lines, unverified)) => {
                lines.retain(|line| ocr::touches(line, region));
                let text = ocr::describe_near(&lines, (0, 0), at, OCR_LINES);
                let (part, said) = read_part(text, unverified);
                note.push_str(&part);
                review = said;
            }
            Err(e) => {
                if matches!(v.observer.target, Target::Screen) {
                    note.push_str(" Screen text could not be read or privacy-checked.");
                }
                eprintln!("canvas: ocr: {e}");
            }
        }
    }
    if let Some(board) = shared.board_note() {
        note.push_str(&format!(
            " On Canvas, {board}. `look` at scope window shows that picture."
        ));
    }
    note.push_str(" No image is attached; call `look` to see a region.");
    if matches!(v.observer.target, Target::Window { .. }) {
        note.push_str(" The rest of the screen is seen only with `look` at scope screen, which the person must allow.");
    }
    note.push(']');
    (note, review)
}

/// What the model is told when the pinned frame's text or image is held back.
const PAST_TEXT: &str = "An older frame may contain a password or secret input that is no \
longer visible, so it is not read without the person's unverified-past opt-in.";

/// How what comes from an older frame that could not be verified, given because the
/// person allows it (see `past`), is marked: to the model, and in the person's review.
const UNVERIFIED_TEXT: &str = "The next text was read from an older screen that could not \
be verified; the person allows it.";
const UNVERIFIED_IMAGE: &str = " From an older screen that could not be verified; the \
person allows it.";
const UNVERIFIED_REVIEW: &str = "an older frame that could not be verified: you allow it";

/// The note's part with the text read near the pointer, marked when it comes from an
/// unverified frame, and what the review says of it. Nothing without text.
fn read_part(text: Option<String>, unverified: bool) -> (String, Option<&'static str>) {
    match text {
        None => (String::new(), None),
        Some(text) if unverified => (
            format!(" {UNVERIFIED_TEXT} {text}"),
            Some(UNVERIFIED_REVIEW),
        ),
        Some(text) => (format!(" {text}"), None),
    }
}

/// The area read by OCR around the pointer, and the lines kept from it.
const OCR_AREA: (u32, u32) = (800, 300);
const OCR_LINES: usize = 12;

/// A region of `size` centred on `at` (clamped to `bounds`).
fn around(at: (f64, f64), bounds: (u32, u32), size: (u32, u32)) -> Rect {
    let (w, h) = (size.0.min(bounds.0), size.1.min(bounds.1));
    let x = (at.0 - f64::from(w) / 2.0).clamp(0.0, f64::from(bounds.0 - w)) as u32;
    let y = (at.1 - f64::from(h) / 2.0).clamp(0.0, f64::from(bounds.1 - h)) as u32;
    Rect {
        x,
        y,
        width: w,
        height: h,
    }
}

/// The tools, as the Responses API takes them (`strict`), or as the Realtime API does.
/// `look` and `point` only when something is observed; `click`, `type`, `key` and
/// `scroll` only while the person lets the model act (`acting`).
pub fn tools(observing: bool, acting: bool, strict: bool) -> Value {
    let mut tools = Vec::new();
    if acting {
        tools.extend(input_tools());
    }
    if observing {
        tools.push(json!({
            "type": "function",
            "name": "look",
            "description": "See a region as it was when the person asked. Scope window: the observed window, in its pixels. Scope screen: the whole screen now, in screen pixels; the person must allow it each time. Costs the person's privacy: ask only for what you need, usually around the pointer.",
            "parameters": {
                "type": "object",
                "properties": {
                    "scope": {"type": "string", "enum": ["window", "screen"]},
                    "x": {"type": "number", "description": "left edge, pixels"},
                    "y": {"type": "number", "description": "top edge, pixels"},
                    "width": {"type": "number", "description": "pixels"},
                    "height": {"type": "number", "description": "pixels"}
                },
                "required": ["scope", "x", "y", "width", "height"],
                "additionalProperties": false
            }
        }));
        tools.push(json!({
            "type": "function",
            "name": "point",
            "description": "Move your pointer, drawn over the person's screen, to a place in the observed window (in its pixels).",
            "parameters": {
                "type": "object",
                "properties": {
                    "x": {"type": "number", "description": "pixels from the left"},
                    "y": {"type": "number", "description": "pixels from the top"}
                },
                "required": ["x", "y"],
                "additionalProperties": false
            }
        }));
    }
    tools.push(json!({
        "type": "function",
        "name": "hide_pointer",
        "description": "Hide your pointer.",
        "parameters": {"type": "object", "properties": {}, "additionalProperties": false}
    }));
    if strict {
        for t in &mut tools {
            t["strict"] = json!(true);
        }
    }
    Value::Array(tools)
}

/// The model's input tools, offered only while the person lets it act. Positions are in
/// the observed window's pixels.
fn input_tools() -> Vec<Value> {
    let keys = [
        "enter",
        "tab",
        "escape",
        "backspace",
        "delete",
        "up",
        "down",
        "left",
        "right",
        "home",
        "end",
        "pageup",
        "pagedown",
    ];
    vec![
        json!({
            "type": "function",
            "name": "click",
            "description": "Click in the observed window, at its pixels. The person let you act for a short while and can take control back at any time; then this fails.",
            "parameters": {
                "type": "object",
                "properties": {
                    "x": {"type": "number"},
                    "y": {"type": "number"},
                    "button": {"type": "string", "enum": ["left", "right", "middle"]},
                    "count": {"type": "integer", "enum": [1, 2]}
                },
                "required": ["x", "y", "button", "count"],
                "additionalProperties": false
            }
        }),
        json!({
            "type": "function",
            "name": "type",
            "description": "Type text into the observed window, which must be in front (click it first).",
            "parameters": {
                "type": "object",
                "properties": {"text": {"type": "string"}},
                "required": ["text"],
                "additionalProperties": false
            }
        }),
        json!({
            "type": "function",
            "name": "key",
            "description": "Press a named key in the observed window, which must be in front.",
            "parameters": {
                "type": "object",
                "properties": {"key": {"type": "string", "enum": keys}},
                "required": ["key"],
                "additionalProperties": false
            }
        }),
        json!({
            "type": "function",
            "name": "scroll",
            "description": "Scroll at a point of the observed window: dy notches down (negative: up), dx right.",
            "parameters": {
                "type": "object",
                "properties": {
                    "x": {"type": "number"},
                    "y": {"type": "number"},
                    "dx": {"type": "integer"},
                    "dy": {"type": "integer"}
                },
                "required": ["x", "y", "dx", "dy"],
                "additionalProperties": false
            }
        }),
    ]
}

/// What a tool call gives back: the text for the model and, for `look`, an image to send
/// after it (a PNG data URL) with its description.
pub struct ToolResult {
    pub output: String,
    pub image: Option<(String, String)>,
}

impl ToolResult {
    fn text(output: impl Into<String>) -> Self {
        Self {
            output: output.into(),
            image: None,
        }
    }
}

/// Runs one tool call (`arguments` as the JSON text the model sent) for the question
/// pinned to `selection`.
pub fn run_tool(
    shared: &Shared,
    channel: &'static str,
    name: &str,
    arguments: &str,
    selection: &Selection,
) -> ToolResult {
    let args: Value = serde_json::from_str(arguments).unwrap_or(Value::Null);
    let now = shared.now();
    if matches!(name, "click" | "type" | "key" | "scroll") {
        // The receipt says whether the action was sent, never whether the UI changed;
        // the model looks to find out. Typed text is not echoed back.
        return ToolResult::text(match shared.act(name, &args, "model") {
            Ok(receipt) => match receipt["delivery"].as_str() {
                Some("sent") => format!(
                    "sent (action {}); this does not show its effect: look to see it",
                    receipt["action"]
                ),
                Some("partial") => format!(
                    "error: only partly sent (action {}): {}; look to see what arrived",
                    receipt["action"],
                    receipt["error"]["detail"].as_str().unwrap_or("stopped")
                ),
                _ => format!(
                    "error: {}",
                    receipt["error"]["detail"].as_str().unwrap_or("refused")
                ),
            },
            Err(e) => format!("error: {e}"),
        });
    }
    match (name, view(shared, selection)) {
        ("hide_pointer", _) => done(shared.workspace().hide_pointer(Author::Assistant, now)),
        ("point" | "look", None) => ToolResult::text("error: nothing is observed"),
        ("point" | "look", Some(Err(e))) => ToolResult::text(format!("error: {e}")),
        ("point", Some(Ok(v))) => {
            let (Some(x), Some(y)) = (args["x"].as_f64(), args["y"].as_f64()) else {
                return ToolResult::text("error: x and y must be numbers");
            };
            let live = || {
                let (w, h) = v.size;
                if !(0.0..=f64::from(w)).contains(&x) || !(0.0..=f64::from(h)).contains(&y) {
                    return Err(format!("error: outside the {w}x{h} pixels observed"));
                }
                let Some((ox, oy)) = v.origin else {
                    return Err("error: the window has closed".to_owned());
                };
                Ok(Position {
                    space: Space::Screen,
                    x: f64::from(ox) + x,
                    y: f64::from(oy) + y,
                })
            };
            let refuse = |refusal| match refusal {
                Refusal::Stale(why) => format!("error: {why}"),
                Refusal::Outside(w, h) => format!("error: outside the {w}x{h} pixels observed"),
            };
            match shared.point_at_window(Viewer::Model, (x, y), live, refuse) {
                Ok(r) => done(r),
                Err(why) => ToolResult::text(why),
            }
        }
        ("look", Some(Ok(v))) => look(shared, channel, &args, &v),
        (other, _) => ToolResult::text(format!("error: no such tool: {other}")),
    }
}

fn done<T, E: std::fmt::Display>(r: Result<T, E>) -> ToolResult {
    ToolResult::text(match r {
        Ok(_) => "ok".to_owned(),
        Err(e) => format!("error: {e}"),
    })
}

/// Clamps a requested region to `(w, h)`, keeping at least the minimum size.
fn clamp_region(args: &Value, (w, h): (u32, u32)) -> Option<Rect> {
    let get = |key: &str| args[key].as_f64().filter(|v| v.is_finite());
    let (x, y, rw, rh) = (get("x")?, get("y")?, get("width")?, get("height")?);
    let x0 = x.clamp(0.0, f64::from(w.saturating_sub(MIN_LOOK))) as u32;
    let y0 = y.clamp(0.0, f64::from(h.saturating_sub(MIN_LOOK))) as u32;
    let x1 = (x + rw).clamp(f64::from(x0 + MIN_LOOK), f64::from(w)) as u32;
    let y1 = (y + rh).clamp(f64::from(y0 + MIN_LOOK), f64::from(h)) as u32;
    Some(Rect {
        x: x0,
        y: y0,
        width: x1 - x0,
        height: y1 - y0,
    })
}

fn look(shared: &Shared, channel: &'static str, args: &Value, v: &View) -> ToolResult {
    let observing_screen = v.observer.target == Target::Screen;
    let screen = args["scope"] == "screen" && !observing_screen;
    // While the board shows a picture, a look at the window is a look at that picture,
    // with what is drawn on it.
    let board = if screen || observing_screen {
        None
    } else {
        shared
            .numbered_picture()
            .map(|(p, _, revision)| (p, revision))
    };
    let revision = board.as_ref().map(|(_, revision)| *revision);
    let board = board.map(|(p, _)| p);
    let bounds = if screen {
        match shared.screen_size() {
            Some(size) => size,
            None => return ToolResult::text("error: the screen size is not known"),
        }
    } else {
        board
            .as_ref()
            .map_or(v.size, |p| (p.image.region.width, p.image.region.height))
    };
    let Some(region) = clamp_region(args, bounds) else {
        return ToolResult::text("error: x, y, width and height must be numbers");
    };
    if let Err(e) = shared.request_look(region, screen) {
        return ToolResult::text(format!("error: {e}"));
    }
    // Keep historical-frame checks, image masking, and the review record on the same
    // settings snapshot for this approved look.
    let privacy = LookPrivacy::snapshot(shared);
    let whole = if let Some(p) = &board {
        Ok(p.image.clone())
    } else if screen {
        crate::observe::screen_image(None)
    } else {
        v.observer
            .image(Some(v.frame), None)
            .map_err(|e| e.to_string())
    };
    let mut whole = match whole {
        Ok(i) => i,
        Err(e) => return ToolResult::text(format!("error: {e}")),
    };
    // The pinned frame may be an older one (see `past`); a screen image is of now.
    let past = if screen || board.is_some() {
        past::Past::default()
    } else {
        match past::check(
            &v.observer,
            privacy.masking,
            privacy.allow_unverified_past,
            &[v.frame],
        ) {
            Ok(past) => past,
            Err(past::Refused::ScreenHistory) => {
                return ToolResult::text(
                    "error: an older screen frame cannot be checked against the current window inventory",
                );
            }
            Err(past::Refused::Unverified) => {
                return ToolResult::text(format!("error: {PAST_TEXT}"));
            }
            Err(past::Refused::NotChecked(why)) => {
                return ToolResult::text(format!(
                    "error: the older screen could not be checked: {why}"
                ));
            }
        }
    };
    shared.note_past(&[v.frame], &past);
    ocr::paint(&mut whole, &past.paint);
    // The window's fields are placed on the screen; a screen image starts at its origin.
    let window = match &v.observer.target {
        Target::Window { id, .. } => Some((*id, if screen { Some((0, 0)) } else { v.origin })),
        Target::Screen => None,
    };
    let report = redact::redact(
        &mut whole,
        privacy.masking,
        window,
        screen || observing_screen,
    );
    if !report.mandatory_failures.is_empty() {
        return ToolResult::text(format!(
            "error: the image could not be checked: {}",
            report.mandatory_failures.join("; ")
        ));
    }
    if let Some(result) = refuse_unchecked_look(&report, privacy, cfg!(windows)) {
        return result;
    }
    let painted = report.painted;
    let mut notes = report.notes;
    notes.extend(report.failures);
    if past.unverified {
        notes.push(UNVERIFIED_REVIEW.into());
    }
    let image = match redact::crop(&whole, region) {
        Ok(i) => i,
        Err(e) => return ToolResult::text(format!("error: {e}")),
    };
    let (sw, sh, _) = fit(region.width, region.height);
    let small = if (sw, sh) == (region.width, region.height) {
        image
    } else {
        downscale(&image, sw, sh)
    };
    let png = match spectrum_photon::encode_png(&small) {
        Ok(p) => p,
        Err(e) => return ToolResult::text(format!("error: {e}")),
    };
    let data_url = format!("data:image/png;base64,{}", base64(&png));
    let what = if screen || observing_screen {
        "the screen"
    } else {
        "the window"
    };
    let when = if screen {
        "now"
    } else {
        "when the person asked"
    };
    let painted_note = if painted > 0 {
        " Some areas are painted black: masked secrets, password fields or blocked windows."
    } else {
        ""
    };
    let unverified_note = if past.unverified {
        UNVERIFIED_IMAGE
    } else {
        ""
    };
    let description = format!(
        "[look: {what} {when}, region x={} y={} width={} height={}, shown at {sw}x{sh}.{painted_note}{unverified_note}{}]",
        region.x,
        region.y,
        region.width,
        region.height,
        past.describe_changed()
    );
    shared.record(OutboxEntry {
        id: 0,
        at_ms: 0,
        channel,
        masking: privacy.masking,
        text: description.clone(),
        image: Some(data_url.clone()),
        masks: Vec::new(),
        note: Some(notes.join("; ")),
    });
    if !screen && !observing_screen {
        shared.note_given(Viewer::Model, revision);
    }
    ToolResult {
        output: format!("ok: the image follows ({sw}x{sh})"),
        image: Some((data_url, description)),
    }
}

/// Person-controlled privacy settings captured after a look request is approved.
#[derive(Clone, Copy)]
struct LookPrivacy {
    masking: bool,
    allow_unverified_past: bool,
}

impl LookPrivacy {
    fn snapshot(shared: &Shared) -> Self {
        Self {
            masking: shared.masking(),
            allow_unverified_past: shared.unverified_past(),
        }
    }
}

/// On Windows, a failed optional text scan means secrets in the image may be visible.
/// Keep the image in memory only and refuse to send it while masking is enabled.
fn refuse_unchecked_look(
    report: &redact::Report,
    privacy: LookPrivacy,
    require_verified_masking: bool,
) -> Option<ToolResult> {
    if privacy.masking && require_verified_masking && !report.failures.is_empty() {
        Some(ToolResult::text(format!(
            "error: the image could not be masked, so it is not given: {}",
            report.failures.join("; ")
        )))
    } else {
        None
    }
}

/// The size an image is sent at, and source pixels per image pixel across and down.
pub fn fit(width: u32, height: u32) -> (u32, u32, (f64, f64)) {
    let (w, h) = (f64::from(width), f64::from(height));
    let s = (FIT_BOX / w.max(h)).min(FIT_SHORT / w.min(h)).min(1.0);
    let (sw, sh) = ((w * s).round().max(1.0), (h * s).round().max(1.0));
    (sw as u32, sh as u32, (w / sw, h / sh))
}

pub use spectrum_observe::filmstrip::downscale;

pub fn base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = u32::from(b[0]) << 16 | u32::from(b[1]) << 8 | u32::from(b[2]);
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(TABLE[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::observe::Observer;
    use spectrum_contracts::Delivery;
    use spectrum_horizon::synthetic::SyntheticSource;

    fn observed(width: u32, height: u32) -> std::sync::Arc<Shared> {
        let shared = Shared::new();
        let observer = Observer::start(
            SyntheticSource::new(width, height, Delivery::ChangeDriven),
            crate::observe::Target::Screen,
            false,
        );
        observer.pump().unwrap();
        shared.set_observer(Some(observer));
        shared
    }

    fn pinned(shared: &Shared, x: f64, y: f64) -> Selection {
        let now = shared.now();
        Selection {
            positions: vec![(
                now,
                Position {
                    space: Space::Screen,
                    x,
                    y,
                },
            )],
            observation: shared.observer().and_then(|o| o.newest()),
        }
    }

    #[test]
    fn a_question_carries_values_and_no_pixels() {
        let shared = observed(1600, 1200);
        let (note, review) = context(&shared, &pinned(&shared, 800.0, 600.0));
        assert_eq!(review, None);
        assert!(
            note.starts_with(
                "[The screen, 1600x1200 pixels. Pointer at (800, 600). Positions are in its pixels."
            ),
            "{note}"
        );
        assert!(
            note.ends_with(" No image is attached; call `look` to see a region.]"),
            "{note}"
        );
        // OCR availability and the current desktop inventory vary by host.
        if note.contains("privacy-checked") {
            assert!(note.contains("Screen text could not be read or privacy-checked."));
        }
        assert_eq!(
            context(&Shared::new(), &Selection::default()).0,
            "[Nothing is observed: the person has not designated a window.]"
        );
        assert_eq!(tools(true, false, true)[0]["name"], "look");
        assert_eq!(tools(true, false, true)[0]["strict"], true);
        assert_eq!(tools(false, false, false).as_array().unwrap().len(), 1);
        assert!(tools(true, false, false)[0].get("strict").is_none());
    }

    /// An older window frame is refused without the explicit unverified-past opt-in.
    #[cfg(windows)]
    #[test]
    fn the_model_is_refused_an_older_frame_without_opt_in() {
        let shared = Shared::new();
        let observer = Observer::start(
            SyntheticSource::new(320, 200, Delivery::Polled),
            crate::observe::Target::Window {
                id: 1,
                title: "gone".into(),
                process: "none".into(),
                pid: None,
            },
            false,
        );
        observer.pump().unwrap();
        shared.set_observer(Some(std::sync::Arc::clone(&observer)));
        shared.set_look_policy(LookPolicy::Always);
        let selection = pinned(&shared, 10.0, 10.0);
        let pinned_frame = observer.newest().unwrap().frame;
        while observer.newest().unwrap().frame == pinned_frame {
            observer.pump().unwrap();
        }
        let args = r#"{"scope":"window","x":0,"y":0,"width":100,"height":50}"#;
        let r = run_tool(&shared, "text", "look", args, &selection);
        assert_eq!(r.output, format!("error: {PAST_TEXT}"));
        assert!(r.image.is_none());
        // Changing masking forgets the frame the question was asked about.
        shared.set_masking(false);
        let r = run_tool(&shared, "text", "look", args, &selection);
        assert!(r.output.contains("has expired"), "{}", r.output);
        assert!(r.image.is_none());
        // Password-field checks remain mandatory when optional masking is off.
        let selection = pinned(&shared, 10.0, 10.0);
        let pinned_frame = observer.newest().unwrap().frame;
        while observer.newest().unwrap().frame == pinned_frame {
            observer.pump().unwrap();
        }
        let r = run_tool(&shared, "text", "look", args, &selection);
        assert_eq!(r.output, format!("error: {PAST_TEXT}"));
        assert!(r.image.is_none());
    }

    #[test]
    fn text_from_an_unverified_frame_is_marked_for_the_model_and_the_review() {
        let text = || Some("Text read near the pointer: \"hello\".".to_owned());
        let (part, review) = read_part(text(), true);
        assert_eq!(part, format!(" {UNVERIFIED_TEXT} {}", text().unwrap()));
        assert_eq!(review, Some(UNVERIFIED_REVIEW));
        assert_eq!(
            read_part(text(), false),
            (format!(" {}", text().unwrap()), None)
        );
        // Nothing read, nothing to mark.
        assert_eq!(read_part(None, true), (String::new(), None));
        // What the model is told goes out as written: the masking rules leave it.
        for said in [UNVERIFIED_TEXT, UNVERIFIED_IMAGE, PAST_TEXT] {
            assert_eq!(crate::mask::mask(said).0, said);
        }
    }

    #[test]
    fn look_refuses_an_image_when_required_text_masking_fails() {
        let mut report = redact::Report::default();
        report
            .failures
            .push("text in the image is not masked: OCR failed".into());
        let masking_on = LookPrivacy {
            masking: true,
            allow_unverified_past: false,
        };
        let masking_off = LookPrivacy {
            masking: false,
            allow_unverified_past: false,
        };

        let refused = refuse_unchecked_look(&report, masking_on, true)
            .expect("verified masking is required on Windows");
        assert!(refused.image.is_none());
        assert!(refused.output.contains("the image could not be masked"));
        assert!(refuse_unchecked_look(&report, masking_off, true).is_none());
        assert!(refuse_unchecked_look(&report, masking_on, false).is_none());
    }

    #[test]
    fn look_keeps_its_privacy_snapshot_after_settings_change() {
        let shared = Shared::new();
        let privacy = LookPrivacy::snapshot(&shared);
        shared.set_masking(false);
        shared.set_unverified_past(true);

        assert!(privacy.masking);
        assert!(!privacy.allow_unverified_past);

        let mut report = redact::Report::default();
        report
            .failures
            .push("text in the image is not masked: OCR failed".into());
        assert!(refuse_unchecked_look(&report, privacy, true).is_some());
    }

    #[test]
    fn look_follows_the_policy_and_crops_the_pinned_frame() {
        let shared = observed(1600, 1200);
        #[cfg(windows)]
        // SyntheticSource emits RGBA, while Windows OCR accepts BGRA. This test covers
        // look approval and crop geometry, not Windows text masking.
        shared.set_masking(false);
        let selection = pinned(&shared, 800.0, 600.0);
        let args = r#"{"x":700,"y":550,"width":200,"height":100}"#;

        shared.set_look_policy(LookPolicy::Never);
        let r = run_tool(&shared, "text", "look", args, &selection);
        assert!(
            r.output.starts_with("error: images are turned off"),
            "{}",
            r.output
        );
        assert!(r.image.is_none());

        shared.set_look_policy(LookPolicy::Always);
        let r = run_tool(&shared, "text", "look", args, &selection);
        assert_eq!(r.output, "ok: the image follows (200x100)");
        let (url, description) = r.image.unwrap();
        assert!(url.starts_with("data:image/png;base64,iVBORw0KGgo"));
        assert!(
            description.contains("x=700 y=550 width=200 height=100"),
            "{description}"
        );
        let outbox = shared.outbox_json(false);
        assert_eq!(outbox[0]["image"], json!(url));
        assert_eq!(outbox[0]["channel"], "text");

        // Clamped to the frame, at least the minimum size.
        let r = run_tool(
            &shared,
            "text",
            "look",
            r#"{"x":1595,"y":-5,"width":2,"height":2}"#,
            &selection,
        );
        assert!(r.image.unwrap().1.contains("x=1584 y=0 width=16 height=16"));

        // The person answers in the canvas window.
        shared.set_look_policy(LookPolicy::Ask);
        let asker = {
            let shared = std::sync::Arc::clone(&shared);
            let selection = selection.clone();
            std::thread::spawn(move || run_tool(&shared, "voice", "look", args, &selection).output)
        };
        let id = loop {
            if let Some(id) = shared.state_json()["look_request"]["id"].as_u64() {
                break id;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        };
        assert_eq!(shared.state_json()["look_request"]["region"]["width"], 200);
        shared.answer_look(id, false);
        assert_eq!(
            asker.join().unwrap(),
            "error: the person declined to show this region"
        );
        assert!(shared.state_json()["look_request"].is_null());
    }

    #[test]
    fn point_is_in_screen_pixels_within_the_frame() {
        let shared = observed(64, 48);
        let selection = pinned(&shared, 1.0, 1.0);
        let r = run_tool(&shared, "text", "point", r#"{"x":10,"y":20}"#, &selection);
        assert_eq!(r.output, "ok");
        let p = shared.workspace().pointer(Author::Assistant).unwrap();
        assert_eq!((p.x, p.y), (10.0, 20.0));
        let r = run_tool(&shared, "text", "point", r#"{"x":65,"y":1}"#, &selection);
        assert_eq!(r.output, "error: outside the 64x48 pixels observed");
        let r = run_tool(
            &Shared::new(),
            "text",
            "point",
            r#"{"x":1,"y":1}"#,
            &Selection::default(),
        );
        assert_eq!(r.output, "error: nothing is observed");
    }

    #[test]
    fn a_window_that_closed_is_said_to_have_closed() {
        let shared = Shared::new();
        let target = Target::Window {
            id: u64::MAX,
            title: "Gone".into(),
            process: "gone.exe".into(),
            pid: None,
        };
        let observer = Observer::start(
            SyntheticSource::new(64, 48, Delivery::ChangeDriven),
            target,
            false,
        );
        observer.pump().unwrap();
        shared.set_observer(Some(observer));
        let selection = pinned(&shared, 10.0, 10.0);
        assert_eq!(
            context(&shared, &selection).0,
            "[The window \"Gone\" (gone.exe), 64x48 pixels. The window has closed.]"
        );
        let r = run_tool(&shared, "text", "point", r#"{"x":1,"y":1}"#, &selection);
        assert_eq!(r.output, "error: the window has closed");
    }

    #[test]
    fn a_look_at_the_whole_screen_is_always_asked() {
        let shared = Shared::new();
        let target = Target::Window {
            id: u64::MAX,
            title: "Editor".into(),
            process: "editor".into(),
            pid: None,
        };
        let observer = Observer::start(
            SyntheticSource::new(64, 48, Delivery::ChangeDriven),
            target,
            false,
        );
        observer.pump().unwrap();
        shared.set_observer(Some(observer));
        shared.set_screen_size((1920, 1080));
        // Even when looks at the window are always allowed.
        shared.set_look_policy(LookPolicy::Always);
        let selection = pinned(&shared, 10.0, 10.0);
        let asker = {
            let shared = std::sync::Arc::clone(&shared);
            std::thread::spawn(move || {
                let args = r#"{"scope":"screen","x":0,"y":0,"width":1920,"height":1080}"#;
                run_tool(&shared, "text", "look", args, &selection).output
            })
        };
        let request = loop {
            let r = shared.state_json()["look_request"].clone();
            if !r.is_null() {
                break r;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        };
        assert_eq!(request["screen"], true);
        assert_eq!(request["region"]["width"], 1920);
        shared.answer_look(request["id"].as_u64().unwrap(), false);
        assert_eq!(
            asker.join().unwrap(),
            "error: the person declined to show this region"
        );
    }

    #[test]
    fn the_outbox_is_bounded_and_reveals_only_on_request() {
        let mut outbox = Outbox::default();
        for i in 0..60 {
            outbox.push(OutboxEntry {
                id: 0,
                at_ms: i,
                channel: "text",
                masking: true,
                text: format!("entry {i}"),
                image: Some("data:".into()),
                masks: vec![Mask {
                    rule: "api key",
                    original: "sk-secret".into(),
                }],
                note: None,
            });
        }
        let all = outbox.json(false);
        let all = all.as_array().unwrap();
        assert_eq!(all.len(), OUTBOX_ENTRIES);
        assert_eq!(
            all.iter().filter(|e| !e["image"].is_null()).count(),
            OUTBOX_IMAGES
        );
        assert_eq!(
            all[0]["masks"][0],
            json!({"rule": "api key", "original": null})
        );
        assert_eq!(outbox.json(true)[0]["masks"][0]["original"], "sk-secret");
    }

    #[test]
    fn fitting_and_encoding() {
        assert_eq!(
            fit(1920, 1080),
            (1365, 768, (1920.0 / 1365.0, 1080.0 / 768.0))
        );
        assert_eq!(fit(640, 480), (640, 480, (1.0, 1.0)));
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
    }
}
