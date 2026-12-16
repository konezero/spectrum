//! The menus, drop-downs and other pop-ups of a window. Each is a top-level window of
//! its own, so capturing or clicking the window alone misses it.

use std::time::{Duration, Instant};

use spectrum_contracts::{ErrorKind, Frame, SpectrumError};
use windows::Win32::Foundation::{HWND, LPARAM, RECT};
use windows::Win32::Graphics::Dwm::{DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, FindWindowExW, GW_OWNER, GWL_STYLE, GetClassNameW, GetWindow, GetWindowLongW,
    GetWindowRect, GetWindowThreadProcessId, IsWindowVisible, WS_CAPTION, WS_POPUP,
};
use windows::core::{BOOL, PCWSTR, w};

use crate::CaptureSource;
use crate::targets::Bounds;
use crate::wgc::WgcSource;
use crate::windows_dpi::PhysicalDpi;

/// More owners than this between a pop-up and its window is not believed.
const MAX_POPUP_OWNERS: usize = 8;
/// The most pop-ups of one window that are listed; the topmost are kept.
pub const MAX_POPUPS: usize = 8;

/// One pop-up of a window, and where it is on the screen in physical pixels.
#[derive(Clone, Copy, Debug)]
pub struct Popup {
    pub id: u64,
    pub bounds: Bounds,
}

/// Whether `window` is a menu, drop-down or other pop-up of `target`, so what is meant
/// for `target` includes it. All of these must hold:
/// - it is a visible pop-up without a title bar (a dialog with one is its own target);
/// - `target` owns it, directly or through other windows;
/// - it is of `target`'s process or, for a UWP frame window, of the app that frame hosts.
///
/// The last rule matters because any process may give its own window a foreign owner.
pub(crate) fn popup_of(target: HWND, window: HWND) -> bool {
    // SAFETY: plain window queries; any handle value is accepted.
    unsafe {
        if window == target || !IsWindowVisible(window).as_bool() {
            return false;
        }
        let style = GetWindowLongW(window, GWL_STYLE) as u32;
        if style & WS_POPUP.0 == 0 || style & WS_CAPTION.0 == WS_CAPTION.0 {
            return false;
        }
        let mut current = window;
        let mut owned = false;
        for _ in 0..MAX_POPUP_OWNERS {
            match GetWindow(current, GW_OWNER) {
                Ok(owner) if owner == target => {
                    owned = true;
                    break;
                }
                Ok(owner) => current = owner,
                Err(_) => break,
            }
        }
        if !owned {
            return false;
        }
        let process = |window: HWND| {
            let mut pid = 0u32;
            GetWindowThreadProcessId(window, Some(&mut pid));
            pid
        };
        let pid = process(window);
        if pid == 0 {
            return false;
        }
        if pid == process(target) {
            return true;
        }
        let mut class = [0u16; 64];
        let len = GetClassNameW(target, &mut class).max(0) as usize;
        String::from_utf16_lossy(&class[..len]) == "ApplicationFrameWindow"
            && FindWindowExW(
                Some(target),
                None,
                w!("Windows.UI.Core.CoreWindow"),
                PCWSTR::null(),
            )
            .is_ok_and(|content| process(content) == pid)
    }
}

/// Where a window is drawn: its frame without the shadow, as its capture is.
fn bounds(window: HWND) -> Option<Bounds> {
    let mut rect = RECT::default();
    // SAFETY: a RECT out-pointer of the size passed; a stale handle gives an error.
    unsafe {
        DwmGetWindowAttribute(
            window,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&raw mut rect).cast(),
            size_of::<RECT>() as u32,
        )
        .or_else(|_| GetWindowRect(window, &raw mut rect))
    }
    .ok()?;
    let width = u32::try_from(rect.right.checked_sub(rect.left)?).ok()?;
    let height = u32::try_from(rect.bottom.checked_sub(rect.top)?).ok()?;
    (width > 0 && height > 0).then_some(Bounds {
        x: rect.left,
        y: rect.top,
        width,
        height,
    })
}

/// The pop-ups of the window `target`, the lowest first, as they are painted.
pub fn of_window(target: u64) -> Vec<Popup> {
    struct Search {
        target: HWND,
        found: Vec<Popup>,
    }
    unsafe extern "system" fn visit(window: HWND, state: LPARAM) -> BOOL {
        // SAFETY: `state` is the `Search` that outlives the enumeration below.
        let search = unsafe { &mut *(state.0 as *mut Search) };
        if popup_of(search.target, window)
            && let Some(bounds) = bounds(window)
        {
            search.found.push(Popup {
                id: window.0 as usize as u64,
                bounds,
            });
        }
        BOOL::from(search.found.len() < MAX_POPUPS)
    }
    let Ok(_dpi) = PhysicalDpi::enter() else {
        return Vec::new();
    };
    let mut search = Search {
        target: HWND(target as usize as *mut core::ffi::c_void),
        found: Vec::new(),
    };
    // SAFETY: the callback only uses `search` during this call. Stopping the
    // enumeration early is reported as an error, which changes nothing here.
    let _ = unsafe { EnumWindows(Some(visit), LPARAM(&raw mut search as isize)) };
    // Windows lists the topmost first.
    search.found.reverse();
    search.found
}

/// One frame of a pop-up alone, waiting at most `timeout` for it.
pub fn capture(popup: u64, timeout: Duration) -> Result<Frame, SpectrumError> {
    let mut source = WgcSource::connect_window(popup as isize)?;
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(frame) = source.poll_frame()? {
            return Ok(frame);
        }
        if Instant::now() >= deadline {
            return Err(SpectrumError::new(
                ErrorKind::Busy,
                "no frame of the pop-up arrived",
            ));
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}
