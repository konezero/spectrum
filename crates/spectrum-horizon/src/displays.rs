//! Display discovery only. It grants no capture or input capability.
use crate::targets::Bounds;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Display {
    /// Physical screen pixels, including negative virtual-desktop coordinates.
    pub bounds: Bounds,
    pub primary: bool,
}

/// Displays are a bounded snapshot, not stable identities for capture.
pub struct DisplayList {
    pub displays: Vec<Display>,
    pub truncated: bool,
}

#[cfg(windows)]
pub fn list() -> Result<DisplayList, String> {
    use windows::Win32::Foundation::{LPARAM, RECT};
    use windows::Win32::Graphics::Gdi::{
        EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO,
    };
    use windows::core::BOOL;
    let _dpi = crate::windows_dpi::PhysicalDpi::enter().map_err(str::to_owned)?;

    const LIMIT: usize = 64;
    struct Collected {
        displays: Vec<Display>,
        truncated: bool,
        failed: bool,
    }
    unsafe extern "system" fn collect(
        monitor: HMONITOR,
        _: HDC,
        _: *mut RECT,
        param: LPARAM,
    ) -> BOOL {
        // SAFETY: EnumDisplayMonitors receives the live Collected pointer below.
        let collected = unsafe { &mut *(param.0 as *mut Collected) };
        if collected.displays.len() == LIMIT {
            collected.truncated = true;
            return BOOL(1);
        }
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: info has the required size and is valid for the call.
        if !unsafe { GetMonitorInfoW(monitor, &raw mut info) }.as_bool() {
            collected.failed = true;
            return BOOL(0);
        }
        let rect = info.rcMonitor;
        let width = i64::from(rect.right) - i64::from(rect.left);
        let height = i64::from(rect.bottom) - i64::from(rect.top);
        let (Ok(width), Ok(height)) = (u32::try_from(width), u32::try_from(height)) else {
            collected.failed = true;
            return BOOL(0);
        };
        if width == 0 || height == 0 {
            collected.failed = true;
            return BOOL(0);
        }
        collected.displays.push(Display {
            bounds: Bounds {
                x: rect.left,
                y: rect.top,
                width,
                height,
            },
            primary: info.dwFlags & 1 != 0,
        });
        BOOL(1)
    }
    let mut collected = Collected {
        displays: Vec::new(),
        truncated: false,
        failed: false,
    };
    // SAFETY: callback and data remain valid during this synchronous call.
    let ok = unsafe {
        EnumDisplayMonitors(
            None,
            None,
            Some(collect),
            LPARAM(&raw mut collected as isize),
        )
    };
    if !ok.as_bool() || collected.failed {
        return Err("display enumeration could not be completed".into());
    }
    Ok(DisplayList {
        displays: collected.displays,
        truncated: collected.truncated,
    })
}

#[cfg(not(windows))]
pub fn list() -> Result<DisplayList, String> {
    Err("display discovery is not supported on this platform".into())
}

#[cfg(all(test, windows))]
mod tests {
    use windows::Win32::UI::HiDpi::{AreDpiAwarenessContextsEqual, GetThreadDpiAwarenessContext};

    #[test]
    fn discovery_restores_the_calling_thread_dpi_context() {
        // SAFETY: both functions query only the current thread's DPI context.
        let before = unsafe { GetThreadDpiAwarenessContext() };
        let result = super::list();
        let after = unsafe { GetThreadDpiAwarenessContext() };
        assert!(unsafe { AreDpiAwarenessContextsEqual(before, after) }.as_bool());
        let displays = result.expect("display discovery should run with per-monitor DPI awareness");
        assert!(
            displays
                .displays
                .iter()
                .all(|d| d.bounds.width > 0 && d.bounds.height > 0)
        );
    }
}
