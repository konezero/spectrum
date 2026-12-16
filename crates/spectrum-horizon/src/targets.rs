//! The windows the person can designate for observation, and where they are on
//! the screen. Canvas uses these same platform operations.
//!
//! - Windows: visible, uncloaked top-level windows with a title, not tool windows, and
//!   the foreground window even where `EnumWindows` leaves it out. The bounds are the visible frame (DWM extended frame bounds), which is what window
//!   capture records.
//! - X11: the window manager's client list, or without one the mapped children of the
//!   root window, with `_NET_WM_NAME` or `WM_NAME` as the title.
//!
//! The app's own windows are never listed. Windows of blocked processes (password
//! managers by default) are listed as blocked and cannot be designated. Bounds are in
//! screen pixels with the primary monitor's top-left corner at (0, 0), the space of
//! `Space::Screen`.

/// A window the person can pick.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowInfo {
    /// The platform's handle: an `HWND` on Windows, an X11 window id on Linux.
    pub id: u64,
    pub title: String,
    /// The process's executable name, lower case, when known.
    pub process: String,
    /// The id of the process that owns the window, when the platform says.
    pub pid: Option<u32>,
    /// OS-provided process creation identity, when verified. Internal to the host;
    /// this does not identify a particular window created by that process.
    pub process_start: Option<u64>,
    /// Native owner window, when reported by the OS; not process ownership.
    pub owner: Option<u64>,
    pub bounds: Bounds,
    /// Blocklisted, or conservatively blocked in redaction inventory when identity is
    /// unknown; screen masking covers these bounds.
    pub blocked: bool,
}

/// How `--observe` names a window. It must name exactly one: input goes to the
/// designated window, so a guess between look-alikes could act on the wrong application.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Selector<'a> {
    /// `window:TEXT`: the title contains TEXT.
    Title(&'a str),
    /// `pid:N`: the window belongs to process N.
    Process(u32),
}

impl<'a> Selector<'a> {
    pub fn parse(what: &'a str) -> Result<Self, String> {
        if let Some(text) = what.strip_prefix("window:") {
            if text.trim().is_empty() {
                return Err("window selector requires a nonempty title".into());
            }
            Ok(Self::Title(text))
        } else if let Some(pid) = what.strip_prefix("pid:") {
            pid.parse()
                .map(Self::Process)
                .map_err(|_| format!("not a process id: {pid:?}"))
        } else {
            Err(format!(
                "unknown --observe value: {what} (use none, screen, window:TITLE or pid:N)"
            ))
        }
    }

    fn matches(self, window: &WindowInfo) -> bool {
        match self {
            Self::Title(text) => window.title.contains(text),
            Self::Process(pid) => window.pid == Some(pid),
        }
    }

    /// The one window named, or why there is none: nothing matches, or several do.
    pub fn pick(self, windows: &[WindowInfo]) -> Result<&WindowInfo, String> {
        if matches!(self, Self::Title(text) if text.trim().is_empty()) {
            return Err("window selector requires a nonempty title".into());
        }
        let found: Vec<&WindowInfo> = windows.iter().filter(|w| self.matches(w)).collect();
        match (found.as_slice(), self) {
            ([window], _) => Ok(window),
            ([], Self::Title(text)) => Err(format!("no window title contains {text:?}")),
            ([], Self::Process(pid)) => Err(format!("process {pid} has no window to observe")),
            (several, _) => Err(format!(
                "{} windows match, so none is observed. Use --observe pid:N or a more \
                     specific title, or configure authorized desktop-scope window discovery",
                several.len()
            )),
        }
    }
}

/// A rectangle in screen pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Bounds {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// Processes whose windows are never observed: password managers. Compared with the
/// executable name, lower case, without `.exe`.
pub const DEFAULT_BLOCKED: &[&str] = &[
    "1password",
    "bitwarden",
    "keepass",
    "keepassxc",
    "enpass",
    "dashlane",
    "lastpass",
];

pub fn is_blocked(process: &str) -> bool {
    let name = process.strip_suffix(".exe").unwrap_or(process);
    DEFAULT_BLOCKED.contains(&name)
}

/// The windows the person can pick, front to back where the platform says.
pub fn list() -> Result<Vec<WindowInfo>, String> {
    platform::list()
}

/// Discover ordinary windows and visible owned tool popups for a desktop task.
/// This is not the complete screen surface inventory needed for privacy masking.
pub fn list_task() -> Result<Vec<WindowInfo>, String> {
    platform::list_task()
}

/// Inventory for screen redaction, separate from the user-facing window picker.
/// This is not a guarantee that all composited surfaces are enumerable.
pub fn list_for_redaction() -> Result<Vec<WindowInfo>, String> {
    let windows = platform::list_for_redaction()?;
    #[cfg(not(windows))]
    let windows = {
        let mut windows = windows;
        mark_unknown_processes_blocked(&mut windows);
        windows
    };
    Ok(windows)
}

#[cfg(not(windows))]
fn mark_unknown_processes_blocked(windows: &mut [WindowInfo]) {
    for window in windows {
        if window.process.trim().is_empty() {
            window.blocked = true;
        }
    }
}

/// Where a window is now, or `None` when it is gone.
pub fn bounds(id: u64) -> Option<Bounds> {
    platform::bounds(id)
}

/// Whether an already designated window is hidden or minimized, after checking
/// its process identity. `None` means the status cannot be verified.
#[cfg(windows)]
pub fn verified_hidden(window: &WindowInfo) -> Option<bool> {
    platform::verified_hidden(window)
}

/// State of a previously discovered window when checked outside enumeration.
#[cfg(windows)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KnownWindowState {
    Gone,
    Visible,
    Hidden,
    Unknown,
}

#[cfg(windows)]
pub fn known_window_state(window: &WindowInfo) -> KnownWindowState {
    platform::known_window_state(window)
}

#[cfg(windows)]
pub(crate) use platform::owner as window_owner;

/// Request a window close after rechecking its observed native identity. The
/// caller owns authorization. A successful post does not prove closure. A Canvas window,
/// or one that cannot be identified, is refused.
pub fn request_close(window: &WindowInfo) -> Result<(), String> {
    if window.blocked || window.pid.is_none() || window.process_start.is_none() {
        return Err("permission_denied: window identity is unavailable or blocked".into());
    }
    let current = list_task()?.into_iter().any(|w| {
        w.id == window.id
            && w.pid == window.pid
            && w.process_start == window.process_start
            && w.process == window.process
            && !w.blocked
    });
    if !current {
        return Err("stale_reference: window identity changed before close request".into());
    }
    #[cfg(windows)]
    crate::protected::check_window(&crate::protected::Win32, window.id)
        .map_err(|e| format!("{}: {}", e.kind().as_str(), e.detail()))?;
    post_close(window.id)
}

#[cfg(windows)]
fn post_close(id: u64) -> Result<(), String> {
    use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_CLOSE};
    let handle = usize::try_from(id).map_err(|_| "invalid_argument: invalid window handle")?;
    // SAFETY: This only posts a message to a native window; ownership was
    // checked above. The OS can still reuse a handle in the intervening race.
    unsafe {
        PostMessageW(
            Some(HWND(handle as *mut core::ffi::c_void)),
            WM_CLOSE,
            WPARAM(0),
            LPARAM(0),
        )
    }
    .map_err(|e| format!("permission_denied: close request was not posted: {e}"))
}

#[cfg(not(windows))]
fn post_close(_: u64) -> Result<(), String> {
    Err("unsupported: requesting window close is not supported on this platform".into())
}

#[cfg(windows)]
mod platform {
    use super::{Bounds, WindowInfo, is_blocked};
    use windows::Win32::Foundation::{
        CloseHandle, FILETIME, GetLastError, HWND, LPARAM, RECT, SetLastError, WIN32_ERROR,
    };
    use windows::Win32::Graphics::Dwm::{
        DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute,
    };
    use windows::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
        QueryFullProcessImageNameW,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GA_ROOT, GW_OWNER, GWL_EXSTYLE, GetAncestor, GetForegroundWindow, GetWindow,
        GetWindowLongW, GetWindowRect, GetWindowTextLengthW, GetWindowTextW,
        GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible, WS_EX_TOOLWINDOW,
    };
    use windows::core::{BOOL, PWSTR};

    fn hwnd(id: u64) -> HWND {
        HWND(id as usize as *mut core::ffi::c_void)
    }

    fn frame_bounds(window: HWND) -> Option<Bounds> {
        let mut rect = RECT::default();
        // SAFETY: a RECT out-pointer of the size passed; a stale handle gives an error.
        unsafe {
            DwmGetWindowAttribute(
                window,
                DWMWA_EXTENDED_FRAME_BOUNDS,
                (&raw mut rect).cast(),
                size_of::<RECT>() as u32,
            )
        }
        .ok()?;
        let (w, h) = (
            rect.right.checked_sub(rect.left)?,
            rect.bottom.checked_sub(rect.top)?,
        );
        (w > 0 && h > 0).then_some(Bounds {
            x: rect.left,
            y: rect.top,
            width: w as u32,
            height: h as u32,
        })
    }

    fn checked_rect(rect: RECT) -> Result<Option<Bounds>, String> {
        let width = rect
            .right
            .checked_sub(rect.left)
            .ok_or("busy: invalid window bounds")?;
        let height = rect
            .bottom
            .checked_sub(rect.top)
            .ok_or("busy: invalid window bounds")?;
        if width < 0 || height < 0 {
            return Err("busy: invalid window bounds".into());
        }
        Ok((width > 0 && height > 0).then_some(Bounds {
            x: rect.left,
            y: rect.top,
            width: width as u32,
            height: height as u32,
        }))
    }

    fn task_bounds(
        frame: Result<RECT, String>,
        fallback: impl FnOnce() -> Result<RECT, String>,
    ) -> Result<Option<Bounds>, String> {
        match checked_rect(frame?)? {
            Some(bounds) => Ok(Some(bounds)),
            None if checked_rect(fallback()?)?.is_none() => Ok(None),
            None => Err("busy: window bounds disagree".into()),
        }
    }

    fn task_window_bounds(window: HWND) -> Result<Option<Bounds>, String> {
        let mut frame = RECT::default();
        // SAFETY: both APIs receive initialized RECT out-pointers.
        let frame_result = unsafe {
            DwmGetWindowAttribute(
                window,
                DWMWA_EXTENDED_FRAME_BOUNDS,
                (&raw mut frame).cast(),
                size_of::<RECT>() as u32,
            )
        }
        .map(|()| frame)
        .map_err(|_| "busy: visible window bounds could not be verified".to_owned());
        task_bounds(frame_result, || {
            let mut native = RECT::default();
            unsafe { GetWindowRect(window, &raw mut native) }
                .map(|()| native)
                .map_err(|_| "busy: visible window bounds could not be verified".to_owned())
        })
    }

    fn cloaked(window: HWND) -> Result<bool, String> {
        let mut value = 0u32;
        // SAFETY: a u32 out-pointer of the size passed.
        let read = unsafe {
            DwmGetWindowAttribute(
                window,
                DWMWA_CLOAKED,
                (&raw mut value).cast(),
                size_of::<u32>() as u32,
            )
        };
        read.map(|_| value != 0)
            .map_err(|_| "busy: window cloak state could not be verified".to_owned())
    }

    fn title(window: HWND) -> Result<String, String> {
        // SAFETY: the buffer is as long as passed; the handle may be stale (gives 0).
        unsafe {
            SetLastError(WIN32_ERROR(0));
            let len = GetWindowTextLengthW(window);
            if len <= 0 {
                return if GetLastError().0 == 0 {
                    Ok(String::new())
                } else {
                    Err("busy: window title could not be verified".into())
                };
            }
            let mut buf = vec![0u16; len as usize + 1];
            SetLastError(WIN32_ERROR(0));
            let got = GetWindowTextW(window, &mut buf);
            if got == 0 && GetLastError().0 != 0 {
                return Err("busy: window title could not be verified".into());
            }
            Ok(String::from_utf16_lossy(&buf[..got.max(0) as usize]))
        }
    }

    fn process(pid: u32) -> (String, Option<u64>) {
        // SAFETY: the handle is closed below; the buffer is as long as passed.
        unsafe {
            let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
                return (String::new(), None);
            };
            let mut buf = [0u16; 1024];
            let mut len = buf.len() as u32;
            let got = QueryFullProcessImageNameW(
                handle,
                PROCESS_NAME_WIN32,
                PWSTR(buf.as_mut_ptr()),
                &mut len,
            );
            let (mut created, mut exited, mut kernel, mut user) = (
                FILETIME::default(),
                FILETIME::default(),
                FILETIME::default(),
                FILETIME::default(),
            );
            let times = GetProcessTimes(
                handle,
                &raw mut created,
                &raw mut exited,
                &raw mut kernel,
                &raw mut user,
            );
            let _ = CloseHandle(handle);
            if got.is_err() {
                return (String::new(), None);
            }
            let path = String::from_utf16_lossy(&buf[..len as usize]);
            let start = times.ok().map(|_| {
                (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime)
            });
            (
                path.rsplit(['\\', '/']).next().unwrap_or("").to_lowercase(),
                start,
            )
        }
    }

    unsafe extern "system" fn collect(window: HWND, data: LPARAM) -> BOOL {
        // SAFETY: `data` is the address of the Vec passed by `list`, alive for the call.
        let found = unsafe { &mut *(data.0 as *mut Vec<HWND>) };
        found.push(window);
        BOOL(1)
    }

    /// The top-level windows, front first as far as `EnumWindows` says, plus the
    /// foreground window when it is missing: Windows moves a UWP frame that goes
    /// fullscreen to a band that `EnumWindows` does not report, while the window stays
    /// the same, visible and in front.
    fn top_level_windows() -> windows::core::Result<Vec<HWND>> {
        let mut found: Vec<HWND> = Vec::new();
        // SAFETY: the callback only pushes into `found`, which outlives the call.
        unsafe { EnumWindows(Some(collect), LPARAM(&raw mut found as isize)) }?;
        // SAFETY: plain window queries.
        let front = unsafe { GetAncestor(GetForegroundWindow(), GA_ROOT) };
        add_front(&mut found, front);
        Ok(found)
    }

    fn add_front(found: &mut Vec<HWND>, front: HWND) {
        if !front.is_invalid() && !found.contains(&front) {
            found.insert(0, front);
        }
    }

    pub fn list() -> Result<Vec<WindowInfo>, String> {
        collect_windows(false)
    }

    pub fn list_task() -> Result<Vec<WindowInfo>, String> {
        collect_windows(true)
    }

    pub fn verified_hidden(expected: &WindowInfo) -> Option<bool> {
        match known_window_state(expected) {
            super::KnownWindowState::Hidden => Some(true),
            super::KnownWindowState::Visible => Some(false),
            super::KnownWindowState::Gone | super::KnownWindowState::Unknown => None,
        }
    }

    pub fn known_window_state(expected: &WindowInfo) -> super::KnownWindowState {
        use super::KnownWindowState;
        let window = hwnd(expected.id);
        if !unsafe { IsWindow(Some(window)) }.as_bool() {
            return KnownWindowState::Gone;
        }
        let mut pid = 0u32;
        unsafe { GetWindowThreadProcessId(window, Some(&mut pid)) };
        if pid == 0 {
            return KnownWindowState::Unknown;
        }
        if expected.pid != Some(pid) {
            return KnownWindowState::Gone;
        }
        let (name, start) = process(pid);
        if start.is_none() || name.is_empty() {
            return KnownWindowState::Unknown;
        }
        if start != expected.process_start || name != expected.process || is_blocked(&name) {
            return KnownWindowState::Gone;
        }
        if let Err(state) = check_owner(expected.owner, owner(window)) {
            return state;
        }
        if !unsafe { IsWindowVisible(window) }.as_bool() || unsafe { IsIconic(window) }.as_bool() {
            KnownWindowState::Hidden
        } else {
            KnownWindowState::Visible
        }
    }

    pub fn list_for_redaction() -> Result<Vec<WindowInfo>, String> {
        // DWM bounds are physical; GetWindowRect fallback must use the same space.
        let _dpi = crate::windows_dpi::PhysicalDpi::enter().map_err(str::to_owned)?;
        let found = top_level_windows().map_err(|e| e.to_string())?;
        let mut windows = Vec::new();
        for window in found {
            // SAFETY: a stale handle is treated as not visible. Unknown cloak
            // state is conservatively retained for redaction, never skipped.
            if !unsafe { IsWindowVisible(window) }.as_bool() || cloaked(window).unwrap_or(false) {
                continue;
            }
            let bounds = if let Some(bounds) = frame_bounds(window) {
                bounds
            } else {
                let mut rect = RECT::default();
                // SAFETY: rect is a valid output pointer. An empty native rectangle
                // cannot contribute pixels; a query failure is not treated as empty.
                unsafe { GetWindowRect(window, &raw mut rect) }
                    .map_err(|_| "visible window bounds unavailable during redaction inventory")?;
                let width = i64::from(rect.right) - i64::from(rect.left);
                let height = i64::from(rect.bottom) - i64::from(rect.top);
                if width <= 0 || height <= 0 {
                    continue;
                }
                Bounds {
                    x: rect.left,
                    y: rect.top,
                    width: u32::try_from(width).map_err(|_| "invalid window width")?,
                    height: u32::try_from(height).map_err(|_| "invalid window height")?,
                }
            };
            let mut pid = 0u32;
            // SAFETY: a plain query of a window returned by EnumWindows.
            unsafe { GetWindowThreadProcessId(window, Some(&mut pid)) };
            let (process, process_start) = process(pid);
            windows.push(WindowInfo {
                id: window.0 as usize as u64,
                blocked: process.is_empty() || is_blocked(&process),
                title: String::new(),
                process,
                pid: (pid != 0).then_some(pid),
                process_start,
                owner: None,
                bounds,
            });
        }
        Ok(windows)
    }

    fn collect_windows(include_owned_tools: bool) -> Result<Vec<WindowInfo>, String> {
        let found = top_level_windows().map_err(|e| e.to_string())?;
        let own = std::process::id();
        let mut windows = Vec::new();
        for window in found {
            let mut pid = 0u32;
            // SAFETY: plain queries on a handle from EnumWindows.
            let (visible, minimized, ex_style) = unsafe {
                GetWindowThreadProcessId(window, Some(&mut pid));
                (
                    IsWindowVisible(window).as_bool(),
                    IsIconic(window).as_bool(),
                    GetWindowLongW(window, GWL_EXSTYLE) as u32,
                )
            };
            let tool = ex_style & WS_EX_TOOLWINDOW.0 != 0;
            // A failed owner query makes the inventory incomplete; do not report absence.
            // A window destroyed since EnumWindows is absent, though, and is skipped.
            let Some(owner) = unless_gone(window, owner(window))? else {
                continue;
            };
            let owned_tool = tool && include_owned_tools && owner.is_some();
            if !visible || minimized || pid == own || (tool && !owned_tool) {
                continue;
            }
            if unless_gone(window, cloaked(window))?.is_none_or(|cloaked| cloaked) {
                continue;
            }
            let Some(title) = unless_gone(window, title(window))? else {
                continue;
            };
            if title.is_empty() && !owned_tool {
                continue;
            }
            let Some(Some(bounds)) = unless_gone(window, task_window_bounds(window))? else {
                continue;
            };
            let (process, process_start) = process(pid);
            windows.push(WindowInfo {
                id: window.0 as usize as u64,
                blocked: is_blocked(&process),
                title,
                process,
                pid: (pid != 0).then_some(pid),
                process_start,
                owner,
                bounds,
            });
        }
        Ok(windows)
    }

    /// A query's failure, unless the window has been destroyed meanwhile: then `None`,
    /// as a window that no longer exists is not part of the inventory. Windows come and
    /// go between EnumWindows and the queries on them, most on a busy machine.
    fn unless_gone<T>(window: HWND, result: Result<T, String>) -> Result<Option<T>, String> {
        match result {
            Ok(value) => Ok(Some(value)),
            // SAFETY: IsWindow accepts any value.
            Err(_) if !unsafe { IsWindow(Some(window)) }.as_bool() => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn owner_from_query(result: Result<HWND, windows::core::Error>) -> Result<Option<u64>, String> {
        match result {
            Ok(owner) => Ok(Some(owner.0 as usize as u64)),
            Err(error) if error.code().0 == 0 => Ok(None),
            Err(_) => Err("busy: window owner could not be verified".into()),
        }
    }

    pub(crate) fn owner(window: HWND) -> Result<Option<u64>, String> {
        // GetWindow returns NULL for both an unowned window and an API error. Clearing
        // the thread-local last error lets the generated Result wrapper distinguish them.
        unsafe {
            SetLastError(WIN32_ERROR(0));
            owner_from_query(GetWindow(window, GW_OWNER))
        }
    }

    fn check_owner(
        expected: Option<u64>,
        observed: Result<Option<u64>, String>,
    ) -> Result<(), super::KnownWindowState> {
        use super::KnownWindowState;
        match observed {
            Ok(owner) if owner == expected => Ok(()),
            Ok(_) => Err(KnownWindowState::Gone),
            Err(_) => Err(KnownWindowState::Unknown),
        }
    }

    pub fn bounds(id: u64) -> Option<Bounds> {
        let window = hwnd(id);
        // SAFETY: IsWindow accepts any value.
        if !unsafe { IsWindow(Some(window)) }.as_bool() {
            return None;
        }
        frame_bounds(window)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn owner_query_distinguishes_successful_null_from_api_error() {
            assert_eq!(
                owner_from_query(Err(windows::core::Error::from_hresult(
                    windows::core::HRESULT(0),
                ))),
                Ok(None)
            );
            assert_eq!(
                owner_from_query(Err(windows::core::Error::from_hresult(
                    windows::core::HRESULT(0x8007_0005_u32 as i32),
                ))),
                Err("busy: window owner could not be verified".into())
            );
        }

        #[test]
        fn a_foreground_window_left_out_of_the_enumeration_is_added_once() {
            let h = |v: usize| HWND(v as *mut _);
            let mut found = vec![h(1), h(2)];
            add_front(&mut found, h(2));
            add_front(&mut found, h(0));
            assert_eq!(found, [h(1), h(2)]);
            add_front(&mut found, h(3));
            assert_eq!(found, [h(3), h(1), h(2)]);
        }

        #[test]
        fn a_window_destroyed_during_inventory_is_skipped_not_busy() {
            let gone = HWND(0x7fff_fff0usize as *mut _);
            let busy = || Err::<u8, _>("busy: window owner could not be verified".to_owned());
            assert_eq!(unless_gone(gone, busy()), Ok(None));
            assert_eq!(unless_gone(gone, Ok(3)), Ok(Some(3)));
            // A live window whose query fails still makes the inventory incomplete.
            let live = unsafe { windows::Win32::UI::WindowsAndMessaging::GetDesktopWindow() };
            assert_eq!(unless_gone(live, busy()), busy().map(Some));
        }

        #[test]
        fn owner_change_invalidates_and_unavailable_owner_is_unknown() {
            use super::super::KnownWindowState;

            assert_eq!(check_owner(Some(10), Ok(Some(10))), Ok(()));
            assert_eq!(check_owner(Some(10), Ok(None)), Err(KnownWindowState::Gone));
            assert_eq!(check_owner(None, Ok(Some(10))), Err(KnownWindowState::Gone));
            assert_eq!(
                check_owner(None, Err("busy: window owner could not be verified".into())),
                Err(KnownWindowState::Unknown)
            );
        }

        #[test]
        fn unavailable_window_title_is_an_error() {
            assert!(
                title(HWND(std::ptr::null_mut()))
                    .unwrap_err()
                    .starts_with("busy:")
            );
        }

        #[test]
        fn unavailable_cloak_status_is_an_error() {
            assert!(
                cloaked(HWND(std::ptr::null_mut()))
                    .unwrap_err()
                    .starts_with("busy:")
            );
        }

        #[test]
        fn task_bounds_require_verified_geometry() {
            let empty = RECT {
                left: 1,
                top: 2,
                right: 1,
                bottom: 2,
            };
            let rect = RECT {
                left: -10,
                top: 20,
                right: 20,
                bottom: 60,
            };
            assert!(task_bounds(Err("busy: failed".into()), || Ok(empty)).is_err());
            assert!(task_bounds(Ok(empty), || Err("busy: failed".into())).is_err());
            assert!(task_bounds(Ok(empty), || Ok(rect)).is_err());
            assert_eq!(task_bounds(Ok(empty), || Ok(empty)).unwrap(), None);
            assert_eq!(
                task_bounds(Ok(rect), || panic!("fallback is unnecessary")).unwrap(),
                Some(Bounds {
                    x: -10,
                    y: 20,
                    width: 30,
                    height: 40
                })
            );
            let overflow = RECT {
                left: i32::MIN,
                top: 0,
                right: i32::MAX,
                bottom: 1,
            };
            assert!(task_bounds(Ok(overflow), || Ok(empty)).is_err());
        }
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use super::{Bounds, WindowInfo, is_blocked};
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{AtomEnum, ConnectionExt, MapState, Window};
    use x11rb::rust_connection::RustConnection;

    fn atom(conn: &RustConnection, name: &str) -> Option<u32> {
        Some(
            conn.intern_atom(false, name.as_bytes())
                .ok()?
                .reply()
                .ok()?
                .atom,
        )
    }

    fn property(conn: &RustConnection, window: Window, name: u32, kind: u32) -> Option<Vec<u8>> {
        let reply = conn
            .get_property(false, window, name, kind, 0, 1 << 16)
            .ok()?
            .reply()
            .ok()?;
        (reply.format != 0).then_some(reply.value)
    }

    fn title(conn: &RustConnection, window: Window) -> String {
        let utf8 = atom(conn, "UTF8_STRING");
        let net = atom(conn, "_NET_WM_NAME");
        if let (Some(net), Some(utf8)) = (net, utf8)
            && let Some(v) = property(conn, window, net, utf8)
        {
            return String::from_utf8_lossy(&v).into_owned();
        }
        property(
            conn,
            window,
            AtomEnum::WM_NAME.into(),
            AtomEnum::STRING.into(),
        )
        .map(|v| String::from_utf8_lossy(&v).into_owned())
        .unwrap_or_default()
    }

    fn pid(conn: &RustConnection, window: Window) -> Option<u32> {
        let name = atom(conn, "_NET_WM_PID")?;
        let v = property(conn, window, name, AtomEnum::CARDINAL.into())?;
        Some(u32::from_ne_bytes(v.get(..4)?.try_into().ok()?))
    }

    fn process(pid: Option<u32>) -> String {
        pid.and_then(|p| std::fs::read_to_string(format!("/proc/{p}/comm")).ok())
            .map(|s| s.trim().to_lowercase())
            .unwrap_or_default()
    }

    fn window_bounds(conn: &RustConnection, root: Window, window: Window) -> Option<Bounds> {
        let g = conn.get_geometry(window).ok()?.reply().ok()?;
        let t = conn
            .translate_coordinates(window, root, 0, 0)
            .ok()?
            .reply()
            .ok()?;
        (g.width > 0 && g.height > 0).then(|| Bounds {
            x: i32::from(t.dst_x),
            y: i32::from(t.dst_y),
            width: u32::from(g.width),
            height: u32::from(g.height),
        })
    }

    fn connect() -> Result<(RustConnection, Window), String> {
        let (conn, screen) = RustConnection::connect(None).map_err(|e| e.to_string())?;
        let root = conn.setup().roots[screen].root;
        Ok((conn, root))
    }

    /// The window manager's client list, or the mapped children of the root window.
    fn candidates(conn: &RustConnection, root: Window) -> Vec<Window> {
        if let Some(name) = atom(conn, "_NET_CLIENT_LIST")
            && let Some(v) = property(conn, root, name, AtomEnum::WINDOW.into())
        {
            return v
                .as_chunks::<4>()
                .0
                .iter()
                .map(|b| u32::from_ne_bytes(*b))
                .collect();
        }
        let Some(tree) = conn.query_tree(root).ok().and_then(|c| c.reply().ok()) else {
            return Vec::new();
        };
        tree.children
            .into_iter()
            .filter(|&w| {
                conn.get_window_attributes(w)
                    .ok()
                    .and_then(|c| c.reply().ok())
                    .is_some_and(|a| a.map_state == MapState::VIEWABLE && !a.override_redirect)
            })
            .collect()
    }

    pub fn list() -> Result<Vec<WindowInfo>, String> {
        let (conn, root) = connect()?;
        let own = std::process::id();
        let mut windows = Vec::new();
        for window in candidates(&conn, root).into_iter().rev() {
            let pid = pid(&conn, window);
            if pid == Some(own) {
                continue;
            }
            let title = title(&conn, window);
            let Some(bounds) = window_bounds(&conn, root, window) else {
                continue;
            };
            if title.is_empty() {
                continue;
            }
            let process = process(pid);
            windows.push(WindowInfo {
                id: u64::from(window),
                blocked: is_blocked(&process),
                title,
                process,
                pid,
                process_start: None,
                owner: None,
                bounds,
            });
        }
        Ok(windows)
    }

    pub fn list_task() -> Result<Vec<WindowInfo>, String> {
        list()
    }

    pub fn list_for_redaction() -> Result<Vec<WindowInfo>, String> {
        list()
    }

    pub fn bounds(id: u64) -> Option<Bounds> {
        let (conn, root) = connect().ok()?;
        window_bounds(&conn, root, u32::try_from(id).ok()?)
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
mod platform {
    use super::{Bounds, WindowInfo};

    pub fn list() -> Result<Vec<WindowInfo>, String> {
        Err("listing windows is not supported on this platform".into())
    }

    pub fn list_task() -> Result<Vec<WindowInfo>, String> {
        list()
    }

    pub fn list_for_redaction() -> Result<Vec<WindowInfo>, String> {
        list()
    }

    pub fn bounds(_id: u64) -> Option<Bounds> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(id: u64, pid: Option<u32>, title: &str) -> WindowInfo {
        WindowInfo {
            id,
            title: title.into(),
            process: "viewer.exe".into(),
            pid,
            process_start: pid.map(u64::from),
            owner: None,
            bounds: Bounds {
                x: 0,
                y: 0,
                width: 10,
                height: 10,
            },
            blocked: false,
        }
    }

    #[test]
    fn a_window_is_named_by_a_title_only_it_has_or_by_its_process() {
        let windows = [
            window(1, Some(100), "Universe · Workspace"),
            window(2, Some(200), "Universe · Workspace"),
            window(3, Some(300), "notes - Editor"),
        ];
        let pick = |what| Selector::parse(what).and_then(|s| s.pick(&windows).map(|w| w.id));
        assert_eq!(pick("window:Editor"), Ok(3));
        assert_eq!(pick("pid:200"), Ok(2));

        // Two look-alikes: neither is taken and their identities are not exposed.
        let refused = pick("window:Universe").unwrap_err();
        for part in ["2 windows match", "pid:N"] {
            assert!(refused.contains(part), "{part}: {refused}");
        }
        for part in ["pid 100", "pid 200", "viewer.exe", "Universe · Workspace"] {
            assert!(!refused.contains(part), "{part}: {refused}");
        }
        // An empty title matches everything, so it names nothing.
        assert!(pick("window:").unwrap_err().contains("nonempty title"));
        assert!(Selector::Title("").pick(&windows[..1]).is_err());
        assert!(Selector::Title("  ").pick(&windows[..1]).is_err());

        assert!(
            pick("window:Calculator")
                .unwrap_err()
                .contains("no window title")
        );
        assert!(
            pick("pid:999")
                .unwrap_err()
                .contains("no window to observe")
        );
        for bad in [
            "window:",
            "window:  ",
            "pid:",
            "pid:abc",
            "pid:-1",
            "title:Editor",
            "Editor",
        ] {
            assert!(Selector::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_process_with_several_windows_is_not_guessed_at() {
        let windows = [
            window(1, Some(100), "first"),
            window(2, Some(100), "second"),
            window(3, None, "nobody"),
        ];
        let refused = Selector::Process(100).pick(&windows).unwrap_err();
        assert!(refused.contains("2 windows match"), "{refused}");
        assert!(
            !refused.contains("first") && !refused.contains("second"),
            "{refused}"
        );
        // A window of an unknown process is matched by its title only.
        assert_eq!(
            Selector::Title("nobody").pick(&windows).map(|w| w.id),
            Ok(3)
        );
    }

    #[test]
    fn ambiguous_candidates_do_not_disclose_titles_or_processes() {
        let windows: Vec<WindowInfo> = (0..15)
            .map(|i| window(i, Some(i as u32 + 1), "same"))
            .collect();
        let refused = Selector::Title("same").pick(&windows).unwrap_err();
        assert!(refused.contains("15 windows match"), "{refused}");
        assert!(
            !refused.contains("same") && !refused.contains("pid 11 "),
            "{refused}"
        );
    }

    #[test]
    fn password_managers_are_blocked() {
        assert!(is_blocked("keepassxc"));
        assert!(is_blocked("1password.exe"));
        assert!(!is_blocked("notepad.exe"));
        assert!(!is_blocked(""));
    }

    #[cfg(not(windows))]
    #[test]
    fn redaction_only_blocks_unidentified_processes() {
        let mut windows = [
            window(1, None, "unknown process"),
            window(2, Some(20), "ordinary process"),
        ];
        windows[0].process.clear();
        windows[0].blocked = false;
        windows[1].process = "notepad".into();
        windows[1].blocked = false;

        mark_unknown_processes_blocked(&mut windows);

        assert!(windows[0].blocked);
        assert!(!windows[1].blocked);
        assert!(!is_blocked(""));
    }

    #[cfg(windows)]
    #[test]
    fn redaction_inventory_restores_thread_dpi_context() {
        use windows::Win32::UI::HiDpi::{
            AreDpiAwarenessContextsEqual, GetThreadDpiAwarenessContext,
        };
        // SAFETY: both calls query the current thread's DPI context.
        let before = unsafe { GetThreadDpiAwarenessContext() };
        let result = list_for_redaction();
        let after = unsafe { GetThreadDpiAwarenessContext() };
        assert!(unsafe { AreDpiAwarenessContextsEqual(before, after) }.as_bool());
        assert!(result.is_ok(), "{result:?}");
    }

    #[cfg(windows)]
    #[test]
    fn redaction_inventory_includes_own_untitled_tool_window() {
        use crate::wgc::test_support::{TestWindow, rgb};
        let Some(window) = TestWindow::create_tool_window(200, 200, 100, 80, rgb(20, 30, 40))
        else {
            eprintln!("no desktop; fixture not run");
            return;
        };
        let id = window.hwnd() as u64;
        let inventory = super::list_for_redaction().expect("redaction inventory");
        assert!(inventory.iter().any(|w| w.id == id), "tool window missing");
        assert!(!super::list().unwrap().iter().any(|w| w.id == id));
    }
}
