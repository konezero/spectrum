//! `spectrum mcp --headless[:WxH]`: the MCP session runs against a private Xvfb display
//! that this process starts (Linux only). The headless screen is the only display the
//! session can list, capture or send input to; window discovery stays unsupported on
//! Linux. Nothing falls back to the person's desktop: on other platforms, or without
//! Xvfb, startup fails with `unsupported`.
//!
//! Capture and XTEST input connect to the headless display with its private cookie.
//! As a second guard, `DISPLAY` and `XAUTHORITY` of this process are pointed at the
//! headless display and `WAYLAND_DISPLAY` is removed, so any X11 connection made from
//! the environment also reaches only the headless server.

use std::ffi::OsString;
use std::path::PathBuf;

#[cfg(not(windows))]
use spectrum_horizon::displays::Display;
use spectrum_horizon::displays::DisplayList;
#[cfg(not(windows))]
use spectrum_runtime::Session;

pub(crate) const DEFAULT_SIZE: (u16, u16) = (1280, 800);

/// Parses `--headless` or `--headless:WxH`; `None` for any other argument.
pub(crate) fn parse_flag(arg: &str) -> Option<Result<(u16, u16), String>> {
    if arg == "--headless" {
        return Some(Ok(DEFAULT_SIZE));
    }
    let size = arg.strip_prefix("--headless:")?;
    Some(
        size.split_once('x')
            .and_then(|(w, h)| Some((w.parse::<u16>().ok()?, h.parse::<u16>().ok()?)))
            .filter(|(w, h)| *w > 0 && *h > 0)
            .ok_or_else(|| format!("--headless needs a size WxH, not {size}")),
    )
}

/// Keeps the headless display (and the processes launched into it) for the MCP session.
/// Dropping it stops Xvfb.
pub(crate) struct Active {
    #[cfg(target_os = "linux")]
    _launched: Vec<spectrum_horizon::application::LaunchedApplication>,
}

#[cfg(target_os = "linux")]
mod platform {
    use std::sync::{Arc, Mutex, PoisonError};

    use spectrum_horizon::x11::headless::HeadlessDisplay;

    static ACTIVE: Mutex<Option<Arc<HeadlessDisplay>>> = Mutex::new(None);

    pub(super) fn current() -> Option<Arc<HeadlessDisplay>> {
        ACTIVE
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(super) fn install(display: HeadlessDisplay) -> Result<Arc<HeadlessDisplay>, String> {
        let mut slot = ACTIVE.lock().unwrap_or_else(PoisonError::into_inner);
        if slot.is_some() {
            return Err("busy: a headless display is already active in this process".into());
        }
        let display = Arc::new(display);
        *slot = Some(Arc::clone(&display));
        Ok(display)
    }

    pub(super) fn uninstall() -> Option<Arc<HeadlessDisplay>> {
        ACTIVE.lock().unwrap_or_else(PoisonError::into_inner).take()
    }
}

/// Starts the headless display and launches each executable into it (absolute path,
/// no shell). Must be called from the main thread before other threads start: Xvfb's
/// parent-death signal follows the calling thread, and this changes the environment.
#[cfg(target_os = "linux")]
pub(crate) fn start(
    (width, height): (u16, u16),
    launches: Vec<(PathBuf, Vec<OsString>)>,
) -> Result<Active, String> {
    use spectrum_horizon::x11::headless::HeadlessDisplay;

    let server = HeadlessDisplay::start(width, height).map_err(|e| e.to_string())?;
    // SAFETY: called from `mcp::run` before it spawns any thread; the only other thread
    // that may still exist is Xvfb's start-up reader, which does not read the environment.
    unsafe {
        std::env::set_var("DISPLAY", server.display());
        std::env::set_var("XAUTHORITY", server.auth_file());
        std::env::remove_var("WAYLAND_DISPLAY");
    }
    let server = platform::install(server)?;
    let mut launched = Vec::with_capacity(launches.len());
    for (path, arguments) in launches {
        match server.launch(&path, &arguments) {
            Ok(app) => launched.push(app),
            Err(error) => {
                drop(server);
                drop(platform::uninstall());
                return Err(error);
            }
        }
    }
    Ok(Active {
        _launched: launched,
    })
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn start(
    _size: (u16, u16),
    _launches: Vec<(PathBuf, Vec<OsString>)>,
) -> Result<Active, String> {
    Err("unsupported: --headless is implemented only on Linux (Xvfb); attach an existing window or display instead".into())
}

#[cfg(target_os = "linux")]
impl Drop for Active {
    fn drop(&mut self) {
        // The last reference stops Xvfb; capture sources fail afterwards.
        drop(platform::uninstall());
    }
}

/// Whether this process runs an MCP session against a headless display.
pub(crate) fn active() -> bool {
    #[cfg(target_os = "linux")]
    {
        platform::current().is_some()
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

#[cfg(target_os = "linux")]
fn headless_display(
    display: &Display,
) -> Result<std::sync::Arc<spectrum_horizon::x11::headless::HeadlessDisplay>, String> {
    let server = platform::current()
        .ok_or("unsupported: display capture is only available on Windows or in a Linux --headless MCP session")?;
    if *display != screen(&server) {
        return Err("stale_reference: the display is not the headless screen".into());
    }
    Ok(server)
}

#[cfg(target_os = "linux")]
fn screen(server: &spectrum_horizon::x11::headless::HeadlessDisplay) -> Display {
    let (width, height) = server.size();
    Display {
        bounds: spectrum_horizon::targets::Bounds {
            x: 0,
            y: 0,
            width: u32::from(width),
            height: u32::from(height),
        },
        primary: true,
    }
}

/// The displays the MCP session may use: only the headless screen while one is active.
pub(crate) fn display_inventory() -> Result<DisplayList, String> {
    #[cfg(target_os = "linux")]
    if let Some(server) = platform::current() {
        return Ok(DisplayList {
            displays: vec![screen(&server)],
            truncated: false,
        });
    }
    spectrum_horizon::displays::list()
}

/// Captures the headless screen.
#[cfg(target_os = "linux")]
pub(crate) fn open_display(display: Display) -> Result<Session, String> {
    let source = headless_display(&display)?
        .screen_source()
        .map_err(|e| e.to_string())?;
    Ok(Session::attach(
        source,
        spectrum_runtime::SessionConfig::default(),
    ))
}

#[cfg(not(any(windows, target_os = "linux")))]
pub(crate) fn open_display(_: Display) -> Result<Session, String> {
    Err("unsupported: display capture is only available on Windows".into())
}

/// XTEST input bound to the headless display's own authenticated connection.
#[cfg(target_os = "linux")]
pub(crate) fn display_input_sink(
    display: Display,
) -> Result<Box<dyn spectrum_runtime::InputSink + Send>, String> {
    let input = headless_display(&display)?
        .screen_input()
        .map_err(|e| e.to_string())?;
    Ok(Box::new(input))
}

#[cfg(not(any(windows, target_os = "linux")))]
pub(crate) fn display_input_sink(
    _: Display,
) -> Result<Box<dyn spectrum_runtime::InputSink + Send>, String> {
    Err("unsupported: display input is only supported on Windows".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_headless_flag() {
        assert_eq!(parse_flag("--headless"), Some(Ok(DEFAULT_SIZE)));
        assert_eq!(parse_flag("--headless:640x480"), Some(Ok((640, 480))));
        for bad in ["--headless:0x10", "--headless:640", "--headless:70000x1"] {
            assert!(parse_flag(bad).is_some_and(|r| r.is_err()), "{bad}");
        }
        assert_eq!(parse_flag("--allow-input"), None);
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn headless_is_unsupported_off_linux() {
        let error = start((64, 64), Vec::new()).err().unwrap();
        assert!(error.starts_with("unsupported:"), "{error}");
        assert!(!active());
    }
}
