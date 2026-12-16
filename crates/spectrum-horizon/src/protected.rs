//! Windows that take no input from Spectrum: those of the Canvas app, where the person
//! answers for an LLM session (and will allow or refuse its tool requests). See "Canvas
//! windows take no input" in `docs/contracts.md`.
//!
//! - **Identity** is the file name of the window's process, `spectrum-canvas.exe`: of
//!   the window, of any window that owns it, and, for a WebView2 process, of the program
//!   that started it. Nothing has to be set by Canvas, so Canvas builds older than this
//!   check are covered. A renamed copy of Canvas is not.
//! - **Fail closed.** A window whose process or owner cannot be read, or a point with no
//!   window to be read, is refused.
//! - **Click-through windows** (layered and transparent, such as the Canvas overlay) are
//!   passed over, as mouse input passes through them.
//!
//! The checks happen just before input is sent; a window that appears between the two is
//! not caught.

use spectrum_contracts::{ErrorKind, SpectrumError};

use crate::input::{ScreenAction, drag_path};

/// The Canvas app's executable.
const CANVAS_IMAGE: &str = "spectrum-canvas.exe";
/// What every refusal's detail starts with, under `permission_denied`.
const REASON: &str = "canvas_window: ";
/// More owners, or click-through windows over one point, than this is not believed.
const MAX_WINDOWS: usize = 64;

/// A property of a window that could not be read.
pub(crate) struct Unreadable;

/// What the check asks the window system.
pub(crate) trait Desktop {
    /// The top-level window Windows finds at this screen point.
    fn window_at(&self, x: i32, y: i32) -> Option<u64>;
    /// Whether mouse input passes through the window.
    fn click_through(&self, window: u64) -> Option<bool>;
    /// The next visible top-level window under `window` whose rectangle holds the point.
    fn window_below(&self, window: u64, x: i32, y: i32) -> Option<u64>;
    fn owner(&self, window: u64) -> Result<Option<u64>, Unreadable>;
    /// The file name, lower case, of the program the window belongs to: its process, or
    /// for a WebView2 process the program that started it.
    fn program(&self, window: u64) -> Result<String, Unreadable>;
    /// The top-level window that receives keyboard input.
    fn foreground(&self) -> Option<u64>;
}

fn is_canvas() -> SpectrumError {
    refusal("that is a Spectrum Canvas window, which takes input only from the person")
}

fn unknown() -> SpectrumError {
    refusal("the window there cannot be identified, so it may be a Spectrum Canvas window")
}

fn refusal(why: &str) -> SpectrumError {
    SpectrumError::new(ErrorKind::PermissionDenied, format!("{REASON}{why}"))
}

/// Whether `error` is a refusal from this module.
pub(crate) fn is_refusal(error: &SpectrumError) -> bool {
    error.kind() == ErrorKind::PermissionDenied && error.detail().starts_with(REASON)
}

/// Refuses a Canvas window, or one owned by a Canvas window.
pub(crate) fn check_window(desktop: &dyn Desktop, window: u64) -> Result<(), SpectrumError> {
    let mut current = window;
    for _ in 0..MAX_WINDOWS {
        if desktop.program(current).map_err(|_| unknown())? == CANVAS_IMAGE {
            return Err(is_canvas());
        }
        match desktop.owner(current).map_err(|_| unknown())? {
            Some(owner) => current = owner,
            None => return Ok(()),
        }
    }
    Err(unknown())
}

/// Refuses a point where mouse input would reach a Canvas window.
pub(crate) fn check_point(desktop: &dyn Desktop, x: i32, y: i32) -> Result<(), SpectrumError> {
    let mut window = desktop.window_at(x, y).ok_or_else(unknown)?;
    for _ in 0..MAX_WINDOWS {
        if !desktop.click_through(window).ok_or_else(unknown)? {
            return check_window(desktop, window);
        }
        window = desktop.window_below(window, x, y).ok_or_else(unknown)?;
    }
    Err(unknown())
}

/// Refuses keyboard input while a Canvas window is in front.
pub(crate) fn check_foreground(desktop: &dyn Desktop) -> Result<(), SpectrumError> {
    check_window(desktop, desktop.foreground().ok_or_else(unknown)?)
}

/// Everything that must hold before any of `action` is sent. `target` is the window of a
/// window surface; a display surface has none.
pub(crate) fn check_action(
    desktop: &dyn Desktop,
    target: Option<u64>,
    action: &ScreenAction,
) -> Result<(), SpectrumError> {
    if let Some(window) = target {
        check_window(desktop, window)?;
    }
    match *action {
        ScreenAction::Focus => Ok(()),
        ScreenAction::Click { x, y, .. }
        | ScreenAction::Scroll { x, y, .. }
        | ScreenAction::Hover { x, y } => check_point(desktop, x, y),
        ScreenAction::Drag {
            x, y, to_x, to_y, ..
        } => std::iter::once((x, y))
            .chain(drag_path((x, y), (to_x, to_y)))
            .try_for_each(|(x, y)| check_point(desktop, x, y)),
        ScreenAction::Type { .. } | ScreenAction::Key { .. } => check_foreground(desktop),
    }
}

#[cfg(windows)]
pub(crate) use platform::Win32;

#[cfg(windows)]
mod platform {
    use super::{Desktop, Unreadable};
    use windows::Win32::Foundation::{CloseHandle, HWND, POINT, RECT};
    use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };
    use windows::Win32::System::Threading::{
        OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
        QueryFullProcessImageNameW,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        GA_ROOT, GW_HWNDNEXT, GWL_EXSTYLE, GetAncestor, GetForegroundWindow, GetWindow,
        GetWindowLongW, GetWindowRect, GetWindowThreadProcessId, IsWindow, IsWindowVisible,
        WS_EX_LAYERED, WS_EX_TRANSPARENT, WindowFromPoint,
    };
    use windows::core::PWSTR;

    /// The embedded browser Canvas draws with; its pop-ups are its own processes'.
    const WEBVIEW_IMAGE: &str = "msedgewebview2.exe";

    /// The real desktop. Screen points are physical pixels, so the caller must be in
    /// per-monitor DPI awareness.
    pub(crate) struct Win32;

    fn hwnd(window: u64) -> HWND {
        HWND(window as usize as *mut core::ffi::c_void)
    }

    fn id(window: HWND) -> Option<u64> {
        (!window.is_invalid()).then_some(window.0 as usize as u64)
    }

    fn process_id(window: u64) -> Option<u32> {
        let mut pid = 0u32;
        // SAFETY: a valid out-pointer; any handle value is accepted.
        unsafe { GetWindowThreadProcessId(hwnd(window), Some(&mut pid)) };
        (pid != 0).then_some(pid)
    }

    fn file_name(path: &[u16]) -> String {
        let end = path.iter().position(|&c| c == 0).unwrap_or(path.len());
        let path = String::from_utf16_lossy(&path[..end]);
        path.rsplit(['\\', '/']).next().unwrap_or("").to_lowercase()
    }

    fn image(pid: u32) -> Option<String> {
        // SAFETY: the handle is closed below; the buffer is as long as passed.
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
            let mut buf = [0u16; 1024];
            let mut len = buf.len() as u32;
            let got = QueryFullProcessImageNameW(
                handle,
                PROCESS_NAME_WIN32,
                PWSTR(buf.as_mut_ptr()),
                &mut len,
            );
            let _ = CloseHandle(handle);
            got.ok()?;
            Some(file_name(&buf[..len as usize])).filter(|name| !name.is_empty())
        }
    }

    /// Every process's id, parent id and file name.
    fn processes() -> Option<Vec<(u32, u32, String)>> {
        // SAFETY: the snapshot is closed below; the entry carries its own size.
        unsafe {
            let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0).ok()?;
            let mut entry = PROCESSENTRY32W {
                dwSize: size_of::<PROCESSENTRY32W>() as u32,
                ..Default::default()
            };
            let mut found = Vec::new();
            let mut more = Process32FirstW(snapshot, &mut entry).is_ok();
            while more {
                found.push((
                    entry.th32ProcessID,
                    entry.th32ParentProcessID,
                    file_name(&entry.szExeFile),
                ));
                more = Process32NextW(snapshot, &mut entry).is_ok();
            }
            let _ = CloseHandle(snapshot);
            (!found.is_empty()).then_some(found)
        }
    }

    /// The first ancestor of a WebView2 process that is not one itself. A host that has
    /// exited leaves the WebView2 name: it is nobody's window then.
    fn webview_host(pid: u32) -> Option<String> {
        let all = processes()?;
        let entry = |pid: u32| all.iter().find(|(id, ..)| *id == pid);
        let mut current = entry(pid)?;
        for _ in 0..8 {
            match entry(current.1) {
                Some(parent) if parent.2 == WEBVIEW_IMAGE => current = parent,
                Some(parent) => return Some(parent.2.clone()),
                None => break,
            }
        }
        Some(WEBVIEW_IMAGE.to_owned())
    }

    fn cloaked(window: HWND) -> bool {
        let mut cloaked = 0u32;
        // SAFETY: the out-pointer is of the size passed.
        unsafe {
            DwmGetWindowAttribute(
                window,
                DWMWA_CLOAKED,
                (&raw mut cloaked).cast(),
                size_of::<u32>() as u32,
            )
        }
        // Not known to be cloaked: it is checked like any other window.
        .is_ok()
            && cloaked != 0
    }

    impl Desktop for Win32 {
        fn window_at(&self, x: i32, y: i32) -> Option<u64> {
            // SAFETY: plain window queries.
            id(unsafe { GetAncestor(WindowFromPoint(POINT { x, y }), GA_ROOT) })
        }

        fn click_through(&self, window: u64) -> Option<bool> {
            // SAFETY: plain queries; IsWindow accepts any value.
            unsafe {
                if !IsWindow(Some(hwnd(window))).as_bool() {
                    return None;
                }
                let style = GetWindowLongW(hwnd(window), GWL_EXSTYLE) as u32;
                let through = WS_EX_LAYERED.0 | WS_EX_TRANSPARENT.0;
                Some(style & through == through)
            }
        }

        fn window_below(&self, window: u64, x: i32, y: i32) -> Option<u64> {
            let mut current = hwnd(window);
            // The z-order can change while it is walked; do not walk it for ever.
            for _ in 0..4096 {
                // SAFETY: plain window queries with a valid out-pointer.
                unsafe {
                    current = GetWindow(current, GW_HWNDNEXT).ok()?;
                    if !IsWindowVisible(current).as_bool() || cloaked(current) {
                        continue;
                    }
                    let mut rect = RECT::default();
                    GetWindowRect(current, &mut rect).ok()?;
                    if x >= rect.left && x < rect.right && y >= rect.top && y < rect.bottom {
                        return id(current);
                    }
                }
            }
            None
        }

        fn owner(&self, window: u64) -> Result<Option<u64>, Unreadable> {
            crate::targets::window_owner(hwnd(window)).map_err(|_| Unreadable)
        }

        fn program(&self, window: u64) -> Result<String, Unreadable> {
            let pid = process_id(window).ok_or(Unreadable)?;
            let name = image(pid).ok_or(Unreadable)?;
            if name == WEBVIEW_IMAGE {
                webview_host(pid).ok_or(Unreadable)
            } else {
                Ok(name)
            }
        }

        fn foreground(&self) -> Option<u64> {
            // SAFETY: plain window queries.
            id(unsafe { GetAncestor(GetForegroundWindow(), GA_ROOT) })
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn protected_identity_reads_a_file_name_from_a_path() {
            let wide: Vec<u16> = "C:\\x\\Spectrum-Canvas.EXE\0junk".encode_utf16().collect();
            assert_eq!(file_name(&wide), super::super::CANVAS_IMAGE);
            // This test process, read the way a window's process is.
            let own = image(std::process::id()).expect("own image");
            assert!(own.ends_with(".exe"), "{own}");
            assert!(
                processes()
                    .expect("snapshot")
                    .iter()
                    .any(|(id, ..)| *id == std::process::id())
            );
        }
    }
}

#[cfg(test)]
pub(crate) mod fake {
    use std::collections::HashMap;

    use super::{Desktop, Unreadable};

    /// Windows, front to back: each covers the pixels `left <= x < right` at any `y`.
    #[derive(Default)]
    pub(crate) struct FakeDesktop {
        pub windows: Vec<FakeWindow>,
        pub foreground: Option<u64>,
    }

    pub(crate) struct FakeWindow {
        pub id: u64,
        pub program: Option<&'static str>,
        pub owner: Option<u64>,
        pub span: (i32, i32),
        pub click_through: bool,
    }

    pub(crate) fn window(id: u64, program: &'static str, span: (i32, i32)) -> FakeWindow {
        FakeWindow {
            id,
            program: Some(program),
            owner: None,
            span,
            click_through: false,
        }
    }

    impl FakeDesktop {
        fn by_id(&self) -> HashMap<u64, &FakeWindow> {
            self.windows.iter().map(|w| (w.id, w)).collect()
        }

        fn first_at(&self, from: usize, x: i32) -> Option<u64> {
            self.windows[from..]
                .iter()
                .find(|w| (w.span.0..w.span.1).contains(&x))
                .map(|w| w.id)
        }
    }

    impl Desktop for FakeDesktop {
        fn window_at(&self, x: i32, _: i32) -> Option<u64> {
            self.first_at(0, x)
        }
        fn click_through(&self, window: u64) -> Option<bool> {
            self.by_id().get(&window).map(|w| w.click_through)
        }
        fn window_below(&self, window: u64, x: i32, _: i32) -> Option<u64> {
            let at = self.windows.iter().position(|w| w.id == window)?;
            self.first_at(at + 1, x)
        }
        fn owner(&self, window: u64) -> Result<Option<u64>, Unreadable> {
            self.by_id().get(&window).map(|w| w.owner).ok_or(Unreadable)
        }
        fn program(&self, window: u64) -> Result<String, Unreadable> {
            self.by_id()
                .get(&window)
                .and_then(|w| w.program)
                .map(str::to_owned)
                .ok_or(Unreadable)
        }
        fn foreground(&self) -> Option<u64> {
            self.foreground
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fake::{FakeDesktop, window};
    use super::*;
    use spectrum_contracts::{Button, Key};

    const APP: u64 = 1;
    const CANVAS: u64 = 2;
    const OVERLAY: u64 = 3;

    /// The Canvas overlay over everything; the Canvas window at 100..200; an application
    /// at 0..1000 behind it.
    fn desktop() -> FakeDesktop {
        let mut overlay = window(OVERLAY, CANVAS_IMAGE, (0, 1000));
        overlay.click_through = true;
        FakeDesktop {
            windows: vec![
                overlay,
                window(CANVAS, CANVAS_IMAGE, (100, 200)),
                window(APP, "notepad.exe", (0, 1000)),
            ],
            foreground: Some(APP),
        }
    }

    fn click(x: i32) -> ScreenAction {
        ScreenAction::Click {
            x,
            y: 0,
            button: Button::Left,
            count: 1,
        }
    }

    fn drag(x: i32, to_x: i32) -> ScreenAction {
        ScreenAction::Drag {
            x,
            y: 0,
            to_x,
            to_y: 0,
            button: Button::Left,
        }
    }

    fn pointer_actions(x: i32) -> [ScreenAction; 3] {
        [
            click(x),
            ScreenAction::Hover { x, y: 0 },
            ScreenAction::Scroll {
                x,
                y: 0,
                dx: 0,
                dy: 1,
            },
        ]
    }

    fn keyboard_actions() -> [ScreenAction; 2] {
        [
            ScreenAction::Type { text: "1".into() },
            ScreenAction::Key {
                key: Key::parse("Enter").unwrap(),
            },
        ]
    }

    fn refused(result: Result<(), SpectrumError>, why: &str) {
        let error = result.expect_err("must be refused");
        assert!(is_refusal(&error), "{error}");
        assert!(error.detail().contains(why), "{error}");
    }

    #[test]
    fn pointer_input_passes_the_click_through_overlay_and_not_the_canvas_window() {
        let desktop = desktop();
        for action in pointer_actions(50) {
            check_action(&desktop, None, &action).expect("through the overlay to the app");
        }
        for action in pointer_actions(150) {
            refused(
                check_action(&desktop, None, &action),
                "is a Spectrum Canvas",
            );
            // A window target whose point Canvas covers is refused too.
            refused(
                check_action(&desktop, Some(APP), &action),
                "is a Spectrum Canvas",
            );
        }
    }

    #[test]
    fn an_overlay_that_takes_input_is_refused() {
        let mut desktop = desktop();
        desktop.windows[0].click_through = false;
        refused(
            check_action(&desktop, None, &click(50)),
            "is a Spectrum Canvas",
        );
    }

    #[test]
    fn every_point_of_a_drag_path_is_checked() {
        let desktop = desktop();
        check_action(&desktop, None, &drag(0, 90)).expect("all on the app");
        // Both ends are on the application; the pointer would cross Canvas.
        refused(
            check_action(&desktop, None, &drag(50, 250)),
            "is a Spectrum Canvas",
        );
        refused(
            check_action(&desktop, None, &drag(150, 50)),
            "is a Spectrum Canvas",
        );
        refused(
            check_action(&desktop, Some(APP), &drag(50, 150)),
            "is a Spectrum Canvas",
        );
    }

    #[test]
    fn keys_and_text_are_refused_while_canvas_is_in_front() {
        let mut desktop = desktop();
        for action in keyboard_actions() {
            check_action(&desktop, None, &action).expect("the app is in front");
        }
        for front in [CANVAS, OVERLAY] {
            desktop.foreground = Some(front);
            for action in keyboard_actions() {
                refused(
                    check_action(&desktop, None, &action),
                    "is a Spectrum Canvas",
                );
            }
        }
        desktop.foreground = None;
        for action in keyboard_actions() {
            refused(
                check_action(&desktop, None, &action),
                "cannot be identified",
            );
        }
    }

    #[test]
    fn a_canvas_window_target_takes_no_action_at_all() {
        let desktop = desktop();
        let all = pointer_actions(50)
            .into_iter()
            .chain(keyboard_actions())
            .chain([ScreenAction::Focus, drag(0, 50)]);
        for action in all {
            refused(
                check_action(&desktop, Some(CANVAS), &action),
                "is a Spectrum Canvas",
            );
        }
        check_action(&desktop, Some(APP), &ScreenAction::Focus).expect("focus the app");
    }

    #[test]
    fn a_window_owned_by_canvas_is_canvas() {
        let mut desktop = desktop();
        let mut popup = window(4, "other.exe", (300, 400));
        popup.owner = Some(CANVAS);
        desktop.windows.insert(1, popup);
        refused(
            check_action(&desktop, None, &click(350)),
            "is a Spectrum Canvas",
        );
    }

    #[test]
    fn an_unidentified_window_is_refused() {
        let mut desktop = desktop();
        // Its process cannot be read.
        desktop.windows[2].program = None;
        refused(
            check_action(&desktop, None, &click(50)),
            "cannot be identified",
        );
        // Its owner is not a window that can be read.
        let mut desktop = self::desktop();
        desktop.windows[2].owner = Some(99);
        refused(
            check_action(&desktop, None, &click(50)),
            "cannot be identified",
        );
        // Owners that go round.
        desktop.windows[2].owner = Some(APP);
        refused(
            check_action(&desktop, None, &click(50)),
            "cannot be identified",
        );
        // No window at the point, or nothing under a click-through one.
        let desktop = self::desktop();
        refused(
            check_action(&desktop, None, &click(5000)),
            "cannot be identified",
        );
        let mut desktop = self::desktop();
        desktop.windows.truncate(1);
        refused(
            check_action(&desktop, None, &click(50)),
            "cannot be identified",
        );
    }

    #[test]
    fn other_permission_errors_are_not_refusals() {
        assert!(!is_refusal(&SpectrumError::new(
            ErrorKind::PermissionDenied,
            "the input lease expired"
        )));
    }
}
