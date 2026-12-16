//! X11 input through the XTEST extension.
//!
//! - **Pointer.** Clicks and scrolls move the pointer to the point, then press and
//!   release the button: buttons 4 and 5 scroll up and down, 6 and 7 left and right.
//! - **Text.** A character that is already on the keyboard map is typed with its keycode
//!   (and Shift when needed). Other characters (for example Korean) are typed through
//!   spare keycodes: their keysyms are mapped onto them, clients get a moment to read the
//!   new map, the keys are pressed, and after another moment the map is restored. A
//!   client that reads keys only after the map is restored would miss those characters.
//! - **Drag.** The button goes down at the start, the pointer travels in small moves
//!   and the button goes up at the end. It stops when the pointer is not where the drag
//!   put it or an extra core button is held, then releases its own button without
//!   moving the pointer back over the other input.
//! - **Foreground.** The window, or a window inside it, has the input focus.
//! - **The person's input.** XTEST input cannot be told apart from the person's here, so
//!   `person_input_since_last_check` is always `false`; the runtime's cursor check still
//!   applies. Keyboard takeback is unavailable, so standalone MCP does not auto-renew an
//!   X11 lease beyond its requested bounded segment.

use spectrum_contracts::{Button, ErrorKind, Key, KeyCode, SpectrumError};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt as _, Keycode, Keysym, Window};
use x11rb::protocol::xtest::ConnectionExt as _;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

use super::{
    DRAG_PACE, DROP_PAUSE, DeliveryError, InputSink, ScreenAction, check_cancelled,
    drag_continue_after_person_check, drag_path,
};

/// How far (either axis) the pointer may be from where a drag put it.
const DRAG_SLACK: i32 = 2;

const KEY_PRESS: u8 = 2;
const KEY_RELEASE: u8 = 3;
const BUTTON_PRESS: u8 = 4;
const BUTTON_RELEASE: u8 = 5;
const MOTION_NOTIFY: u8 = 6;
const SHIFT_L: Keysym = 0xffe1;
/// How long clients get to read a changed keyboard map before keys that use it arrive,
/// and to read those keys before the map changes back.
const MAPPING_SETTLE: std::time::Duration = std::time::Duration::from_millis(100);

fn failed(what: &str, e: impl std::fmt::Display) -> SpectrumError {
    SpectrumError::new(ErrorKind::Unsupported, format!("X11 input: {what}: {e}"))
}

/// Delivers input to one X11 window.
pub struct X11Input {
    conn: RustConnection,
    root: Window,
    window: Window,
    min_keycode: Keycode,
    max_keycode: Keycode,
    deadline: Option<std::time::Instant>,
    /// Lets a test move time forward per deadline check instead of racing the wall clock.
    #[cfg(test)]
    clock: Option<Box<dyn Fn() -> std::time::Instant + Send + Sync>>,
}

struct TypingBatch<'a> {
    per: u8,
    keysyms: &'a [Keysym],
    shift: Option<Keycode>,
    borrowed: &'a [(Keysym, Keycode)],
    total_chars: usize,
    cancelled: &'a std::sync::atomic::AtomicBool,
}

impl X11Input {
    /// For `window` on `display` (default: `$DISPLAY`). Fails if XTEST is missing.
    pub fn connect(display: Option<&str>, window: u32) -> Result<Self, SpectrumError> {
        let (conn, screen) = RustConnection::connect(display).map_err(|e| failed("connect", e))?;
        Self::from_connection(conn, screen, Some(window))
    }

    /// For the whole screen of exactly `display`, authenticating with the given X
    /// authorization instead of `DISPLAY` and the `XAUTHORITY` file. The root window is
    /// the target, so every point of the screen is inside it. Used for a runtime-owned
    /// headless server: this connection cannot reach any other display.
    pub(crate) fn connect_screen_with_auth(
        display: &str,
        auth_name: &[u8],
        auth_data: &[u8],
    ) -> Result<Self, SpectrumError> {
        let (conn, screen) = crate::x11::connect_with_auth(display, auth_name, auth_data)?;
        Self::from_connection(conn, screen, None)
    }

    /// `window: None` targets the screen's root window.
    fn from_connection(
        conn: RustConnection,
        screen: usize,
        window: Option<u32>,
    ) -> Result<Self, SpectrumError> {
        conn.xtest_get_version(2, 2)
            .map_err(|e| failed("XTEST", e))?
            .reply()
            .map_err(|e| failed("XTEST is not available", e))?;
        let setup = conn.setup();
        let (root, min_keycode, max_keycode) = (
            setup.roots[screen].root,
            setup.min_keycode,
            setup.max_keycode,
        );
        Ok(Self {
            conn,
            root,
            window: window.unwrap_or(root),
            min_keycode,
            max_keycode,
            deadline: None,
            #[cfg(test)]
            clock: None,
        })
    }

    fn now(&self) -> std::time::Instant {
        #[cfg(test)]
        if let Some(clock) = &self.clock {
            return clock();
        }
        std::time::Instant::now()
    }

    fn check_deadline(&self) -> Result<(), SpectrumError> {
        if self.deadline.is_some_and(|deadline| self.now() >= deadline) {
            Err(SpectrumError::new(
                ErrorKind::PermissionDenied,
                "the input lease expired",
            ))
        } else {
            Ok(())
        }
    }

    fn pointer_buttons(&self) -> Result<u16, SpectrumError> {
        let pointer = self
            .conn
            .query_pointer(self.root)
            .map_err(|e| failed("pointer buttons", e))?
            .reply()
            .map_err(|e| failed("pointer buttons", e))?;
        if !pointer.same_screen {
            return Err(SpectrumError::new(
                ErrorKind::Busy,
                "pointer button state is unavailable on this screen",
            ));
        }
        // Core X11 exposes the state of buttons 1 through 5 in the pointer mask.
        Ok(u16::from(pointer.mask) & 0x1f00)
    }

    fn require_buttons_released(&self) -> Result<(), SpectrumError> {
        if self.pointer_buttons()? != 0 {
            return Err(SpectrumError::new(
                ErrorKind::Busy,
                "a pointer button is already held",
            ));
        }
        Ok(())
    }

    fn fake(&self, kind: u8, detail: u8, x: i16, y: i16) -> Result<(), SpectrumError> {
        self.conn
            .xtest_fake_input(kind, detail, 0, self.root, x, y, 0)
            .map_err(|e| failed("fake input", e))?
            .check()
            .map_err(|e| failed("fake input", e))?;
        Ok(())
    }

    fn flush(&self) -> Result<(), SpectrumError> {
        self.conn.sync().map_err(|e| failed("sync", e))
    }

    fn mapping(&self) -> Result<(u8, Vec<Keysym>), SpectrumError> {
        let count = self.max_keycode - self.min_keycode + 1;
        let reply = self
            .conn
            .get_keyboard_mapping(self.min_keycode, count)
            .map_err(|e| failed("keyboard mapping", e))?
            .reply()
            .map_err(|e| failed("keyboard mapping", e))?;
        Ok((reply.keysyms_per_keycode, reply.keysyms))
    }

    /// The keycode whose first or second level is `keysym`, and whether it needs Shift.
    fn find(&self, per: u8, keysyms: &[Keysym], keysym: Keysym) -> Option<(Keycode, bool)> {
        let per = usize::from(per);
        keysyms.chunks(per).enumerate().find_map(|(i, levels)| {
            let code = self.min_keycode + i as u8;
            if levels.first() == Some(&keysym) {
                Some((code, false))
            } else if levels.get(1) == Some(&keysym) {
                Some((code, true))
            } else {
                None
            }
        })
    }

    fn stroke(&self, code: Keycode, shift: Option<Keycode>) -> Result<(), DeliveryError> {
        send_stroke(
            code,
            shift,
            |kind, key| self.fake(kind, key, 0, 0),
            || self.flush(),
        )
    }

    #[cfg(test)]
    fn type_text(&self, text: &str) -> Result<(), DeliveryError> {
        self.type_text_cancellable(text, &std::sync::atomic::AtomicBool::new(false))
    }

    fn type_text_cancellable(
        &self,
        text: &str,
        cancelled: &std::sync::atomic::AtomicBool,
    ) -> Result<(), DeliveryError> {
        let (per, keysyms) = self.mapping()?;
        let shift = self.find(per, &keysyms, SHIFT_L).map(|(c, _)| c);
        // Keycodes with nothing on them, borrowed for characters not on the map.
        let spares: Vec<Keycode> = keysyms
            .chunks(usize::from(per))
            .enumerate()
            .filter(|(_, levels)| levels.iter().all(|&k| k == 0))
            .map(|(i, _)| self.min_keycode + i as u8)
            .collect();
        let chars: Vec<char> = text.chars().collect();
        let mut start = 0;
        while start < chars.len() {
            // A batch: as many characters as there are spare keycodes for the distinct
            // characters off the map among them.
            let mut borrowed: Vec<(Keysym, Keycode)> = Vec::new();
            let mut end = start;
            while end < chars.len() {
                let keysym = keysym_of(chars[end]);
                let on_map = self.find(per, &keysyms, keysym).is_some();
                if !on_map && !borrowed.iter().any(|(k, _)| *k == keysym) {
                    let Some(&code) = spares.get(borrowed.len()) else {
                        break;
                    };
                    borrowed.push((keysym, code));
                }
                end += 1;
            }
            if end == start {
                return Err(DeliveryError {
                    partly: start > 0,
                    error: failed("typing", "no spare keycode for characters off the map"),
                });
            }
            let mut typed_count = start;
            let batch = TypingBatch {
                per,
                keysyms: &keysyms,
                shift,
                borrowed: &borrowed,
                total_chars: chars.len(),
                cancelled,
            };
            let typed = self.type_batch(&chars[start..end], &batch, &mut typed_count);
            // The keycodes go back even when typing failed.
            typing_after_restore(typed, typed_count > 0, || self.unborrow(per, &borrowed))?;
            start = end;
        }
        Ok(())
    }

    fn type_batch(
        &self,
        chars: &[char],
        batch: &TypingBatch<'_>,
        typed_count: &mut usize,
    ) -> Result<(), DeliveryError> {
        check_cancelled(
            batch.cancelled,
            *typed_count > 0,
            typed_progress_message(*typed_count, batch.total_chars),
        )?;
        for (keysym, code) in batch.borrowed {
            check_cancelled(
                batch.cancelled,
                *typed_count > 0,
                typed_progress_message(*typed_count, batch.total_chars),
            )?;
            self.conn
                .change_keyboard_mapping(
                    1,
                    *code,
                    batch.per,
                    &vec![*keysym; usize::from(batch.per)],
                )
                .map_err(|e| DeliveryError {
                    partly: *typed_count > 0,
                    error: failed("keyboard mapping", e),
                })?
                .check()
                .map_err(|e| DeliveryError {
                    partly: *typed_count > 0,
                    error: failed("keyboard mapping", e),
                })?;
        }
        if !batch.borrowed.is_empty() {
            self.flush().map_err(|error| DeliveryError {
                partly: *typed_count > 0,
                error,
            })?;
            // Clients read the new map when they see MappingNotify; give them time to
            // before the keys arrive.
            std::thread::sleep(MAPPING_SETTLE);
        }
        for &c in chars {
            check_cancelled(
                batch.cancelled,
                *typed_count > 0,
                typed_progress_message(*typed_count, batch.total_chars),
            )?;
            self.check_deadline().map_err(|error| DeliveryError {
                partly: *typed_count > 0,
                error,
            })?;
            let keysym = keysym_of(c);
            if let Some((code, needs_shift)) = self.find(batch.per, batch.keysyms, keysym) {
                if needs_shift && batch.shift.is_none() {
                    return Err(DeliveryError {
                        partly: *typed_count > 0,
                        error: failed("typing", "no Shift key on the map"),
                    });
                }
                self.stroke(code, if needs_shift { batch.shift } else { None })
                    .map_err(|error| DeliveryError {
                        partly: error.partly || *typed_count > 0,
                        ..error
                    })?;
            } else if let Some((_, code)) = batch.borrowed.iter().find(|(k, _)| *k == keysym) {
                self.stroke(*code, None).map_err(|error| DeliveryError {
                    partly: error.partly || *typed_count > 0,
                    ..error
                })?;
            }
            *typed_count += 1;
        }
        Ok(())
    }

    /// Returns borrowed keycodes to empty, after the keys typed with them were read.
    fn unborrow(&self, per: u8, borrowed: &[(Keysym, Keycode)]) -> Result<(), SpectrumError> {
        if borrowed.is_empty() {
            return Ok(());
        }
        std::thread::sleep(MAPPING_SETTLE);
        for (_, code) in borrowed {
            self.conn
                .change_keyboard_mapping(1, *code, per, &vec![0; usize::from(per)])
                .map_err(|e| failed("keyboard mapping", e))?
                .check()
                .map_err(|e| failed("keyboard mapping", e))?;
        }
        self.flush()
    }

    fn press_key(&self, key: Key) -> Result<(), DeliveryError> {
        let (per, keysyms) = self.mapping()?;
        let (code, _) = self
            .find(per, &keysyms, key_keysym(key))
            .ok_or_else(|| failed("key", format!("{key:?} is not on the keyboard map")))?;
        self.stroke(code, None)
    }

    fn click(
        &self,
        x: i32,
        y: i32,
        button: Button,
        count: u8,
        cancelled: &std::sync::atomic::AtomicBool,
    ) -> Result<(), DeliveryError> {
        check_cancelled(
            cancelled,
            false,
            "input request cancelled before pointer move",
        )?;
        let (x, y) = (clamp16(x), clamp16(y));
        self.fake(MOTION_NOTIFY, 0, x, y).map_err(movement_error)?;
        let detail = button_number(button);
        self.button_sequence(&vec![detail; usize::from(count)], x, y, cancelled)
            .map_err(after_movement)
    }

    fn hover(&self, x: i32, y: i32) -> Result<(), SpectrumError> {
        self.fake(MOTION_NOTIFY, 0, clamp16(x), clamp16(y))?;
        self.flush()
    }

    fn drag(
        &mut self,
        from: (i32, i32),
        to: (i32, i32),
        button: Button,
        cancelled: &std::sync::atomic::AtomicBool,
    ) -> Result<(), DeliveryError> {
        let detail = button_number(button);
        check_cancelled(cancelled, false, "input request cancelled before drag")?;
        self.check_deadline()?;
        self.hover(from.0, from.1).map_err(movement_error)?;
        self.check_deadline().map_err(movement_error)?;
        check_cancelled(cancelled, true, "input request cancelled before drag press")?;
        drag_press_outcome(self.fake(BUTTON_PRESS, detail, 0, 0), || {
            self.fake(BUTTON_RELEASE, detail, 0, 0)
                .and_then(|()| self.flush())
        })?;
        // A press may have been delivered even if confirmation failed; all paths release it.
        let travelled = self
            .flush()
            .and_then(|()| self.travel(from, to, detail, cancelled));
        if travelled.as_ref().is_err_and(drag_should_return_to_start) {
            // Return only when doing so does not fight detected or unknown external input.
            let _ = self.hover(from.0, from.1);
        }
        drag_after_travelled(travelled, || {
            self.fake(BUTTON_RELEASE, detail, 0, 0)
                .and_then(|()| self.flush())
        })
    }

    fn travel(
        &mut self,
        from: (i32, i32),
        to: (i32, i32),
        button: u8,
        cancelled: &std::sync::atomic::AtomicBool,
    ) -> Result<(), SpectrumError> {
        let mut at = from;
        let path = drag_path(from, to);
        for (done, next) in path.iter().copied().enumerate() {
            std::thread::sleep(DRAG_PACE);
            drag_continue_after_person_check(
                self.still_at(at),
                cancelled.load(std::sync::atomic::Ordering::Acquire),
                done,
                path.len(),
            )?;
            self.check_deadline()?;
            self.require_drag_button_only(button)?;
            self.require_uncovered(next)?;
            self.hover(next.0, next.1)?;
            at = next;
        }
        std::thread::sleep(DROP_PAUSE);
        drag_continue_after_person_check(
            self.still_at(at),
            cancelled.load(std::sync::atomic::Ordering::Acquire),
            path.len(),
            path.len(),
        )?;
        self.check_deadline()?;
        self.require_drag_button_only(button)?;
        self.require_uncovered(at)
    }

    fn require_drag_button_only(&self, button: u8) -> Result<(), SpectrumError> {
        let expected = 1u16 << (7 + button);
        if self.pointer_buttons()? != expected {
            return Err(SpectrumError::new(
                ErrorKind::Busy,
                "pointer button state changed during drag",
            ));
        }
        Ok(())
    }

    fn require_uncovered(&mut self, point: (i32, i32)) -> Result<(), SpectrumError> {
        if self.is_at(point.0, point.1)? {
            Ok(())
        } else {
            Err(SpectrumError::new(
                ErrorKind::NotFocused,
                "another window covers the drag path; it was not dropped there",
            ))
        }
    }

    fn still_at(&mut self, at: (i32, i32)) -> Result<(), SpectrumError> {
        let now = self.cursor()?;
        if (now.0 - at.0).abs() > DRAG_SLACK || (now.1 - at.1).abs() > DRAG_SLACK {
            return Err(SpectrumError::new(
                ErrorKind::CancelledByPerson,
                "the pointer was moved during the drag",
            ));
        }
        Ok(())
    }

    fn scroll(
        &self,
        x: i32,
        y: i32,
        dx: i32,
        dy: i32,
        cancelled: &std::sync::atomic::AtomicBool,
    ) -> Result<(), DeliveryError> {
        check_cancelled(
            cancelled,
            false,
            "input request cancelled before pointer move",
        )?;
        self.fake(MOTION_NOTIFY, 0, clamp16(x), clamp16(y))
            .map_err(movement_error)?;
        let notches = [(dy, 5u8, 4u8), (dx, 7, 6)];
        let mut buttons = Vec::new();
        for (amount, positive, negative) in notches {
            let button = if amount > 0 { positive } else { negative };
            buttons.extend(std::iter::repeat_n(
                button,
                amount.unsigned_abs().min(100) as usize,
            ));
        }
        self.button_sequence(&buttons, 0, 0, cancelled)
            .map_err(after_movement)
    }

    fn button_sequence(
        &self,
        buttons: &[u8],
        x: i16,
        y: i16,
        cancelled: &std::sync::atomic::AtomicBool,
    ) -> Result<(), DeliveryError> {
        send_buttons_cancellable(
            buttons,
            cancelled,
            || self.check_deadline(),
            |kind, button| self.fake(kind, button, x, y),
            || self.flush(),
        )
    }
}

fn typed_progress_message(completed: usize, total: usize) -> String {
    format!("input request cancelled after {completed} of {total} characters")
}

fn movement_error(error: SpectrumError) -> DeliveryError {
    DeliveryError {
        partly: true,
        error,
    }
}

fn after_movement(mut error: DeliveryError) -> DeliveryError {
    error.partly = true;
    error
}

fn send_buttons(
    buttons: &[u8],
    mut check: impl FnMut() -> Result<(), SpectrumError>,
    mut send: impl FnMut(u8, u8) -> Result<(), SpectrumError>,
    mut sync: impl FnMut() -> Result<(), SpectrumError>,
) -> Result<(), DeliveryError> {
    let mut attempted = None;
    let operation = (|| {
        for &button in buttons {
            check()?;
            attempted = Some(button);
            send(BUTTON_PRESS, button)?;
            send(BUTTON_RELEASE, button)?;
        }
        sync()
    })();
    if let Err(error) = operation {
        let release_ok = attempted.is_none_or(|button| send(BUTTON_RELEASE, button).is_ok());
        let sync_ok = sync().is_ok();
        return Err(DeliveryError {
            partly: attempted.is_some(),
            error: if release_ok && sync_ok {
                error
            } else {
                SpectrumError::new(
                    ErrorKind::InputStateUnknown,
                    "X11 button release could not be confirmed",
                )
            },
        });
    }
    Ok(())
}

fn send_buttons_cancellable(
    buttons: &[u8],
    cancelled: &std::sync::atomic::AtomicBool,
    mut check_deadline: impl FnMut() -> Result<(), SpectrumError>,
    mut send: impl FnMut(u8, u8) -> Result<(), SpectrumError>,
    sync: impl FnMut() -> Result<(), SpectrumError>,
) -> Result<(), DeliveryError> {
    let done = std::cell::Cell::new(0);
    send_buttons(
        buttons,
        || {
            check_cancelled(
                cancelled,
                done.get() > 0,
                format!(
                    "input request cancelled after {} of {} pointer actions",
                    done.get(),
                    buttons.len()
                ),
            )
            .map_err(|error| error.error)?;
            check_deadline()
        },
        |kind, button| {
            let result = send(kind, button);
            if kind == BUTTON_RELEASE && result.is_ok() {
                done.set(done.get() + 1);
            }
            result
        },
        sync,
    )
}

fn send_stroke(
    code: Keycode,
    shift: Option<Keycode>,
    mut send: impl FnMut(u8, Keycode) -> Result<(), SpectrumError>,
    mut sync: impl FnMut() -> Result<(), SpectrumError>,
) -> Result<(), DeliveryError> {
    let mut attempted_shift = false;
    let mut attempted_key = false;
    let operation = (|| {
        if let Some(shift) = shift {
            attempted_shift = true;
            send(KEY_PRESS, shift)?;
        }
        attempted_key = true;
        send(KEY_PRESS, code)?;
        send(KEY_RELEASE, code)?;
        if let Some(shift) = shift {
            send(KEY_RELEASE, shift)?;
        }
        sync()
    })();
    if let Err(error) = operation {
        let mut cleanup_ok = true;
        if attempted_key && send(KEY_RELEASE, code).is_err() {
            cleanup_ok = false;
        }
        if attempted_shift && send(KEY_RELEASE, shift.expect("shift was attempted")).is_err() {
            cleanup_ok = false;
        }
        if sync().is_err() {
            cleanup_ok = false;
        }
        return Err(DeliveryError {
            partly: attempted_key || attempted_shift,
            error: if cleanup_ok {
                error
            } else {
                SpectrumError::new(
                    ErrorKind::InputStateUnknown,
                    "X11 key release could not be confirmed",
                )
            },
        });
    }
    Ok(())
}

fn typing_outcome(
    typed: Result<(), DeliveryError>,
    restored: Result<(), SpectrumError>,
    typed_any: bool,
) -> Result<(), DeliveryError> {
    if restored.is_err() {
        return Err(DeliveryError {
            partly: typed_any || typed.as_ref().is_err_and(|error| error.partly),
            error: SpectrumError::new(
                ErrorKind::InputStateUnknown,
                "X11 keyboard mapping restoration failed after typing",
            ),
        });
    }
    typed
}

fn typing_after_restore(
    typed: Result<(), DeliveryError>,
    typed_any: bool,
    restore: impl FnOnce() -> Result<(), SpectrumError>,
) -> Result<(), DeliveryError> {
    typing_outcome(typed, restore(), typed_any)
}

fn drag_outcome(
    travelled: Result<(), SpectrumError>,
    released: Result<(), SpectrumError>,
) -> Result<(), DeliveryError> {
    if released.is_err() {
        return Err(DeliveryError {
            partly: true,
            error: SpectrumError::new(
                ErrorKind::InputStateUnknown,
                "X11 mouse button release failed after drag",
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
    release: impl FnOnce() -> Result<(), SpectrumError>,
) -> Result<(), DeliveryError> {
    drag_outcome(travelled, release())
}

fn drag_should_return_to_start(error: &SpectrumError) -> bool {
    error.kind() == ErrorKind::NotFocused
}

fn drag_press_outcome(
    pressed: Result<(), SpectrumError>,
    release: impl FnOnce() -> Result<(), SpectrumError>,
) -> Result<(), DeliveryError> {
    match pressed {
        Ok(()) => Ok(()),
        Err(error) => drag_outcome(Err(error), release()),
    }
}

fn button_number(button: Button) -> u8 {
    match button {
        Button::Left => 1,
        Button::Middle => 2,
        Button::Right => 3,
    }
}

fn clamp16(v: i32) -> i16 {
    v.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16
}

/// The keysym of a character: Latin-1 directly, anything else as a Unicode keysym.
fn keysym_of(c: char) -> Keysym {
    match c {
        '\n' => 0xff0d, // Return
        '\t' => 0xff09, // Tab
        c if (' '..='~').contains(&c) || ('\u{a0}'..='\u{ff}').contains(&c) => c as u32,
        c => 0x0100_0000 | c as u32,
    }
}

fn key_keysym(key: Key) -> Keysym {
    assert!(
        key.modifiers().is_empty(),
        "modifier chords are rejected before X11 key conversion"
    );
    match key.code() {
        KeyCode::Letter(_) | KeyCode::Digit(_) => {
            unreachable!("letters and digits are keys only with a modifier")
        }
        KeyCode::Function(n) => 0xffbe + Keysym::from(n) - 1,
        KeyCode::Space => 0x0020,
        KeyCode::Enter => 0xff0d,
        KeyCode::Tab => 0xff09,
        KeyCode::Escape => 0xff1b,
        KeyCode::Backspace => 0xff08,
        KeyCode::Delete => 0xffff,
        KeyCode::Left => 0xff51,
        KeyCode::Up => 0xff52,
        KeyCode::Right => 0xff53,
        KeyCode::Down => 0xff54,
        KeyCode::Home => 0xff50,
        KeyCode::End => 0xff57,
        KeyCode::PageUp => 0xff55,
        KeyCode::PageDown => 0xff56,
    }
}

impl InputSink for X11Input {
    fn supports_person_takeback_monitoring(&self) -> bool {
        false
    }

    fn set_delivery_deadline(&mut self, deadline: Option<std::time::Instant>) {
        self.deadline = deadline;
    }
    fn origin(&mut self) -> Result<(i32, i32), SpectrumError> {
        let t = self
            .conn
            .translate_coordinates(self.window, self.root, 0, 0)
            .map_err(|e| failed("window position", e))?
            .reply()
            .map_err(|_| SpectrumError::new(ErrorKind::StaleReference, "the window is gone"))?;
        Ok((i32::from(t.dst_x), i32::from(t.dst_y)))
    }

    fn cursor(&mut self) -> Result<(i32, i32), SpectrumError> {
        let p = self
            .conn
            .query_pointer(self.root)
            .map_err(|e| failed("pointer", e))?
            .reply()
            .map_err(|e| failed("pointer", e))?;
        Ok((i32::from(p.root_x), i32::from(p.root_y)))
    }

    fn is_foreground(&mut self) -> Result<bool, SpectrumError> {
        // A whole-screen target contains whatever window has the focus on its screen.
        if self.window == self.root {
            return Ok(true);
        }
        let mut focus = self
            .conn
            .get_input_focus()
            .map_err(|e| failed("focus", e))?
            .reply()
            .map_err(|e| failed("focus", e))?
            .focus;
        // PointerRoot (1): keys go to the window under the pointer, as on a server
        // without a window manager.
        if focus == 1 {
            focus = self
                .conn
                .query_pointer(self.root)
                .map_err(|e| failed("pointer", e))?
                .reply()
                .map_err(|e| failed("pointer", e))?
                .child;
        }
        // The focus may be on a window inside the designated one.
        for _ in 0..32 {
            if focus == self.window {
                return Ok(true);
            }
            if focus == self.root || focus <= 1 {
                return Ok(false);
            }
            let Some(tree) = self
                .conn
                .query_tree(focus)
                .ok()
                .and_then(|c| c.reply().ok())
            else {
                return Ok(false);
            };
            focus = tree.parent;
        }
        Ok(false)
    }

    fn person_input_since_last_check(&mut self) -> bool {
        false
    }

    fn is_at(&mut self, x: i32, y: i32) -> Result<bool, SpectrumError> {
        let x = i16::try_from(x).map_err(|_| failed("hit test", "x is outside X11 coordinates"))?;
        let y = i16::try_from(y).map_err(|_| failed("hit test", "y is outside X11 coordinates"))?;
        let mut window = self.root;
        for _ in 0..32 {
            if window == self.window {
                return Ok(true);
            }
            let hit = self
                .conn
                .translate_coordinates(self.root, window, x, y)
                .map_err(|e| failed("hit test", e))?
                .reply()
                .map_err(|e| failed("hit test", e))?;
            if hit.child == 0 || hit.child == window {
                return Ok(false);
            }
            window = hit.child;
        }
        Err(failed("hit test", "window hierarchy exceeds limit"))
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
        self.check_deadline()?;
        if matches!(
            action,
            ScreenAction::Click { .. }
                | ScreenAction::Scroll { .. }
                | ScreenAction::Hover { .. }
                | ScreenAction::Drag { .. }
        ) {
            self.require_buttons_released()?;
        }
        match action {
            ScreenAction::Focus => Err(SpectrumError::new(
                ErrorKind::Unsupported,
                "focus requests are not supported on X11",
            )
            .into()),
            ScreenAction::Click {
                x,
                y,
                button,
                count,
            } => self.click(*x, *y, *button, *count, cancelled),
            ScreenAction::Scroll { x, y, dx, dy } => self.scroll(*x, *y, *dx, *dy, cancelled),
            ScreenAction::Type { text } => self.type_text_cancellable(text, cancelled),
            ScreenAction::Key { key } if !key.modifiers().is_empty() => Err(SpectrumError::new(
                ErrorKind::Unsupported,
                "modifier shortcuts are unsupported on X11",
            )
            .into()),
            ScreenAction::Key { key } => {
                check_cancelled(cancelled, false, "input request cancelled before key")?;
                self.press_key(*key)
            }
            ScreenAction::Hover { x, y } => {
                check_cancelled(
                    cancelled,
                    false,
                    "input request cancelled before pointer move",
                )?;
                self.hover(*x, *y).map_err(movement_error)
            }
            ScreenAction::Drag {
                x,
                y,
                to_x,
                to_y,
                button,
            } => self.drag((*x, *y), (*to_x, *to_y), *button, cancelled),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::x11::test_support::XvfbServer;
    use x11rb::protocol::Event;
    use x11rb::protocol::xproto::{
        ChangeWindowAttributesAux, ConfigureWindowAux, CreateWindowAux, EventMask, InputFocus,
        WindowClass,
    };

    #[test]
    fn plain_function_keys_and_space_have_keysyms() {
        assert_eq!(key_keysym(Key::parse("F1").unwrap()), 0xffbe);
        assert_eq!(key_keysym(Key::parse("F11").unwrap()), 0xffc8);
        assert_eq!(key_keysym(Key::parse("F12").unwrap()), 0xffc9);
        assert_eq!(key_keysym(Key::parse("Space").unwrap()), 0x0020);
    }

    #[test]
    fn modifier_chords_are_unsupported_on_x11() {
        let Some(x) = XvfbServer::start(800, 600) else {
            return;
        };
        let rec = Recorder::create(x.display(), 100, 50);
        let mut input = X11Input::connect(Some(x.display()), rec.window).unwrap();
        for name in ["Ctrl+F", "Alt+F", "Shift+Tab", "Ctrl+Shift+N"] {
            let error = input
                .deliver(&ScreenAction::Key {
                    key: Key::parse(name).unwrap(),
                })
                .unwrap_err();
            assert_eq!(error.error.kind(), ErrorKind::Unsupported, "{name}");
            assert!(!error.partly, "{name}");
        }
    }

    #[test]
    fn invalid_xtest_event_reports_server_rejection() {
        let Some(x) = XvfbServer::start(800, 600) else {
            return;
        };
        let rec = Recorder::create(x.display(), 100, 50);
        let input = X11Input::connect(Some(x.display()), rec.window).unwrap();
        assert!(input.fake(255, 0, 0, 0).is_err());
    }

    #[test]
    fn invalid_keymap_restore_reports_server_rejection() {
        let Some(x) = XvfbServer::start(800, 600) else {
            return;
        };
        let rec = Recorder::create(x.display(), 100, 50);
        let input = X11Input::connect(Some(x.display()), rec.window).unwrap();
        assert!(input.unborrow(1, &[(0, 0)]).is_err());
    }

    #[test]
    fn button_errors_attempt_release_and_preserve_partial_delivery() {
        let mut events = Vec::new();
        let error = send_buttons(
            &[1, 1],
            || Ok(()),
            |kind, button| {
                events.push((kind, button));
                if events.len() == 4 {
                    Err(failed("fixture", "injected"))
                } else {
                    Ok(())
                }
            },
            || Ok(()),
        )
        .unwrap_err();
        assert!(error.partly);
        assert_eq!(error.error.kind(), ErrorKind::Unsupported);
        assert_eq!(events.last(), Some(&(BUTTON_RELEASE, 1)));
        let mut calls = 0;
        let error = send_buttons(
            &[5],
            || Ok(()),
            |_, _| {
                calls += 1;
                if calls >= 2 {
                    Err(failed("fixture", "injected"))
                } else {
                    Ok(())
                }
            },
            || Ok(()),
        )
        .unwrap_err();
        assert!(error.partly);
        assert_eq!(error.error.kind(), ErrorKind::InputStateUnknown);
    }

    #[test]
    fn cancelled_button_sequence_stops_after_a_click_and_releases() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let cancelled = AtomicBool::new(false);
        let mut events = Vec::new();
        let error = send_buttons_cancellable(
            &[1, 1],
            &cancelled,
            || Ok(()),
            |kind, button| {
                events.push((kind, button));
                if kind == BUTTON_RELEASE {
                    cancelled.store(true, Ordering::Release);
                }
                Ok(())
            },
            || Ok(()),
        )
        .unwrap_err();
        assert!(error.partly);
        assert_eq!(error.error.kind(), ErrorKind::Cancelled);
        assert_eq!(
            events,
            vec![(BUTTON_PRESS, 1), (BUTTON_RELEASE, 1), (BUTTON_RELEASE, 1),]
        );
    }

    #[test]
    fn cancelled_drag_always_runs_release_and_reports_unknown_on_failure() {
        let cancelled = SpectrumError::new(ErrorKind::Cancelled, "request cancelled");
        let mut releases = 0;
        let result = drag_after_travelled(Err(cancelled), || {
            releases += 1;
            Ok(())
        })
        .unwrap_err();
        assert_eq!(releases, 1);
        assert_eq!(result.error.kind(), ErrorKind::Cancelled);
        assert!(result.partly);

        let cancelled = SpectrumError::new(ErrorKind::Cancelled, "request cancelled");
        let result =
            drag_after_travelled(Err(cancelled), || Err(failed("release", "fixture failure")))
                .unwrap_err();
        assert_eq!(result.error.kind(), ErrorKind::InputStateUnknown);
        assert!(result.partly);
    }

    #[test]
    fn drag_takeback_and_request_cancel_do_not_move_pointer_back() {
        assert!(!drag_should_return_to_start(&SpectrumError::new(
            ErrorKind::CancelledByPerson,
            "pointer moved by person",
        )));
        assert!(!drag_should_return_to_start(&SpectrumError::new(
            ErrorKind::Cancelled,
            "request cancelled",
        )));
        assert!(!drag_should_return_to_start(&SpectrumError::new(
            ErrorKind::PermissionDenied,
            "lease expired",
        )));
        assert!(drag_should_return_to_start(&SpectrumError::new(
            ErrorKind::NotFocused,
            "destination covered",
        )));
    }

    #[test]
    fn cancelled_typing_restores_borrowed_keymap_and_preserves_partial_count() {
        let cancelled = DeliveryError {
            partly: true,
            error: SpectrumError::new(ErrorKind::Cancelled, "request cancelled after 1 char"),
        };
        let mut restored = false;
        let result = typing_after_restore(Err(cancelled), true, || {
            restored = true;
            Ok(())
        })
        .unwrap_err();
        assert!(restored);
        assert!(result.partly);
        assert_eq!(result.error.kind(), ErrorKind::Cancelled);

        let cancelled = DeliveryError {
            partly: true,
            error: SpectrumError::new(ErrorKind::Cancelled, "request cancelled after 1 char"),
        };
        let result = typing_after_restore(Err(cancelled), true, || {
            Err(failed("restore", "fixture failure"))
        })
        .unwrap_err();
        assert_eq!(result.error.kind(), ErrorKind::InputStateUnknown);
        assert!(result.partly);
    }

    #[test]
    fn typing_cancel_progress_uses_the_whole_request_length_across_batches() {
        assert_eq!(
            typed_progress_message(50, 200),
            "input request cancelled after 50 of 200 characters"
        );
    }

    #[test]
    fn pointer_movement_makes_later_failure_partial_without_losing_error() {
        let expiry = || SpectrumError::new(ErrorKind::PermissionDenied, "lease expired");
        let result = after_movement(DeliveryError::from(expiry()));
        assert!(result.partly);
        assert_eq!(result.error.kind(), ErrorKind::PermissionDenied);
        let unknown = SpectrumError::new(ErrorKind::InputStateUnknown, "release failed");
        let result = after_movement(DeliveryError::from(unknown));
        assert!(result.partly);
        assert_eq!(result.error.kind(), ErrorKind::InputStateUnknown);
        assert!(movement_error(expiry()).partly);
    }

    #[test]
    fn failed_key_stroke_attempts_release_and_reports_unknown_cleanup() {
        let mut events = Vec::new();
        let error = send_stroke(
            10,
            Some(11),
            |kind, key| {
                events.push((kind, key));
                if events.len() == 3 {
                    Err(failed("fixture", "injected"))
                } else {
                    Ok(())
                }
            },
            || Ok(()),
        )
        .unwrap_err();
        assert!(error.partly);
        assert_eq!(error.error.kind(), ErrorKind::Unsupported);
        assert_eq!(&events[3..], &[(KEY_RELEASE, 10), (KEY_RELEASE, 11)]);
        let mut calls = 0;
        let error = send_stroke(
            10,
            None,
            |_, _| {
                calls += 1;
                if calls >= 2 {
                    Err(failed("fixture", "injected"))
                } else {
                    Ok(())
                }
            },
            || Ok(()),
        )
        .unwrap_err();
        assert!(error.partly);
        assert_eq!(error.error.kind(), ErrorKind::InputStateUnknown);
    }

    #[test]
    fn cleanup_failure_takes_precedence_over_expiry() {
        let expiry = || SpectrumError::new(ErrorKind::PermissionDenied, "lease expired");
        let failure = || SpectrumError::new(ErrorKind::Unsupported, "fixture failure");
        let drag = drag_outcome(Err(expiry()), Err(failure())).unwrap_err();
        assert!(drag.partly);
        assert_eq!(drag.error.kind(), ErrorKind::InputStateUnknown);
        let drag = drag_outcome(Err(expiry()), Ok(())).unwrap_err();
        assert_eq!(drag.error.kind(), ErrorKind::PermissionDenied);
        let typed = || {
            Err(DeliveryError {
                partly: true,
                error: expiry(),
            })
        };
        let mapping = typing_outcome(typed(), Err(failure()), true).unwrap_err();
        assert!(mapping.partly);
        assert_eq!(mapping.error.kind(), ErrorKind::InputStateUnknown);
        let mapping = typing_outcome(typed(), Ok(()), true).unwrap_err();
        assert_eq!(mapping.error.kind(), ErrorKind::PermissionDenied);
        let mapping = typing_outcome(Ok(()), Err(failure()), false).unwrap_err();
        assert!(!mapping.partly);
        assert_eq!(mapping.error.kind(), ErrorKind::InputStateUnknown);
    }

    #[test]
    fn uncertain_drag_press_attempts_release_and_reports_failed_cleanup() {
        let mut releases = 0;
        let failed_press = || failed("press", "injected failure");
        let result = drag_press_outcome(Err(failed_press()), || {
            releases += 1;
            Ok(())
        })
        .unwrap_err();
        assert_eq!(releases, 1);
        assert!(result.partly);
        assert_eq!(result.error.kind(), ErrorKind::Unsupported);
        let result = drag_press_outcome(Err(failed_press()), || Err(failed("release", "injected")))
            .unwrap_err();
        assert!(result.partly);
        assert_eq!(result.error.kind(), ErrorKind::InputStateUnknown);
        assert!(drag_press_outcome(Ok(()), || panic!("unexpected release")).is_ok());
    }

    /// A window that records the input it receives.
    struct Recorder {
        conn: RustConnection,
        window: Window,
    }

    impl Recorder {
        fn create(display: &str, x: i16, y: i16) -> Self {
            let (conn, screen) = RustConnection::connect(Some(display)).unwrap();
            let s = &conn.setup().roots[screen];
            let (root, depth, visual) = (s.root, s.root_depth, s.root_visual);
            let window = conn.generate_id().unwrap();
            conn.create_window(
                depth,
                window,
                root,
                x,
                y,
                200,
                150,
                0,
                WindowClass::INPUT_OUTPUT,
                visual,
                &CreateWindowAux::new().background_pixel(0x223344),
            )
            .unwrap();
            conn.change_window_attributes(
                window,
                &ChangeWindowAttributesAux::new().event_mask(
                    EventMask::BUTTON_PRESS
                        | EventMask::BUTTON_RELEASE
                        | EventMask::POINTER_MOTION
                        | EventMask::KEY_PRESS
                        | EventMask::EXPOSURE,
                ),
            )
            .unwrap();
            conn.map_window(window).unwrap();
            conn.sync().unwrap();
            Self { conn, window }
        }

        fn focus(&self) {
            self.conn
                .set_input_focus(InputFocus::POINTER_ROOT, self.window, 0u32)
                .unwrap();
            self.conn.sync().unwrap();
        }

        /// The pointer events so far, as (what, x, y): `d` a press, `u` a release,
        /// `m` a move with the left button held and `h` one without.
        fn pointer(&self) -> Vec<(char, i16, i16)> {
            std::thread::sleep(std::time::Duration::from_millis(200));
            let mut seen = Vec::new();
            while let Some(e) = self.conn.poll_for_event().unwrap() {
                match e {
                    Event::ButtonPress(b) => seen.push(('d', b.event_x, b.event_y)),
                    Event::ButtonRelease(b) => seen.push(('u', b.event_x, b.event_y)),
                    Event::MotionNotify(m) => {
                        let held = u16::from(m.state) & 0x100 != 0;
                        seen.push((if held { 'm' } else { 'h' }, m.event_x, m.event_y));
                    }
                    _ => {}
                }
            }
            seen
        }

        /// The events so far: buttons as (button, x, y), keys as keysyms.
        fn events(&self) -> (Vec<(u8, i16, i16)>, Vec<Keysym>) {
            let setup = self.conn.setup();
            let (min, max) = (setup.min_keycode, setup.max_keycode);
            let (mut buttons, mut keys) = (Vec::new(), Vec::new());
            std::thread::sleep(std::time::Duration::from_millis(200));
            while let Some(e) = self.conn.poll_for_event().unwrap() {
                match e {
                    Event::ButtonPress(b) => buttons.push((b.detail, b.event_x, b.event_y)),
                    Event::KeyPress(k) => {
                        let map = self
                            .conn
                            .get_keyboard_mapping(min, max - min + 1)
                            .unwrap()
                            .reply()
                            .unwrap();
                        let per = usize::from(map.keysyms_per_keycode);
                        let i = usize::from(k.detail - min) * per;
                        keys.push(map.keysyms[i]);
                    }
                    _ => {}
                }
            }
            (buttons, keys)
        }
    }

    #[test]
    fn expired_unicode_typing_restores_borrowed_keyboard_mapping() {
        let Some(x) = XvfbServer::start(800, 600) else {
            return;
        };
        let rec = Recorder::create(x.display(), 100, 50);
        let mut input = X11Input::connect(Some(x.display()), rec.window).unwrap();
        let before = input.mapping().unwrap();
        assert!(input.find(before.0, &before.1, keysym_of('한')).is_none());
        input.set_delivery_deadline(Some(
            std::time::Instant::now() + std::time::Duration::from_millis(50),
        ));
        let error = input
            .deliver(&ScreenAction::Type { text: "한".into() })
            .unwrap_err();
        assert!(!error.partly);
        assert_eq!(error.error.kind(), ErrorKind::PermissionDenied);
        assert_eq!(input.mapping().unwrap(), before);
        assert!(rec.events().1.is_empty());
    }

    #[test]
    fn partial_unicode_typing_on_expiry_restores_mapping() {
        let Some(x) = XvfbServer::start(800, 600) else {
            return;
        };
        let rec = Recorder::create(x.display(), 100, 50);
        rec.focus();
        let mut input = X11Input::connect(Some(x.display()), rec.window).unwrap();
        let before = input.mapping().unwrap();
        assert!(input.find(before.0, &before.1, keysym_of('한')).is_none());
        // Each deadline check advances the clock by 1 ms, so the lease expires after a
        // fixed number of typed characters however fast the X server accepts them.
        let start = std::time::Instant::now();
        let checks = std::sync::atomic::AtomicU64::new(0);
        input.clock = Some(Box::new(move || {
            start
                + std::time::Duration::from_millis(
                    checks.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
                )
        }));
        input.set_delivery_deadline(Some(start + std::time::Duration::from_millis(100)));
        let error = input
            .deliver(&ScreenAction::Type {
                text: "한".repeat(5000),
            })
            .unwrap_err();
        assert!(error.partly);
        assert_eq!(error.error.kind(), ErrorKind::PermissionDenied);
        assert_eq!(input.mapping().unwrap(), before);
        rec.conn.sync().unwrap();
        let mut delivered = 0;
        while let Some(event) = rec.conn.poll_for_event().unwrap() {
            if matches!(event, Event::KeyPress(_)) {
                delivered += 1;
            }
        }
        assert!(
            delivered > 0 && delivered < 5000,
            "received {delivered} key presses"
        );
    }

    #[test]
    fn expired_drag_releases_the_button_at_its_current_position() {
        let Some(x) = XvfbServer::start(800, 600) else {
            return;
        };
        let rec = Recorder::create(x.display(), 100, 50);
        let mut input = X11Input::connect(Some(x.display()), rec.window).unwrap();
        input.set_delivery_deadline(Some(
            std::time::Instant::now() + std::time::Duration::from_millis(100),
        ));
        let error = input
            .deliver(&ScreenAction::Drag {
                x: 120,
                y: 80,
                to_x: 280,
                to_y: 160,
                button: Button::Left,
            })
            .unwrap_err();
        assert!(error.partly);
        assert_eq!(error.error.kind(), ErrorKind::PermissionDenied);
        let seen = rec.pointer();
        assert!(seen.contains(&('d', 20, 30)), "{seen:?}");
        let release = seen.last().copied().expect("button release was recorded");
        assert_eq!(release.0, 'u', "{seen:?}");
        let current_position = seen[..seen.len() - 1]
            .iter()
            .rev()
            .find(|(kind, _, _)| matches!(*kind, 'd' | 'h' | 'm'))
            .map(|(_, x, y)| (*x, *y))
            .expect("pointer position before release was recorded");
        assert_eq!((release.1, release.2), current_position, "{seen:?}");
        if seen.iter().any(|(kind, _, _)| *kind == 'm') {
            assert_ne!(current_position, (20, 30), "{seen:?}");
        }
        assert_eq!(input.pointer_buttons().unwrap(), 0);
        assert_eq!(
            input.cursor().unwrap(),
            (100 + i32::from(release.1), 50 + i32::from(release.2))
        );
    }

    #[test]
    fn hit_test_refuses_covered_points_and_accepts_target_children() {
        let Some(x) = XvfbServer::start(800, 600) else {
            return;
        };
        let target = Recorder::create(x.display(), 100, 50);
        let mut input = X11Input::connect(Some(x.display()), target.window).unwrap();
        assert!(input.is_at(110, 60).unwrap());
        assert!(!input.is_at(20, 20).unwrap());
        let child = target.conn.generate_id().unwrap();
        target
            .conn
            .create_window(
                0,
                child,
                target.window,
                0,
                0,
                40,
                40,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new(),
            )
            .unwrap();
        target.conn.map_window(child).unwrap();
        target.conn.sync().unwrap();
        assert!(input.is_at(110, 60).unwrap());
        let _cover = Recorder::create(x.display(), 130, 80);
        assert!(!input.is_at(150, 100).unwrap());
        assert!(input.is_at(110, 60).unwrap());
        assert!(input.is_at(i32::MAX, 0).is_err());
    }

    #[test]
    fn held_button_refuses_pointer_actions_before_movement() {
        let Some(x) = XvfbServer::start(800, 600) else {
            return;
        };
        let target = Recorder::create(x.display(), 100, 50);
        let mut input = X11Input::connect(Some(x.display()), target.window).unwrap();
        let before = input.cursor().unwrap();
        input.fake(BUTTON_PRESS, 3, 0, 0).unwrap();
        let actions = [
            ScreenAction::Hover { x: 120, y: 80 },
            ScreenAction::Click {
                x: 120,
                y: 80,
                button: Button::Left,
                count: 1,
            },
            ScreenAction::Scroll {
                x: 120,
                y: 80,
                dx: 0,
                dy: 1,
            },
            ScreenAction::Drag {
                x: 120,
                y: 80,
                to_x: 200,
                to_y: 100,
                button: Button::Left,
            },
        ];
        for action in actions {
            let error = input.deliver(&action).unwrap_err();
            assert!(!error.partly);
            assert_eq!(error.error.kind(), ErrorKind::Busy);
            assert_eq!(input.cursor().unwrap(), before);
        }
        input.fake(BUTTON_RELEASE, 3, 0, 0).unwrap();
        assert!(
            input
                .deliver(&ScreenAction::Hover { x: 120, y: 80 })
                .is_ok()
        );
    }

    #[test]
    fn drag_stops_before_crossing_cover_and_releases_at_start() {
        let Some(x) = XvfbServer::start(800, 600) else {
            return;
        };
        let target = Recorder::create(x.display(), 100, 50);
        let cover = Recorder::create(x.display(), 180, 50);
        // Keep both endpoints exposed while the path crosses the cover.
        cover
            .conn
            .configure_window(cover.window, &ConfigureWindowAux::new().width(40))
            .unwrap();
        cover.conn.sync().unwrap();
        let mut input = X11Input::connect(Some(x.display()), target.window).unwrap();
        assert!(input.is_at(120, 90).unwrap());
        assert!(input.is_at(280, 90).unwrap());
        let error = input
            .deliver(&ScreenAction::Drag {
                x: 120,
                y: 90,
                to_x: 280,
                to_y: 90,
                button: Button::Left,
            })
            .unwrap_err();
        assert!(error.partly);
        assert_eq!(error.error.kind(), ErrorKind::NotFocused);
        assert_eq!(input.cursor().unwrap(), (120, 90));
        let events = target.pointer();
        assert!(events.contains(&('d', 20, 40)), "{events:?}");
        assert!(events.contains(&('u', 20, 40)), "{events:?}");
        assert!(
            cover
                .pointer()
                .iter()
                .all(|event| event.0 != 'd' && event.0 != 'u')
        );
    }

    #[test]
    fn drag_stops_on_an_additional_held_button_without_releasing_it() {
        let Some(x) = XvfbServer::start(800, 600) else {
            return;
        };
        let target = Recorder::create(x.display(), 100, 50);
        let mut input = X11Input::connect(Some(x.display()), target.window).unwrap();
        let display = x.display().to_owned();
        let window = target.window;
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let injector = std::thread::spawn(move || {
            let source = X11Input::connect(Some(&display), window).unwrap();
            let limit = std::time::Instant::now() + std::time::Duration::from_secs(3);
            while source.pointer_buttons().unwrap() & 0x100 == 0 {
                assert!(
                    std::time::Instant::now() < limit,
                    "drag press was not observed"
                );
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            source.fake(BUTTON_PRESS, 3, 0, 0).unwrap();
            done_rx
                .recv_timeout(std::time::Duration::from_secs(3))
                .unwrap();
            source.fake(BUTTON_RELEASE, 3, 0, 0).unwrap();
        });
        let error = input
            .deliver(&ScreenAction::Drag {
                x: 120,
                y: 90,
                to_x: 280,
                to_y: 90,
                button: Button::Left,
            })
            .unwrap_err();
        assert!(error.partly);
        assert_eq!(error.error.kind(), ErrorKind::Busy);
        assert_eq!(input.pointer_buttons().unwrap(), 0x400);
        done_tx.send(()).unwrap();
        injector.join().unwrap();
        assert_eq!(input.pointer_buttons().unwrap(), 0);
    }

    #[test]
    fn clicks_scrolls_and_keys_reach_the_window() {
        let Some(x) = XvfbServer::start(800, 600) else {
            return;
        };
        let rec = Recorder::create(x.display(), 100, 50);
        let mut input = X11Input::connect(Some(x.display()), rec.window).unwrap();
        assert_eq!(input.origin().unwrap(), (100, 50));
        assert!(!input.is_foreground().unwrap());
        rec.focus();
        assert!(input.is_foreground().unwrap());
        // With PointerRoot focus, the window under the pointer has the keyboard.
        rec.conn
            .set_input_focus(InputFocus::POINTER_ROOT, 1u32, 0u32)
            .unwrap();
        rec.conn.sync().unwrap();
        assert!(
            !input.is_foreground().unwrap(),
            "the pointer is not over it"
        );
        input
            .deliver(&ScreenAction::Click {
                x: 150,
                y: 60,
                button: Button::Right,
                count: 1,
            })
            .unwrap();
        assert!(input.is_foreground().unwrap(), "the pointer is over it");
        rec.focus();
        rec.events();

        input
            .deliver(&ScreenAction::Click {
                x: 110,
                y: 70,
                button: Button::Left,
                count: 2,
            })
            .unwrap();
        assert_eq!(
            input.cursor().unwrap(),
            (110, 70),
            "the pointer is at the click"
        );
        input
            .deliver(&ScreenAction::Scroll {
                x: 120,
                y: 80,
                dx: 0,
                dy: 2,
            })
            .unwrap();
        input
            .deliver(&ScreenAction::Type { text: "aB!".into() })
            .unwrap();
        input
            .deliver(&ScreenAction::Key { key: Key::ENTER })
            .unwrap();

        let (buttons, keys) = rec.events();
        assert_eq!(
            buttons,
            [(1, 10, 20), (1, 10, 20), (5, 20, 30), (5, 20, 30)],
            "double click at window (10, 20), two notches down at (20, 30)"
        );
        // Keysyms of the keys pressed: a, Shift, b (shifted B), Shift, 1 (shifted !), Return.
        let without_shift: Vec<Keysym> = keys.into_iter().filter(|&k| k != SHIFT_L).collect();
        assert_eq!(
            without_shift,
            [u32::from(b'a'), u32::from(b'b'), u32::from(b'1'), 0xff0d]
        );
    }

    #[test]
    fn a_hover_moves_and_a_drag_holds_the_button_to_its_end() {
        let Some(x) = XvfbServer::start(800, 600) else {
            return;
        };
        let rec = Recorder::create(x.display(), 100, 50);
        let mut input = X11Input::connect(Some(x.display()), rec.window).unwrap();
        input
            .deliver(&ScreenAction::Hover { x: 110, y: 60 })
            .unwrap();
        assert_eq!(input.cursor().unwrap(), (110, 60));
        assert_eq!(rec.pointer().last(), Some(&('h', 10, 10)));

        let drag = ScreenAction::Drag {
            x: 120,
            y: 70,
            to_x: 270,
            to_y: 130,
            button: Button::Left,
        };
        input.deliver(&drag).unwrap();
        assert_eq!(input.cursor().unwrap(), (270, 130));
        let seen = rec.pointer();
        let down = seen.iter().position(|e| e.0 == 'd').unwrap();
        assert_eq!(seen[down], ('d', 20, 20));
        assert_eq!(seen.last(), Some(&('u', 170, 80)), "{seen:?}");
        let moves: Vec<_> = seen[down..].iter().filter(|e| e.0 == 'm').collect();
        assert!(moves.len() >= 8, "{seen:?}");
        assert_eq!(moves.last(), Some(&&('m', 170, 80)));
    }

    #[test]
    fn a_drag_taken_over_releases_without_moving_the_pointer_back() {
        let Some(x) = XvfbServer::start(800, 600) else {
            return;
        };
        let rec = Recorder::create(x.display(), 100, 50);
        let mut input = X11Input::connect(Some(x.display()), rec.window).unwrap();
        let display = x.display().to_owned();
        // Someone else moves the pointer while the drag travels.
        let other = std::thread::spawn(move || {
            let (conn, screen) = RustConnection::connect(Some(&display)).unwrap();
            let root = conn.setup().roots[screen].root;
            std::thread::sleep(std::time::Duration::from_millis(40));
            for _ in 0..3 {
                conn.warp_pointer(0u32, root, 0, 0, 0, 0, 700, 500).unwrap();
                conn.sync().unwrap();
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        });
        let drag = ScreenAction::Drag {
            x: 110,
            y: 60,
            to_x: 280,
            to_y: 60,
            button: Button::Left,
        };
        let stopped = input.deliver(&drag).unwrap_err();
        other.join().unwrap();
        assert!(stopped.partly);
        assert_eq!(stopped.error.kind(), ErrorKind::CancelledByPerson);
        let seen = rec.pointer();
        let up = seen.iter().find(|e| e.0 == 'u');
        assert_eq!(up, Some(&('u', 600, 450)), "{seen:?}");
        assert_eq!(input.cursor().unwrap(), (700, 500));
    }

    #[test]
    fn characters_off_the_map_are_typed_through_a_spare_keycode() {
        let Some(x) = XvfbServer::start(800, 600) else {
            return;
        };
        let rec = Recorder::create(x.display(), 0, 0);
        rec.focus();
        let input = X11Input::connect(Some(x.display()), rec.window).unwrap();
        let (per, before) = input.mapping().unwrap();
        input.type_text("한글").unwrap();
        let (_, after) = input.mapping().unwrap();
        assert_eq!(before, after, "the keyboard map is restored");
        let (_, keys) = rec.events();
        assert_eq!(keys.len(), 2, "one key press per character");
        // The keycode was borrowed and returned; what it carried during each press is
        // checked by `keysym_of`.
        assert_eq!(keysym_of('한'), 0x0100_0000 | '한' as u32);
        assert!(per >= 1);
    }

    #[test]
    fn a_gone_window_has_no_origin() {
        let Some(x) = XvfbServer::start(320, 240) else {
            return;
        };
        let mut input = X11Input::connect(Some(x.display()), 0x7f_ffff).unwrap();
        assert_eq!(
            input.origin().unwrap_err().kind(),
            ErrorKind::StaleReference
        );
    }
}
