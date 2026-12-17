//! Spectrum Canvas, the Tauri app.
//!
//! Windows: the canvas window (the conversation); the drawing layer over the observed
//! window and its tool window (see `layer`); and a transparent, always-on-top,
//! click-through overlay over the real screen where the LLM pointer is drawn. On
//! Windows the overlay is excluded from screen capture (`WDA_EXCLUDEFROMCAPTURE`,
//! verified by probe P17), so Spectrum never sees it.
//!
//! Harnesses take part through the local API (see `api`) and the `canvas` CLI. The
//! person's pointer is the real cursor, read and recorded; nothing here sends input to
//! the host.
//!
//! What Canvas observes through Spectrum is a window the person designates in the canvas
//! window (see `targets`); until then, nothing. `--observe window:TITLE` or
//! `--observe pid:N` designates one at start, if exactly one window matches.
//! `--observe screen` observes the whole screen (the primary monitor on Windows, the
//! X11 screen on Linux) instead. Otherwise the screen is seen only through `look` at
//! scope screen, which the person allows each time.
//!
//! The conversation is answered by the OpenAI connector when a key is stored
//! (`spectrum-canvas key set openai`, the key on standard input), and through the
//! harness relay in any case. `--provider none` turns the connector off; `--model` and
//! `--openai-base-url` choose the model and the API. `--ask TEXT` sends TEXT as the
//! person's first question, as if typed, once they point into the designated window
//! (for trying it out, and for CI).
//!
//! What the model learns about the screen is values by default, not pixels (see
//! `outgoing`). It sees an image only by asking with `look`, which `--look ask|always|never`
//! governs: by default the person allows or refuses each request in the canvas window.
//! Text is masked before it is sent unless the person turns masking off there.
//!
//! Input goes only to the designated window, under a lease (see `control`):
//! `--input ask|always|never` says whether the person grants a harness's request in the
//! canvas window (the default), every request is granted, or none.
//!
//! Voice (push-to-talk through OpenAI's Realtime API, see `voice` and `realtime`) is off
//! unless `--voice-key SHORTCUT` names the key to hold, for example `ctrl+shift+space`. It
//! needs the stored key, and uses the default microphone and speaker; the microphone is
//! open only while the shortcut is held. `--realtime-model` and `--voice` choose the
//! model and the voice.
//!
//! When Universe Desktop is installed, the canvas window can instead start an
//! independent Desktop chat session and type to it (see `partner` and `desktop`);
//! `--desktop-mcp PATH` names its adapter.
//!
//! `--smoke` reports what the overlay setup achieved as one JSON line and exits, for CI.

// An installed Canvas opens no console window behind itself. Debug builds, which tests
// and CI run, stay console programs.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod api;
mod audio;
mod control;
mod desktop;
mod draw;
mod export;
mod layer;
mod observe;
mod outgoing;
mod partner;
mod past;
mod picture;
mod provider;
mod realtime;
use spectrum_horizon::targets;
use spectrum_observe::{access, filmstrip, mask, ocr, redact};
mod scroll;
mod values;
mod voice;
mod voice_settings;

use std::sync::Arc;
use std::time::Duration;

use canvas_core::{Author, Position, Space};
use tauri::{Emitter, Manager};

use crate::api::{Rendered, Shared};
use crate::observe::{Observer, Target};

/// Resolves `--observe`: `none` (the default: the person designates a window in the
/// canvas window), `screen`, `window:TEXT` (the one window whose title contains TEXT)
/// or `pid:N` (the one window of process N). When several windows match, none is
/// observed.
fn target_for(what: &str) -> Result<Option<Target>, String> {
    match what {
        "none" => Ok(None),
        "screen" => Ok(Some(Target::Screen)),
        _ => {
            let selector = targets::Selector::parse(what)?;
            window_target(selector.pick(&targets::list()?)?).map(Some)
        }
    }
}

/// A window as a target, unless it is blocked.
fn window_target(w: &targets::WindowInfo) -> Result<Target, String> {
    if w.blocked {
        return Err(format!(
            "{} ({}) is on the block list and is never observed",
            w.title, w.process
        ));
    }
    Ok(Target::Window {
        id: w.id,
        title: w.title.clone(),
        process: w.process.clone(),
        pid: w.pid,
    })
}

/// Whether `--ask` can ask now: a frame is in, and when a window is designated, the
/// person's pointer is inside it.
fn ask_ready(shared: &Shared) -> bool {
    let Some(observer) = shared.observer() else {
        return true;
    };
    if observer.newest().is_none() {
        return false;
    }
    let Target::Window { id, .. } = observer.target else {
        return true;
    };
    let (Some(b), Some(p)) = (
        targets::bounds(id),
        shared.workspace().pointer(Author::Human),
    ) else {
        return false;
    };
    let (x, y) = (p.x - f64::from(b.x), p.y - f64::from(b.y));
    (0.0..f64::from(b.width)).contains(&x) && (0.0..f64::from(b.height)).contains(&y)
}

/// Pumps whatever is observed about 30 times a second and keeps the workspace's
/// surface up to date. A capture failure is reported in the state, not fatal; when the
/// person designates another window the next pump follows it.
fn pump_observer(app: tauri::AppHandle, shared: Arc<Shared>) {
    std::thread::spawn(move || {
        loop {
            // A lease ends as soon as the person steps in, not only at the next action.
            shared.watch_input();
            let surface = match shared.observer() {
                Some(observer) => {
                    let surface = observer.pump().ok();
                    // Receipts learn their first frame after an action.
                    if let Some(newest) = observer.newest() {
                        shared.note_input_frame(newest.frame);
                    }
                    // And the window's answer to each, while the history holds it.
                    shared.record_responses();
                    surface
                }
                None => Some(None),
            };
            if let Some(surface) = surface {
                let changed = {
                    let mut ws = shared.workspace();
                    if ws.surface() == surface {
                        false
                    } else {
                        let now = shared.now();
                        ws.set_surface(surface, now).is_ok()
                    }
                };
                if changed {
                    notify(&app, &shared);
                }
            }
            std::thread::sleep(Duration::from_millis(33));
        }
    });
}

/// What the overlay setup achieved, reported by `--smoke`.
struct OverlayReport {
    click_through: Result<(), String>,
    covers_primary_monitor: Result<(u32, u32), String>,
    capture_exclusion: Result<u32, String>,
}

fn json_result<T: std::fmt::Display>(r: &Result<T, String>) -> String {
    match r {
        Ok(v) => format!("{{\"ok\":true,\"value\":\"{v}\"}}"),
        Err(e) => format!(
            "{{\"ok\":false,\"error\":\"{}\"}}",
            e.replace('\\', "\\\\").replace('"', "\\\"")
        ),
    }
}

/// Excludes the window from screen capture. Returns the affinity read back.
#[cfg(windows)]
fn exclude_from_capture(window: &tauri::WebviewWindow) -> Result<u32, String> {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{
        GetWindowDisplayAffinity, SetWindowDisplayAffinity, WDA_EXCLUDEFROMCAPTURE,
    };
    let handle = window.hwnd().map_err(|e| e.to_string())?;
    // Tauri and this crate may use different versions of the `windows` bindings, so
    // the handle is passed on as its raw value.
    let hwnd = HWND(handle.0);
    // SAFETY: a window this process owns, alive for the call, and a valid out-pointer.
    unsafe {
        SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE).map_err(|e| e.to_string())?;
        let mut affinity = 0u32;
        GetWindowDisplayAffinity(hwnd, &mut affinity).map_err(|e| e.to_string())?;
        Ok(affinity)
    }
}

#[cfg(not(windows))]
fn exclude_from_capture(_window: &tauri::WebviewWindow) -> Result<u32, String> {
    // X11 has no such exclusion. Canvas captures the observed window instead of the
    // screen, and reports a screen capture with the overlay up as polluted.
    Err("no capture exclusion on this platform".into())
}

fn set_up_overlay(overlay: &tauri::WebviewWindow) -> OverlayReport {
    let click_through = overlay
        .set_ignore_cursor_events(true)
        .map_err(|e| e.to_string());
    let covers_primary_monitor = (|| {
        let monitor = overlay
            .primary_monitor()
            .map_err(|e| e.to_string())?
            .ok_or("no primary monitor")?;
        overlay
            .set_position(*monitor.position())
            .map_err(|e| e.to_string())?;
        overlay
            .set_size(*monitor.size())
            .map_err(|e| e.to_string())?;
        Ok((monitor.size().width, monitor.size().height))
    })();
    let capture_exclusion = exclude_from_capture(overlay);
    OverlayReport {
        click_through,
        covers_primary_monitor,
        capture_exclusion,
    }
}

/// Tells both windows that the workspace changed; they fetch what they need.
fn notify(app: &tauri::AppHandle, shared: &Shared) {
    let _ = app.emit("workspace-changed", shared.workspace().revision().0);
}

/// Records where the person's real pointer is, relative to the primary monitor, about
/// 30 times a second. Reading the cursor position sends nothing to the host.
fn follow_human_pointer(app: tauri::AppHandle, shared: Arc<Shared>) {
    std::thread::spawn(move || {
        let mut last: Option<(f64, f64)> = None;
        let mut still_since = std::time::Instant::now();
        let mut rested: Option<Position> = None;
        loop {
            std::thread::sleep(Duration::from_millis(33));
            let (Ok(cursor), Ok(Some(monitor))) = (app.cursor_position(), app.primary_monitor())
            else {
                continue;
            };
            let origin = monitor.position();
            let (x, y) = (
                cursor.x - f64::from(origin.x),
                cursor.y - f64::from(origin.y),
            );
            let inside = over_own_window(&app, (cursor.x, cursor.y));
            shared.set_pointer_in_canvas(inside.then_some(rested));
            if last.is_some_and(|(lx, ly)| (lx - x).abs() < 0.5 && (ly - y).abs() < 0.5) {
                if still_since.elapsed() >= Duration::from_millis(400)
                    && !on_own_window(&app, (cursor.x, cursor.y))
                {
                    rested = Some(Position {
                        space: Space::Screen,
                        x,
                        y,
                    });
                }
                continue;
            }
            still_since = std::time::Instant::now();
            last = Some((x, y));
            let now = shared.now();
            let moved = shared.workspace().move_pointer(
                Author::Human,
                Position {
                    space: Space::Screen,
                    x,
                    y,
                },
                now,
            );
            if moved.is_ok() {
                notify(&app, &shared);
            }
        }
    });
}

/// Whether `cursor` (desktop pixels) is over the chat or the tool window while that
/// window has the focus, which it has by the time a message is sent from it.
fn over_own_window(app: &tauri::AppHandle, cursor: (f64, f64)) -> bool {
    ["canvas", layer::TOOLS].iter().any(|label| {
        let Some(w) = app.get_webview_window(label) else {
            return false;
        };
        if !w.is_focused().unwrap_or(false) || !w.is_visible().unwrap_or(false) {
            return false;
        }
        let (Ok(at), Ok(size)) = (w.outer_position(), w.outer_size()) else {
            return false;
        };
        let (x, y) = (cursor.0 - f64::from(at.x), cursor.1 - f64::from(at.y));
        (0.0..f64::from(size.width)).contains(&x) && (0.0..f64::from(size.height)).contains(&y)
    })
}

/// Whether what is under `cursor` (desktop pixels) is one of Canvas's windows, focused
/// or not: a person on their way to the message box may rest there before clicking it,
/// and that is not pointing at anything.
#[cfg(windows)]
fn on_own_window(_app: &tauri::AppHandle, cursor: (f64, f64)) -> bool {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::UI::WindowsAndMessaging::{
        GA_ROOT, GetAncestor, GetWindowThreadProcessId, WindowFromPoint,
    };
    let at = POINT {
        x: cursor.0.round() as i32,
        y: cursor.1.round() as i32,
    };
    let mut pid = 0u32;
    // SAFETY: plain queries; no window or a stale handle leaves `pid` at 0. The webview
    // inside a window belongs to another process, so the top-level window is asked.
    unsafe {
        let root = GetAncestor(WindowFromPoint(at), GA_ROOT);
        GetWindowThreadProcessId(root, Some(&mut pid));
    }
    pid == std::process::id()
}

/// Which window is on top is not asked here: anywhere within a visible one counts.
#[cfg(not(windows))]
fn on_own_window(app: &tauri::AppHandle, cursor: (f64, f64)) -> bool {
    ["canvas", layer::TOOLS].iter().any(|label| {
        let Some(w) = app.get_webview_window(label) else {
            return false;
        };
        let (Ok(true), Ok(at), Ok(size)) = (w.is_visible(), w.outer_position(), w.outer_size())
        else {
            return false;
        };
        let (x, y) = (cursor.0 - f64::from(at.x), cursor.1 - f64::from(at.y));
        (0.0..f64::from(size.width)).contains(&x) && (0.0..f64::from(size.height)).contains(&y)
    })
}

/// The person's masking toggle. Only the canvas window can change it.
#[tauri::command]
fn set_masking(on: bool, shared: tauri::State<'_, Arc<Shared>>) {
    shared.set_masking(on);
    shared.set_picture(None);
}

/// The person's setting for older frames that cannot be verified (see `past`). Only the
/// canvas window can change it.
#[tauri::command]
fn set_unverified_past(on: bool, shared: tauri::State<'_, Arc<Shared>>) {
    shared.set_unverified_past(on);
}

/// The person drops the frames held from before now. Only the canvas window can do this.
#[tauri::command]
fn forget_past(shared: tauri::State<'_, Arc<Shared>>) {
    shared.forget_past();
    shared.set_picture(None);
}

/// What was sent to the provider, with the masked originals for the person's eyes:
/// served to the canvas window only, never through the local API.
#[tauri::command]
fn get_outbox(shared: tauri::State<'_, Arc<Shared>>) -> serde_json::Value {
    shared.outbox_json(true)
}

/// The person's answer to a request for an input lease.
#[tauri::command]
fn answer_input_lease(
    id: u64,
    allow: bool,
    shared: tauri::State<'_, Arc<Shared>>,
) -> Result<(), String> {
    shared.answer_lease(id, allow).map_err(|e| e.to_string())
}

/// The person lets the model act on the designated window for a while.
#[tauri::command]
fn let_model_act(seconds: u64, shared: tauri::State<'_, Arc<Shared>>) -> Result<(), String> {
    shared.grant_model_lease(seconds).map_err(|e| e.to_string())
}

/// The person takes back control: ends any input lease.
#[tauri::command]
fn end_input_lease(shared: tauri::State<'_, Arc<Shared>>) {
    shared.end_lease(None);
}

/// The person's answer to the model's request to see a region.
#[tauri::command]
fn answer_look(id: u64, allow: bool, shared: tauri::State<'_, Arc<Shared>>) {
    shared.answer_look(id, allow);
}

/// The windows the person can designate, for the canvas window's picker.
#[tauri::command]
fn list_windows(shared: tauri::State<'_, Arc<Shared>>) -> Result<serde_json::Value, String> {
    let observed = shared.observer().and_then(|o| match &o.target {
        observe::Target::Window { id, .. } => Some(*id),
        observe::Target::Screen => None,
    });
    Ok(targets::list()?
        .into_iter()
        .map(|w| {
            serde_json::json!({
                "id": w.id, "title": w.title, "process": w.process, "pid": w.pid,
                "blocked": w.blocked, "observed": Some(w.id) == observed,
            })
        })
        .collect())
}

/// The person designates a window to observe (or, with no id, stops observing). Only
/// the canvas window can do this; the local API cannot.
#[tauri::command]
fn observe_window(
    id: Option<u64>,
    app: tauri::AppHandle,
    layer: tauri::State<'_, layer::Layer>,
    shared: tauri::State<'_, Arc<Shared>>,
) -> Result<(), String> {
    let observer = match id {
        None => None,
        Some(id) => {
            let w = targets::list()?
                .into_iter()
                .find(|w| w.id == id)
                .ok_or("that window is gone")?;
            Some(Observer::open(window_target(&w)?, false)?)
        }
    };
    shared.set_observer(observer);
    // Choosing a window lays the drawing layer over it.
    let on = id.is_some() && layer.set_on(true, &shared).is_ok();
    if !on {
        let _ = layer.set_on(false, &shared);
    }
    hold_layer_shortcut(&app, on);
    let _ = app.emit("layer-changed", ());
    notify(&app, &shared);
    Ok(())
}

/// The image the person draws on: only the chat window asks for it.
#[tauri::command]
fn capture_base(
    window: tauri::WebviewWindow,
    shared: tauri::State<'_, Arc<Shared>>,
) -> Result<String, String> {
    if window.label() != "canvas" {
        return Err("only the canvas window takes a base image".into());
    }
    shared.base_image()
}

#[tauri::command]
fn set_board(
    picture: Option<(f64, f64, u32, u32)>,
    window: tauri::WebviewWindow,
    shared: tauri::State<'_, Arc<Shared>>,
) {
    if window.label() == "canvas" {
        shared.set_board(picture.map(|(width, height, w, h)| api::Board {
            width,
            height,
            image: (w, h),
            person: None,
        }));
    }
}

/// The person took the picture away: it is not kept.
#[tauri::command]
fn drop_picture(window: tauri::WebviewWindow, shared: tauri::State<'_, Arc<Shared>>) {
    if window.label() == "canvas" {
        shared.set_picture(None);
    }
}

#[tauri::command]
fn board_point(
    x: f64,
    y: f64,
    window: tauri::WebviewWindow,
    shared: tauri::State<'_, Arc<Shared>>,
) {
    if window.label() == "canvas" {
        shared.point_on_board(x, y);
    }
}

/// Lays the drawing layer over the observed window, or takes it away.
#[tauri::command]
fn layer_on(
    on: bool,
    window: tauri::WebviewWindow,
    app: tauri::AppHandle,
    layer: tauri::State<'_, layer::Layer>,
    shared: tauri::State<'_, Arc<Shared>>,
) -> Result<(), String> {
    if !["canvas", layer::SKETCH, layer::TOOLS].contains(&window.label()) {
        return Err("only Canvas's own windows move the layer".into());
    }
    layer.set_on(on, &shared)?;
    hold_layer_shortcut(&app, on);
    let _ = app.emit("layer-changed", ());
    Ok(())
}

#[tauri::command]
fn layer_state(layer: tauri::State<'_, layer::Layer>) -> serde_json::Value {
    layer.json()
}

/// Drawing or using the app, the marks shown or hidden, and the tool and colour drawn with.
#[tauri::command]
fn layer_change(
    drawing: Option<bool>,
    hidden: Option<bool>,
    tool: Option<String>,
    color: Option<String>,
    app: tauri::AppHandle,
    layer: tauri::State<'_, layer::Layer>,
) {
    layer.change(drawing, hidden, tool);
    if let Some(color) = color {
        layer.set_color(color);
    }
    let _ = app.emit("layer-changed", ());
}

/// Brings the chat window to where the person is, and gives it the message to start.
#[tauri::command]
fn bring_chat(text: Option<String>, app: tauri::AppHandle) -> Result<(), String> {
    let say = |e: tauri::Error| e.to_string();
    let chat = app
        .get_webview_window("canvas")
        .ok_or("the chat window is gone")?;
    let cursor = app.cursor_position().map_err(say)?;
    let size = chat.outer_size().map_err(say)?;
    let mut at = (cursor.x as i32 + 24, cursor.y as i32 - 80);
    if let Some(monitor) = app.monitor_from_point(cursor.x, cursor.y).map_err(say)? {
        let (origin, screen) = (monitor.position(), monitor.size());
        at.0 =
            at.0.min(origin.x + screen.width as i32 - size.width as i32)
                .max(origin.x);
        at.1 =
            at.1.min(origin.y + screen.height as i32 - size.height as i32)
                .max(origin.y);
    }
    chat.unminimize().map_err(say)?;
    chat.set_position(tauri::PhysicalPosition::new(at.0, at.1))
        .map_err(say)?;
    chat.set_focus().map_err(say)?;
    app.emit_to("canvas", "chat-asked", text).map_err(say)
}

/// The key that switches between drawing and using the app, while the layer is on.
const LAYER_SHORTCUT: &str = "ctrl+shift+d";

thread_local! {
    /// The shortcuts' manager lives on the main thread, whose event loop serves it.
    static SHORTCUTS: std::cell::OnceCell<Option<global_hotkey::GlobalHotKeyManager>> =
        const { std::cell::OnceCell::new() };
}

fn layer_hotkey() -> Option<global_hotkey::hotkey::HotKey> {
    LAYER_SHORTCUT.parse().ok()
}

fn with_shortcuts<T>(f: impl FnOnce(&global_hotkey::GlobalHotKeyManager) -> T) -> Option<T> {
    SHORTCUTS.with(|cell| {
        cell.get_or_init(|| global_hotkey::GlobalHotKeyManager::new().ok())
            .as_ref()
            .map(f)
    })
}

/// Takes the layer's shortcut only while the layer is on, so that other programs keep it
/// otherwise. A shortcut another program holds is left to it.
fn hold_layer_shortcut(app: &tauri::AppHandle, hold: bool) {
    let _ = app.run_on_main_thread(move || {
        if let Some(key) = layer_hotkey() {
            with_shortcuts(|m| {
                let _ = m.unregister(key);
                if hold && let Err(e) = m.register(key) {
                    eprintln!("canvas: {LAYER_SHORTCUT}: {e}");
                }
            });
        }
    });
}

/// The chat alone is this wide, in logical pixels.
const FOLDED_WIDTH: f64 = 380.0;

/// The window's width before its sketch area was folded away.
#[derive(Default)]
struct Unfolded(std::sync::Mutex<Option<u32>>);

/// Narrows the chat window to the chat, or gives the sketch area back. The right edge,
/// where the chat is, stays where it was.
#[tauri::command]
fn fold_sketch(
    folded: bool,
    window: tauri::WebviewWindow,
    unfolded: tauri::State<'_, Unfolded>,
) -> Result<(), String> {
    if window.label() != "canvas" {
        return Err("only the canvas window folds".into());
    }
    let say = |e: tauri::Error| e.to_string();
    let mut saved = unfolded.0.lock().unwrap_or_else(|e| e.into_inner());
    if folded && window.is_maximized().map_err(say)? {
        window.unmaximize().map_err(say)?;
    }
    let size = window.inner_size().map_err(say)?;
    let width = if folded {
        saved.get_or_insert(size.width);
        (FOLDED_WIDTH * window.scale_factor().map_err(say)?).round() as u32
    } else {
        match saved.take() {
            Some(width) => width,
            None => return Ok(()),
        }
    };
    let at = window.outer_position().map_err(say)?;
    window
        .set_size(tauri::PhysicalSize::new(width, size.height))
        .map_err(say)?;
    let x = at.x + size.width as i32 - width as i32;
    window
        .set_position(tauri::PhysicalPosition::new(x, at.y))
        .map_err(say)
}

#[tauri::command]
fn get_state(shared: tauri::State<'_, Arc<Shared>>) -> serde_json::Value {
    shared.state_json()
}

#[tauri::command]
fn get_changes(
    since: u64,
    shared: tauri::State<'_, Arc<Shared>>,
) -> Result<serde_json::Value, String> {
    shared.changes_json(since).map_err(|e| e.to_string())
}

#[tauri::command]
fn send_message(
    text: String,
    app: tauri::AppHandle,
    shared: tauri::State<'_, Arc<Shared>>,
    partner: tauri::State<'_, Arc<partner::Partner>>,
) -> Result<u64, String> {
    let revision = partner.person_typed(&text)?;
    notify(&app, &shared);
    Ok(revision)
}

/// The authored scene, for the canvas window to draw.
#[tauri::command]
fn get_scene(shared: tauri::State<'_, Arc<Shared>>) -> serde_json::Value {
    draw::scene_json(shared.workspace().scene())
}

/// The person's change to the scene, made against the revision the window read (the
/// same operations as `POST /v1/scene`). A refusal is the API's typed error.
#[tauri::command]
fn edit_scene(
    change: serde_json::Value,
    app: tauri::AppHandle,
    shared: tauri::State<'_, Arc<Shared>>,
) -> Result<serde_json::Value, serde_json::Value> {
    let r = shared.change_scene(Author::Human, &change, false);
    if r.is_ok() {
        notify(&app, &shared);
    }
    r.map_err(|(_, e)| e)
}

/// The person's undo of their own newest scene change.
#[tauri::command]
fn undo_scene(
    base: u64,
    app: tauri::AppHandle,
    shared: tauri::State<'_, Arc<Shared>>,
) -> Result<serde_json::Value, serde_json::Value> {
    let r = shared.change_scene(Author::Human, &serde_json::json!({ "base": base }), true);
    if r.is_ok() {
        notify(&app, &shared);
    }
    r.map_err(|(_, e)| e)
}

/// Saves the scene to the file the person typed. Only the canvas window can do this;
/// the app writes no scene file otherwise.
#[tauri::command]
fn save_scene(
    path: String,
    shared: tauri::State<'_, Arc<Shared>>,
) -> Result<serde_json::Value, String> {
    shared.save_scene(&path)
}

/// Opens the scene file the person typed in place of the current scene.
#[tauri::command]
fn open_scene(
    path: String,
    app: tauri::AppHandle,
    shared: tauri::State<'_, Arc<Shared>>,
) -> Result<serde_json::Value, String> {
    let r = shared.open_scene(&path)?;
    notify(&app, &shared);
    Ok(r)
}

/// The overlay reports where it drew the LLM pointer, for the end-to-end check.
#[tauri::command]
fn overlay_rendered(x: f64, y: f64, revision: u64, shared: tauri::State<'_, Arc<Shared>>) {
    shared.set_rendered(Rendered { x, y, revision });
}

/// Starts the local API and writes the discovery file. Returns what to remove on exit.
fn start_api(
    app: &tauri::AppHandle,
    shared: &Arc<Shared>,
) -> Result<(std::path::PathBuf, canvas_client::Endpoint), String> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    let token = api::new_token()?;
    let path = canvas_client::discovery_path().ok_or("no place for the discovery file")?;
    let endpoint = canvas_client::Endpoint {
        port,
        token: token.clone(),
    };
    canvas_client::write_discovery(&path, &endpoint).map_err(|e| e.to_string())?;
    let (handle, state) = (app.clone(), Arc::clone(shared));
    api::serve(listener, token, Arc::clone(shared), move || {
        notify(&handle, &state)
    });
    Ok((path, endpoint))
}

/// Starts the provider connector if one is chosen and its key is stored. Returns what
/// it is doing, for `--smoke`; the state carries the same for the windows and the API.
fn start_provider(
    app: &tauri::AppHandle,
    shared: &Arc<Shared>,
    provider: &str,
    config: provider::Config,
) -> Result<String, String> {
    match provider {
        "none" => return Ok("none".into()),
        "openai" => {}
        other => {
            return Err(format!(
                "unknown --provider value: {other} (use openai or none)"
            ));
        }
    }
    let status = |status: &str, detail: &str| {
        shared.set_provider_status(serde_json::json!({
            "name": "openai", "model": config.model, "status": status, "detail": detail,
        }));
    };
    if let Err(e) = config.check() {
        status("error", &e);
        return Err(e);
    }
    match provider::load_key() {
        Ok(Some(key)) => {
            let connector = provider::Connector::new(
                Arc::clone(shared),
                Box::new(provider::Http::new()),
                key,
                config,
            );
            let (handle, state) = (app.clone(), Arc::clone(shared));
            provider::run(connector, move || notify(&handle, &state));
            Ok("openai".into())
        }
        Ok(None) => {
            let detail =
                "no key: run `spectrum-canvas key set openai` with the key on standard input";
            status("no_key", detail);
            Err(detail.into())
        }
        Err(e) => {
            status("error", &e);
            Err(e)
        }
    }
}

/// Starts voice on the push-to-talk `shortcut`: the voice thread, and the shortcut's
/// press and release feeding it (returned, for the one handler of all shortcuts). Runs on the main thread, whose event loop serves the
/// shortcut's hidden window on Windows.
fn start_voice(
    app: &tauri::AppHandle,
    shared: &Arc<Shared>,
    shortcut: &str,
    config: &provider::Config,
    voice: voice::Config,
) -> Result<VoiceKey, String> {
    use global_hotkey::hotkey::HotKey;
    let fail = |e: String| {
        shared.set_voice_status(serde_json::json!({
            "name": "openai-realtime", "model": voice.model, "voice": voice.voice,
            "shortcut": shortcut, "status": "error", "detail": e,
        }));
        e
    };
    config.check().map_err(fail)?;
    let key = provider::load_key()
        .map_err(fail)?
        .ok_or_else(|| fail("no key: run `spectrum-canvas key set openai`".into()))?;
    let hotkey: HotKey = shortcut
        .parse()
        .map_err(|e| fail(format!("--voice-key {shortcut}: {e}")))?;
    // The registration lasts as long as the app.
    with_shortcuts(|m| m.register(hotkey))
        .ok_or_else(|| fail("shortcut: unavailable".into()))?
        .map_err(|e| fail(format!("shortcut {shortcut}: {e}")))?;
    let link = realtime::Link::new(&config.base_url, &voice.model, key);
    let (handle, state) = (app.clone(), Arc::clone(shared));
    let tx = realtime::run(
        Arc::clone(shared),
        voice,
        link,
        Box::new(audio::Cpal),
        Box::new(audio::Cpal),
        move || notify(&handle, &state),
    );
    let id = hotkey.id();
    let stop_tx = tx.clone();
    let tx = std::sync::Mutex::new(tx);
    let stop_tx = std::sync::Mutex::new(stop_tx);
    let press = move |pressed: bool| {
        let input = if pressed {
            realtime::Input::Press
        } else {
            realtime::Input::Release
        };
        let _ = tx.lock().unwrap_or_else(|e| e.into_inner()).send(input);
    };
    Ok(VoiceKey {
        shortcut: shortcut.to_owned(),
        hotkey,
        id,
        press: Box::new(press),
        stop: Box::new(move || {
            let tx = stop_tx.lock().unwrap_or_else(|e| e.into_inner());
            let _ = tx.send(realtime::Input::Stop);
        }),
    })
}

struct VoiceKey {
    shortcut: String,
    hotkey: global_hotkey::hotkey::HotKey,
    id: u32,
    press: Box<dyn Fn(bool) + Send + Sync>,
    stop: Box<dyn Fn() + Send + Sync>,
}

/// The one handler of the global shortcuts: push-to-talk, and drawing or using the app.
fn handle_shortcuts(app: &tauri::AppHandle) {
    use global_hotkey::{GlobalHotKeyEvent, HotKeyState};
    let app = app.clone();
    let layer_key = layer_hotkey().map(|k| k.id());
    GlobalHotKeyEvent::set_event_handler(Some(move |e: GlobalHotKeyEvent| {
        let pressed = e.state == HotKeyState::Pressed;
        if !app.state::<voice_settings::Voices>().key(e.id, pressed)
            && pressed
            && Some(e.id) == layer_key
        {
            app.state::<layer::Layer>().toggle_drawing();
            let _ = app.emit("layer-changed", ());
        }
    }));
}

/// The Desktop chat partner: the adapter given with `--desktop-mcp`, or Desktop's
/// default install. Without either, nothing of Desktop is started or shown.
fn desktop_partner(shared: &Arc<Shared>, adapter: Option<String>) -> Arc<partner::Partner> {
    let given = adapter.is_some();
    let program = adapter
        .map(std::path::PathBuf::from)
        .or_else(desktop::default_adapter)
        .unwrap_or_default();
    let installed = given || program.is_file();
    // Beside the discovery file: the ids of sessions not yet closed, no credential.
    let record = canvas_client::discovery_path().map(|p| p.with_file_name("desktop-chat.json"));
    // A given adapter is started as it is.
    let args = desktop::record_args(desktop::default_record().filter(|_| !given));
    let spec = desktop::Spec { program, args };
    let partner = partner::Partner::new(Arc::clone(shared), spec, Default::default(), record);
    partner.connect(installed);
    partner
}

/// Set by `scripts/install-canvas.ps1` at build time (`<crate version>+g<commit>`); absent
/// in an ordinary development build.
const BUILD_ID: Option<&str> = option_env!("SPECTRUM_BUILD_ID");

/// One line: the package version and build identifier.
fn version_line() -> String {
    format!(
        "spectrum-canvas {} ({})",
        env!("CARGO_PKG_VERSION"),
        BUILD_ID.unwrap_or("development build")
    )
}

/// Run from a terminal with arguments, print into that terminal. Redirected standard
/// handles are kept; started from the shortcut there is no console to attach to.
#[cfg(windows)]
fn attach_parent_console() {
    use windows::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole};
    // SAFETY: no pointers; failing (no parent console, or one already attached) is fine.
    let _ = unsafe { AttachConsole(ATTACH_PARENT_PROCESS) };
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    #[cfg(windows)]
    if args.len() > 1 {
        attach_parent_console();
    }
    // Answered before Tauri starts: no window, overlay or API is created.
    if args
        .get(1)
        .is_some_and(|a| a == "version" || a == "--version")
    {
        println!("{}", version_line());
        return;
    }
    if args.get(1).is_some_and(|a| a == "key") {
        match provider::key_command(&args[2..]) {
            Ok(message) => println!("{message}"),
            Err(e) => {
                eprintln!("spectrum-canvas: {e}");
                std::process::exit(1);
            }
        }
        return;
    }
    let smoke = args.iter().any(|a| a == "--smoke");
    let value = |name: &str| {
        args.iter()
            .position(|a| a == name)
            .and_then(|i| args.get(i + 1).cloned())
    };
    let observe = value("--observe").unwrap_or_else(|| "none".to_owned());
    let provider_name = value("--provider").unwrap_or_else(|| "openai".to_owned());
    let provider_config = provider::Config {
        base_url: value("--openai-base-url")
            .unwrap_or_else(|| provider::DEFAULT_BASE_URL.to_owned()),
        model: value("--model").unwrap_or_else(|| provider::DEFAULT_MODEL.to_owned()),
    };
    let ask = value("--ask");
    let voice_key = value("--voice-key");
    let voices = voice_settings::Voices::new(
        provider_config.base_url.clone(),
        value("--realtime-model").unwrap_or_else(|| voice::DEFAULT_MODEL.to_owned()),
        value("--voice").unwrap_or_else(|| voice::DEFAULT_VOICE.to_owned()),
    );
    let provider_given = value("--provider").is_some();
    let look = match value("--look").map_or(Ok(outgoing::LookPolicy::Ask), |v| {
        outgoing::LookPolicy::parse(&v)
    }) {
        Ok(policy) => policy,
        Err(e) => {
            eprintln!("spectrum-canvas: {e}");
            std::process::exit(2);
        }
    };
    let input = match value("--input").map_or(Ok(control::InputPolicy::Ask), |v| {
        control::InputPolicy::parse(&v)
    }) {
        Ok(policy) => policy,
        Err(e) => {
            eprintln!("spectrum-canvas: {e}");
            std::process::exit(2);
        }
    };
    let shared = Shared::new();
    shared.set_look_policy(look);
    shared.set_input_policy(input);
    let partner = desktop_partner(&shared, value("--desktop-mcp"));
    let partner_for_exit = Arc::clone(&partner);
    let discovery = Arc::new(std::sync::Mutex::new(
        None::<(std::path::PathBuf, canvas_client::Endpoint)>,
    ));
    let discovery_for_exit = Arc::clone(&discovery);
    let app = tauri::Builder::default()
        .manage(Arc::clone(&shared))
        .manage(partner)
        .manage(layer::Layer::default())
        .manage(Unfolded::default())
        .manage(voices)
        .invoke_handler(tauri::generate_handler![
            get_state,
            voice_settings::voice_settings,
            voice_settings::voice_save_key,
            voice_settings::voice_delete_key,
            voice_settings::voice_set,
            capture_base,
            set_board,
            board_point,
            drop_picture,
            fold_sketch,
            layer_on,
            layer_state,
            layer_change,
            bring_chat,
            get_changes,
            send_message,
            overlay_rendered,
            set_masking,
            set_unverified_past,
            forget_past,
            get_outbox,
            answer_look,
            list_windows,
            observe_window,
            answer_input_lease,
            let_model_act,
            end_input_lease,
            get_scene,
            edit_scene,
            undo_scene,
            save_scene,
            open_scene,
            export::export_background,
            export::export_document,
            export::open_document_folder,
            export::export_folder,
            export::choose_export_folder,
            partner::commands::desktop_state,
            partner::commands::desktop_projects,
            partner::commands::desktop_options,
            partner::commands::desktop_start,
            partner::commands::desktop_approval,
            partner::commands::desktop_ask_again,
            partner::commands::desktop_retry,
            partner::commands::desktop_end,
            partner::commands::desktop_leftover
        ])
        .setup(move |app| {
            {
                // Held weakly: `Shared` owns this notifier.
                let (handle, weak) = (app.handle().clone(), Arc::downgrade(&shared));
                shared.set_notifier(move || {
                    if let Some(state) = weak.upgrade() {
                        notify(&handle, &state);
                    }
                });
            }
            let overlay = app
                .get_webview_window("overlay")
                .ok_or("the overlay window is missing")?;
            let report = set_up_overlay(&overlay);
            if let Ok((w, h)) = &report.covers_primary_monitor {
                shared.set_screen_size((*w, *h));
            }
            let observer = target_for(&observe).and_then(|t| {
                t.map(|t| Observer::open(t, report.capture_exclusion.is_ok()))
                    .transpose()
            });
            match &observer {
                Ok(o) => shared.set_observer(o.clone()),
                Err(e) => eprintln!("canvas: not observing: {e}"),
            }
            pump_observer(app.handle().clone(), Arc::clone(&shared));
            let api = start_api(app.handle(), &shared);
            if let Ok((path, endpoint)) = &api {
                *discovery.lock().unwrap_or_else(|e| e.into_inner()) =
                    Some((path.clone(), endpoint.clone()));
                eprintln!("canvas: API ready; discovery file {}", path.display());
            }
            follow_human_pointer(app.handle().clone(), Arc::clone(&shared));
            let typed = if provider_given || voice_settings::text_answers() {
                provider_name.as_str()
            } else {
                "none"
            };
            let provider = start_provider(app.handle(), &shared, typed, provider_config);
            if let Err(e) = &provider {
                eprintln!("canvas: no provider: {e}");
            }
            let voices = app.state::<voice_settings::Voices>();
            let voice = match (&voice_key, provider_name.as_str()) {
                (None, "none") => Ok("off".to_owned()),
                (None, _) => voices
                    .resume(app.handle(), &shared)
                    .unwrap_or_else(|| Ok("off".to_owned())),
                (Some(_), "none") => Err("--voice-key needs the OpenAI provider".to_owned()),
                (Some(shortcut), _) => voices
                    .start(app.handle(), &shared, shortcut)
                    .map(|()| shortcut.clone()),
            };
            handle_shortcuts(app.handle());
            layer::run(app.handle().clone(), Arc::clone(&shared));
            scroll::run(app.handle().clone(), Arc::clone(&shared));
            if app.state::<layer::Layer>().set_on(true, &shared).is_ok() {
                hold_layer_shortcut(app.handle(), true);
            }
            match &voice {
                Ok(v) if v != "off" => eprintln!("canvas: voice: hold {v} to speak"),
                Ok(_) => {}
                Err(e) => eprintln!("canvas: no voice: {e}"),
            }
            if let Some(text) = &ask {
                // Once the first frame is in, so the question is pinned to one, and the
                // person points into the designated window (at most 15 s).
                let (handle, state, text) = (app.handle().clone(), Arc::clone(&shared), text.clone());
                std::thread::spawn(move || {
                    for _ in 0..150 {
                        if ask_ready(&state) {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(100));
                    }
                    match state.human_message(&text) {
                        Ok(_) => notify(&handle, &state),
                        Err(e) => eprintln!("canvas: --ask: {e}"),
                    }
                });
            }
            if smoke {
                let size = report
                    .covers_primary_monitor
                    .as_ref()
                    .map(|(w, h)| format!("{w}x{h}"))
                    .map_err(Clone::clone);
                let api = api.map(|(p, _)| p.display().to_string());
                let observing = observer.map(|o| o.map_or("none".to_owned(), |o| o.label()));
                println!(
                    "{{\"canvas_window\":{},\"overlay_window\":true,\"click_through\":{},\"covers_primary_monitor\":{},\"capture_exclusion_affinity\":{},\"api\":{},\"observing\":{},\"provider\":{},\"voice\":{}}}",
                    app.get_webview_window("canvas").is_some(),
                    json_result(&report.click_through.map(|()| "set")),
                    json_result(&size),
                    json_result(&report.capture_exclusion),
                    json_result(&api),
                    json_result(&observing),
                    json_result(&provider),
                    json_result(&voice),
                );
                let handle = app.handle().clone();
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_secs(2));
                    handle.exit(0);
                });
            }
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error while building Spectrum Canvas");
    app.run(move |handle, event| {
        // The layer's windows are taken away, never closed: closing one turns the
        // layer off.
        if let tauri::RunEvent::WindowEvent {
            label,
            event: tauri::WindowEvent::CloseRequested { api, .. },
            ..
        } = &event
            && (label == layer::SKETCH || label == layer::TOOLS)
        {
            api.prevent_close();
            let shared = handle.state::<Arc<Shared>>();
            let _ = handle.state::<layer::Layer>().set_on(false, &shared);
            hold_layer_shortcut(handle, false);
            let _ = handle.emit("layer-changed", ());
        }
        // A closed canvas window leaves no way to end the session, so it ends it.
        if let tauri::RunEvent::WindowEvent {
            label,
            event: tauri::WindowEvent::Destroyed,
            ..
        } = &event
            && label == "canvas"
        {
            partner_for_exit.end();
            // The hidden overlay would otherwise keep Canvas running with no window.
            handle.exit(0);
        }
        if let tauri::RunEvent::Exit = event {
            partner_for_exit.shutdown();
            if let Some((path, endpoint)) = discovery_for_exit
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
            {
                // Leaves a newer instance's file in place.
                canvas_client::remove_discovery(&path, &endpoint);
            }
        }
    });
}
