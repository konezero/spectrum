//! Windows input through `SendInput`.
//!
//! - **Pointer.** Positions are physical screen pixels. Operations temporarily use
//!   per-monitor DPI awareness on the executing thread. They are normalised to the virtual
//!   desktop for absolute moves, which land a pixel off at many positions, so `SetPhysicalCursorPos` then puts the cursor
//!   on the pixel asked for, before any button or wheel event.
//! - **Text.** Each UTF-16 unit is sent as a Unicode key event (`KEYEVENTF_UNICODE`),
//!   independent of the keyboard layout, one at a time: an application that reads key
//!   events later than they arrive takes a newer character for an older one, or loses
//!   one (measured with Windows 11 Notepad). Before the next unit, the window's thread
//!   must answer a message (so a stalled application is waited for), then `TYPE_PACE`
//!   passes. That makes it unlikely, not impossible: answering does not prove the key
//!   events were read. Only the frames after the action show what arrived.
//!   A line break (`\n`, `\r` or `\r\n`) is the Enter key, as on X11: applications
//!   drop or misread a line feed sent as a character.
//! - **Drag.** The button goes down at the start, the pointer travels in small moves,
//!   each after the window answers, and the button goes up at the end. It stops when
//!   the person used the mouse or keyboard, the window stops answering, or another
//!   window is over the end; the pointer then returns to the start before the release,
//!   so that nothing is dropped elsewhere.
//! - **The window's place.** Its DWM extended frame bounds, which are what window
//!   capture records. A point belongs to the window only when the window found there is
//!   it, so one covered by another window (its own pop-ups included) takes no click.
//! - **The person's input** is noticed through `GetLastInputInfo`. Its tick is taken
//!   just after each delivery (and after each typed unit), and any later change means
//!   input that was not ours.
//! - **Canvas windows** take no input: see `crate::protected`.
//! - **Limit.** Windows does not deliver injected input to a window of a higher
//!   integrity level (an elevated application), and `SendInput` does not reliably say
//!   so; only the frames after the action can show that nothing happened.

use std::time::{Duration, Instant};

use crate::popups::popup_of;
use crate::protected::{self, Desktop};
use crate::targets::Bounds;
use spectrum_contracts::{Button, ErrorKind, Key, KeyCode, SpectrumError};
use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, GetLastInputInfo, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE,
    KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE,
    LASTINPUTINFO, MOUSE_EVENT_FLAGS, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL,
    MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP,
    MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK,
    MOUSEEVENTF_WHEEL, MOUSEINPUT, SendInput, VIRTUAL_KEY, VK_BACK, VK_CONTROL, VK_DELETE, VK_DOWN,
    VK_END, VK_ESCAPE, VK_F1, VK_HOME, VK_LBUTTON, VK_LEFT, VK_LWIN, VK_MBUTTON, VK_MENU, VK_NEXT,
    VK_PRIOR, VK_RBUTTON, VK_RETURN, VK_RIGHT, VK_RWIN, VK_SHIFT, VK_SPACE, VK_TAB, VK_UP,
    VK_XBUTTON1, VK_XBUTTON2,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GA_ROOT, GUITHREADINFO, GetAncestor, GetForegroundWindow, GetGUIThreadInfo,
    GetPhysicalCursorPos, GetSystemMetrics, GetWindowRect, GetWindowThreadProcessId, IsIconic,
    IsWindow, IsWindowVisible, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
    SM_YVIRTUALSCREEN, SMTO_ABORTIFHUNG, SendMessageTimeoutW, SetForegroundWindow,
    SetPhysicalCursorPos, WM_NULL, WindowFromPoint,
};

use super::{
    DRAG_PACE, DROP_PAUSE, DeliveryError, InputSink, ScreenAction, check_cancelled,
    drag_continue_after_person_check, drag_path,
};

/// How far (either axis) the cursor may be from where a drag put it.
const DRAG_SLACK: i32 = 2;

/// One wheel notch.
const WHEEL_DELTA: i32 = 120;
/// Between typed UTF-16 units. In Windows 11 Notepad 10 ms and, over longer text,
/// 20 ms still lost characters (see docs/phase4-input-design.md).
const TYPE_PACE: Duration = Duration::from_millis(30);
/// How long a window may take to answer between typed units before typing stops.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(1);
/// How long reading back the focused field may take.
const FOCUSED_VALUE_TIMEOUT: Duration = Duration::from_millis(500);

fn display_contains(bounds: Bounds, x: i32, y: i32) -> bool {
    let right = i64::from(bounds.x) + i64::from(bounds.width);
    let bottom = i64::from(bounds.y) + i64::from(bounds.height);
    i64::from(x) >= i64::from(bounds.x)
        && i64::from(x) < right
        && i64::from(y) >= i64::from(bounds.y)
        && i64::from(y) < bottom
}

fn display_intersects_rect(bounds: Bounds, rect: RECT) -> bool {
    i64::from(rect.left).max(i64::from(bounds.x))
        < i64::from(rect.right).min(i64::from(bounds.x) + i64::from(bounds.width))
        && i64::from(rect.top).max(i64::from(bounds.y))
            < i64::from(rect.bottom).min(i64::from(bounds.y) + i64::from(bounds.height))
}

fn failed(what: &str, e: impl std::fmt::Display) -> SpectrumError {
    SpectrumError::new(
        ErrorKind::Unsupported,
        format!("Windows input: {what}: {e}"),
    )
}

/// The UTF-16 units to type for `text`, with each line break as one `\n`.
fn type_units(text: &str) -> Vec<u16> {
    text.replace("\r\n", "\n")
        .replace('\r', "\n")
        .encode_utf16()
        .collect()
}

/// Sends one unit of typed text: a line break as the Enter key, anything else as a
/// Unicode key event.
fn send_type_unit(unit: u16, inject: impl FnMut(&[INPUT]) -> usize) -> Result<(), DeliveryError> {
    if unit == u16::from(b'\n') {
        send_key_events(VK_RETURN, 0, KEYBD_EVENT_FLAGS(0), inject)
    } else {
        send_key_events(VIRTUAL_KEY(0), unit, KEYEVENTF_UNICODE, inject)
    }
}

/// The value of the element that has the keyboard focus, when UI Automation says it is
/// not a password field and gives one. Read on its own thread, so an application that
/// does not answer holds the caller for `FOCUSED_VALUE_TIMEOUT` at most; while such a
/// read is still out, further ones give nothing.
fn focused_value() -> Option<String> {
    use std::sync::atomic::{AtomicBool, Ordering};
    static BUSY: AtomicBool = AtomicBool::new(false);
    if BUSY.swap(true, Ordering::AcqRel) {
        return None;
    }
    let (tx, rx) = std::sync::mpsc::channel();
    let spawned = std::thread::Builder::new()
        .name("spectrum-focused-value".into())
        .spawn(move || {
            struct Done;
            impl Drop for Done {
                fn drop(&mut self) {
                    BUSY.store(false, Ordering::Release);
                }
            }
            let done = Done;
            let value = read_focused_value();
            drop(done);
            let _ = tx.send(value);
        });
    if spawned.is_err() {
        BUSY.store(false, Ordering::Release);
        return None;
    }
    rx.recv_timeout(FOCUSED_VALUE_TIMEOUT).ok().flatten()
}

fn read_focused_value() -> Option<String> {
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
        CoUninitialize,
    };
    use windows::Win32::UI::Accessibility::{
        CUIAutomation, IUIAutomation, IUIAutomationValuePattern, UIA_ValuePatternId,
    };
    // SAFETY: COM is initialised for this thread and released after every interface made
    // in the closure is dropped.
    unsafe {
        let init = CoInitializeEx(None, COINIT_MULTITHREADED);
        let value = (|| {
            let uia: IUIAutomation =
                CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER).ok()?;
            let element = uia.GetFocusedElement().ok()?;
            // Fails closed: the value is read only after the element says it is no
            // password field.
            if element.CurrentIsPassword().ok()?.as_bool() {
                return None;
            }
            let pattern = element
                .GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
                .ok()?;
            Some(pattern.CurrentValue().ok()?.to_string())
        })();
        if init.is_ok() {
            CoUninitialize();
        }
        value
    }
}

fn check_type_unit(
    cancelled: &std::sync::atomic::AtomicBool,
    person_used_input: bool,
    done: usize,
    total: usize,
) -> Result<(), DeliveryError> {
    if person_used_input {
        return Err(DeliveryError {
            partly: done > 0,
            error: SpectrumError::new(
                ErrorKind::CancelledByPerson,
                format!(
                    "the person used the mouse or keyboard; stopped after {done} of {total} UTF-16 units"
                ),
            ),
        });
    }
    check_cancelled(
        cancelled,
        done > 0,
        format!("input request cancelled after {done} of {total} UTF-16 units"),
    )
}

#[derive(Clone, Copy)]
enum InputSurface {
    Window(isize),
    Display(Bounds),
}

/// Delivers input to one top-level window or one explicitly selected display.
pub struct WindowsInput {
    surface: InputSurface,
    /// `GetLastInputInfo`'s tick right after our last delivery (or at creation).
    last_tick: Option<u32>,
    deadline: Option<Instant>,
    /// Asked which windows are Canvas's before anything is sent.
    desktop: &'static (dyn Desktop + Sync),
}

impl WindowsInput {
    fn finish_delivery(&mut self, result: Result<(), DeliveryError>) -> Result<(), DeliveryError> {
        match result {
            Ok(()) => {
                self.last_tick = Some(query_last_input_tick().map_err(|error| DeliveryError {
                    partly: true,
                    error,
                })?);
                Ok(())
            }
            Err(error) => {
                if let Ok(tick) = query_last_input_tick() {
                    self.last_tick = Some(tick);
                }
                Err(error)
            }
        }
    }

    pub fn new(hwnd: isize) -> Self {
        Self {
            surface: InputSurface::Window(hwnd),
            last_tick: query_last_input_tick().ok(),
            deadline: None,
            desktop: &protected::Win32,
        }
    }

    pub fn for_display(bounds: Bounds) -> Self {
        Self {
            surface: InputSurface::Display(bounds),
            last_tick: query_last_input_tick().ok(),
            deadline: None,
            desktop: &protected::Win32,
        }
    }

    fn hwnd(&self) -> Option<HWND> {
        match self.surface {
            InputSurface::Window(hwnd) => Some(HWND(hwnd as *mut core::ffi::c_void)),
            InputSurface::Display(_) => None,
        }
    }

    fn active_window(&self) -> HWND {
        self.hwnd()
            .unwrap_or_else(|| unsafe { GetForegroundWindow() })
    }

    fn target_id(&self) -> Option<u64> {
        self.hwnd().map(|window| window.0 as usize as u64)
    }

    fn display_contains(&self, x: i32, y: i32) -> bool {
        let InputSurface::Display(bounds) = self.surface else {
            return false;
        };
        display_contains(bounds, x, y)
    }

    fn check_deadline(&self) -> Result<(), SpectrumError> {
        if self
            .deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            Err(SpectrumError::new(
                ErrorKind::PermissionDenied,
                "the input lease expired",
            ))
        } else {
            Ok(())
        }
    }

    /// Waits until the thread that holds the window's focus answers a message. `false`
    /// when it does not within `ANSWER_TIMEOUT`.
    fn answers(&self) -> bool {
        let window = self.active_window();
        if window.is_invalid() {
            return false;
        }
        let mut info = GUITHREADINFO {
            cbSize: size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: window queries with a correctly sized out-structure, and a message
        // that carries nothing, with a time limit.
        unsafe {
            let thread = GetWindowThreadProcessId(window, None);
            let focus = match GetGUIThreadInfo(thread, &mut info) {
                Ok(()) if !info.hwndFocus.is_invalid() => info.hwndFocus,
                _ => window,
            };
            let timeout = ANSWER_TIMEOUT.as_millis() as u32;
            let answer = SendMessageTimeoutW(
                focus,
                WM_NULL,
                WPARAM(0),
                LPARAM(0),
                SMTO_ABORTIFHUNG,
                timeout,
                None,
            );
            answer.0 != 0
        }
    }

    /// Sends text one UTF-16 unit at a time. Between units it waits for the window to
    /// answer and for `TYPE_PACE`, and stops, leaving the text partly typed, when the
    /// window does not answer, the person used the mouse or keyboard, or the window is
    /// no longer in front.
    #[cfg(test)]
    fn type_text(&mut self, text: &str) -> Result<(), DeliveryError> {
        self.type_text_cancellable(text, &std::sync::atomic::AtomicBool::new(false))
    }

    fn type_text_cancellable(
        &mut self,
        text: &str,
        cancelled: &std::sync::atomic::AtomicBool,
    ) -> Result<(), DeliveryError> {
        let units = type_units(text);
        for (done, &unit) in units.iter().enumerate() {
            let stopped = |kind: ErrorKind, why: &str| DeliveryError {
                partly: done > 0,
                error: SpectrumError::new(
                    kind,
                    format!(
                        "{why}; stopped after {done} of {} UTF-16 units",
                        units.len()
                    ),
                ),
            };
            if done > 0 {
                if !self.answers() {
                    return Err(stopped(ErrorKind::Busy, "the window stopped answering"));
                }
                std::thread::sleep(TYPE_PACE);
            }
            let person_used_input =
                Some(query_last_input_tick().map_err(|error| DeliveryError {
                    partly: done > 0,
                    error,
                })?) != self.last_tick;
            check_type_unit(cancelled, person_used_input, done, units.len())?;
            protected::check_foreground(self.desktop).map_err(|error| DeliveryError {
                partly: done > 0,
                error,
            })?;
            if done > 0 && !self.is_foreground()? {
                return Err(stopped(
                    ErrorKind::NotFocused,
                    "the window is no longer in the foreground",
                ));
            }
            if modifier_is_held() {
                return Err(stopped(
                    if done == 0 {
                        ErrorKind::Busy
                    } else {
                        ErrorKind::CancelledByPerson
                    },
                    "a modifier is held",
                ));
            }
            self.check_deadline().map_err(|error| DeliveryError {
                partly: done > 0,
                error,
            })?;
            // Cancellation can arrive during the answer, focus, modifier, or deadline
            // checks above. Check again at the last safe boundary before SendInput.
            check_cancelled(
                cancelled,
                done > 0,
                format!(
                    "input request cancelled after {done} of {} UTF-16 units",
                    units.len()
                ),
            )?;
            let result = send_type_unit(unit, |events| unsafe {
                SendInput(events, size_of::<INPUT>() as i32) as usize
            });
            // The injected events must not be mistaken for subsequent human input,
            // including when only part of the pair was accepted.
            result.map_err(|e| DeliveryError {
                partly: e.partly || done > 0,
                ..e
            })?;
            self.last_tick = Some(query_last_input_tick().map_err(|error| DeliveryError {
                partly: true,
                error,
            })?);
        }
        Ok(())
    }
}

/// The press and release events of a button.
fn buttons(button: Button) -> (MOUSE_EVENT_FLAGS, MOUSE_EVENT_FLAGS) {
    match button {
        Button::Left => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP),
        Button::Right => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP),
        Button::Middle => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP),
    }
}

fn any_button_is_held() -> bool {
    [VK_LBUTTON, VK_RBUTTON, VK_MBUTTON, VK_XBUTTON1, VK_XBUTTON2]
        .into_iter()
        .any(|vk| unsafe { GetAsyncKeyState(i32::from(vk.0)) } < 0)
}

fn modifier_is_held() -> bool {
    [VK_CONTROL, VK_SHIFT, VK_MENU, VK_LWIN, VK_RWIN]
        .into_iter()
        .any(|vk| unsafe { GetAsyncKeyState(i32::from(vk.0)) } < 0)
}

impl WindowsInput {
    fn drag(
        &mut self,
        from: (i32, i32),
        to: (i32, i32),
        button: Button,
        cancelled: &std::sync::atomic::AtomicBool,
    ) -> Result<(), DeliveryError> {
        let (down, up) = buttons(button);
        if any_button_is_held() {
            return Err(
                SpectrumError::new(ErrorKind::Busy, "a mouse button is already held").into(),
            );
        }
        check_cancelled(cancelled, false, "input request cancelled before drag")?;
        self.check_deadline()?;
        point_at(from.0, from.1)?;
        check_drag_press(cancelled)?;
        self.check_deadline()?;
        send(&[mouse(0, 0, 0, down)]).map_err(|error| DeliveryError {
            partly: true,
            ..error
        })?;
        // The button is down: even a failed monitor query must release it.
        let travelled = match query_last_input_tick() {
            Ok(tick) => {
                self.last_tick = Some(tick);
                self.travel(from, to, cancelled)
            }
            Err(error) => Err(error),
        };
        if travelled.as_ref().is_err_and(drag_should_return_to_start) {
            // The reason it stopped is what is reported, not a failure to go back.
            let _ = point_at(from.0, from.1);
        }
        let outcome = drag_after_travelled(travelled, || send(&[mouse(0, 0, 0, up)]));
        // As in `deliver`: our own input reaches the queue before the tick is taken.
        std::thread::sleep(Duration::from_millis(30));
        let tick = query_last_input_tick();
        match outcome {
            Err(error) => {
                if let Ok(tick) = tick {
                    self.last_tick = Some(tick);
                }
                Err(error)
            }
            Ok(()) => {
                self.last_tick = Some(tick.map_err(|error| DeliveryError {
                    partly: true,
                    error,
                })?);
                Ok(())
            }
        }
    }

    fn travel(
        &mut self,
        from: (i32, i32),
        to: (i32, i32),
        cancelled: &std::sync::atomic::AtomicBool,
    ) -> Result<(), SpectrumError> {
        let mut at = from;
        let path = drag_path(from, to);
        for (done, next) in path.iter().copied().enumerate() {
            std::thread::sleep(DRAG_PACE);
            drag_continue_after_person_check(
                self.still_ours(at),
                cancelled.load(std::sync::atomic::Ordering::Acquire),
                done,
                path.len(),
            )?;
            self.check_deadline()?;
            protected::check_point(self.desktop, next.0, next.1)?;
            point_at(next.0, next.1).map_err(|e| e.error)?;
            self.last_tick = Some(query_last_input_tick()?);
            at = next;
        }
        std::thread::sleep(DROP_PAUSE);
        drag_continue_after_person_check(
            self.still_ours(at),
            cancelled.load(std::sync::atomic::Ordering::Acquire),
            path.len(),
            path.len(),
        )?;
        self.check_deadline()?;
        if !self.is_at(to.0, to.1)? {
            return Err(SpectrumError::new(
                ErrorKind::NotFocused,
                "another window is over the end of the drag; it was not dropped there",
            ));
        }
        Ok(())
    }

    /// Whether a drag may go on with the pointer left at `at`.
    fn still_ours(&mut self, at: (i32, i32)) -> Result<(), SpectrumError> {
        if !self.answers() {
            return Err(SpectrumError::new(
                ErrorKind::Busy,
                "the window stopped answering during the drag",
            ));
        }
        let now = self.cursor()?;
        let moved = (now.0 - at.0).abs() > DRAG_SLACK || (now.1 - at.1).abs() > DRAG_SLACK;
        if moved || Some(query_last_input_tick()?) != self.last_tick {
            return Err(SpectrumError::new(
                ErrorKind::CancelledByPerson,
                "the person used the mouse or keyboard during the drag",
            ));
        }
        Ok(())
    }
}

fn drag_outcome(
    travelled: Result<(), SpectrumError>,
    released: Result<(), DeliveryError>,
) -> Result<(), DeliveryError> {
    if released.is_err() {
        return Err(DeliveryError {
            partly: true,
            error: SpectrumError::new(
                ErrorKind::InputStateUnknown,
                "mouse button release failed after drag",
            ),
        });
    }
    travelled.map_err(|error| DeliveryError {
        partly: true,
        error,
    })
}

fn drag_after_travelled(
    travelled: Result<(), SpectrumError>,
    release: impl FnOnce() -> Result<(), DeliveryError>,
) -> Result<(), DeliveryError> {
    drag_outcome(travelled, release())
}

fn drag_should_return_to_start(error: &SpectrumError) -> bool {
    error.kind() == ErrorKind::NotFocused || protected::is_refusal(error)
}

fn check_drag_press(cancelled: &std::sync::atomic::AtomicBool) -> Result<(), DeliveryError> {
    check_cancelled(
        cancelled,
        true,
        "input request cancelled after positioning and before drag press",
    )
}

fn query_last_input_tick() -> Result<u32, SpectrumError> {
    let mut info = LASTINPUTINFO {
        cbSize: size_of::<LASTINPUTINFO>() as u32,
        dwTime: 0,
    };
    // SAFETY: a correctly sized out-structure.
    if unsafe { GetLastInputInfo(&mut info) }.as_bool() {
        Ok(info.dwTime)
    } else {
        Err(SpectrumError::new(
            ErrorKind::InputMonitorUnavailable,
            "Windows input monitoring is unavailable",
        ))
    }
}

fn mouse(dx: i32, dy: i32, data: i32, flags: MOUSE_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: data as u32,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn key(vk: VIRTUAL_KEY, scan: u16, flags: KEYBD_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

/// An absolute move to a screen point, normalised to the virtual desktop.
fn move_to(x: i32, y: i32) -> INPUT {
    // SAFETY: plain system metric queries.
    let (vx, vy, vw, vh) = unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN).max(2),
            GetSystemMetrics(SM_CYVIRTUALSCREEN).max(2),
        )
    };
    let nx = ((i64::from(x - vx) * 65535) / i64::from(vw - 1)) as i32;
    let ny = ((i64::from(y - vy) * 65535) / i64::from(vh - 1)) as i32;
    mouse(
        nx,
        ny,
        0,
        MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
    )
}

/// Moves the pointer to a screen pixel: a move event, then the exact position.
fn point_at(x: i32, y: i32) -> Result<(), DeliveryError> {
    send(&[move_to(x, y)])?;
    // SAFETY: a plain call with screen coordinates.
    unsafe { SetPhysicalCursorPos(x, y) }.map_err(|e| failed("cursor", e))?;
    Ok(())
}

fn send(inputs: &[INPUT]) -> Result<(), DeliveryError> {
    // SAFETY: a slice of initialised INPUT structures of the size passed.
    let sent = unsafe { SendInput(inputs, size_of::<INPUT>() as i32) };
    if sent as usize == inputs.len() {
        Ok(())
    } else {
        Err(DeliveryError {
            partly: sent > 0,
            error: SpectrumError::new(
                ErrorKind::Busy,
                format!(
                    "SendInput delivered {sent} of {} events (input blocked by another process or the system)",
                    inputs.len()
                ),
            ),
        })
    }
}

fn send_click(
    button: Button,
    count: u8,
    mut inject: impl FnMut(&[INPUT]) -> usize,
) -> Result<(), DeliveryError> {
    let (down, up) = buttons(button);
    let mut events = Vec::new();
    for _ in 0..count {
        events.push(mouse(0, 0, 0, down));
        events.push(mouse(0, 0, 0, up));
    }
    let sent = inject(&events);
    if sent == events.len() {
        return Ok(());
    }
    let released = sent.is_multiple_of(2) || inject(&[mouse(0, 0, 0, up)]) == 1;
    Err(DeliveryError {
        partly: sent > 0,
        error: SpectrumError::new(
            if released {
                ErrorKind::Busy
            } else {
                ErrorKind::InputStateUnknown
            },
            format!(
                "click delivered {sent} of {} events; cleanup {}",
                events.len(),
                if released { "sent" } else { "failed" }
            ),
        ),
    })
}

fn send_click_cancellable(
    button: Button,
    count: u8,
    cancelled: &std::sync::atomic::AtomicBool,
    mut inject: impl FnMut(&[INPUT]) -> usize,
) -> Result<(), DeliveryError> {
    for done in 0..count {
        check_cancelled(
            cancelled,
            done > 0,
            format!("input request cancelled after {done} of {count} clicks"),
        )?;
        send_click(button, 1, &mut inject).map_err(|mut error| {
            error.partly |= done > 0;
            error
        })?;
    }
    Ok(())
}

/// Send a complete chord in one batch: modifiers down in order, the key down and up,
/// modifiers up in reverse. On partial delivery release only the keys which that batch
/// pressed but did not release, last pressed first. The sink is injectable so failure
/// and cleanup outcomes can be checked without generating real input.
fn send_chord(
    modifiers: &[VIRTUAL_KEY],
    target: VIRTUAL_KEY,
    extended: bool,
    mut inject: impl FnMut(&[INPUT]) -> usize,
) -> Result<(), DeliveryError> {
    let zero = KEYBD_EVENT_FLAGS(0);
    let target_flags = if extended {
        KEYEVENTF_EXTENDEDKEY
    } else {
        zero
    };
    // (key, flags, is_release)
    let mut plan: Vec<(VIRTUAL_KEY, KEYBD_EVENT_FLAGS, bool)> = Vec::new();
    plan.extend(modifiers.iter().map(|&m| (m, zero, false)));
    plan.push((target, target_flags, false));
    plan.push((target, target_flags | KEYEVENTF_KEYUP, true));
    plan.extend(modifiers.iter().rev().map(|&m| (m, KEYEVENTF_KEYUP, true)));
    let events: Vec<INPUT> = plan.iter().map(|&(vk, f, _)| key(vk, 0, f)).collect();
    let sent = inject(&events).min(events.len());
    if sent == events.len() {
        return Ok(());
    }
    let mut down: Vec<(VIRTUAL_KEY, KEYBD_EVENT_FLAGS)> = Vec::new();
    for &(vk, flags, release) in &plan[..sent] {
        if release {
            down.retain(|(pressed, _)| *pressed != vk);
        } else {
            down.push((vk, flags));
        }
    }
    let release: Vec<INPUT> = down
        .iter()
        .rev()
        .map(|&(vk, flags)| key(vk, 0, flags | KEYEVENTF_KEYUP))
        .collect();
    let released = release.is_empty() || inject(&release) == release.len();
    Err(DeliveryError {
        partly: sent > 0,
        error: SpectrumError::new(
            if released {
                ErrorKind::Busy
            } else {
                ErrorKind::InputStateUnknown
            },
            format!(
                "shortcut delivered {sent} of {} events; cleanup {}",
                events.len(),
                if released { "sent" } else { "failed" }
            ),
        ),
    })
}

fn send_single_key(
    target: VIRTUAL_KEY,
    extended: bool,
    mut inject: impl FnMut(&[INPUT]) -> usize,
) -> Result<(), DeliveryError> {
    let flags = if extended {
        KEYEVENTF_EXTENDEDKEY
    } else {
        KEYBD_EVENT_FLAGS(0)
    };
    send_key_events(target, 0, flags, &mut inject)
}

fn send_key_events(
    target: VIRTUAL_KEY,
    scan: u16,
    flags: KEYBD_EVENT_FLAGS,
    mut inject: impl FnMut(&[INPUT]) -> usize,
) -> Result<(), DeliveryError> {
    let events = [
        key(target, scan, flags),
        key(target, scan, flags | KEYEVENTF_KEYUP),
    ];
    let sent = inject(&events);
    if sent == events.len() {
        return Ok(());
    }
    let released = sent != 1 || inject(&[key(target, scan, flags | KEYEVENTF_KEYUP)]) == 1;
    Err(DeliveryError {
        partly: sent > 0,
        error: SpectrumError::new(
            if released {
                ErrorKind::Busy
            } else {
                ErrorKind::InputStateUnknown
            },
            format!(
                "key delivered {sent} of 2 events; cleanup {}",
                if released { "sent" } else { "failed" }
            ),
        ),
    })
}

/// The virtual key for a key code, and whether it is an extended key.
fn virtual_key(code: KeyCode) -> (VIRTUAL_KEY, bool) {
    match code {
        // Virtual-key codes for letters and main-row digits are their ASCII capitals.
        KeyCode::Letter(c) | KeyCode::Digit(c) => (VIRTUAL_KEY(u16::from(c)), false),
        KeyCode::Function(n) => (VIRTUAL_KEY(VK_F1.0 + u16::from(n) - 1), false),
        KeyCode::Enter => (VK_RETURN, false),
        KeyCode::Tab => (VK_TAB, false),
        KeyCode::Escape => (VK_ESCAPE, false),
        KeyCode::Backspace => (VK_BACK, false),
        KeyCode::Space => (VK_SPACE, false),
        KeyCode::Delete => (VK_DELETE, true),
        KeyCode::Up => (VK_UP, true),
        KeyCode::Down => (VK_DOWN, true),
        KeyCode::Left => (VK_LEFT, true),
        KeyCode::Right => (VK_RIGHT, true),
        KeyCode::Home => (VK_HOME, true),
        KeyCode::End => (VK_END, true),
        KeyCode::PageUp => (VK_PRIOR, true),
        KeyCode::PageDown => (VK_NEXT, true),
    }
}

/// The modifier keys of a chord, in the order they are pressed.
fn modifier_keys(key: Key) -> Vec<VIRTUAL_KEY> {
    let m = key.modifiers();
    [(m.ctrl, VK_CONTROL), (m.alt, VK_MENU), (m.shift, VK_SHIFT)]
        .into_iter()
        .filter_map(|(on, vk)| on.then_some(vk))
        .collect()
}

impl InputSink for WindowsInput {
    fn supports_person_takeback_monitoring(&self) -> bool {
        true
    }

    fn set_delivery_deadline(&mut self, deadline: Option<Instant>) {
        self.deadline = deadline;
    }

    fn check_input_monitor(&mut self) -> Result<(), SpectrumError> {
        if self.last_tick.is_none() {
            return Err(SpectrumError::new(
                ErrorKind::InputMonitorUnavailable,
                "Windows input monitoring baseline is unavailable",
            ));
        }
        query_last_input_tick().map(|_| ())
    }

    fn reset_input_monitor(&mut self) -> Result<(), SpectrumError> {
        self.last_tick = Some(query_last_input_tick()?);
        Ok(())
    }

    fn origin(&mut self) -> Result<(i32, i32), SpectrumError> {
        let _dpi =
            crate::windows_dpi::PhysicalDpi::enter().map_err(|e| failed("DPI awareness", e))?;
        match self.surface {
            InputSurface::Display(bounds) => Ok((bounds.x, bounds.y)),
            InputSurface::Window(_) => {
                let window = self.hwnd().expect("window surface has an HWND");
                // SAFETY: IsWindow accepts any value; the RECT out-pointer is of the size passed.
                unsafe {
                    if !IsWindow(Some(window)).as_bool() {
                        return Err(SpectrumError::new(
                            ErrorKind::StaleReference,
                            "the window is gone",
                        ));
                    }
                    let mut rect = RECT::default();
                    DwmGetWindowAttribute(
                        window,
                        DWMWA_EXTENDED_FRAME_BOUNDS,
                        (&raw mut rect).cast(),
                        size_of::<RECT>() as u32,
                    )
                    .map_err(|e| failed("window position", e))?;
                    Ok((rect.left, rect.top))
                }
            }
        }
    }

    fn cursor(&mut self) -> Result<(i32, i32), SpectrumError> {
        let _dpi =
            crate::windows_dpi::PhysicalDpi::enter().map_err(|e| failed("DPI awareness", e))?;
        let mut p = POINT::default();
        // SAFETY: a valid out-pointer.
        unsafe { GetPhysicalCursorPos(&mut p) }.map_err(|e| failed("cursor", e))?;
        Ok((p.x, p.y))
    }

    fn is_foreground(&mut self) -> Result<bool, SpectrumError> {
        // SAFETY: plain window queries.
        let front = unsafe { GetAncestor(GetForegroundWindow(), GA_ROOT) };
        match self.surface {
            InputSurface::Window(_) => {
                protected::check_window(self.desktop, self.target_id().expect("window surface"))?;
                let target = self.hwnd().expect("window surface has an HWND");
                Ok(!front.is_invalid() && (front == target || popup_of(target, front)))
            }
            InputSurface::Display(bounds) => {
                if front.is_invalid() {
                    return Ok(false);
                }
                protected::check_foreground(self.desktop)?;
                let _dpi = crate::windows_dpi::PhysicalDpi::enter()
                    .map_err(|e| failed("DPI awareness", e))?;
                let mut rect = RECT::default();
                unsafe { GetWindowRect(front, &mut rect) }
                    .map_err(|error| failed("foreground window bounds", error))?;
                Ok(display_intersects_rect(bounds, rect))
            }
        }
    }

    fn foreground_window(&mut self) -> Option<super::ForegroundWindow> {
        // SAFETY: plain window queries.
        let front = unsafe { GetAncestor(GetForegroundWindow(), GA_ROOT) };
        if front.is_invalid() {
            return None;
        }
        let mut pid = 0u32;
        // SAFETY: a valid out-pointer.
        unsafe { GetWindowThreadProcessId(front, Some(&mut pid)) };
        Some(super::ForegroundWindow {
            id: front.0 as usize as u64,
            pid: (pid != 0).then_some(pid),
        })
    }

    fn person_input_since_last_check(&mut self) -> bool {
        self.observe_person_input().unwrap_or(true)
    }

    fn observe_person_input(&mut self) -> Result<bool, SpectrumError> {
        let previous = self.last_tick.ok_or_else(|| {
            SpectrumError::new(
                ErrorKind::InputMonitorUnavailable,
                "Windows input monitoring baseline is unavailable",
            )
        })?;
        let now = query_last_input_tick()?;
        let changed = now != previous;
        self.last_tick = Some(now);
        Ok(changed)
    }

    fn is_at(&mut self, x: i32, y: i32) -> Result<bool, SpectrumError> {
        let _dpi =
            crate::windows_dpi::PhysicalDpi::enter().map_err(|e| failed("DPI awareness", e))?;
        if let Some(window) = self.target_id() {
            protected::check_window(self.desktop, window)?;
        }
        match self.surface {
            InputSurface::Display(_) => {
                if !self.display_contains(x, y) {
                    return Ok(false);
                }
                protected::check_point(self.desktop, x, y)?;
                Ok(true)
            }
            InputSurface::Window(_) => {
                protected::check_point(self.desktop, x, y)?;
                // SAFETY: plain window queries. A click-through overlay is passed over here as
                // it is by input.
                let hit = unsafe { GetAncestor(WindowFromPoint(POINT { x, y }), GA_ROOT) };
                let target = self.hwnd().expect("window surface has an HWND");
                Ok(!hit.is_invalid() && (hit == target || popup_of(target, hit)))
            }
        }
    }

    fn is_popup_at(&mut self, x: i32, y: i32) -> Result<bool, SpectrumError> {
        let InputSurface::Window(_) = self.surface else {
            return Ok(false);
        };
        let _dpi =
            crate::windows_dpi::PhysicalDpi::enter().map_err(|e| failed("DPI awareness", e))?;
        let target = self.hwnd().expect("window surface has an HWND");
        // SAFETY: plain window queries.
        let hit = unsafe { GetAncestor(WindowFromPoint(POINT { x, y }), GA_ROOT) };
        Ok(!hit.is_invalid() && popup_of(target, hit))
    }

    fn focused_text(&mut self) -> Option<String> {
        if !matches!(self.is_foreground(), Ok(true)) {
            return None;
        }
        focused_value()
    }

    fn deliver(&mut self, action: &ScreenAction) -> Result<(), DeliveryError> {
        self.deliver_cancellable(action, &std::sync::atomic::AtomicBool::new(false))
    }

    fn deliver_cancellable(
        &mut self,
        action: &ScreenAction,
        cancelled: &std::sync::atomic::AtomicBool,
    ) -> Result<(), DeliveryError> {
        check_cancelled(cancelled, false, "input request cancelled before delivery")?;
        let _dpi =
            crate::windows_dpi::PhysicalDpi::enter().map_err(|e| failed("DPI awareness", e))?;
        self.check_deadline()?;
        protected::check_action(self.desktop, self.target_id(), action)?;
        if let ScreenAction::Key { key: k } = action {
            check_cancelled(cancelled, false, "input request cancelled before key")?;
            let (vk, extended) = virtual_key(k.code());
            let modifiers = modifier_keys(*k);
            // Do not synthesize a release for a key the person is already holding.
            if [VK_CONTROL, VK_SHIFT, VK_MENU, VK_LWIN, VK_RWIN, vk]
                .into_iter()
                .any(|pressed| unsafe { GetAsyncKeyState(i32::from(pressed.0)) } < 0)
            {
                return Err(SpectrumError::new(
                    ErrorKind::Busy,
                    "a key or modifier is already held",
                )
                .into());
            }
            let send =
                |events: &[INPUT]| unsafe { SendInput(events, size_of::<INPUT>() as i32) as usize };
            let result = if modifiers.is_empty() {
                send_single_key(vk, extended, send)
            } else {
                send_chord(&modifiers, vk, extended, send)
            };
            std::thread::sleep(Duration::from_millis(30));
            return self.finish_delivery(result);
        }
        if let ScreenAction::Click {
            x,
            y,
            button,
            count,
        } = action
        {
            if any_button_is_held() {
                return Err(
                    SpectrumError::new(ErrorKind::Busy, "a mouse button is already held").into(),
                );
            }
            point_at(*x, *y)?;
            let result = send_click_cancellable(*button, *count, cancelled, |events| unsafe {
                SendInput(events, size_of::<INPUT>() as i32) as usize
            });
            std::thread::sleep(Duration::from_millis(30));
            return self.finish_delivery(result.map_err(|error| DeliveryError {
                partly: true,
                ..error
            }));
        }
        let inputs: Vec<INPUT> = match action {
            ScreenAction::Focus => {
                check_cancelled(cancelled, false, "input request cancelled before focus")?;
                let Some(window) = self.hwnd() else {
                    return Err(SpectrumError::new(
                        ErrorKind::Unsupported,
                        "focus is not supported for a display surface",
                    )
                    .into());
                };
                // SAFETY: plain queries and a foreground request for the selected HWND.
                if !unsafe { IsWindow(Some(window)) }.as_bool()
                    || !unsafe { IsWindowVisible(window) }.as_bool()
                    || unsafe { IsIconic(window) }.as_bool()
                {
                    return Err(SpectrumError::new(
                        ErrorKind::NotFocused,
                        "the selected window is unavailable, hidden or minimized",
                    )
                    .into());
                }
                if self.is_foreground()? {
                    return Ok(());
                }
                let requested = unsafe { SetForegroundWindow(window) }.as_bool();
                if !self.is_foreground()? {
                    return Err(DeliveryError {
                        partly: requested,
                        error: SpectrumError::new(
                            ErrorKind::NotFocused,
                            "Windows did not grant the selected window foreground",
                        ),
                    });
                }
                return Ok(());
            }
            ScreenAction::Type { text } => return self.type_text_cancellable(text, cancelled),
            ScreenAction::Drag {
                x,
                y,
                to_x,
                to_y,
                button,
            } => return self.drag((*x, *y), (*to_x, *to_y), *button, cancelled),
            ScreenAction::Hover { x, y } => {
                if any_button_is_held() {
                    return Err(SpectrumError::new(
                        ErrorKind::Busy,
                        "a mouse button is already held",
                    )
                    .into());
                }
                check_cancelled(
                    cancelled,
                    false,
                    "input request cancelled before pointer move",
                )?;
                point_at(*x, *y)?;
                Vec::new()
            }
            ScreenAction::Click { .. } => unreachable!("click actions are handled above"),
            ScreenAction::Scroll { x, y, dx, dy } => {
                if any_button_is_held() {
                    return Err(SpectrumError::new(
                        ErrorKind::Busy,
                        "a mouse button is already held",
                    )
                    .into());
                }
                point_at(*x, *y)?;
                let mut v = Vec::new();
                if *dy != 0 {
                    // Positive wheel data scrolls up (away from the person).
                    v.push(mouse(
                        0,
                        0,
                        -(*dy).clamp(-100, 100) * WHEEL_DELTA,
                        MOUSEEVENTF_WHEEL,
                    ));
                }
                if *dx != 0 {
                    v.push(mouse(
                        0,
                        0,
                        (*dx).clamp(-100, 100) * WHEEL_DELTA,
                        MOUSEEVENTF_HWHEEL,
                    ));
                }
                v
            }
            ScreenAction::Key { .. } => unreachable!("keyboard actions are handled above"),
        };
        // A hover, and a scroll of no notches, only move the pointer. Wheel events
        // are separate OS calls so cancellation can stop a long scroll between them.
        let sent = (|| {
            for (done, event) in inputs.iter().enumerate() {
                check_cancelled(
                    cancelled,
                    true,
                    format!(
                        "input request cancelled after {done} of {} wheel events",
                        inputs.len()
                    ),
                )?;
                if let ScreenAction::Scroll { x, y, .. } = *action {
                    protected::check_point(self.desktop, x, y).map_err(|error| DeliveryError {
                        partly: done > 0,
                        error,
                    })?;
                }
                send(std::slice::from_ref(event))?;
            }
            Ok(())
        })();
        // Let our own input reach the input queue before taking the tick, so it is not
        // mistaken for the person's.
        std::thread::sleep(Duration::from_millis(30));
        self.finish_delivery(sent)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Sends nothing: it asks only the hit test, the foreground check, and a focus of
    /// a window that does not exist.
    #[test]
    fn protected_windows_are_asked_about_by_the_sink() {
        use crate::protected::fake::{FakeDesktop, window};
        static CANVAS_EVERYWHERE: std::sync::LazyLock<FakeDesktop> =
            std::sync::LazyLock::new(|| FakeDesktop {
                windows: vec![window(7, "spectrum-canvas.exe", (i32::MIN, i32::MAX))],
                foreground: Some(7),
            });
        let mut display = WindowsInput::for_display(Bounds {
            x: 0,
            y: 0,
            width: 100,
            height: 100,
        });
        display.desktop = &*CANVAS_EVERYWHERE;
        let error = display.is_at(10, 10).unwrap_err();
        assert!(protected::is_refusal(&error), "{error}");
        assert!(!display.is_at(500, 10).unwrap());
        // A foreground window may be missing (a locked desktop), or be elsewhere.
        if let Err(error) = display.is_foreground() {
            assert!(protected::is_refusal(&error), "{error}");
        }

        let mut selected = WindowsInput::new(7);
        selected.desktop = &*CANVAS_EVERYWHERE;
        for error in [
            selected.is_at(10, 10).unwrap_err(),
            selected.is_foreground().unwrap_err(),
            selected.deliver(&ScreenAction::Focus).unwrap_err().error,
        ] {
            assert!(protected::is_refusal(&error), "{error}");
        }
    }

    #[test]
    fn a_line_break_is_typed_as_the_enter_key() {
        let units = type_units("a\r\nb\nc\r한");
        assert_eq!(String::from_utf16_lossy(&units), "a\nb\nc\n한");
        let sent = |unit: u16| {
            let mut keys = Vec::new();
            send_type_unit(unit, |events| {
                for event in events {
                    // SAFETY: `send_type_unit` builds keyboard events only.
                    let ki = unsafe { event.Anonymous.ki };
                    keys.push((ki.wVk, ki.wScan, ki.dwFlags));
                }
                events.len()
            })
            .unwrap();
            keys
        };
        let plain = KEYBD_EVENT_FLAGS(0);
        assert_eq!(
            sent(10),
            [(VK_RETURN, 0, plain), (VK_RETURN, 0, KEYEVENTF_KEYUP)]
        );
        assert_eq!(
            sent(0xd55c),
            [
                (VIRTUAL_KEY(0), 0xd55c, KEYEVENTF_UNICODE),
                (VIRTUAL_KEY(0), 0xd55c, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP),
            ]
        );
    }

    #[test]
    fn display_hit_testing_uses_negative_origin_and_exclusive_edges() {
        let bounds = Bounds {
            x: -1920,
            y: 0,
            width: 1920,
            height: 1080,
        };
        assert!(display_contains(bounds, -1920, 0));
        assert!(display_contains(bounds, -1, 1079));
        assert!(!display_contains(bounds, 0, 0));
        assert!(!display_contains(bounds, -1, 1080));
    }

    #[test]
    fn foreground_window_must_intersect_selected_display_by_area() {
        let bounds = Bounds {
            x: -100,
            y: 0,
            width: 100,
            height: 100,
        };
        assert!(display_intersects_rect(
            bounds,
            RECT {
                left: -1,
                top: 25,
                right: 20,
                bottom: 75,
            }
        ));
        assert!(!display_intersects_rect(
            bounds,
            RECT {
                left: 0,
                top: 25,
                right: 20,
                bottom: 75,
            }
        ));
        assert!(!display_intersects_rect(
            bounds,
            RECT {
                left: -120,
                top: 25,
                right: -100,
                bottom: 75,
            }
        ));
    }

    #[test]
    fn type_person_takeback_precedes_request_cancel_at_unit_boundary() {
        use std::sync::atomic::AtomicBool;

        let cancelled = AtomicBool::new(true);
        let person = check_type_unit(&cancelled, true, 3, 8).unwrap_err();
        assert_eq!(person.error.kind(), ErrorKind::CancelledByPerson);
        assert!(person.partly);
        assert!(person.error.detail().contains("3 of 8"));

        let request = check_type_unit(&cancelled, false, 3, 8).unwrap_err();
        assert_eq!(request.error.kind(), ErrorKind::Cancelled);
        assert!(request.partly);

        assert!(check_type_unit(&AtomicBool::new(false), false, 0, 1).is_ok());
    }

    #[test]
    fn drag_takeback_precedes_request_cancel_and_never_returns_pointer() {
        let person = Err(SpectrumError::new(
            ErrorKind::CancelledByPerson,
            "cursor moved by the person",
        ));
        let error =
            super::super::drag_continue_after_person_check(person, true, 1, 10).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::CancelledByPerson);
        assert!(!drag_should_return_to_start(&error));
        assert!(!drag_should_return_to_start(&SpectrumError::new(
            ErrorKind::Cancelled,
            "request cancelled",
        )));
        assert!(drag_should_return_to_start(&SpectrumError::new(
            ErrorKind::NotFocused,
            "destination covered",
        )));
    }

    #[test]
    fn cancellation_after_positioning_prevents_drag_press() {
        use std::sync::atomic::AtomicBool;

        let cancelled = AtomicBool::new(true);
        let mut press_sent = false;
        let result = check_drag_press(&cancelled).map(|()| press_sent = true);
        let error = result.unwrap_err();
        assert!(!press_sent);
        assert!(error.partly);
        assert_eq!(error.error.kind(), ErrorKind::Cancelled);
    }

    #[test]
    fn cancelled_click_count_stops_between_complete_clicks() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let cancelled = AtomicBool::new(false);
        let mut events = Vec::new();
        let error = send_click_cancellable(Button::Left, 3, &cancelled, |batch| {
            events.extend(batch.iter().map(|event| {
                // SAFETY: send_click_cancellable constructs mouse events only.
                unsafe { event.Anonymous.mi.dwFlags.0 }
            }));
            cancelled.store(true, Ordering::Release);
            batch.len()
        })
        .unwrap_err();
        assert!(error.partly);
        assert_eq!(error.error.kind(), ErrorKind::Cancelled);
        assert_eq!(events, vec![MOUSEEVENTF_LEFTDOWN.0, MOUSEEVENTF_LEFTUP.0]);
    }

    #[test]
    fn cancelled_drag_runs_release_and_unknown_release_disables_input() {
        let cancelled = SpectrumError::new(ErrorKind::Cancelled, "request cancelled");
        let mut releases = 0;
        let result = drag_after_travelled(Err(cancelled), || {
            releases += 1;
            Ok(())
        })
        .unwrap_err();
        assert_eq!(releases, 1);
        assert!(result.partly);
        assert_eq!(result.error.kind(), ErrorKind::Cancelled);

        let cancelled = SpectrumError::new(ErrorKind::Cancelled, "request cancelled");
        let result = drag_after_travelled(Err(cancelled), || {
            Err(DeliveryError::from(SpectrumError::new(
                ErrorKind::Busy,
                "release failed",
            )))
        })
        .unwrap_err();
        assert_eq!(result.error.kind(), ErrorKind::InputStateUnknown);
        assert!(result.partly);
    }

    #[test]
    fn coordinate_queries_restore_the_calling_thread_dpi_context() {
        use windows::Win32::UI::HiDpi::{
            AreDpiAwarenessContextsEqual, GetThreadDpiAwarenessContext,
        };
        // SAFETY: these APIs query only the current thread's DPI context.
        let before = unsafe { GetThreadDpiAwarenessContext() };
        let mut input = WindowsInput::new(0x7fff_fff0);
        let _ = input.origin();
        let _ = input.cursor();
        let _ = input.is_at(0, 0);
        let error = input.deliver(&ScreenAction::Focus).unwrap_err();
        assert_eq!(error.error.kind(), ErrorKind::NotFocused);
        let after = unsafe { GetThreadDpiAwarenessContext() };
        assert!(unsafe { AreDpiAwarenessContextsEqual(before, after) }.as_bool());
    }

    #[test]
    fn missing_initial_baseline_is_not_treated_as_human_input() {
        let mut input = WindowsInput {
            surface: InputSurface::Window(0),
            last_tick: None,
            deadline: None,
            desktop: &protected::Win32,
        };
        assert_eq!(
            input.check_input_monitor().unwrap_err().kind(),
            ErrorKind::InputMonitorUnavailable
        );
        assert_eq!(
            input.observe_person_input().unwrap_err().kind(),
            ErrorKind::InputMonitorUnavailable
        );
        assert!(input.last_tick.is_none());
    }
    use crate::wgc::test_support::{Received, TestWindow, rgb};
    use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTONULL, MonitorFromPoint};
    use windows::Win32::UI::WindowsAndMessaging::{
        HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SetForegroundWindow, SetWindowPos,
    };

    /// Sends nothing: it only asks which windows a click through the window would accept.
    #[test]
    fn an_owned_popup_counts_as_its_window() {
        let Some(window) = TestWindow::create_topmost(120, 140, 300, 200, rgb(0x20, 0x20, 0x20))
        else {
            return;
        };
        let Some(_menu) = TestWindow::create_owned(&window, 140, 160, 60, 40, rgb(0xff, 0, 0))
        else {
            return;
        };
        let Some(_other) = TestWindow::create_topmost(240, 160, 60, 40, rgb(0, 0xff, 0)) else {
            return;
        };
        let Some(front) = TestWindow::create_topmost(340, 160, 60, 40, rgb(0, 0, 0xff)) else {
            return;
        };
        let Some(_foreign_menu) =
            TestWindow::create_owned(&front, 340, 220, 60, 40, rgb(0xff, 0xff, 0))
        else {
            return;
        };
        std::thread::sleep(std::time::Duration::from_millis(300));
        let mut input = WindowsInput::new(window.hwnd());
        let (left, top) = input.origin().expect("window position");
        let at = |input: &mut WindowsInput, x: i32, y: i32| {
            input.is_at(left + x, top + y).expect("hit test")
        };
        assert!(at(&mut input, 5, 5), "the window itself");
        assert!(at(&mut input, 40, 40), "its own pop-up");
        assert!(!at(&mut input, 140, 40), "a window it does not own");
        assert!(!at(&mut input, 240, 100), "another window's pop-up");
    }

    #[test]
    fn partial_double_click_releases_only_a_held_button() {
        for sent in 0..=4 {
            for cleanup_ok in [true, false] {
                let mut batches = Vec::<Vec<u32>>::new();
                let outcome = send_click(Button::Left, 2, |events| {
                    batches.push(
                        events
                            .iter()
                            .map(|event| {
                                // SAFETY: send_click constructs mouse events only.
                                unsafe { event.Anonymous.mi.dwFlags.0 }
                            })
                            .collect(),
                    );
                    if batches.len() == 1 {
                        sent
                    } else if cleanup_ok {
                        events.len()
                    } else {
                        0
                    }
                });
                if sent == 4 {
                    assert!(outcome.is_ok());
                } else {
                    let error = outcome.unwrap_err();
                    assert_eq!(error.partly, sent > 0);
                    let expected = if sent % 2 == 1 && !cleanup_ok {
                        ErrorKind::InputStateUnknown
                    } else {
                        ErrorKind::Busy
                    };
                    assert_eq!(error.error.kind(), expected);
                }
                if sent % 2 == 1 {
                    assert_eq!(batches[1], vec![MOUSEEVENTF_LEFTUP.0]);
                } else {
                    assert_eq!(batches.len(), 1);
                }
            }
        }
    }

    #[test]
    fn drag_release_failure_is_not_hidden_by_human_takeback() {
        let travelled = Err(SpectrumError::new(
            ErrorKind::CancelledByPerson,
            "human input",
        ));
        let released = Err(DeliveryError::from(SpectrumError::new(
            ErrorKind::Busy,
            "release failed",
        )));
        let error = drag_outcome(travelled, released).unwrap_err();
        assert!(error.partly);
        assert_eq!(error.error.kind(), ErrorKind::InputStateUnknown);
    }

    #[test]
    fn drag_monitor_failure_preserves_release_outcome() {
        let monitor_failure = || Err(SpectrumError::new(ErrorKind::Busy, "monitor unavailable"));
        let error = drag_outcome(monitor_failure(), Ok(())).unwrap_err();
        assert!(error.partly);
        assert_eq!(error.error.kind(), ErrorKind::Busy);
        let release_failure = Err(DeliveryError::from(SpectrumError::new(
            ErrorKind::Busy,
            "release failed",
        )));
        let error = drag_outcome(monitor_failure(), release_failure).unwrap_err();
        assert!(error.partly);
        assert_eq!(error.error.kind(), ErrorKind::InputStateUnknown);
    }

    #[test]
    fn single_key_partial_delivery_releases_or_disables_input() {
        for (sent, cleanup_succeeds) in [(0, true), (1, true), (1, false), (2, true)] {
            let mut batches = Vec::new();
            let result = send_single_key(VK_DELETE, true, |events| {
                batches.push(
                    events
                        .iter()
                        .map(|event| {
                            // SAFETY: send_single_key only constructs keyboard events.
                            let keyboard = unsafe { event.Anonymous.ki };
                            (keyboard.wVk.0, keyboard.dwFlags.0)
                        })
                        .collect::<Vec<_>>(),
                );
                if batches.len() == 1 {
                    sent
                } else if cleanup_succeeds {
                    events.len()
                } else {
                    0
                }
            });
            if sent == 2 {
                assert!(result.is_ok());
            } else {
                let error = result.unwrap_err();
                assert_eq!(error.partly, sent == 1);
                assert_eq!(
                    error.error.kind(),
                    if cleanup_succeeds {
                        ErrorKind::Busy
                    } else {
                        ErrorKind::InputStateUnknown
                    }
                );
            }
            if sent == 1 {
                assert_eq!(
                    batches[1],
                    vec![(VK_DELETE.0, (KEYEVENTF_EXTENDEDKEY | KEYEVENTF_KEYUP).0)]
                );
            } else {
                assert_eq!(batches.len(), 1);
            }
        }
    }

    #[test]
    fn unicode_partial_delivery_releases_same_unit_without_logging_it() {
        for cleanup_succeeds in [true, false] {
            let mut batches = Vec::new();
            let error = send_key_events(VIRTUAL_KEY(0), 0xd55c, KEYEVENTF_UNICODE, |events| {
                batches.push(
                    events
                        .iter()
                        .map(|event| {
                            // SAFETY: send_key_events constructs keyboard events only.
                            let keyboard = unsafe { event.Anonymous.ki };
                            (keyboard.wScan, keyboard.dwFlags.0)
                        })
                        .collect::<Vec<_>>(),
                );
                if batches.len() == 1 || cleanup_succeeds {
                    1
                } else {
                    0
                }
            })
            .unwrap_err();
            assert!(error.partly);
            assert_eq!(
                error.error.kind(),
                if cleanup_succeeds {
                    ErrorKind::Busy
                } else {
                    ErrorKind::InputStateUnknown
                }
            );
            assert_eq!(
                batches[1],
                vec![(0xd55c, (KEYEVENTF_UNICODE | KEYEVENTF_KEYUP).0)]
            );
            assert!(!error.error.to_string().contains("한"));
        }
    }

    #[test]
    fn shortcut_partial_delivery_releases_only_pressed_keys_and_reports_failure() {
        let target = VIRTUAL_KEY(u16::from(b'F'));
        for (sent, expected) in [
            (0, vec![]),
            (1, vec![VK_CONTROL.0]),
            (2, vec![target.0, VK_CONTROL.0]),
            (3, vec![VK_CONTROL.0]),
            (4, vec![]),
        ] {
            let mut calls = Vec::<Vec<(u16, u32)>>::new();
            let result = send_chord(&[VK_CONTROL], target, false, |events| {
                calls.push(
                    events
                        .iter()
                        .map(|event| {
                            // SAFETY: all events passed by send_chord are KEYBDINPUT.
                            let keyboard = unsafe { event.Anonymous.ki };
                            (keyboard.wVk.0, keyboard.dwFlags.0)
                        })
                        .collect(),
                );
                if calls.len() == 1 { sent } else { events.len() }
            });
            assert_eq!(result.is_ok(), sent == 4);
            if let Err(error) = result {
                assert_eq!(error.partly, sent > 0);
                assert!(error.error.to_string().contains("cleanup sent"));
            }
            let releases = calls.get(1).cloned().unwrap_or_default();
            assert_eq!(
                releases.iter().map(|event| event.0).collect::<Vec<_>>(),
                expected
            );
            assert!(
                releases
                    .iter()
                    .all(|event| event.1 & KEYEVENTF_KEYUP.0 != 0)
            );
        }
        let mut calls = 0;
        let error = send_chord(&[VK_CONTROL], target, false, |_| {
            calls += 1;
            if calls == 1 { 2 } else { 0 }
        })
        .unwrap_err();
        assert!(error.partly);
        assert_eq!(error.error.kind(), ErrorKind::InputStateUnknown);
        assert!(error.error.to_string().contains("cleanup failed"));
    }

    #[test]
    fn two_modifier_chord_presses_in_order_and_releases_in_reverse() {
        let up = KEYEVENTF_KEYUP.0;
        let ext = KEYEVENTF_EXTENDEDKEY.0;
        let mut batches = Vec::<Vec<(u16, u32)>>::new();
        send_chord(&[VK_CONTROL, VK_SHIFT], VK_END, true, |events| {
            batches.push(
                events
                    .iter()
                    .map(|event| {
                        // SAFETY: send_chord constructs keyboard events only.
                        let keyboard = unsafe { event.Anonymous.ki };
                        (keyboard.wVk.0, keyboard.dwFlags.0)
                    })
                    .collect(),
            );
            events.len()
        })
        .unwrap();
        assert_eq!(
            batches,
            [vec![
                (VK_CONTROL.0, 0),
                (VK_SHIFT.0, 0),
                (VK_END.0, ext),
                (VK_END.0, ext | up),
                (VK_SHIFT.0, up),
                (VK_CONTROL.0, up),
            ]]
        );

        // Each partial prefix releases exactly what it left down, last pressed first.
        for (sent, expected) in [
            (0, vec![]),
            (1, vec![(VK_CONTROL.0, up)]),
            (2, vec![(VK_SHIFT.0, up), (VK_CONTROL.0, up)]),
            (
                3,
                vec![(VK_END.0, ext | up), (VK_SHIFT.0, up), (VK_CONTROL.0, up)],
            ),
            (4, vec![(VK_SHIFT.0, up), (VK_CONTROL.0, up)]),
            (5, vec![(VK_CONTROL.0, up)]),
        ] {
            for cleanup_succeeds in [true, false] {
                let mut calls = Vec::<Vec<(u16, u32)>>::new();
                let error = send_chord(&[VK_CONTROL, VK_SHIFT], VK_END, true, |events| {
                    calls.push(
                        events
                            .iter()
                            .map(|event| {
                                // SAFETY: send_chord constructs keyboard events only.
                                let keyboard = unsafe { event.Anonymous.ki };
                                (keyboard.wVk.0, keyboard.dwFlags.0)
                            })
                            .collect(),
                    );
                    match calls.len() {
                        1 => sent,
                        _ if cleanup_succeeds => events.len(),
                        _ => 0,
                    }
                })
                .unwrap_err();
                assert_eq!(error.partly, sent > 0);
                assert_eq!(calls.get(1).cloned().unwrap_or_default(), expected);
                let unknown = !expected.is_empty() && !cleanup_succeeds;
                assert_eq!(
                    error.error.kind(),
                    if unknown {
                        ErrorKind::InputStateUnknown
                    } else {
                        ErrorKind::Busy
                    },
                    "sent {sent}"
                );
            }
        }
    }

    #[test]
    fn key_codes_map_to_virtual_keys_and_modifier_order() {
        for n in 1..=12u8 {
            let key = Key::parse(&format!("F{n}")).unwrap();
            assert_eq!(
                virtual_key(key.code()),
                (VIRTUAL_KEY(0x70 + u16::from(n) - 1), false)
            );
        }
        assert_eq!(
            virtual_key(Key::parse("Space").unwrap().code()),
            (VK_SPACE, false)
        );
        assert_eq!(
            virtual_key(Key::parse("Alt+7").unwrap().code()),
            (VIRTUAL_KEY(u16::from(b'7')), false)
        );
        assert_eq!(
            virtual_key(Key::parse("Shift+Left").unwrap().code()),
            (VK_LEFT, true)
        );
        assert!(modifier_keys(Key::parse("F11").unwrap()).is_empty());
        assert_eq!(modifier_keys(Key::parse("Alt+F").unwrap()), [VK_MENU]);
        assert_eq!(
            modifier_keys(Key::parse("Shift+Ctrl+S").unwrap()),
            [VK_CONTROL, VK_SHIFT]
        );
    }

    fn desktop() -> std::sync::MutexGuard<'static, ()> {
        crate::wgc::test_support::DESKTOP_TEST
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    fn wait_for(window: &TestWindow, done: impl Fn(&[Received]) -> bool) -> Vec<Received> {
        for _ in 0..100 {
            let r = window.received();
            if done(&r) {
                return r;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        window.received()
    }

    #[test]
    fn focus_refuses_a_hidden_window_without_activating_it() {
        let _desktop = desktop();
        let Some(window) = TestWindow::create_never_shown(200, 150, 320, 240, rgb(10, 20, 30))
        else {
            return;
        };
        let mut input = WindowsInput::new(window.hwnd());
        let before = unsafe { GetForegroundWindow() };
        let error = input.deliver(&ScreenAction::Focus).unwrap_err();
        assert_eq!(error.error.kind(), ErrorKind::NotFocused);
        assert!(!error.partly);
        assert_eq!(unsafe { GetForegroundWindow() }, before);
    }

    // Runs on a desktop (the person's PC); it moves the real cursor and types into the
    // test window, so it needs the window in front.
    #[test]
    fn clicks_text_keys_and_wheel_reach_the_window() {
        let _desktop = desktop();
        let Some(window) = TestWindow::create_topmost(200, 150, 320, 240, rgb(10, 20, 30)) else {
            return;
        };
        std::thread::sleep(Duration::from_millis(300));
        let mut input = WindowsInput::new(window.hwnd());
        let (ox, oy) = input.origin().unwrap();
        assert_eq!(
            (ox, oy),
            (200, 150),
            "a popup's frame bounds are its rectangle"
        );

        input
            .deliver(&ScreenAction::Click {
                x: ox + 10,
                y: oy + 20,
                button: Button::Left,
                count: 1,
            })
            .unwrap();
        assert_eq!(input.cursor().unwrap(), (ox + 10, oy + 20));
        // SAFETY: bringing a window this test owns to the front.
        let _ = unsafe { SetForegroundWindow(HWND(window.hwnd() as *mut core::ffi::c_void)) };
        std::thread::sleep(Duration::from_millis(200));
        assert!(
            input.is_foreground().unwrap(),
            "the clicked window is in front"
        );
        assert!(
            !input.person_input_since_last_check(),
            "our own input is not the person's"
        );

        input
            .deliver(&ScreenAction::Type {
                text: "aB한".into(),
            })
            .unwrap();
        input
            .deliver(&ScreenAction::Key { key: Key::ENTER })
            .unwrap();
        input
            .deliver(&ScreenAction::Key {
                key: Key::parse("Ctrl+F").unwrap(),
            })
            .unwrap();
        input
            .deliver(&ScreenAction::Scroll {
                x: ox + 30,
                y: oy + 30,
                dx: 0,
                dy: 1,
            })
            .unwrap();

        let got = wait_for(&window, |r| {
            r.iter().any(|e| matches!(e, Received::Wheel(_)))
        });
        assert!(got.contains(&Received::KeyDown(u32::from(b'F'))), "{got:?}");
        assert!(unsafe { GetAsyncKeyState(i32::from(VK_CONTROL.0)) } >= 0);
        assert!(got.contains(&Received::LeftDown(10, 20)), "{got:?}");
        let typed: Vec<u16> = got
            .iter()
            .filter_map(|e| match e {
                Received::Char(c) => Some(*c),
                _ => None,
            })
            .collect();
        // Enter and Ctrl+F also produce control characters in this fixture.
        assert_eq!(String::from_utf16_lossy(&typed), "aB한\r\u{6}", "{got:?}");
        assert!(
            got.contains(&Received::KeyDown(u32::from(VK_RETURN.0))),
            "{got:?}"
        );
        assert!(
            got.contains(&Received::Wheel(-120)),
            "one notch down: {got:?}"
        );
    }

    // Real input, as above.
    #[test]
    fn text_reaches_a_window_that_reads_key_events_late() {
        let _desktop = desktop();
        let color = rgb(30, 20, 10);
        types_exactly(TestWindow::create_reading_ahead(600, 150, 320, 240, color));
    }

    // Real input, as above. The window stalls for longer than the pace.
    #[test]
    fn text_reaches_a_window_that_is_busy_between_characters() {
        let _desktop = desktop();
        let (color, busy) = (rgb(10, 30, 20), Duration::from_millis(80));
        types_exactly(TestWindow::create_busy_reading_ahead(
            600, 420, 320, 240, color, busy,
        ));
    }

    #[test]
    fn held_modifier_refuses_text_before_delivery() {
        let _desktop = desktop();
        let Some(window) = TestWindow::create_topmost(200, 150, 320, 240, rgb(20, 30, 10)) else {
            return;
        };
        if modifier_is_held() {
            eprintln!("modifier already held; fixture not run");
            return;
        }
        struct Release;
        impl Drop for Release {
            fn drop(&mut self) {
                let _ = send(&[key(VK_SHIFT, 0, KEYEVENTF_KEYUP)]);
            }
        }
        send(&[key(VK_SHIFT, 0, KEYBD_EVENT_FLAGS(0))]).unwrap();
        let _release = Release;
        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        while !modifier_is_held() {
            assert!(
                std::time::Instant::now() < deadline,
                "test modifier was not observed"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        // The input-monitor baseline is taken after the fixture's own Shift press, as
        // delivery does after its own SendInput: only the held modifier is under test.
        let mut input = WindowsInput::new(window.hwnd());
        let error = input.type_text("fixture").unwrap_err();
        assert_ne!(
            error.error.kind(),
            ErrorKind::CancelledByPerson,
            "other mouse or keyboard input arrived during the test (the person, or another \
             program): {}",
            error.error
        );
        assert_eq!(error.error.kind(), ErrorKind::Busy, "{}", error.error);
        assert!(!error.partly);
        assert!(
            !window
                .received()
                .iter()
                .any(|event| matches!(event, Received::Char(_)))
        );
    }

    #[test]
    fn simulated_modifier_during_typing_stops_after_partial_delivery() {
        let _desktop = desktop();
        let Some(window) = TestWindow::create_busy_reading_ahead(
            600,
            150,
            320,
            240,
            rgb(30, 20, 10),
            Duration::from_millis(200),
        ) else {
            return;
        };
        if modifier_is_held() || any_button_is_held() {
            eprintln!("input already held; fixture not run");
            return;
        }
        std::thread::sleep(Duration::from_millis(300));
        let mut input = WindowsInput::new(window.hwnd());
        let (ox, oy) = input.origin().unwrap();
        input
            .deliver(&ScreenAction::Click {
                x: ox + 10,
                y: oy + 20,
                button: Button::Left,
                count: 1,
            })
            .unwrap();
        let _ = unsafe { SetForegroundWindow(HWND(window.hwnd() as *mut core::ffi::c_void)) };
        std::thread::sleep(Duration::from_millis(200));
        assert!(input.is_foreground().unwrap());
        std::thread::scope(|scope| {
            let (finished, release) = std::sync::mpsc::channel();
            let fixture = &window;
            let injector = scope.spawn(move || {
                let until = std::time::Instant::now() + Duration::from_secs(3);
                while !fixture
                    .received()
                    .iter()
                    .any(|event| matches!(event, Received::Char(_)))
                {
                    assert!(
                        std::time::Instant::now() < until,
                        "first fixture character not observed"
                    );
                    std::thread::sleep(Duration::from_millis(2));
                }
                send(&[key(VK_SHIFT, 0, KEYBD_EVENT_FLAGS(0))]).unwrap();
                struct Release;
                impl Drop for Release {
                    fn drop(&mut self) {
                        let _ = send(&[key(VK_SHIFT, 0, KEYEVENTF_KEYUP)]);
                    }
                }
                let _release = Release;
                release.recv_timeout(Duration::from_secs(5)).unwrap();
            });
            let result = input.deliver(&ScreenAction::Type {
                text: "abcdefghij".into(),
            });
            finished.send(()).unwrap();
            injector.join().unwrap();
            let error = result.unwrap_err();
            assert!(error.partly);
            assert_eq!(error.error.kind(), ErrorKind::CancelledByPerson);
            let units: Vec<_> = window
                .received()
                .into_iter()
                .filter_map(|event| match event {
                    Received::Char(c) => Some(c),
                    _ => None,
                })
                .collect();
            assert!(!units.is_empty() && units.len() < 10, "{units:?}");
        });
    }

    /// Types into the window and checks that it got exactly that.
    fn types_exactly(window: Option<TestWindow>) {
        let Some(window) = window else {
            return;
        };
        std::thread::sleep(Duration::from_millis(300));
        let mut input = WindowsInput::new(window.hwnd());
        let (ox, oy) = input.origin().unwrap();
        input
            .deliver(&ScreenAction::Click {
                x: ox + 10,
                y: oy + 20,
                button: Button::Left,
                count: 1,
            })
            .unwrap();
        // SAFETY: bringing a window this test owns to the front.
        let _ = unsafe { SetForegroundWindow(HWND(window.hwnd() as *mut core::ffi::c_void)) };
        std::thread::sleep(Duration::from_millis(200));
        assert!(input.is_foreground().unwrap());

        // ASCII, Hangul and a surrogate pair.
        let text = "ab \u{d55c}\u{ae00} \u{1f600} 12";
        input
            .deliver(&ScreenAction::Type { text: text.into() })
            .unwrap();
        let units = text.encode_utf16().count();
        let chars = |r: &[Received]| -> Vec<u16> {
            r.iter()
                .filter_map(|e| match e {
                    Received::Char(c) => Some(*c),
                    _ => None,
                })
                .collect()
        };
        let got = wait_for(&window, |r| chars(r).len() >= units);
        assert_eq!(String::from_utf16_lossy(&chars(&got)), text);
    }

    // Real input, as above.
    #[test]
    fn a_hover_moves_and_a_drag_holds_the_button_to_its_end() {
        let _desktop = desktop();
        let Some(window) = TestWindow::create_topmost(200, 150, 320, 240, rgb(20, 30, 10)) else {
            return;
        };
        std::thread::sleep(Duration::from_millis(300));
        let mut input = WindowsInput::new(window.hwnd());
        let (ox, oy) = input.origin().unwrap();
        input
            .deliver(&ScreenAction::Hover {
                x: ox + 15,
                y: oy + 25,
            })
            .unwrap();
        let got = wait_for(&window, |r| r.contains(&Received::Moved(15, 25, false)));
        assert!(got.contains(&Received::Moved(15, 25, false)), "{got:?}");
        assert!(
            !input.person_input_since_last_check(),
            "our own input is not the person's"
        );

        input
            .deliver(&ScreenAction::Drag {
                x: ox + 20,
                y: oy + 30,
                to_x: ox + 200,
                to_y: oy + 120,
                button: Button::Left,
            })
            .unwrap();
        assert_eq!(input.cursor().unwrap(), (ox + 200, oy + 120));
        let got = wait_for(&window, |r| r.contains(&Received::LeftUp(200, 120)));
        let at = |e: &Received| got.iter().position(|r| r == e);
        let down = at(&Received::LeftDown(20, 30)).expect("pressed at the start");
        let up = at(&Received::LeftUp(200, 120)).expect("released at the end");
        let moves = got[down..up]
            .iter()
            .filter(|r| matches!(r, Received::Moved(_, _, true)))
            .count();
        assert!(moves >= 5, "{got:?}");
    }

    // Like X11: after the lease expires the pointer is not moved back; only the button
    // is released, where the pointer already is.
    #[test]
    fn expired_drag_releases_the_button_at_its_current_position() {
        let _desktop = desktop();
        let Some(window) = TestWindow::create_topmost(200, 150, 320, 240, rgb(20, 30, 10)) else {
            return;
        };
        if any_button_is_held() {
            eprintln!("mouse button already held; fixture not run");
            return;
        }
        std::thread::sleep(Duration::from_millis(300));
        let mut input = WindowsInput::new(window.hwnd());
        let (ox, oy) = input.origin().unwrap();
        input.set_delivery_deadline(Some(Instant::now() + Duration::from_millis(100)));
        let error = input
            .deliver(&ScreenAction::Drag {
                x: ox + 20,
                y: oy + 30,
                to_x: ox + 200,
                to_y: oy + 120,
                button: Button::Left,
            })
            .unwrap_err();
        assert_ne!(
            error.error.kind(),
            ErrorKind::CancelledByPerson,
            "other mouse or keyboard input arrived during the test (the person, or another \
             program): {}",
            error.error
        );
        assert!(error.partly);
        assert_eq!(
            error.error.kind(),
            ErrorKind::PermissionDenied,
            "{}",
            error.error
        );
        assert!(error.error.to_string().contains("lease expired"));
        let got = wait_for(&window, |r| {
            r.iter().any(|e| matches!(e, Received::LeftUp(..)))
        });
        let down = got
            .iter()
            .position(|e| *e == Received::LeftDown(20, 30))
            .unwrap_or_else(|| panic!("pressed at the start: {got:?}"));
        let up = got
            .iter()
            .position(|e| matches!(e, Received::LeftUp(..)))
            .unwrap_or_else(|| panic!("button release was received: {got:?}"));
        assert!(down < up, "{got:?}");
        let Received::LeftUp(ux, uy) = got[up] else {
            unreachable!()
        };
        let last = got[..up]
            .iter()
            .rev()
            .find_map(|e| match *e {
                Received::Moved(x, y, _) | Received::LeftDown(x, y) => Some((x, y)),
                _ => None,
            })
            .expect("a position before the release");
        assert_eq!((ux, uy), last, "released where the pointer was: {got:?}");
        if got[down..up]
            .iter()
            .any(|e| matches!(*e, Received::Moved(x, y, true) if (x, y) != (20, 30)))
        {
            assert_ne!((ux, uy), (20, 30), "not moved back to the start: {got:?}");
        }
        assert_eq!(input.cursor().unwrap(), (ox + ux, oy + uy));
        assert!(!any_button_is_held());
    }

    #[test]
    fn held_mouse_button_blocks_all_pointer_movement() {
        let _desktop = desktop();
        let Some(window) = TestWindow::create_topmost(200, 150, 320, 240, rgb(20, 30, 10)) else {
            return;
        };
        if any_button_is_held() {
            eprintln!("mouse button already held; fixture not run");
            return;
        }
        struct Release;
        impl Drop for Release {
            fn drop(&mut self) {
                let _ = send(&[mouse(0, 0, 0, MOUSEEVENTF_RIGHTUP)]);
            }
        }
        let mut input = WindowsInput::new(window.hwnd());
        let (ox, oy) = input.origin().unwrap();
        point_at(ox + 100, oy + 100).unwrap();
        // The preceding absolute move may still be in the Windows input queue.
        std::thread::sleep(Duration::from_millis(100));
        send(&[mouse(0, 0, 0, MOUSEEVENTF_RIGHTDOWN)]).unwrap();
        let _release = Release;
        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        while !any_button_is_held() {
            assert!(
                std::time::Instant::now() < deadline,
                "test button press was not observed"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        let initial = input.cursor().unwrap();
        for action in [
            ScreenAction::Hover {
                x: ox + 30,
                y: oy + 30,
            },
            ScreenAction::Scroll {
                x: ox + 30,
                y: oy + 30,
                dx: 0,
                dy: 1,
            },
            ScreenAction::Click {
                x: ox + 30,
                y: oy + 30,
                button: Button::Left,
                count: 1,
            },
            ScreenAction::Drag {
                x: ox + 30,
                y: oy + 30,
                to_x: ox + 80,
                to_y: oy + 80,
                button: Button::Left,
            },
        ] {
            let result = input.deliver(&action).unwrap_err();
            assert_eq!(result.error.kind(), ErrorKind::Busy);
            assert!(!result.partly);
            assert_eq!(input.cursor().unwrap(), initial);
        }
    }

    // Real input, as above. Another window appears over where the drag would end while
    // it travels (one already there goes under the window the press brings forward).
    #[test]
    fn a_drag_that_cannot_end_there_is_let_go_at_its_start() {
        let _desktop = desktop();
        let Some(window) = TestWindow::create_topmost(200, 150, 320, 240, rgb(10, 10, 40)) else {
            return;
        };
        std::thread::sleep(Duration::from_millis(300));
        let mut input = WindowsInput::new(window.hwnd());
        let (ox, oy) = input.origin().unwrap();
        let drag = std::thread::spawn(move || {
            input.deliver(&ScreenAction::Drag {
                x: ox + 20,
                y: oy + 30,
                to_x: ox + 260,
                to_y: oy + 30,
                button: Button::Left,
            })
        });
        wait_for(&window, |r| {
            r.iter().any(|e| matches!(e, Received::LeftDown(..)))
        });
        let Some(cover) = TestWindow::create_topmost(400, 150, 120, 240, rgb(40, 10, 10)) else {
            return;
        };
        // SAFETY: raising a window this test owns, above the one in front.
        let _ = unsafe {
            SetWindowPos(
                HWND(cover.hwnd() as *mut core::ffi::c_void),
                Some(HWND_TOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            )
        };
        let stopped = drag.join().unwrap().unwrap_err();
        assert!(stopped.partly);
        assert_eq!(stopped.error.kind(), ErrorKind::NotFocused);
        let got = wait_for(&window, |r| {
            r.iter().any(|e| matches!(e, Received::LeftUp(..)))
        });
        assert!(got.contains(&Received::LeftUp(20, 30)), "{got:?}");
        assert!(
            !cover
                .received()
                .iter()
                .any(|r| matches!(r, Received::LeftUp(..) | Received::LeftDown(..))),
            "{:?}",
            cover.received()
        );
    }

    // Moves the real cursor over the screens; it clicks nothing.
    #[test]
    fn the_cursor_lands_on_the_exact_pixel() {
        let _desktop = desktop();
        // SAFETY: plain system metric queries.
        let (vx, vy, vw, vh) = unsafe {
            (
                GetSystemMetrics(SM_XVIRTUALSCREEN),
                GetSystemMetrics(SM_YVIRTUALSCREEN),
                GetSystemMetrics(SM_CXVIRTUALSCREEN),
                GetSystemMetrics(SM_CYVIRTUALSCREEN),
            )
        };
        // The corners, and points spread over every monitor.
        let corners = [(0, 0), (vw - 1, 0), (0, vh - 1), (vw - 1, vh - 1)];
        let spread = (0..150).map(|i| ((i * 977) % vw, (i * 613) % vh));
        let mut input = WindowsInput::new(0);
        let (mut tried, mut off) = (0, Vec::new());
        for (x, y) in corners.into_iter().chain(spread) {
            let (x, y) = (vx + x, vy + y);
            // SAFETY: a query for the monitor at a point.
            let monitor = unsafe { MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONULL) };
            if monitor.is_invalid() {
                continue;
            }
            // A scroll of no notches only moves the cursor.
            input
                .deliver(&ScreenAction::Scroll { x, y, dx: 0, dy: 0 })
                .unwrap();
            tried += 1;
            let got = input.cursor().unwrap();
            if got != (x, y) {
                off.push(((x, y), got));
            }
        }
        assert!(tried > 0, "no point on any monitor");
        assert!(off.is_empty(), "{} of {tried} off: {off:?}", off.len());
    }

    #[test]
    fn a_gone_window_has_no_origin() {
        let mut input = WindowsInput::new(0x7fff_fff0);
        assert_eq!(
            input.origin().unwrap_err().kind(),
            ErrorKind::StaleReference
        );
    }
}
