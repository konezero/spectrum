//! The drawing layer: a see-through window laid over the observed window, with a small
//! tool window above it, so that the person draws on the window itself while the chat
//! stays a separate window they can put anywhere.
//!
//! The layer either takes the mouse (drawing) or lets it through to the window under it
//! (using the app). It always lets it through while an input lease is held: Spectrum
//! refuses input that would reach a Canvas window (`spectrum-horizon`'s `protected`).
//! Both windows follow the observed window and are hidden while it is minimized or
//! another program is in front, so that the drawings never lie over unrelated windows.

use std::sync::{Arc, Mutex, MutexGuard};

use serde_json::{Value, json};
use tauri::{Emitter, Manager, PhysicalPosition, PhysicalSize};

use crate::api::{Over, Shared};
use crate::observe::Target;

pub const SKETCH: &str = "sketch";
pub const TOOLS: &str = "tools";
/// The tool window, in logical pixels.
const TOOLS_SIZE: (f64, f64) = (552.0, 48.0);
/// The space between the tool window and the observed window, in logical pixels.
const GAP: f64 = 6.0;

const TOOL_NAMES: [&str; 5] = ["select", "rect", "ellipse", "stroke", "text"];

#[derive(Default)]
pub struct Layer {
    /// Locked by commands, which run on the main thread: never held across a call on a
    /// window, since such a call waits for the main thread.
    state: Mutex<State>,
    /// Only the following thread locks this, so it may be held across calls on windows.
    shown: Mutex<Shown>,
}

struct State {
    on: bool,
    drawing: bool,
    hidden: bool,
    tool: String,
    /// The person's pen colour, `#rrggbb`, for the layer and the board alike.
    color: String,
}

#[derive(Default)]
struct Shown {
    /// What was last applied to the windows, so that only changes reach them.
    applied: Option<Placement>,
    /// The window in front when the layer was last put in order.
    front: u64,
}

impl Default for State {
    fn default() -> Self {
        Self {
            on: false,
            drawing: true,
            hidden: false,
            tool: "rect".into(),
            color: "#ef4444".into(),
        }
    }
}

/// Where the two windows are, in physical screen pixels, and what the layer does with
/// the mouse.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Placement {
    layer: (i32, i32, u32, u32),
    tools: (i32, i32),
    scale: f64,
    through: bool,
}

/// Where the tool window goes: centred above the observed window, or just inside its
/// top edge when the screen has no room above it.
fn tools_at(
    target: (i32, i32, u32, u32),
    size: (i32, i32),
    gap: i32,
    screen_top: i32,
) -> (i32, i32) {
    let (x, y, width, _) = target;
    let left = x + (width as i32 - size.0) / 2;
    let above = y - size.1 - gap;
    (left, if above >= screen_top { above } else { y + gap })
}

impl Layer {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn json(&self) -> Value {
        let s = self.state();
        json!({
            "on": s.on,
            "drawing": s.drawing,
            "hidden": s.hidden,
            "tool": s.tool,
            "color": s.color,
        })
    }

    /// Turns the layer on or off. It needs a designated window.
    pub fn set_on(&self, on: bool, shared: &Shared) -> Result<(), String> {
        if on && target_window(shared).is_none() {
            return Err("choose a window first".into());
        }
        let mut s = self.state();
        s.on = on;
        s.drawing = true;
        s.hidden = false;
        // The following thread hides or shows the windows.
        Ok(())
    }

    pub fn change(&self, drawing: Option<bool>, hidden: Option<bool>, tool: Option<String>) {
        let mut s = self.state();
        if let Some(drawing) = drawing {
            s.drawing = drawing;
        }
        if let Some(hidden) = hidden {
            s.hidden = hidden;
        }
        if let Some(tool) = tool.filter(|t| TOOL_NAMES.contains(&t.as_str())) {
            s.tool = tool;
            // Choosing a tool means drawing with it.
            s.drawing = true;
        }
    }

    /// A value that is not `#rrggbb` is ignored. Choosing a colour changes nothing else.
    pub fn set_color(&self, color: String) {
        let hex = color.strip_prefix('#');
        if hex.is_some_and(|h| h.len() == 6 && h.bytes().all(|b| b.is_ascii_hexdigit())) {
            self.state().color = color;
        }
    }

    pub fn is_on(&self) -> bool {
        self.state().on
    }

    pub fn toggle_drawing(&self) {
        let mut s = self.state();
        s.drawing = !s.drawing;
    }

    /// Brings the windows to what the layer's state and the observed window ask for.
    /// Called often.
    pub fn follow(&self, app: &tauri::AppHandle, shared: &Shared) {
        let (Some(layer), Some(tools)) = (
            app.get_webview_window(SKETCH),
            app.get_webview_window(TOOLS),
        ) else {
            return;
        };
        let mut applied = self.shown.lock().unwrap_or_else(|e| e.into_inner());
        let target = target_window(shared);
        let (on, takes_mouse, ended) = {
            let mut s = self.state();
            // The layer goes with the window it lies over.
            let ended = s.on && target.is_none();
            if ended {
                s.on = false;
            }
            (s.on, s.drawing && !s.hidden, ended)
        };
        if ended {
            let _ = app.emit("layer-changed", ());
        }
        let front = front_window();
        let shown = target
            .filter(|_| on)
            .filter(|&id| belongs_in_front(front, id))
            .and_then(spectrum_horizon::targets::bounds)
            .filter(|b| b.width > 0 && b.height > 0);
        let Some(bounds) = shown else {
            if applied.applied.take().is_some() {
                let _ = layer.hide();
                let _ = tools.hide();
            }
            // Turned off, not only out of sight: nothing lies over the window.
            if !on {
                shared.set_over_if_changed(None);
            }
            return;
        };
        let scale = layer.scale_factor().unwrap_or(1.0);
        let area = (bounds.x, bounds.y, bounds.width, bounds.height);
        let size = (
            (TOOLS_SIZE.0 * scale).round() as i32,
            (TOOLS_SIZE.1 * scale).round() as i32,
        );
        let screen_top = tools
            .available_monitors()
            .unwrap_or_default()
            .iter()
            .find(|m| {
                let (at, size) = (m.position(), m.size());
                (at.x..at.x + size.width as i32).contains(&bounds.x)
            })
            .map_or(0, |m| m.position().y);
        let placement = Placement {
            layer: area,
            tools: tools_at(area, size, (GAP * scale).round() as i32, screen_top),
            scale,
            through: !takes_mouse || shared.lease_active(),
        };
        let moved = applied.applied != Some(placement);
        if moved {
            if applied.applied.is_none() {
                let _ = layer.show();
                let _ = tools.show();
            }
            let _ = layer.set_position(PhysicalPosition::new(area.0, area.1));
            let _ = layer.set_size(PhysicalSize::new(area.2, area.3));
            let _ = tools.set_position(PhysicalPosition::new(placement.tools.0, placement.tools.1));
            let _ = tools.set_size(PhysicalSize::new(size.0 as u32, size.1 as u32));
            let _ = layer.set_ignore_cursor_events(placement.through);
            applied.applied = Some(placement);
        }
        // The chat and the tools stay above the layer where they overlap it.
        if moved || applied.front != front {
            applied.front = front;
            order(app, &layer, &tools);
        }
        drop(applied);
        shared.set_over_if_changed(Some(Over {
            screen: (f64::from(area.0), f64::from(area.1)),
            scale,
            width: f64::from(area.2) / scale,
            height: f64::from(area.3) / scale,
        }));
        if moved {
            let _ = app.emit("layer-changed", ());
        }
    }
}

fn target_window(shared: &Shared) -> Option<u64> {
    match shared.observer()?.target {
        Target::Window { id, .. } => Some(id),
        _ => None,
    }
}

/// The window the person is working in, or 0 where that is not asked.
#[cfg(windows)]
fn front_window() -> u64 {
    // SAFETY: takes no arguments.
    let front = unsafe { windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow() };
    front.0 as usize as u64
}

#[cfg(not(windows))]
fn front_window() -> u64 {
    0
}

/// Whether the layer may be shown with `front` in front: the observed window itself,
/// another window of its program (a dialog of it), or one of Canvas's own.
#[cfg(windows)]
fn belongs_in_front(front: u64, target: u64) -> bool {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{GetWindowThreadProcessId, IsIconic};
    let hwnd = |id: u64| HWND(id as usize as *mut core::ffi::c_void);
    let process = |id: u64| {
        let mut pid = 0u32;
        // SAFETY: a valid out-pointer; any handle value is accepted.
        unsafe { GetWindowThreadProcessId(hwnd(id), Some(&mut pid)) };
        pid
    };
    // SAFETY: any handle value is accepted.
    if unsafe { IsIconic(hwnd(target)) }.as_bool() {
        return false;
    }
    front == target || {
        let pid = process(front);
        pid != 0 && (pid == std::process::id() || pid == process(target))
    }
}

/// X11 is not asked which window is in front: the layer stays while the window exists.
#[cfg(not(windows))]
fn belongs_in_front(_front: u64, _target: u64) -> bool {
    true
}

/// Puts the chat above the tools above the layer, without giving any of them the focus.
#[cfg(windows)]
fn order(app: &tauri::AppHandle, layer: &tauri::WebviewWindow, tools: &tauri::WebviewWindow) {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{
        SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SetWindowPos,
    };
    // Tauri and this crate may use different versions of the `windows` bindings, so
    // handles are passed on as their raw values.
    let hwnd = |w: &tauri::WebviewWindow| w.hwnd().ok().map(|h| HWND(h.0));
    let chat = app.get_webview_window("canvas").as_ref().and_then(hwnd);
    let (Some(layer), Some(tools)) = (hwnd(layer), hwnd(tools)) else {
        return;
    };
    let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
    // SAFETY: windows this process owns, alive for the calls.
    unsafe {
        if let Some(chat) = chat {
            let _ = SetWindowPos(tools, Some(chat), 0, 0, 0, 0, flags);
        }
        let _ = SetWindowPos(layer, Some(tools), 0, 0, 0, 0, flags);
    }
}

#[cfg(not(windows))]
fn order(_app: &tauri::AppHandle, _layer: &tauri::WebviewWindow, _tools: &tauri::WebviewWindow) {}

/// Follows the observed window about 30 times a second.
pub fn run(app: tauri::AppHandle, shared: Arc<Shared>) {
    std::thread::spawn(move || {
        loop {
            app.state::<Layer>().follow(&app, &shared);
            std::thread::sleep(std::time::Duration::from_millis(33));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_tools_sit_above_the_window_or_inside_it_at_the_top_of_the_screen() {
        let size = (400, 48);
        assert_eq!(tools_at((100, 300, 800, 600), size, 6, 0), (300, 246));
        // No room above: inside the window's top edge.
        assert_eq!(tools_at((0, 0, 800, 600), size, 6, 0), (200, 6));
        // A monitor above the primary one has negative coordinates.
        assert_eq!(tools_at((0, -900, 800, 600), size, 6, -1080), (200, -954));
    }

    #[test]
    fn choosing_a_tool_means_drawing_and_unknown_tools_are_ignored() {
        let layer = Layer::default();
        layer.change(Some(false), None, None);
        layer.change(None, None, Some("nothing".into()));
        assert_eq!(layer.json()["drawing"], false);
        assert_eq!(layer.json()["tool"], "rect");
        layer.change(None, None, Some("stroke".into()));
        assert_eq!(layer.json()["drawing"], true);
        assert_eq!(layer.json()["tool"], "stroke");
    }

    #[test]
    fn only_a_hex_colour_is_taken_and_it_does_not_start_drawing() {
        let layer = Layer::default();
        layer.change(Some(false), None, None);
        layer.set_color("#22c55e".into());
        layer.set_color("green".into());
        layer.set_color("#12345".into());
        assert_eq!(layer.json()["color"], "#22c55e");
        assert_eq!(layer.json()["drawing"], false);
    }
}
