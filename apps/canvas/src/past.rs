//! Whether a window frame older than the newest may be given. Masking (secret fields,
//! blocked windows, OCR secrets) is checked against the window as it is now, which
//! describes the newest frame; an older frame could show a field where it was, or one
//! removed since. Current fields cannot reveal fields removed since then.
//!
//! So an older frame is compared with the newest, pixel by pixel. Where they are the same
//! the newest frame's checks hold; the boxes around the pixels that differ are painted
//! black, as unchecked, whatever changed there (a caret, a secret, anything). When more
//! than a little changed it is refused, unless the person allows unverified older window
//! frames, which then behave as before. See docs/phase2-canvas-design.md, "Observation
//! and privacy".
//!
//! The same for the local API and for the model.

use std::time::Duration;

use spectrum_contracts::Rect;

use crate::access::{self, Field};
use crate::observe::{Observer, Target};
use crate::{redact, targets};

/// Added around a field's box, in pixels: its edge shows when it grows or shrinks.
const MARGIN: i64 = 4;

/// How long to let capture catch up with what the application said about its fields.
const SETTLE: Duration = Duration::from_millis(150);

/// Most of a frame's area that may differ from the newest and still be given, painted:
/// a hypothesis, not measured (a blinking caret is a few hundred pixels).
const MOST_CHANGED_SHARE: f64 = 0.01;

/// Most painted boxes: a hypothesis, not measured.
const MOST_CHANGED_BOXES: usize = 16;

/// How older frames that are given are treated.
#[derive(Debug, Default, PartialEq)]
pub struct Past {
    /// To be painted in every frame given: the secret fields' places, unchanged since
    /// the oldest frame (with the opt-in), or the boxes in `changed`.
    pub paint: Vec<(f64, f64, f64, f64)>,
    /// Given although it could not be verified: the person allows it.
    pub unverified: bool,
    /// Where an older frame differs from the newest, painted as unchecked.
    pub changed: Vec<Changed>,
    /// The newest frame it was compared with, when it was.
    pub compared_with: Option<u64>,
}

/// A box of an older frame that differs from the newest frame, painted.
#[derive(Debug, Clone, PartialEq)]
pub struct Changed {
    /// In the frame's pixels.
    pub area: Rect,
    /// What the system says is there, when it says: informative only, the box is
    /// painted either way.
    pub reason: Option<&'static str>,
}

impl Past {
    /// The painted boxes, for an answer or the state.
    pub fn changed_json(&self) -> serde_json::Value {
        serde_json::Value::Array(
            self.changed
                .iter()
                .map(|c| {
                    serde_json::json!({
                        "x": c.area.x, "y": c.area.y,
                        "width": c.area.width, "height": c.area.height,
                        "reason": c.reason,
                    })
                })
                .collect(),
        )
    }

    /// A sentence for the model, empty when nothing was painted for this reason.
    pub fn describe_changed(&self) -> String {
        if self.changed.is_empty() {
            return String::new();
        }
        let boxes: Vec<String> = self
            .changed
            .iter()
            .map(|c| {
                let r = c.area;
                let why = c.reason.map(|w| format!(", {w}")).unwrap_or_default();
                format!(
                    "x={} y={} width={} height={}{why}",
                    r.x, r.y, r.width, r.height
                )
            })
            .collect();
        format!(
            " {} area(s) changed after the person asked and are painted black, unchecked: {}.",
            boxes.len(),
            boxes.join("; ")
        )
    }
}

/// Why older frames are not given.
#[derive(Debug, PartialEq, Eq)]
pub enum Refused {
    /// A secret field's place has changed, or cannot be compared.
    Unverified,
    /// The window's fields could not be read, where an unchecked image is not given.
    NotChecked(String),
    /// Current window inventory cannot establish what was visible in an older screen frame.
    ScreenHistory,
}

fn screen_history(newest: Option<u64>, frames: &[u64]) -> Result<(), Refused> {
    if frames.iter().any(|frame| Some(*frame) != newest) {
        Err(Refused::ScreenHistory)
    } else {
        Ok(())
    }
}

/// The places, in the window's pixels, of its secret fields; `None` when one is not
/// wholly in view, so that nothing shows what its place held.
fn places(fields: &[&Field], origin: (i32, i32), size: (u32, u32)) -> Option<Vec<Rect>> {
    let (width, height) = (i64::from(size.0), i64::from(size.1));
    fields
        .iter()
        .map(|f| {
            let (x, y, w, h) = f.bounds.filter(|_| !f.offscreen)?;
            let (x, y) = (
                i64::from(x) - i64::from(origin.0),
                i64::from(y) - i64::from(origin.1),
            );
            let (right, bottom) = (x + i64::from(w), y + i64::from(h));
            if w <= 0 || h <= 0 || x < 0 || y < 0 || right > width || bottom > height {
                return None;
            }
            let (x0, y0) = ((x - MARGIN).max(0), (y - MARGIN).max(0));
            let (x1, y1) = ((right + MARGIN).min(width), (bottom + MARGIN).min(height));
            Some(Rect {
                x: x0 as u32,
                y: y0 as u32,
                width: (x1 - x0) as u32,
                height: (y1 - y0) as u32,
            })
        })
        .collect()
}

/// What to do with older frames of a window with `fields`. `unchanged` says whether
/// none of the places has changed since the oldest of them.
fn decide(
    fields: &[Field],
    window: Option<((i32, i32), (u32, u32))>,
    unchanged: impl FnOnce(&[Rect]) -> bool,
    allow: bool,
) -> Result<Past, Refused> {
    let secret: Vec<&Field> = fields
        .iter()
        .filter(|f| redact::is_secret(f, true))
        .collect();
    if secret.is_empty() {
        return Ok(Past::default());
    }
    let verified = window
        .and_then(|(origin, size)| places(&secret, origin, size))
        .filter(|places| unchanged(places));
    match verified {
        Some(places) => Ok(Past {
            paint: places
                .iter()
                .map(|r| {
                    (
                        f64::from(r.x),
                        f64::from(r.y),
                        f64::from(r.width),
                        f64::from(r.height),
                    )
                })
                .collect(),
            unverified: false,
            ..Past::default()
        }),
        None if allow => Ok(Past {
            paint: Vec::new(),
            unverified: true,
            ..Past::default()
        }),
        None => Err(Refused::Unverified),
    }
}

/// Whether the frames `frames` of what `observer` observes may be given. Nothing is
/// asked of the newest window frame. Older window frames are given with the areas that
/// differ from the newest painted, when those are small (`within_limits`), with or without
/// optional masking; otherwise only with the person's opt-in, as unverified.
/// Older screen frames are always refused: current window positions do not describe them.
pub fn check(
    observer: &Observer,
    masking: bool,
    allow: bool,
    frames: &[u64],
) -> Result<Past, Refused> {
    let newest = observer.newest().map(|r| r.frame.0);
    let Target::Window { id, .. } = &observer.target else {
        screen_history(newest, frames)?;
        return Ok(Past::default());
    };
    let Some(&oldest) = frames.iter().min() else {
        return Ok(Past::default());
    };
    if Some(oldest) == newest {
        return Ok(Past::default());
    }
    if !allow {
        let compared = observer
            .changed_since(frames)
            .map_err(|_| Refused::Unverified)?;
        return within_limits(compared, caret::area(*id)).ok_or(Refused::Unverified);
    }
    if !masking {
        return Ok(Past {
            paint: Vec::new(),
            unverified: true,
            ..Past::default()
        });
    }
    let fields = match access::input_fields(*id) {
        Ok(fields) => fields,
        // Not knowing is refused where an unchecked image is; elsewhere the answer
        // says that nothing was checked.
        Err(e) if cfg!(windows) => return Err(Refused::NotChecked(e)),
        Err(_) => {
            return Ok(Past {
                paint: Vec::new(),
                unverified: true,
                ..Past::default()
            });
        }
    };
    let origin = targets::bounds(*id).map(|b| (b.x, b.y));
    let size = newest.and_then(|f| observer.frame_size(f).ok());
    let mut past = decide(
        &fields,
        origin.zip(size),
        |places| {
            let Some(after) = observer.now() else {
                return false;
            };
            std::thread::sleep(SETTLE);
            observer.unchanged_since(oldest, places, after)
        },
        allow,
    )?;
    // A current field query cannot exclude fields removed after an older frame.
    past.unverified = true;
    Ok(past)
}

/// The boxes where the frames differ from the newest, painted, when they are few and
/// small enough. `caret` is where the system says the caret is, in the frame's pixels.
fn within_limits(
    (newest, (width, height), boxes): crate::observe::ChangedSince,
    caret: Option<Rect>,
) -> Option<Past> {
    let area: u64 = boxes
        .iter()
        .map(|r| u64::from(r.width) * u64::from(r.height))
        .sum();
    let most = (f64::from(width) * f64::from(height) * MOST_CHANGED_SHARE) as u64;
    if boxes.len() > MOST_CHANGED_BOXES || area > most {
        return None;
    }
    let touches = |a: &Rect, b: &Rect| {
        a.x < b.x + b.width && b.x < a.x + a.width && a.y < b.y + b.height && b.y < a.y + a.height
    };
    let changed: Vec<Changed> = boxes
        .into_iter()
        .map(|area| Changed {
            area,
            reason: caret
                .filter(|c| touches(&area, c))
                .map(|_| "caret (native)"),
        })
        .collect();
    Some(Past {
        paint: changed
            .iter()
            .map(|c| {
                let r = c.area;
                (
                    f64::from(r.x),
                    f64::from(r.y),
                    f64::from(r.width),
                    f64::from(r.height),
                )
            })
            .collect(),
        unverified: false,
        changed,
        compared_with: Some(newest),
    })
}

/// Where the system says the window's caret is, in the window's pixels.
mod caret {
    use spectrum_contracts::Rect;

    #[cfg(windows)]
    pub fn area(window: u64) -> Option<Rect> {
        use windows::Win32::Foundation::{HWND, POINT};
        use windows::Win32::Graphics::Gdi::ClientToScreen;
        use windows::Win32::UI::WindowsAndMessaging::{
            GUITHREADINFO, GetGUIThreadInfo, GetWindowThreadProcessId,
        };
        let origin = crate::targets::bounds(window)?;
        let hwnd = HWND(window as usize as *mut _);
        // SAFETY: plain queries on a window handle; a stale handle makes them fail.
        unsafe {
            let thread = GetWindowThreadProcessId(hwnd, None);
            if thread == 0 {
                return None;
            }
            let mut info = GUITHREADINFO {
                cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
                ..Default::default()
            };
            GetGUIThreadInfo(thread, &raw mut info).ok()?;
            let r = info.rcCaret;
            if info.hwndCaret.is_invalid() || r.right <= r.left || r.bottom <= r.top {
                return None;
            }
            let mut corner = POINT {
                x: r.left,
                y: r.top,
            };
            if !ClientToScreen(info.hwndCaret, &raw mut corner).as_bool() {
                return None;
            }
            let (x, y) = (corner.x - origin.x, corner.y - origin.y);
            (x >= 0 && y >= 0).then(|| Rect {
                x: x as u32,
                y: y as u32,
                width: (r.right - r.left) as u32,
                height: (r.bottom - r.top) as u32,
            })
        }
    }

    #[cfg(not(windows))]
    pub fn area(_window: u64) -> Option<Rect> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    #[ignore = "uses a real window and capture; run separately from screen inventory tests"]
    fn removed_native_password_field_does_not_make_old_frame_verified() {
        use spectrum_horizon::wgc::WgcSource;
        use std::sync::mpsc;
        use std::time::{Duration, Instant};
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, DispatchMessageW, MSG, PM_REMOVE, PeekMessageW,
            TranslateMessage, WINDOW_EX_STYLE, WINDOW_STYLE, WS_CHILD, WS_OVERLAPPEDWINDOW,
            WS_VISIBLE,
        };
        use windows::core::w;
        let (created_tx, created_rx) = mpsc::channel();
        let (command_tx, command_rx) = mpsc::channel::<bool>();
        let thread = std::thread::spawn(move || unsafe {
            let parent = CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("STATIC"),
                w!("Spectrum historical fixture"),
                WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                200,
                200,
                300,
                180,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let child = CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("EDIT"),
                w!("synthetic-only"),
                WS_CHILD | WS_VISIBLE | WINDOW_STYLE(0x20),
                20,
                20,
                120,
                30,
                Some(parent),
                None,
                None,
                None,
            )
            .unwrap();
            created_tx.send(parent.0 as usize as u64).unwrap();
            let mut child = Some(child);
            let mut msg = MSG::default();
            loop {
                match command_rx.try_recv() {
                    Ok(true) => {
                        if let Some(child) = child.take() {
                            let _ = DestroyWindow(child);
                        }
                    }
                    Ok(false) | Err(mpsc::TryRecvError::Disconnected) => break,
                    Err(mpsc::TryRecvError::Empty) => {}
                }
                while PeekMessageW(&raw mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&raw const msg);
                    DispatchMessageW(&raw const msg);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            let _ = DestroyWindow(parent);
        });
        struct Fixture(mpsc::Sender<bool>, Option<std::thread::JoinHandle<()>>);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = self.0.send(false);
                if let Some(thread) = self.1.take() {
                    let _ = thread.join();
                }
            }
        }
        let fixture = Fixture(command_tx, Some(thread));
        let id = created_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let source = WgcSource::connect_window(id as isize).unwrap();
        let observer = Observer::start(
            source,
            Target::Window {
                id,
                title: "fixture".into(),
                process: "fixture".into(),
                pid: Some(std::process::id()),
            },
            false,
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while observer.newest().is_none() {
            observer.pump().unwrap();
            assert!(Instant::now() < deadline, "no initial frame");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            access::input_fields(id)
                .unwrap()
                .iter()
                .any(|field| field.password)
        );
        let before = observer.newest().unwrap().frame.0;
        fixture.0.send(true).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            observer.pump().unwrap();
            let absent = !access::input_fields(id)
                .unwrap()
                .iter()
                .any(|field| field.password);
            if absent && observer.newest().unwrap().frame.0 > before {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "field removal or changed frame not observed"
            );
            std::thread::sleep(Duration::from_millis(30));
        }
        assert!(
            observer.image(Some(before), None).is_ok(),
            "older frame must still be retained"
        );
        assert_eq!(
            check(&observer, true, false, &[before]),
            Err(Refused::Unverified)
        );
        assert_eq!(
            check(&observer, false, false, &[before]),
            Err(Refused::Unverified)
        );
        assert!(check(&observer, true, true, &[before]).unwrap().unverified);
        let newest = observer.newest().unwrap().frame.0;
        assert_eq!(
            check(&observer, true, false, &[newest]),
            Ok(Past::default())
        );
        let shared = crate::api::Shared::new();
        shared.set_observer(Some(std::sync::Arc::clone(&observer)));
        let path = format!("/v1/image?frame={before}");
        let denied = crate::api::fixture_request(std::sync::Arc::clone(&shared), &path);
        assert_eq!(denied.status, 409);
        assert!(denied.text().contains("past_not_masked"));
        assert!(!denied.text().contains("synthetic-only"));
        assert_ne!(denied.header("content-type"), Some("image/png"));
        let denied_mcp = crate::api::fixture_mcp_picture(
            std::sync::Arc::clone(&shared),
            "canvas_image",
            serde_json::json!({"frame":before}),
        );
        assert_eq!(denied_mcp["result"]["isError"], true);
        assert!(denied_mcp.to_string().contains("past_not_masked"));
        assert!(
            denied_mcp["result"]["content"]
                .as_array()
                .unwrap()
                .iter()
                .all(|part| part["type"] != "image")
        );
        let denied_sheet = crate::api::fixture_mcp_picture(
            std::sync::Arc::clone(&shared),
            "canvas_filmstrip",
            serde_json::json!({"since":before,"frames":2}),
        );
        assert_eq!(denied_sheet["result"]["isError"], true, "{denied_sheet}");
        assert!(denied_sheet.to_string().contains("past_not_masked"));
        assert!(
            denied_sheet["result"]["content"]
                .as_array()
                .unwrap()
                .iter()
                .all(|part| part["type"] != "image")
        );
        shared.set_unverified_past(true);
        let allowed = crate::api::fixture_request(std::sync::Arc::clone(&shared), &path);
        assert_eq!(allowed.status, 200, "{}", allowed.text());
        assert_eq!(allowed.header("x-unverified-past"), Some("true"));
        assert!(allowed.body.starts_with(b"\x89PNG"));
        let allowed_mcp = crate::api::fixture_mcp_picture(
            std::sync::Arc::clone(&shared),
            "canvas_image",
            serde_json::json!({"frame":before}),
        );
        assert_ne!(allowed_mcp["result"]["isError"], true);
        let content = allowed_mcp["result"]["content"].as_array().unwrap();
        let metadata: serde_json::Value =
            serde_json::from_str(content[0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(metadata["unverified_past"], true);
        assert_eq!(metadata["frame"], before);
        assert_eq!(content[1]["type"], "image");
        let allowed_sheet = crate::api::fixture_mcp_picture(
            std::sync::Arc::clone(&shared),
            "canvas_filmstrip",
            serde_json::json!({"since":before,"frames":2}),
        );
        assert_ne!(allowed_sheet["result"]["isError"], true, "{allowed_sheet}");
        let parts = allowed_sheet["result"]["content"].as_array().unwrap();
        let metadata: serde_json::Value =
            serde_json::from_str(parts[0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(metadata["unverified_past"], true);
        assert!(
            metadata["filmstrip"]["frames"]
                .as_array()
                .is_some_and(|frames| frames.len() >= 2)
        );
        assert_eq!(parts[1]["type"], "image");
    }

    #[test]
    fn old_window_frames_require_unverified_opt_in_even_when_masking_is_off() {
        use spectrum_contracts::Delivery;
        use spectrum_horizon::synthetic::SyntheticSource;
        let source = SyntheticSource::new(64, 48, Delivery::ChangeDriven);
        let control = source.control();
        let observer = Observer::start(
            source,
            Target::Window {
                id: 0,
                title: String::new(),
                process: String::new(),
                pid: None,
            },
            false,
        );
        observer.pump().unwrap();
        control.mark_changed();
        observer.pump().unwrap();
        for masking in [false, true] {
            assert_eq!(
                check(&observer, masking, false, &[1]),
                Err(Refused::Unverified)
            );
            assert_eq!(check(&observer, masking, false, &[2]), Ok(Past::default()));
        }
        assert_eq!(
            check(&observer, false, true, &[1]),
            Ok(Past {
                paint: Vec::new(),
                unverified: true,
                ..Past::default()
            })
        );
    }

    /// A window whose frames are given pixel buffers, one per poll.
    struct Scripted {
        surface: spectrum_contracts::Surface,
        frames: std::collections::VecDeque<Vec<u8>>,
        next: u64,
    }

    impl spectrum_horizon::CaptureSource for Scripted {
        fn surface(&self) -> &spectrum_contracts::Surface {
            &self.surface
        }
        fn now(&self) -> spectrum_contracts::MonotonicNanos {
            spectrum_contracts::MonotonicNanos(self.next * 1_000_000)
        }
        fn poll_frame(
            &mut self,
        ) -> Result<Option<spectrum_contracts::Frame>, spectrum_contracts::SpectrumError> {
            use spectrum_contracts::{Frame, FrameId, FrameMeta, TimeSource};
            let Some(pixels) = self.frames.pop_front() else {
                return Ok(None);
            };
            self.next += 1;
            Ok(Some(Frame {
                meta: FrameMeta {
                    id: FrameId(self.next),
                    surface: self.surface.id,
                    generation: self.surface.generation,
                    captured_at: self.now(),
                    time_source: TimeSource::Capture,
                },
                width: self.surface.width,
                height: self.surface.height,
                format: self.surface.format,
                pixels,
            }))
        }
    }

    const W: u32 = 200;
    const H: u32 = 100;

    /// An observer of a window that showed `frames`, in order (frame 1 first).
    fn showing(frames: Vec<Vec<u8>>) -> std::sync::Arc<Observer> {
        use spectrum_contracts::{
            Capabilities, Delivery, Generation, PixelFormat, Surface, SurfaceId, TimeSource,
        };
        let count = frames.len();
        let observer = Observer::start(
            Scripted {
                surface: Surface {
                    id: SurfaceId(1),
                    generation: Generation(1),
                    width: W,
                    height: H,
                    format: PixelFormat::Rgba8,
                    capabilities: Capabilities {
                        delivery: Delivery::ChangeDriven,
                        time_source: TimeSource::Capture,
                    },
                },
                frames: frames.into(),
                next: 0,
            },
            Target::Window {
                id: 0,
                title: String::new(),
                process: String::new(),
                pid: None,
            },
            false,
        );
        for _ in 0..count {
            observer.pump().unwrap();
        }
        assert_eq!(observer.newest().unwrap().frame.0, count as u64);
        observer
    }

    fn page() -> Vec<u8> {
        vec![200; (W * H * 4) as usize]
    }

    fn fill(pixels: &mut [u8], r: Rect, value: u8) {
        for y in r.y..r.y + r.height {
            for x in r.x..r.x + r.width {
                let i = ((y * W + x) * 4) as usize;
                pixels[i..i + 3].fill(value);
            }
        }
    }

    const CARET: Rect = Rect {
        x: 40,
        y: 10,
        width: 1,
        height: 18,
    };

    #[test]
    fn an_older_frame_that_differs_only_by_a_caret_is_given_with_the_caret_painted() {
        let mut asked = page();
        fill(&mut asked, CARET, 0);
        let observer = showing(vec![asked, page()]);
        for masking in [true, false] {
            let past = check(&observer, masking, false, &[1]).unwrap();
            assert!(!past.unverified);
            assert_eq!(past.compared_with, Some(2));
            assert_eq!(
                past.changed,
                [Changed {
                    area: CARET,
                    reason: None
                }]
            );
            assert_eq!(past.paint, [(40.0, 10.0, 1.0, 18.0)]);
            assert!(
                past.describe_changed()
                    .contains("x=40 y=10 width=1 height=18")
            );
        }
        // The newest frame itself needs nothing.
        assert_eq!(check(&observer, true, false, &[2]), Ok(Past::default()));
    }

    #[test]
    fn what_changed_is_painted_and_everything_else_is_the_newest_frame() {
        // An older frame showed a secret in a small area that is blank now.
        let secret = Rect {
            x: 130,
            y: 70,
            width: 24,
            height: 8,
        };
        let mut asked = page();
        fill(&mut asked, secret, 7);
        let observer = showing(vec![asked, page()]);
        let past = check(&observer, true, false, &[1]).unwrap();
        assert_eq!(past.changed.len(), 1);
        let mut image = observer.image(Some(1), None).unwrap();
        crate::ocr::paint(&mut image, &past.paint);
        let newest = observer.image(Some(2), None).unwrap();
        for (i, (px, now)) in image
            .pixels
            .chunks(4)
            .zip(newest.pixels.chunks(4))
            .enumerate()
        {
            assert_ne!(px[..3], [7, 7, 7], "a secret pixel left at {i}");
            assert!(px == now || px == [0, 0, 0, 255], "pixel {i}: {px:?}");
        }
    }

    #[test]
    fn an_older_frame_that_differs_much_is_refused_unless_allowed() {
        // 300 pixels: more than 1% of the 200x100 area (the box count: below).
        let mut asked = page();
        fill(
            &mut asked,
            Rect {
                x: 0,
                y: 0,
                width: 30,
                height: 10,
            },
            0,
        );
        let observer = showing(vec![asked, page()]);
        assert_eq!(
            check(&observer, true, false, &[1]),
            Err(Refused::Unverified)
        );
        // With the person's opt-in, older frames behave as before: given, unverified.
        let past = check(&observer, false, true, &[1]).unwrap();
        assert!(past.unverified && past.changed.is_empty() && past.paint.is_empty());
    }

    #[test]
    fn the_limits_on_changed_areas() {
        let boxes = |n: u32, side: u32| -> Vec<Rect> {
            (0..n)
                .map(|i| Rect {
                    x: i * 10,
                    y: 0,
                    width: side,
                    height: side,
                })
                .collect()
        };
        // 1000x1000: at most 10 000 pixels and 16 boxes.
        let size = (1000, 1000);
        assert!(within_limits((9, size, boxes(16, 25)), None).is_some());
        assert!(within_limits((9, size, boxes(17, 1)), None).is_none());
        assert!(
            within_limits(
                (
                    9,
                    size,
                    vec![Rect {
                        x: 0,
                        y: 0,
                        width: 100,
                        height: 100
                    }]
                ),
                None
            )
            .is_some()
        );
        assert!(
            within_limits(
                (
                    9,
                    size,
                    vec![Rect {
                        x: 0,
                        y: 0,
                        width: 100,
                        height: 101
                    }]
                ),
                None
            )
            .is_none()
        );
        // Where the system says the caret is: a reason, nothing more.
        let caret = Rect {
            x: 12,
            y: 0,
            width: 2,
            height: 20,
        };
        let past = within_limits((9, size, boxes(3, 5)), Some(caret)).unwrap();
        let reasons: Vec<_> = past.changed.iter().map(|c| c.reason).collect();
        assert_eq!(reasons, [None, Some("caret (native)"), None]);
        assert_eq!(past.paint.len(), 3);
        assert_eq!(past.changed_json()[1]["reason"], "caret (native)");
    }

    #[test]
    fn screen_history_refuses_old_or_unverifiable_frames() {
        assert_eq!(screen_history(Some(10), &[10]), Ok(()));
        assert_eq!(screen_history(Some(10), &[]), Ok(()));
        assert_eq!(
            screen_history(Some(10), &[9, 10]),
            Err(Refused::ScreenHistory)
        );
        assert_eq!(screen_history(None, &[10]), Err(Refused::ScreenHistory));
    }

    fn field(name: &str, bounds: (i32, i32, i32, i32)) -> Field {
        Field {
            kind: "edit",
            name: name.into(),
            id: String::new(),
            password: false,
            offscreen: false,
            bounds: Some(bounds),
        }
    }

    const WINDOW: Option<((i32, i32), (u32, u32))> = Some(((100, 50), (400, 300)));

    #[test]
    fn extreme_field_coordinates_are_refused_without_overflow() {
        let secret = field("password", (i32::MAX, 0, 10, 10));
        assert!(places(&[&secret], (i32::MIN, 0), (400, 300)).is_none());
        assert_eq!(
            decide(
                &[secret],
                Some(((i32::MIN, 0), (400, 300))),
                |_| true,
                false
            ),
            Err(Refused::Unverified)
        );
        let secret = field("password", (0, i32::MIN, 10, 10));
        assert!(places(&[&secret], (0, i32::MAX), (400, 300)).is_none());
    }

    #[test]
    fn a_window_without_secret_inputs_gives_its_past() {
        for fields in [vec![], vec![field("Note", (0, 0, 9, 9))]] {
            let got = decide(&fields, None, |_| panic!("nothing to compare"), false);
            assert_eq!(got, Ok(Past::default()));
        }
    }

    #[test]
    fn the_past_is_given_when_every_secret_place_is_unchanged() {
        let fields = [
            field("Note", (0, 0, 9, 9)),
            field("API key", (120, 60, 100, 20)),
            field("Token", (100, 330, 400, 20)),
        ];
        let got = decide(
            &fields,
            WINDOW,
            |places| {
                // In the window's pixels, with a margin, clipped to it.
                let at = |r: &Rect| (r.x, r.y, r.width, r.height);
                assert_eq!(
                    places.iter().map(at).collect::<Vec<_>>(),
                    [(16, 6, 108, 28), (0, 276, 400, 24)]
                );
                true
            },
            false,
        )
        .unwrap();
        assert!(!got.unverified);
        assert_eq!(got.paint[0], (16.0, 6.0, 108.0, 28.0));
        // Changed: refused, unless the person allows it.
        assert_eq!(
            decide(&fields, WINDOW, |_| false, false),
            Err(Refused::Unverified)
        );
        let allowed = decide(&fields, WINDOW, |_| false, true).unwrap();
        assert!(allowed.unverified && allowed.paint.is_empty());
    }

    #[test]
    fn a_secret_input_out_of_view_cannot_be_verified() {
        let hidden = |change: fn(&mut Field)| {
            let mut f = field("API key", (120, 60, 100, 20));
            change(&mut f);
            f
        };
        for f in [
            hidden(|f| f.offscreen = true),
            hidden(|f| f.bounds = None),
            hidden(|f| f.bounds = Some((120, 60, 0, 0))),
            hidden(|f| f.bounds = Some((120, 1200, 100, 20))),
            // Partly out of the window.
            hidden(|f| f.bounds = Some((450, 60, 100, 20))),
        ] {
            let fields = [f];
            let got = decide(&fields, WINDOW, |_| true, false);
            assert_eq!(got, Err(Refused::Unverified), "{fields:?}");
        }
        // Without the window's place nothing can be compared.
        let fields = [field("API key", (120, 60, 100, 20))];
        assert!(decide(&fields, None, |_| true, false).is_err());
    }
}
