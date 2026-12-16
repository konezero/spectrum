//! The display scale factor of an observed window, as reported by the platform.
//! See `docs/phase3-perception-design.md#scale-source`.
//!
//! Logical units are 1/96-inch device-independent pixels, so `physical_per_logical` is
//! the window's effective DPI divided by 96 (1.5 at 150%). The value is sampled when
//! the function is called; it is not tied to a captured frame, and a window moved to
//! another monitor can change it. When the platform does not report a usable value the
//! result is `None`; callers must keep the scale unknown instead of assuming 1.0.

/// Where a window's DPI was read from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScaleSource {
    /// `GetDpiForWindow` of a per-monitor DPI-aware window: the DPI the window itself
    /// reports rendering at.
    WindowDpi,
    /// The effective DPI of the monitor that holds most of a DPI-unaware or
    /// system-aware window. The compositor stretches such a window from its own DPI to
    /// this monitor DPI, so captured physical pixels relate to logical units by it.
    MonitorEffectiveDpi,
}

impl ScaleSource {
    pub fn as_str(self) -> &'static str {
        match self {
            ScaleSource::WindowDpi => "window_dpi",
            ScaleSource::MonitorEffectiveDpi => "monitor_effective_dpi",
        }
    }
}

/// A platform-reported scale for one window.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WindowScale {
    /// Dots per inch, 96 at 100%.
    pub dpi: u32,
    /// `dpi / 96`: physical pixels per logical unit.
    pub physical_per_logical: f64,
    pub source: ScaleSource,
}

impl WindowScale {
    #[cfg_attr(not(windows), allow(dead_code))]
    fn from_dpi(dpi: u32, source: ScaleSource) -> Option<Self> {
        (dpi > 0).then(|| Self {
            dpi,
            physical_per_logical: f64::from(dpi) / 96.0,
            source,
        })
    }
}

/// The scale of the window with platform handle `id` (an `HWND` on Windows), or `None`
/// when it is not reported: the window is gone, its DPI awareness is unknown, the DPI
/// query fails, or the platform has no supported source (X11 today).
#[cfg(windows)]
pub fn window_scale(id: u64) -> Option<WindowScale> {
    use std::ffi::c_void;
    use windows::Win32::Foundation::HWND;
    use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTONULL, MonitorFromWindow};
    use windows::Win32::UI::HiDpi::{
        DPI_AWARENESS_PER_MONITOR_AWARE, DPI_AWARENESS_SYSTEM_AWARE, DPI_AWARENESS_UNAWARE,
        GetAwarenessFromDpiAwarenessContext, GetDpiForMonitor, GetDpiForWindow,
        GetWindowDpiAwarenessContext, MDT_EFFECTIVE_DPI,
    };
    use windows::Win32::UI::WindowsAndMessaging::IsWindow;

    let hwnd = HWND(id as usize as *mut c_void);
    // Monitor DPI queries are only unvirtualized for a per-monitor-aware caller.
    let _dpi = crate::windows_dpi::PhysicalDpi::enter().ok()?;
    // SAFETY: these calls only read window and monitor state; a stale handle makes
    // IsWindow false or the queries fail, which is reported as unknown.
    unsafe {
        if !IsWindow(Some(hwnd)).as_bool() {
            return None;
        }
        let awareness = GetAwarenessFromDpiAwarenessContext(GetWindowDpiAwarenessContext(hwnd));
        if awareness == DPI_AWARENESS_PER_MONITOR_AWARE {
            WindowScale::from_dpi(GetDpiForWindow(hwnd), ScaleSource::WindowDpi)
        } else if awareness == DPI_AWARENESS_UNAWARE || awareness == DPI_AWARENESS_SYSTEM_AWARE {
            let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONULL);
            if monitor.is_invalid() {
                return None;
            }
            let (mut x, mut y) = (0u32, 0u32);
            GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut x, &mut y).ok()?;
            if x != y {
                return None;
            }
            WindowScale::from_dpi(x, ScaleSource::MonitorEffectiveDpi)
        } else {
            None
        }
    }
}

/// X11 and other platforms: no reliable per-window scale source is used yet
/// (`Xft.dpi` and RandR physical sizes are toolkit- or hardware-dependent).
#[cfg(not(windows))]
pub fn window_scale(_id: u64) -> Option<WindowScale> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_dpi_is_unknown_and_known_dpi_divides_by_96() {
        assert_eq!(WindowScale::from_dpi(0, ScaleSource::WindowDpi), None);
        let s = WindowScale::from_dpi(144, ScaleSource::WindowDpi).unwrap();
        assert_eq!(s.physical_per_logical, 1.5);
        assert_eq!(s.source.as_str(), "window_dpi");
    }

    #[cfg(not(windows))]
    #[test]
    fn other_platforms_report_unknown() {
        assert_eq!(window_scale(1), None);
    }

    /// Creates hidden (never shown) windows on a private thread with chosen DPI
    /// awareness and reads their scale. No window is shown and no input is sent.
    #[cfg(windows)]
    #[test]
    fn reads_the_dpi_of_hidden_test_windows() {
        use windows::Win32::Foundation::HWND;
        use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTONULL, MonitorFromWindow};
        use windows::Win32::UI::HiDpi::{
            DPI_AWARENESS_CONTEXT, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
            DPI_AWARENESS_CONTEXT_UNAWARE, GetDpiForMonitor, GetDpiForWindow, MDT_EFFECTIVE_DPI,
            SetThreadDpiAwarenessContext,
        };
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, WINDOW_EX_STYLE, WS_POPUP,
        };
        use windows::core::w;

        fn hidden(context: DPI_AWARENESS_CONTEXT) -> Option<HWND> {
            // SAFETY: affects only this test thread; the window is destroyed by the caller.
            unsafe {
                SetThreadDpiAwarenessContext(context);
                CreateWindowExW(
                    WINDOW_EX_STYLE::default(),
                    w!("STATIC"),
                    w!("spectrum-scale-test"),
                    WS_POPUP,
                    0,
                    0,
                    64,
                    64,
                    None,
                    None,
                    None,
                    None,
                )
                .ok()
            }
        }

        std::thread::spawn(|| {
            let Some(aware) = hidden(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) else {
                assert!(
                    !crate::wgc::test_support::required(),
                    "no desktop for a hidden test window"
                );
                eprintln!("skipped: no desktop for a hidden test window");
                return;
            };
            let unaware = hidden(DPI_AWARENESS_CONTEXT_UNAWARE).expect("second hidden window");
            // SAFETY: read-only queries on windows this thread owns.
            let (window_dpi, monitor_dpi) = unsafe {
                let (mut x, mut y) = (0u32, 0u32);
                let _ = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
                GetDpiForMonitor(
                    MonitorFromWindow(unaware, MONITOR_DEFAULTTONULL),
                    MDT_EFFECTIVE_DPI,
                    &mut x,
                    &mut y,
                )
                .unwrap();
                (GetDpiForWindow(aware), x)
            };

            let a = window_scale(aware.0 as usize as u64).expect("per-monitor window scale");
            assert_eq!(a.source, ScaleSource::WindowDpi);
            assert_eq!(a.dpi, window_dpi);
            assert_eq!(a.physical_per_logical, f64::from(window_dpi) / 96.0);

            // A DPI-unaware window reports 96 itself, but it is stretched to the
            // monitor DPI, so the monitor value is the one that maps captured pixels.
            let u = window_scale(unaware.0 as usize as u64).expect("unaware window scale");
            assert_eq!(u.source, ScaleSource::MonitorEffectiveDpi);
            assert_eq!(u.dpi, monitor_dpi);

            // SAFETY: both windows belong to this thread.
            unsafe {
                DestroyWindow(aware).unwrap();
                DestroyWindow(unaware).unwrap();
            }
            assert_eq!(window_scale(aware.0 as usize as u64), None);
        })
        .join()
        .unwrap();
    }
}
