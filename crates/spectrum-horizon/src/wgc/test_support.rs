//! A window for tests of the Windows backend: a popup whose whole area is client area
//! and whose color the test controls. Compiled for this crate's tests and, with the
//! `test-support` feature, for tests in other crates.
//!
//! When no desktop is available the helpers return `None` and the test is skipped with
//! a message. When `SPECTRUM_REQUIRE_WGC` is set (CI does this) that panics instead, so
//! a skipped test can never pass as green there.

use std::ffi::c_void;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::Duration;

use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateSolidBrush, DeleteObject, EndPaint, FillRect, InvalidateRect, PAINTSTRUCT,
    SetBkMode, SetTextColor, TRANSPARENT, TextOutW, UpdateWindow,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
#[cfg(test)]
pub(crate) static DESKTOP_TEST: std::sync::Mutex<()> = std::sync::Mutex::new(());

use windows::Win32::UI::WindowsAndMessaging::{
    CREATESTRUCTW, CreateWindowExW, DefWindowProcW, DispatchMessageW, GWLP_USERDATA, GetClientRect,
    GetMessageW, GetWindowLongPtrW, MSG, PM_REMOVE, PeekMessageW, PostMessageW, PostQuitMessage,
    RegisterClassW, SHOW_WINDOW_CMD, SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOZORDER,
    SetWindowLongPtrW, SetWindowPos, ShowWindow, TranslateMessage, WINDOW_EX_STYLE, WINDOW_STYLE,
    WM_APP, WM_CHAR, WM_CLOSE, WM_DESTROY, WM_ERASEBKGND, WM_KEYDOWN, WM_KEYFIRST, WM_KEYLAST,
    WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_NCCREATE, WM_PAINT, WM_QUIT,
    WNDCLASSW, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP, WS_VISIBLE,
};
use windows::core::w;

const WM_REPAINT: u32 = WM_APP + 1;
const WM_GETOBJECT_FIXTURE: u32 = 0x003d;
const STALL_ACCESSIBILITY: u32 = 0x4000_0000;
const ACCESSIBILITY_BLOCKED: u32 = 0x2000_0000;
/// How late a reading-ahead window looks at its key messages.
const READ_AHEAD_DELAY: Duration = Duration::from_millis(5);

/// Input a test window received, for tests of the input backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Received {
    /// A left button press at client coordinates.
    LeftDown(i32, i32),
    /// A left button release at client coordinates.
    LeftUp(i32, i32),
    /// The pointer moved to client coordinates, with the left button held or not.
    Moved(i32, i32, bool),
    /// One UTF-16 unit of typed text.
    Char(u16),
    /// A key press by virtual key code.
    KeyDown(u32),
    /// Wheel data (120 per notch, positive away from the person).
    Wheel(i16),
}

/// What every test window received, by window handle.
static RECEIVED: Mutex<Vec<(isize, Received)>> = Mutex::new(Vec::new());

fn record(hwnd: HWND, r: Received) {
    RECEIVED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push((hwnd.0 as isize, r));
}

/// Whether a missing desktop must fail the test instead of skipping it.
pub fn required() -> bool {
    std::env::var_os("SPECTRUM_REQUIRE_WGC").is_some()
}

/// Packs a color for `TestWindow::set_color`.
pub const fn rgb(r: u8, g: u8, b: u8) -> u32 {
    r as u32 | ((g as u32) << 8) | ((b as u32) << 16)
}

/// # Safety
/// `hwnd` must belong to a `TestWindow`, whose color outlives it: the window thread is
/// joined before the color is dropped.
unsafe fn color<'a>(hwnd: HWND) -> Option<&'a AtomicU32> {
    // SAFETY: per the contract, the pointer is null or points to a live color.
    unsafe { (GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const AtomicU32).as_ref() }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    // SAFETY: standard window procedure; see `color` for the stored pointer.
    unsafe {
        match msg {
            WM_GETOBJECT_FIXTURE => {
                if let Some(c) = color(hwnd)
                    && c.load(Ordering::SeqCst) & STALL_ACCESSIBILITY != 0
                {
                    c.fetch_or(ACCESSIBILITY_BLOCKED, Ordering::SeqCst);
                }
                while color(hwnd)
                    .is_some_and(|c| c.load(Ordering::SeqCst) & STALL_ACCESSIBILITY != 0)
                {
                    std::thread::sleep(Duration::from_millis(10));
                }
                if let Some(c) = color(hwnd) {
                    c.fetch_and(!ACCESSIBILITY_BLOCKED, Ordering::SeqCst);
                }
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            WM_NCCREATE => {
                let create = lparam.0 as *const CREATESTRUCTW;
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, (*create).lpCreateParams as isize);
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                let hdc = BeginPaint(hwnd, &mut ps);
                let mut rc = RECT::default();
                let _ = GetClientRect(hwnd, &mut rc);
                let value = color(hwnd).map_or(0, |c| c.load(Ordering::SeqCst));
                let brush = CreateSolidBrush(COLORREF(value & 0x00ff_ffff));
                FillRect(hdc, &rc, brush);
                let _ = DeleteObject(brush.into());
                if value & 0x8000_0000 != 0 {
                    let _ = SetTextColor(hdc, COLORREF(0x00ff_ffff));
                    let _ = SetBkMode(hdc, TRANSPARENT);
                    let text: Vec<u16> = "READY 2468".encode_utf16().collect();
                    let _ = TextOutW(hdc, 25, 40, &text);
                }
                let _ = EndPaint(hwnd, &ps);
                LRESULT(0)
            }
            WM_ERASEBKGND => LRESULT(1),
            WM_LBUTTONDOWN | WM_LBUTTONUP | WM_MOUSEMOVE => {
                let (x, y) = (
                    (lparam.0 & 0xffff) as i16 as i32,
                    ((lparam.0 >> 16) & 0xffff) as i16 as i32,
                );
                let event = match msg {
                    WM_LBUTTONDOWN => Received::LeftDown(x, y),
                    WM_LBUTTONUP => Received::LeftUp(x, y),
                    // MK_LBUTTON
                    _ => Received::Moved(x, y, wparam.0 & 1 != 0),
                };
                record(hwnd, event);
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            WM_CHAR => {
                record(hwnd, Received::Char(wparam.0 as u16));
                LRESULT(0)
            }
            WM_KEYDOWN => {
                record(hwnd, Received::KeyDown(wparam.0 as u32));
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            WM_MOUSEWHEEL => {
                record(hwnd, Received::Wheel(((wparam.0 >> 16) & 0xffff) as i16));
                LRESULT(0)
            }
            WM_REPAINT => {
                let _ = InvalidateRect(Some(hwnd), None, false);
                let _ = UpdateWindow(hwnd);
                LRESULT(0)
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

pub struct TestWindow {
    hwnd: isize,
    thread: Option<JoinHandle<()>>,
    color: Arc<AtomicU32>,
}

fn thread_main(
    rect: (i32, i32, i32, i32),
    (style, ex_style): (WINDOW_STYLE, WINDOW_EX_STYLE),
    (read_ahead, busy): (bool, Duration),
    color_address: usize,
    owner: isize,
    ready: mpsc::Sender<Result<isize, String>>,
) {
    let (x, y, w, h) = rect;
    // SAFETY: window creation and the message loop run on this one thread; the color
    // address stays valid because `TestWindow` joins this thread before dropping it.
    unsafe {
        let created = (|| -> windows::core::Result<HWND> {
            let hinstance = GetModuleHandleW(None)?;
            let class = w!("SpectrumHorizonTestWindow");
            let wc = WNDCLASSW {
                lpfnWndProc: Some(wndproc),
                hInstance: hinstance.into(),
                lpszClassName: class,
                ..Default::default()
            };
            // Registering again fails harmlessly; the first registration is reused.
            let _ = RegisterClassW(&wc);
            let hwnd = CreateWindowExW(
                ex_style,
                class,
                w!("spectrum horizon test"),
                style & !WS_VISIBLE,
                x,
                y,
                w,
                h,
                (owner != 0).then_some(HWND(owner as *mut c_void)),
                None,
                Some(hinstance.into()),
                Some(color_address as *const c_void),
            )?;
            // Shown without being activated: tests run side by side, and a new window
            // must not take the foreground from one that is being typed into.
            if style.contains(WS_VISIBLE) {
                let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            }
            Ok(hwnd)
        })();
        match created {
            Ok(hwnd) => {
                let _ = ready.send(Ok(hwnd.0 as isize));
                let mut msg = MSG::default();
                let mut quit = false;
                while !quit && GetMessageW(&mut msg, None, 0, 0).as_bool() {
                    let mut batch = vec![msg];
                    if read_ahead && (WM_KEYFIRST..=WM_KEYLAST).contains(&msg.message) {
                        // A little late, then every queued key message at once, before
                        // translating any of them. Only key messages are drained: some
                        // others (WM_PAINT) stay queued until they are handled.
                        std::thread::sleep(READ_AHEAD_DELAY);
                        let mut next = MSG::default();
                        while !quit
                            && PeekMessageW(&mut next, None, WM_KEYFIRST, WM_KEYLAST, PM_REMOVE)
                                .as_bool()
                        {
                            // WM_QUIT is retrieved whatever the filter.
                            quit = next.message == WM_QUIT;
                            if !quit {
                                batch.push(next);
                            }
                        }
                    }
                    for m in &batch {
                        let _ = TranslateMessage(m);
                        DispatchMessageW(m);
                        if m.message == WM_CHAR {
                            std::thread::sleep(busy);
                        }
                    }
                }
            }
            Err(e) => {
                let _ = ready.send(Err(e.to_string()));
            }
        }
    }
}

impl TestWindow {
    /// A popup at `(x, y)` of size `w` x `h`. `None` when no desktop is available and
    /// that is not required.
    pub fn create(x: i32, y: i32, w: i32, h: i32, initial: u32) -> Option<Self> {
        let style = (WS_POPUP | WS_VISIBLE, WINDOW_EX_STYLE(0));
        Self::create_with(x, y, w, h, initial, style)
    }

    /// Like `create`, with the `WS_EX_TOOLWINDOW` style, which some Windows systems
    /// refuse to capture and others accept.
    pub fn create_tool_window(x: i32, y: i32, w: i32, h: i32, initial: u32) -> Option<Self> {
        let style = (WS_POPUP | WS_VISIBLE, WS_EX_TOOLWINDOW);
        Self::create_with(x, y, w, h, initial, style)
    }

    /// Like `create`, but the window is never shown, which Windows refuses to capture.
    pub fn create_never_shown(x: i32, y: i32, w: i32, h: i32, initial: u32) -> Option<Self> {
        let style = (WS_POPUP, WINDOW_EX_STYLE(0));
        Self::create_with(x, y, w, h, initial, style)
    }

    /// Like `create`, but above all other windows, for tests that capture the screen
    /// rather than the window (on the CI runner a console window covers new windows).
    pub fn create_topmost(x: i32, y: i32, w: i32, h: i32, initial: u32) -> Option<Self> {
        let style = (WS_POPUP | WS_VISIBLE, WS_EX_TOPMOST);
        Self::create_with(x, y, w, h, initial, style)
    }

    /// Like `create_topmost`, but its message loop takes every queued message before it
    /// translates the first, as some applications do (Windows 11 Notepad behaves so).
    /// Injected characters that arrive faster than it reads them get mixed up.
    pub fn create_reading_ahead(x: i32, y: i32, w: i32, h: i32, initial: u32) -> Option<Self> {
        Self::create_busy_reading_ahead(x, y, w, h, initial, Duration::ZERO)
    }

    /// Like `create_reading_ahead`, and it spends `busy` on every character it gets,
    /// so that anything sent meanwhile waits in its queue.
    pub fn create_busy_reading_ahead(
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        initial: u32,
        busy: Duration,
    ) -> Option<Self> {
        let style = (WS_POPUP | WS_VISIBLE, WS_EX_TOPMOST);
        Self::create_looping(x, y, w, h, initial, style, (true, busy), 0)
    }

    fn create_with(
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        initial: u32,
        style: (WINDOW_STYLE, WINDOW_EX_STYLE),
    ) -> Option<Self> {
        Self::create_looping(x, y, w, h, initial, style, (false, Duration::ZERO), 0)
    }

    /// A pop-up window owned by `owner`, as a menu or a tooltip is.
    pub fn create_owned(
        owner: &Self,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        initial: u32,
    ) -> Option<Self> {
        let style = (WS_POPUP | WS_VISIBLE, WINDOW_EX_STYLE(0));
        Self::create_looping(
            x,
            y,
            w,
            h,
            initial,
            style,
            (false, Duration::ZERO),
            owner.hwnd,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn create_looping(
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        initial: u32,
        style: (WINDOW_STYLE, WINDOW_EX_STYLE),
        looping: (bool, Duration),
        owner: isize,
    ) -> Option<Self> {
        let color = Arc::new(AtomicU32::new(initial));
        let address = Arc::as_ptr(&color) as usize;
        let (tx, rx) = mpsc::channel();
        let thread = std::thread::spawn(move || {
            thread_main((x, y, w, h), style, looping, address, owner, tx)
        });
        match rx.recv_timeout(Duration::from_secs(10)) {
            Ok(Ok(hwnd)) => Some(Self {
                hwnd,
                thread: Some(thread),
                color,
            }),
            other => {
                let why = match other {
                    Ok(Err(message)) => message,
                    _ => "the window was not created in time".to_owned(),
                };
                assert!(!required(), "no desktop window could be created: {why}");
                eprintln!("skipped: no desktop window could be created: {why}");
                None
            }
        }
    }

    /// The input this window received so far.
    pub fn received(&self) -> Vec<Received> {
        RECEIVED
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|(h, _)| *h == self.hwnd)
            .map(|(_, r)| r.clone())
            .collect()
    }

    /// The handle to pass to `WgcSource::connect_window`.
    pub fn hwnd(&self) -> isize {
        self.hwnd
    }

    fn handle(&self) -> HWND {
        HWND(self.hwnd as *mut c_void)
    }

    /// Asks the window to repaint in `color` (see `rgb`). The paint is asynchronous.
    pub fn set_color(&self, color: u32) {
        self.color.store(color, Ordering::SeqCst);
        // SAFETY: posting to a window this struct owns.
        unsafe {
            let _ = PostMessageW(Some(self.handle()), WM_REPAINT, WPARAM(0), LPARAM(0));
        }
    }

    /// Hold accessibility requests until released, for bounded timeout tests.
    pub fn stall_accessibility(&self, stall: bool) {
        if stall {
            self.color.fetch_or(STALL_ACCESSIBILITY, Ordering::SeqCst);
        } else {
            self.color.fetch_and(!STALL_ACCESSIBILITY, Ordering::SeqCst);
        }
    }

    /// Whether the fixture's window procedure is holding an accessibility request.
    pub fn accessibility_blocked(&self) -> bool {
        self.color.load(Ordering::SeqCst) & ACCESSIBILITY_BLOCKED != 0
    }

    /// Display a known non-secret OCR fixture on the window's own paint thread.
    pub fn show_fixture_text(&self) {
        self.color.fetch_or(0x8000_0000, Ordering::SeqCst);
        unsafe {
            let _ = PostMessageW(Some(self.handle()), WM_REPAINT, WPARAM(0), LPARAM(0));
        }
    }

    /// The window's rectangle on the screen as the system reports it:
    /// (left, top, right, bottom).
    pub fn screen_rect(&self) -> Option<(i32, i32, i32, i32)> {
        let mut rc = RECT::default();
        // SAFETY: a query on a window this struct owns, with a valid out-pointer.
        unsafe { windows::Win32::UI::WindowsAndMessaging::GetWindowRect(self.handle(), &mut rc) }
            .ok()
            .map(|()| (rc.left, rc.top, rc.right, rc.bottom))
    }

    pub fn resize(&self, w: i32, h: i32) {
        // SAFETY: resizing a window this struct owns.
        unsafe {
            let _ = SetWindowPos(
                self.handle(),
                None,
                0,
                0,
                w,
                h,
                SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
    }

    pub fn show(&self, command: SHOW_WINDOW_CMD) {
        // SAFETY: showing a window this struct owns.
        unsafe {
            let _ = ShowWindow(self.handle(), command);
        }
    }
}

impl Drop for TestWindow {
    fn drop(&mut self) {
        // SAFETY: posting to a window this struct owns.
        unsafe {
            let _ = PostMessageW(Some(self.handle()), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
        // The window thread must end before the color is dropped, because the window
        // procedure reads it through a raw pointer.
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}
