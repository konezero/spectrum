//! Input to an observed surface: actions, and the receipts that report their delivery.
//! See `docs/phase4-input-design.md`.
//!
//! Positions are in the surface's own pixels for one generation. A receipt reports
//! delivery, never a UI outcome; the frame ids it carries correlate the action with
//! observations and do not prove cause. Typed text appears in no receipt and in no
//! `Debug` output.

use std::fmt;

use crate::{ErrorKind, FrameId, Generation, MonotonicNanos, SurfaceId};

/// Unique per runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ActionId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Button {
    Left,
    Right,
    Middle,
}

/// A key on its own, or a key with modifiers. Text goes through `InputAction::Type`.
///
/// Only an allowed set can be built (see [`Key::parse`]): named keys, F1–F12 and Space
/// on their own, and Ctrl, Alt, Shift or Ctrl+Shift with a letter, a digit or one of
/// those keys. Letters and digits on their own are text. The Windows/Meta key, Ctrl+Alt
/// (and so Ctrl+Alt+Delete), Alt+Shift (a layout switch) and shortcuts the system
/// handles outside the window (Alt+F4, Alt+Tab, Alt+Escape, Ctrl+Escape,
/// Ctrl+Shift+Escape) are refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Key {
    modifiers: Modifiers,
    code: KeyCode,
}

/// Modifiers held around a key. Only Ctrl, Alt, Shift and Ctrl+Shift are ever set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Modifiers {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
}

impl Modifiers {
    pub fn is_empty(self) -> bool {
        !(self.ctrl || self.alt || self.shift)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyCode {
    /// A physical letter key, `A` through `Z`. Only with a modifier.
    Letter(u8),
    /// A physical digit key on the main row, `0` through `9`. Only with a modifier.
    Digit(u8),
    /// F1 through F12.
    Function(u8),
    Enter,
    Tab,
    Escape,
    Backspace,
    Delete,
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    PageUp,
    PageDown,
    Space,
}

impl Key {
    pub const ENTER: Key = Key::plain(KeyCode::Enter);

    const fn plain(code: KeyCode) -> Key {
        Key {
            modifiers: Modifiers {
                ctrl: false,
                alt: false,
                shift: false,
            },
            code,
        }
    }

    /// The key if it is in the allowed set, or why it is not.
    pub fn new(modifiers: Modifiers, code: KeyCode) -> Result<Key, String> {
        match code {
            KeyCode::Letter(c) if !c.is_ascii_uppercase() => {
                return Err("a letter key must be A through Z".into());
            }
            KeyCode::Digit(c) if !c.is_ascii_digit() => {
                return Err("a digit key must be 0 through 9".into());
            }
            KeyCode::Function(n) if !(1..=12).contains(&n) => {
                return Err("function keys are F1 through F12".into());
            }
            _ => {}
        }
        let Modifiers { ctrl, alt, shift } = modifiers;
        if ctrl && alt {
            return Err("Ctrl+Alt combinations are not allowed".into());
        }
        if alt && shift {
            return Err("Alt+Shift combinations are not allowed".into());
        }
        if modifiers.is_empty() && matches!(code, KeyCode::Letter(_) | KeyCode::Digit(_)) {
            return Err("a letter or digit on its own is text: use type".into());
        }
        let system = match (ctrl, alt, shift, code) {
            (false, true, false, KeyCode::Function(4)) => Some("Alt+F4"),
            (false, true, false, KeyCode::Tab) => Some("Alt+Tab"),
            (false, true, false, KeyCode::Escape) => Some("Alt+Escape"),
            (true, false, false, KeyCode::Escape) => Some("Ctrl+Escape"),
            (true, false, true, KeyCode::Escape) => Some("Ctrl+Shift+Escape"),
            _ => None,
        };
        if let Some(name) = system {
            return Err(format!(
                "{name} is handled by the system outside the window and is not allowed"
            ));
        }
        Ok(Key { modifiers, code })
    }

    pub fn modifiers(self) -> Modifiers {
        self.modifiers
    }

    pub fn code(self) -> KeyCode {
        self.code
    }

    /// Parses `Name` or `Mod+...+Name`, case-insensitively: modifiers `Ctrl`
    /// (`Control`), `Alt` and `Shift`, each at most once; names Enter, Tab, Escape (Esc),
    /// Backspace, Delete, Up, Down, Left, Right, Home, End, PageUp, PageDown, Space,
    /// F1–F12, and with a modifier also a letter or digit. `Win`, `Meta`, `Super` and
    /// `Cmd` are refused.
    pub fn parse(name: &str) -> Result<Self, String> {
        let lower = name.to_ascii_lowercase();
        let mut parts: Vec<&str> = lower.split('+').collect();
        let base = parts.pop().unwrap_or_default();
        let mut modifiers = Modifiers::default();
        for part in parts {
            let slot = match part.trim() {
                "ctrl" | "control" => &mut modifiers.ctrl,
                "alt" => &mut modifiers.alt,
                "shift" => &mut modifiers.shift,
                "win" | "windows" | "meta" | "super" | "cmd" | "command" => {
                    return Err("the Windows/Meta key is not allowed".to_owned());
                }
                other => return Err(format!("unknown modifier {other:?}")),
            };
            if std::mem::replace(slot, true) {
                return Err("a modifier is repeated".to_owned());
            }
        }
        let code = match base.trim() {
            "enter" => KeyCode::Enter,
            "tab" => KeyCode::Tab,
            "escape" | "esc" => KeyCode::Escape,
            "backspace" => KeyCode::Backspace,
            "delete" => KeyCode::Delete,
            "up" => KeyCode::Up,
            "down" => KeyCode::Down,
            "left" => KeyCode::Left,
            "right" => KeyCode::Right,
            "home" => KeyCode::Home,
            "end" => KeyCode::End,
            "pageup" => KeyCode::PageUp,
            "pagedown" => KeyCode::PageDown,
            "space" => KeyCode::Space,
            "win" | "windows" | "meta" | "super" | "cmd" | "command" => {
                return Err("the Windows/Meta key is not allowed".to_owned());
            }
            other => match other.as_bytes() {
                [c] if c.is_ascii_lowercase() => KeyCode::Letter(c.to_ascii_uppercase()),
                [c] if c.is_ascii_digit() => KeyCode::Digit(*c),
                [b'f', rest @ ..] if !rest.is_empty() && rest.iter().all(u8::is_ascii_digit) => {
                    match other[1..].parse::<u8>() {
                        Ok(n) if (1..=12).contains(&n) && !other[1..].starts_with('0') => {
                            KeyCode::Function(n)
                        }
                        _ => return Err("function keys are F1 through F12".to_owned()),
                    }
                }
                _ => return Err("unknown key".to_owned()),
            },
        };
        Key::new(modifiers, code)
    }
}

#[cfg(test)]
mod key_tests {
    use super::{Key, KeyCode, Modifiers};

    fn with(ctrl: bool, alt: bool, shift: bool, code: KeyCode) -> Key {
        Key::new(Modifiers { ctrl, alt, shift }, code).unwrap()
    }

    #[test]
    fn parses_allowed_keys_and_chords() {
        let cases = [
            ("Enter", with(false, false, false, KeyCode::Enter)),
            ("esc", with(false, false, false, KeyCode::Escape)),
            ("Space", with(false, false, false, KeyCode::Space)),
            ("F1", with(false, false, false, KeyCode::Function(1))),
            ("f11", with(false, false, false, KeyCode::Function(11))),
            ("F12", with(false, false, false, KeyCode::Function(12))),
            ("Ctrl+f", with(true, false, false, KeyCode::Letter(b'F'))),
            ("CTRL+Z", with(true, false, false, KeyCode::Letter(b'Z'))),
            ("Control+1", with(true, false, false, KeyCode::Digit(b'1'))),
            (
                "Ctrl+Shift+N",
                with(true, false, true, KeyCode::Letter(b'N')),
            ),
            ("shift+ctrl+tab", with(true, false, true, KeyCode::Tab)),
            ("Alt+f", with(false, true, false, KeyCode::Letter(b'F'))),
            ("Alt+Enter", with(false, true, false, KeyCode::Enter)),
            ("Alt+Space", with(false, true, false, KeyCode::Space)),
            ("Alt+F", with(false, true, false, KeyCode::Letter(b'F'))),
            ("Shift+Tab", with(false, false, true, KeyCode::Tab)),
            ("Shift+F10", with(false, false, true, KeyCode::Function(10))),
            ("Shift+a", with(false, false, true, KeyCode::Letter(b'A'))),
            ("Ctrl+PageDown", with(true, false, false, KeyCode::PageDown)),
            ("Ctrl+F4", with(true, false, false, KeyCode::Function(4))),
        ];
        for (name, key) in cases {
            assert_eq!(Key::parse(name), Ok(key), "{name}");
        }
        assert_eq!(Key::parse("enter"), Ok(Key::ENTER));
    }

    #[test]
    fn refuses_keys_outside_the_allowed_set() {
        for invalid in [
            "",
            "ctrl+",
            "+",
            "a",
            "1",
            "ctrl+ff",
            "ctrl+한",
            "F0",
            "F01",
            "F13",
            "f",
            "Win",
            "Win+R",
            "Meta+a",
            "ctrl+alt+delete",
            "Ctrl+Alt+T",
            "Alt+Shift+Tab",
            "Alt+F4",
            "alt+tab",
            "Alt+Esc",
            "Ctrl+Escape",
            "Ctrl+Shift+Esc",
            "Ctrl+Ctrl+A",
            "Hyper+A",
            "ctrl+f+g",
        ] {
            assert!(Key::parse(invalid).is_err(), "{invalid:?} parsed");
        }
        assert!(Key::parse("Alt+F4").unwrap_err().contains("not allowed"));
        assert!(Key::parse("Win+R").unwrap_err().contains("Windows/Meta"));
        assert!(Key::parse("a").unwrap_err().contains("use type"));
    }

    #[test]
    fn constructor_checks_codes() {
        let ctrl = Modifiers {
            ctrl: true,
            ..Modifiers::default()
        };
        assert!(Key::new(ctrl, KeyCode::Letter(b'!')).is_err());
        assert!(Key::new(ctrl, KeyCode::Letter(b'a')).is_err());
        assert!(Key::new(ctrl, KeyCode::Digit(b'x')).is_err());
        assert!(Key::new(Modifiers::default(), KeyCode::Function(13)).is_err());
    }
}

/// An action on a surface, positions in its pixels.
#[derive(Clone, PartialEq)]
pub enum InputAction {
    /// Request foreground activation of the selected window.
    Focus,
    Click {
        x: f64,
        y: f64,
        button: Button,
        /// 1 for a click, 2 for a double click.
        count: u8,
    },
    /// Text, sent as characters (layout-independent). Never logged.
    Type {
        text: String,
    },
    Key {
        key: Key,
    },
    /// Wheel notches at a position: positive `dy` scrolls down, positive `dx` right.
    Scroll {
        x: f64,
        y: f64,
        dx: i32,
        dy: i32,
    },
    /// Moves the pointer to a point and leaves it there.
    Hover {
        x: f64,
        y: f64,
    },
    /// Presses a button at one point, moves with it held and releases it at another.
    Drag {
        x: f64,
        y: f64,
        to_x: f64,
        to_y: f64,
        button: Button,
    },
}

impl InputAction {
    pub fn kind(&self) -> &'static str {
        match self {
            InputAction::Focus => "focus",
            InputAction::Click { .. } => "click",
            InputAction::Type { .. } => "type",
            InputAction::Key { .. } => "key",
            InputAction::Scroll { .. } => "scroll",
            InputAction::Hover { .. } => "hover",
            InputAction::Drag { .. } => "drag",
        }
    }

    /// Where the action points, if it does; for a drag, where it starts.
    pub fn position(&self) -> Option<(f64, f64)> {
        match self {
            InputAction::Click { x, y, .. }
            | InputAction::Scroll { x, y, .. }
            | InputAction::Hover { x, y }
            | InputAction::Drag { x, y, .. } => Some((*x, *y)),
            InputAction::Type { .. } | InputAction::Key { .. } | InputAction::Focus => None,
        }
    }

    /// Where a drag ends.
    pub fn destination(&self) -> Option<(f64, f64)> {
        match self {
            InputAction::Drag { to_x, to_y, .. } => Some((*to_x, *to_y)),
            _ => None,
        }
    }
}

impl fmt::Debug for InputAction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            InputAction::Focus => write!(f, "Focus"),
            InputAction::Click {
                x,
                y,
                button,
                count,
            } => write!(f, "Click({x}, {y}, {button:?}, {count})"),
            InputAction::Type { text } => write!(f, "Type({} chars)", text.chars().count()),
            InputAction::Key { key } => write!(f, "Key({key:?})"),
            InputAction::Scroll { x, y, dx, dy } => write!(f, "Scroll({x}, {y}, {dx}, {dy})"),
            InputAction::Hover { x, y } => write!(f, "Hover({x}, {y})"),
            InputAction::Drag {
                x,
                y,
                to_x,
                to_y,
                button,
            } => write!(f, "Drag({x}, {y}, {to_x}, {to_y}, {button:?})"),
        }
    }
}

/// Whether the action was handed to the system.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeliveryStatus {
    /// Handed to the system. Not proof that the application acted on it.
    Sent,
    /// Stopped part-way: some of it reached the system, the rest was not sent. Only the
    /// frames after it show what arrived.
    Partial { kind: ErrorKind, detail: String },
    /// Nothing was sent.
    Refused { kind: ErrorKind, detail: String },
}

/// When an action was being sent, in the capture source's time, which frames' capture
/// times share.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sent {
    /// Just before the sending began.
    pub from: MonotonicNanos,
    /// Just after it ended.
    pub until: MonotonicNanos,
}

/// What happened to one action. Carries no typed text, only its length.
#[derive(Debug, Clone, PartialEq)]
pub struct Receipt {
    pub action: ActionId,
    pub kind: &'static str,
    /// The position in surface pixels, for click, scroll and hover; a drag's start.
    pub target: Option<(f64, f64)>,
    /// Where a drag was to end.
    pub to: Option<(f64, f64)>,
    /// Characters typed, for `type`.
    pub text_len: Option<usize>,
    pub surface: SurfaceId,
    pub generation: Generation,
    pub delivery: DeliveryStatus,
    /// The newest frame sampled before the action was handed to the delivery path.
    /// It may advance before the operating system receives any input event.
    pub frame_before: Option<FrameId>,
    /// The first frame after it, once one arrived.
    pub frame_after: Option<FrameId>,
    /// When it was sent, where whoever sent it could tell.
    pub sent: Option<Sent>,
}
