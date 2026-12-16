//! What is painted over in a captured frame before any of it leaves the app: as an
//! image (`/v1/image`, the model's `look`) or as text read from it (`/v1/text`, the
//! note of a question). See docs/phase2-canvas-design.md, "Observation and privacy".
//!
//! Painting works on the whole frame, and a region is cut out afterwards: text cut
//! through would no longer match the rules, and narrow regions could piece a secret
//! together.

use spectrum_contracts::{ErrorKind, Image, Rect, SpectrumError};

use crate::access::{self, Field};
use crate::{mask, ocr, targets};

/// What was painted, and what could not be checked.
#[derive(Debug, Default)]
pub struct Report {
    pub painted: usize,
    /// For the person's review.
    pub notes: Vec<String>,
    /// Checks that could not be made: the image may show what they look for.
    pub failures: Vec<String>,
    /// Mandatory checks failed; callers must not release the image even
    /// when optional masking is disabled.
    pub mandatory_failures: Vec<String>,
    /// A secret field changed between checks; this alone is retryable.
    unstable_fields: bool,
}

const FIELDS_CHANGED: &str = "secret field positions changed during masking";
const FIELD_MOVEMENT_FAILURE: &str = "password and secret fields are not painted over: secret field positions changed during masking";

impl Report {
    /// Whether a report contains only the detected field movement that callers may retry.
    pub fn retryable_field_movement(&self) -> bool {
        self.unstable_fields
            && self.failures.is_empty()
            && self.mandatory_failures.len() == 1
            && self.mandatory_failures[0] == FIELD_MOVEMENT_FAILURE
    }

    /// Refuse incomplete masking; only an isolated detected movement is retryable.
    pub fn error(&self) -> Option<SpectrumError> {
        if self.failures.is_empty() && self.mandatory_failures.is_empty() {
            return None;
        }
        let kind = if self.retryable_field_movement() {
            ErrorKind::Busy
        } else {
            ErrorKind::PermissionDenied
        };
        Some(SpectrumError::new(
            kind,
            format!(
                "masking could not be verified: {}",
                self.failures
                    .iter()
                    .chain(&self.mandatory_failures)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join("; ")
            ),
        ))
    }
}

/// Match only the field movement signal that `read_text` returns before OCR starts.
pub fn is_field_movement_error(detail: &str) -> bool {
    detail == FIELDS_CHANGED
}

/// Classify a text-read failure without treating a transient field change as unsupported.
pub fn text_error(detail: String) -> SpectrumError {
    if is_field_movement_error(&detail) {
        SpectrumError::new(ErrorKind::Busy, detail)
    } else {
        access::platform_error(detail)
    }
}

/// Whether a field's content is painted over: a password field always, and with masking
/// on an input whose name or id marks its content as a secret.
pub fn is_secret(f: &Field, masking: bool) -> bool {
    f.password
        || masking
            && matches!(f.kind, "edit" | "combobox")
            && (mask::is_secret_label(&f.name) || mask::is_secret_label(&f.id))
}

/// The screen boxes of the input fields to paint.
pub fn field_boxes(fields: &[Field], masking: bool) -> Vec<(i32, i32, i32, i32)> {
    fields
        .iter()
        .filter(|f| is_secret(f, masking))
        .filter_map(|f| f.bounds)
        .collect()
}

/// Paints the secret fields of `window` in an image whose top-left pixel is at `origin`
/// on the screen. Returns how many were painted.
#[cfg(all(windows, test))]
fn paint_fields(
    image: &mut Image,
    window: u64,
    origin: (i32, i32),
    masking: bool,
) -> Result<usize, String> {
    paint_fields_with(image, origin, masking, || access::input_fields(window))
}

fn paint_fields_with(
    image: &mut Image,
    origin: (i32, i32),
    masking: bool,
    mut fields: impl FnMut() -> Result<Vec<Field>, String>,
) -> Result<usize, String> {
    let first = fields()?;
    let second = fields()?;
    let boxes = stable_field_boxes(&first, &second, origin, masking)?;
    Ok(ocr::paint(image, &boxes))
}

fn stable_field_boxes(
    first: &[Field],
    second: &[Field],
    origin: (i32, i32),
    masking: bool,
) -> Result<Vec<(f64, f64, f64, f64)>, String> {
    let first = checked_field_boxes(first, origin, masking)?;
    let second = checked_field_boxes(second, origin, masking)?;
    if first.len() != second.len()
        || first.iter().any(|area| !second.contains(area))
        || second.iter().any(|area| !first.contains(area))
    {
        return Err(FIELDS_CHANGED.into());
    }
    Ok(first)
}

/// Never interpret missing geometry for a secret as proof that it needs no masking.
fn checked_field_boxes(
    fields: &[Field],
    origin: (i32, i32),
    masking: bool,
) -> Result<Vec<(f64, f64, f64, f64)>, String> {
    fields
        .iter()
        .filter(|f| is_secret(f, masking))
        .map(|field| {
            let (x, y, width, height) = field.bounds.ok_or("a secret field has unknown bounds")?;
            if width <= 0 || height <= 0 {
                return Err("a secret field has invalid bounds".into());
            }
            Ok((
                f64::from(x) - f64::from(origin.0),
                f64::from(y) - f64::from(origin.1),
                f64::from(width),
                f64::from(height),
            ))
        })
        .collect()
}

/// The designated window of a frame, and where the frame's top-left pixel is on the
/// screen (`None` when the window is gone).
pub type Window = (u64, Option<(i32, i32)>);

/// Paints over, in a whole frame:
/// - blocked windows, when the frame is of the screen;
/// - the designated window's password fields, and with masking on its fields a label
///   marks as secret;
/// - with masking on, the words OCR reads as secrets.
///
/// Spectrum window images use [`redact_fields`] instead, which reads text only when the
/// PP-OCRv5 engine is installed.
///
/// When `screen` is true, the full image is assumed to start at screen (0, 0).
/// For another display origin use [`redact_screen_at`].
pub fn redact(image: &mut Image, masking: bool, window: Option<Window>, screen: bool) -> Report {
    redact_at(image, masking, window, screen.then_some((0, 0)), || Ok(()))
        .expect("infallible barrier")
}

/// Paints over a window image's password fields and its fields a label marks as
/// secret. When the PP-OCRv5 engine is installed ([`crate::ppocr::configured`]) it also
/// paints the words OCR reads as secrets (content masking), and an OCR failure refuses
/// the image like a field-check failure; on Windows a frame the engine cannot read is
/// read with Windows OCR instead. Without the engine, text drawn in the image is
/// returned as captured. The Spectrum window image tools use this.
pub fn redact_fields(image: &mut Image, window: Window) -> Report {
    redact_at_with_fields_and_cancel(
        image,
        true,
        crate::ppocr::configured(),
        Some(window),
        None,
        access::input_fields,
        || Ok(()),
        || Ok(()),
    )
    .expect("infallible barrier")
}

/// [`redact_fields`] with completion tracking for accessibility workers that may
/// outlive their bounded response wait. The callback is invoked before each
/// platform worker starts.
pub fn redact_fields_tracked(
    image: &mut Image,
    window: Window,
    register_worker: impl Fn(access::WorkerCompletion) + Sync,
    check_cancelled: impl Fn() -> Result<(), String> + Sync,
) -> Result<Report, String> {
    let register_worker = &register_worker;
    let check_cancelled = &check_cancelled;
    redact_at_with_fields_and_cancel(
        image,
        true,
        crate::ppocr::configured(),
        Some(window),
        None,
        |id| {
            check_cancelled()?;
            access::input_fields_tracked(id, register_worker)
        },
        check_cancelled,
        check_cancelled,
    )
}

/// Redact a whole display image using its top-left physical-screen coordinate.
/// The caller must supply the origin of the captured frame, not a logical-DPI coordinate.
pub fn redact_screen_at(image: &mut Image, masking: bool, origin: (i32, i32)) -> Report {
    redact_at(image, masking, None, Some(origin), || Ok(())).expect("infallible barrier")
}

/// Check capture freshness after window/field masking, before OCR on the frozen image.
pub fn redact_screen_at_with_barrier(
    image: &mut Image,
    origin: (i32, i32),
    barrier: impl FnOnce() -> Result<(), String>,
) -> Result<Report, String> {
    redact_at(image, true, None, Some(origin), barrier)
}

fn redact_at(
    image: &mut Image,
    masking: bool,
    window: Option<Window>,
    screen_origin: Option<(i32, i32)>,
    barrier: impl FnOnce() -> Result<(), String>,
) -> Result<Report, String> {
    redact_at_with_fields(
        image,
        masking,
        window,
        screen_origin,
        access::input_fields,
        barrier,
    )
}

fn redact_at_with_fields(
    image: &mut Image,
    masking: bool,
    window: Option<Window>,
    screen_origin: Option<(i32, i32)>,
    fields: impl Fn(u64) -> Result<Vec<Field>, String> + Sync,
    barrier: impl FnOnce() -> Result<(), String>,
) -> Result<Report, String> {
    redact_at_with_fields_and_cancel(
        image,
        masking,
        masking,
        window,
        screen_origin,
        fields,
        || Ok(()),
        barrier,
    )
}

/// `masking` paints fields a label marks as secret; `ocr` additionally paints the
/// words OCR reads as secrets and has an effect only with `masking`.
#[allow(clippy::too_many_arguments)]
fn redact_at_with_fields_and_cancel(
    image: &mut Image,
    masking: bool,
    ocr: bool,
    window: Option<Window>,
    screen_origin: Option<(i32, i32)>,
    fields: impl Fn(u64) -> Result<Vec<Field>, String> + Sync,
    check_cancelled: impl Fn() -> Result<(), String> + Sync,
    barrier: impl FnOnce() -> Result<(), String>,
) -> Result<Report, String> {
    check_cancelled()?;
    let mut report = Report::default();
    if let Some(origin) = screen_origin {
        let inventory = (|| {
            check_cancelled()?;
            let inventory = targets::list_for_redaction()?;
            check_cancelled()?;
            Ok::<_, String>(inventory)
        })();
        #[cfg(windows)]
        let checked = inventory.and_then(|windows| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            let painted = paint_screen_windows_parallel_checked(
                image,
                origin,
                &windows,
                |id| {
                    if std::time::Instant::now() >= deadline {
                        return Err("screen field check time limit reached".into());
                    }
                    fields(id)
                },
                masking,
                &check_cancelled,
            )?;
            check_cancelled()?;
            let after = targets::list_for_redaction()?;
            check_cancelled()?;
            if !same_screen_windows(&windows, &after) {
                return Err("window inventory changed during screen masking".into());
            }
            Ok::<_, String>(painted)
        });
        #[cfg(not(windows))]
        let checked = inventory.and_then(|windows| {
            check_cancelled()?;
            let painted = paint_blocked(image, origin, Ok(windows))?;
            check_cancelled()?;
            Ok(painted)
        });
        match checked {
            Ok(n) => {
                if n > 0 {
                    report
                        .notes
                        .push(format!("{n} screen area(s) painted over"));
                }
                report.painted += n;
            }
            Err(e) => {
                check_cancelled()?;
                report
                    .mandatory_failures
                    .push(format!("blocked windows could not be checked: {e}"));
            }
        }
    }
    if let Some((id, origin)) = window {
        let painted = origin
            .ok_or_else(|| "the window is gone".to_owned())
            .and_then(|origin| paint_fields_with(image, origin, masking, || fields(id)));
        match painted {
            Ok(n) => {
                if n > 0 {
                    report
                        .notes
                        .push(format!("{n} password or secret field(s) painted over"));
                }
                report.painted += n;
            }
            Err(e) => {
                report.unstable_fields = e == FIELDS_CHANGED;
                report.mandatory_failures.push(format!(
                    "password and secret fields are not painted over: {e}"
                ));
            }
        }
    }
    if !masking {
        check_cancelled()?;
        report
            .notes
            .push("masking is off: text in the image is not masked".into());
        barrier()?;
        check_cancelled()?;
        return Ok(report);
    }
    if !ocr {
        check_cancelled()?;
        report
            .notes
            .push("text in the image is not OCR-masked; only secret fields are painted".into());
        barrier()?;
        check_cancelled()?;
        return Ok(report);
    }
    if report.error().is_some() {
        check_cancelled()?;
        return Ok(report);
    }
    check_cancelled()?;
    barrier()?;
    check_cancelled()?;
    let ocr_result = ocr::read_reporting(image, || check_cancelled().is_err());
    check_cancelled()?;
    match ocr_result {
        Ok((lines, engine)) => {
            let n = ocr::paint(image, &ocr::secret_boxes(&lines));
            report.notes.push(match n {
                0 => format!(
                    "OCR ({engine}) read {} line(s), no secret found",
                    ocr::merge(lines).len()
                ),
                n => format!("{n} secret text area(s) painted over (OCR: {engine})"),
            });
            report.painted += n;
        }
        Err(e) => report
            .failures
            .push(format!("text in the image is not masked: {e}")),
    }
    Ok(report)
}

/// Compare identities and geometry without depending on z-order or window titles.
#[cfg(windows)]
fn same_screen_windows(before: &[targets::WindowInfo], after: &[targets::WindowInfo]) -> bool {
    let mut before: Vec<_> = before.iter().collect();
    let mut after: Vec<_> = after.iter().collect();
    before.sort_unstable_by_key(|window| window.id);
    after.sort_unstable_by_key(|window| window.id);
    before.len() == after.len()
        && before.iter().zip(after).all(|(a, b)| {
            a.id == b.id
                && a.pid == b.pid
                && a.process_start == b.process_start
                && a.process == b.process
                && a.blocked == b.blocked
                && a.bounds == b.bounds
        })
}

/// When a window's fields cannot be checked, hide the entire intersecting window.
/// This preserves confidentiality at the expense of seeing overlapping content.
#[cfg(all(windows, test))]
fn paint_screen_windows(
    image: &mut Image,
    origin: (i32, i32),
    windows: &[targets::WindowInfo],
    mut fields: impl FnMut(u64) -> Result<Vec<Field>, String>,
    masking: bool,
) -> usize {
    let mut painted = 0;
    for window in windows {
        let b = window.bounds;
        let left = i64::from(b.x) - i64::from(origin.0);
        let top = i64::from(b.y) - i64::from(origin.1);
        if left >= i64::from(image.width())
            || top >= i64::from(image.height())
            || left + i64::from(b.width) <= 0
            || top + i64::from(b.height) <= 0
        {
            continue;
        }
        let boxes = if window.blocked {
            Err("blocked".into())
        } else {
            fields(window.id).and_then(|first| {
                let second = fields(window.id)?;
                stable_field_boxes(&first, &second, origin, masking)
            })
        };
        match boxes {
            Ok(boxes) => painted += ocr::paint(image, &boxes),
            Err(_) => painted += paint_areas(image, origin, &[b]),
        }
    }
    painted
}

/// Bounded parallel field reads. Every missing or failed result covers its window.
#[cfg(any(windows, test))]
fn paint_screen_windows_parallel_checked(
    image: &mut Image,
    origin: (i32, i32),
    windows: &[targets::WindowInfo],
    fields: impl Fn(u64) -> Result<Vec<Field>, String> + Sync,
    masking: bool,
    check_cancelled: impl Fn() -> Result<(), String> + Sync,
) -> Result<usize, String> {
    use std::sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    };
    type Boxes = Result<Vec<(f64, f64, f64, f64)>, String>;
    let width = i64::from(image.width());
    let height = i64::from(image.height());
    let intersects = |window: &targets::WindowInfo| {
        let b = window.bounds;
        let left = i64::from(b.x) - i64::from(origin.0);
        let top = i64::from(b.y) - i64::from(origin.1);
        left < width
            && top < height
            && left + i64::from(b.width) > 0
            && top + i64::from(b.height) > 0
    };
    let next = AtomicUsize::new(0);
    let results: Mutex<Vec<Option<Boxes>>> = Mutex::new(vec![None; windows.len()]);
    let check_cancelled = &check_cancelled;
    std::thread::scope(|scope| {
        let mut workers = Vec::new();
        for _ in 0..windows.len().min(4) {
            let next = &next;
            let results = &results;
            let fields = &fields;
            let intersects = &intersects;
            let worker = std::thread::Builder::new().spawn_scoped(scope, move || {
                loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    let Some(window) = windows.get(index) else {
                        break;
                    };
                    if !intersects(window) {
                        continue;
                    }
                    let boxes = check_cancelled().and_then(|()| {
                        if window.blocked {
                            Err("blocked".into())
                        } else {
                            fields(window.id).and_then(|first| {
                                check_cancelled()?;
                                let second = fields(window.id)?;
                                check_cancelled()?;
                                stable_field_boxes(&first, &second, origin, masking)
                            })
                        }
                    });
                    results.lock().unwrap_or_else(|e| e.into_inner())[index] = Some(boxes);
                }
            });
            match worker {
                Ok(worker) => workers.push(worker),
                Err(_) => break,
            }
        }
        for worker in workers {
            let _ = worker.join();
        }
    });
    check_cancelled()?;
    let mut results = results.into_inner().unwrap_or_else(|e| e.into_inner());
    let mut painted = 0;
    for (index, window) in windows.iter().enumerate() {
        if !intersects(window) {
            continue;
        }
        match results[index].take() {
            Some(Ok(boxes)) => painted += ocr::paint(image, &boxes),
            _ => painted += paint_areas(image, origin, &[window.bounds]),
        }
    }
    check_cancelled()?;
    Ok(painted)
}

#[cfg(all(windows, test))]
fn paint_screen_windows_parallel(
    image: &mut Image,
    origin: (i32, i32),
    windows: &[targets::WindowInfo],
    fields: impl Fn(u64) -> Result<Vec<Field>, String> + Sync,
    masking: bool,
) -> usize {
    paint_screen_windows_parallel_checked(image, origin, windows, fields, masking, || Ok(()))
        .expect("the non-cancellable screen masker cannot be interrupted")
}

/// The lines OCR reads in a whole frame, after its secret fields are painted over, so
/// that their content is not read at all. Nothing is read when the fields cannot be
/// found. The text itself is for the caller to mask.
pub fn read_text(
    image: &mut Image,
    masking: bool,
    window: Option<Window>,
) -> Result<Vec<ocr::Line>, String> {
    read_text_with_fields(
        image,
        masking,
        window,
        || Ok(()),
        access::input_fields,
        ocr::read,
    )
}

/// Read OCR text after the same two stable field checks as [`read_text`], while
/// exposing accessibility worker completion and request cancellation to callers
/// that run the observation asynchronously.
pub fn read_text_tracked(
    image: &mut Image,
    masking: bool,
    window: Option<Window>,
    register_worker: impl Fn(access::WorkerCompletion) + Sync,
    check_cancelled: impl Fn() -> Result<(), String> + Sync,
) -> Result<Vec<ocr::Line>, String> {
    read_text_with_fields(
        image,
        masking,
        window,
        check_cancelled,
        |id| access::input_fields_tracked(id, &register_worker),
        ocr::read,
    )
}

/// [`read_text_tracked`] restricted to `region` (frame/window-local pixels). The whole
/// frame still gets the same two stable field checks and painting; only the painted
/// pixels inside `region` are read, and line bounds stay frame-local.
pub fn read_text_region_tracked(
    image: &mut Image,
    masking: bool,
    window: Option<Window>,
    region: Option<Rect>,
    register_worker: impl Fn(access::WorkerCompletion) + Sync,
    check_cancelled: impl Fn() -> Result<(), String> + Sync,
) -> Result<Vec<ocr::Line>, String> {
    read_text_with_fields_in(
        image,
        masking,
        window,
        region,
        check_cancelled,
        |id| access::input_fields_tracked(id, &register_worker),
        ocr::read,
    )
}

fn read_text_with_fields(
    image: &mut Image,
    masking: bool,
    window: Option<Window>,
    check_cancelled: impl FnMut() -> Result<(), String>,
    fields: impl FnMut(u64) -> Result<Vec<Field>, String>,
    read: impl FnOnce(&Image) -> Result<Vec<ocr::Line>, String>,
) -> Result<Vec<ocr::Line>, String> {
    read_text_with_fields_in(image, masking, window, None, check_cancelled, fields, read)
}

fn read_text_with_fields_in(
    image: &mut Image,
    masking: bool,
    window: Option<Window>,
    region: Option<Rect>,
    mut check_cancelled: impl FnMut() -> Result<(), String>,
    mut fields: impl FnMut(u64) -> Result<Vec<Field>, String>,
    read: impl FnOnce(&Image) -> Result<Vec<ocr::Line>, String>,
) -> Result<Vec<ocr::Line>, String> {
    check_region_if_any(image, region)?;
    check_cancelled()?;
    if let Some((id, origin)) = window {
        let origin = origin.ok_or("the window is gone")?;
        check_cancelled()?;
        let first = fields(id)?;
        check_cancelled()?;
        let second = fields(id)?;
        check_cancelled()?;
        let boxes = stable_field_boxes(&first, &second, origin, masking)?;
        ocr::paint(image, &boxes);
    }
    check_cancelled()?;
    let Some(region) = region else {
        return read(image).map(ocr::merge);
    };
    // Crop only after painting, so masking covered the whole frame first.
    let cropped = crop(image, region).map_err(|error| error.to_string())?;
    let mut lines = read(&cropped).map(ocr::merge)?;
    for word in lines.iter_mut().flat_map(|line| line.words.iter_mut()) {
        word.bounds.0 += f64::from(region.x);
        word.bounds.1 += f64::from(region.y);
    }
    Ok(lines)
}

fn check_region_if_any(image: &Image, region: Option<Rect>) -> Result<(), String> {
    region.map_or(Ok(()), |r| {
        check_region(image, r).map_err(|error| error.to_string())
    })
}

/// Read a screen frame only after its screen-specific privacy checks succeed.
pub fn read_screen_text(image: &mut Image, masking: bool) -> Result<Vec<ocr::Line>, String> {
    read_screen_text_at(image, masking, (0, 0))
}

/// Read a whole display only after privacy checks in its physical-screen coordinate space.
pub fn read_screen_text_at(
    image: &mut Image,
    masking: bool,
    origin: (i32, i32),
) -> Result<Vec<ocr::Line>, String> {
    let report = redact_screen_at(image, masking, origin);
    checked_screen_text(report, || ocr::read(image).map(ocr::merge))
}

fn checked_screen_text<T>(
    report: Report,
    read: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    if !report.mandatory_failures.is_empty() || !report.failures.is_empty() {
        return Err(format!(
            "screen privacy checks could not be completed: {}",
            report
                .mandatory_failures
                .iter()
                .chain(&report.failures)
                .cloned()
                .collect::<Vec<_>>()
                .join("; ")
        ));
    }
    read()
}

/// Paints blocked areas in an image with the given physical-screen origin.
/// Returns how many windows were painted.
#[cfg(any(not(windows), test))]
fn paint_blocked(
    image: &mut Image,
    origin: (i32, i32),
    windows: Result<Vec<targets::WindowInfo>, String>,
) -> Result<usize, String> {
    let blocked: Vec<targets::Bounds> = windows?
        .into_iter()
        .filter(|w| w.blocked)
        .map(|w| w.bounds)
        .collect();
    Ok(paint_areas(image, origin, &blocked))
}

fn paint_areas(image: &mut Image, origin: (i32, i32), areas: &[targets::Bounds]) -> usize {
    let (iw, ih) = (i64::from(image.width()), i64::from(image.height()));
    let mut painted = 0;
    for b in areas {
        let x0 = (i64::from(b.x) - i64::from(origin.0)).clamp(0, iw);
        let y0 = (i64::from(b.y) - i64::from(origin.1)).clamp(0, ih);
        let x1 = (i64::from(b.x) + i64::from(b.width) - i64::from(origin.0)).clamp(0, iw);
        let y1 = (i64::from(b.y) + i64::from(b.height) - i64::from(origin.1)).clamp(0, ih);
        if x0 >= x1 || y0 >= y1 {
            continue;
        }
        painted += 1;
        for y in y0..y1 {
            let row = (y * iw) as usize * 4;
            for x in x0..x1 {
                let i = row + x as usize * 4;
                image.pixels[i..i + 4].copy_from_slice(&[0, 0, 0, 255]);
            }
        }
    }
    painted
}

/// That `region` is a part of `image`, as the frame crop checks it.
pub fn check_region(image: &Image, region: Rect) -> Result<(), SpectrumError> {
    let right = u64::from(region.x) + u64::from(region.width);
    let bottom = u64::from(region.y) + u64::from(region.height);
    if region.width == 0
        || region.height == 0
        || right > u64::from(image.width())
        || bottom > u64::from(image.height())
    {
        return Err(SpectrumError::new(
            ErrorKind::InvalidArgument,
            format!(
                "the {}x{} region at ({}, {}) is empty or not inside the {}x{} frame",
                region.width,
                region.height,
                region.x,
                region.y,
                image.width(),
                image.height()
            ),
        ));
    }
    Ok(())
}

/// Crops `region` from a whole-frame image.
///
/// Returns `invalid_argument` for an empty or out-of-bounds region, `unsupported` for
/// malformed image dimensions or pixel storage, and `quota_exceeded` if the crop buffer
/// cannot be reserved.
pub fn crop(image: &Image, region: Rect) -> Result<Image, SpectrumError> {
    check_region(image, region)?;
    let unsupported = |detail: &'static str| SpectrumError::new(ErrorKind::Unsupported, detail);
    let stride = (image.width() as usize)
        .checked_mul(4)
        .ok_or_else(|| unsupported("image dimensions overflow RGBA row size"))?;
    let expected_len = stride
        .checked_mul(image.height() as usize)
        .ok_or_else(|| unsupported("image dimensions overflow RGBA pixel size"))?;
    if image.pixels.len() != expected_len {
        return Err(unsupported(
            "the image pixel buffer does not match its dimensions",
        ));
    }

    let row = (region.width as usize)
        .checked_mul(4)
        .ok_or_else(|| unsupported("crop dimensions overflow RGBA row size"))?;
    let pixel_len = row
        .checked_mul(region.height as usize)
        .ok_or_else(|| unsupported("crop dimensions overflow RGBA pixel size"))?;
    let mut pixels = Vec::new();
    pixels.try_reserve_exact(pixel_len).map_err(|_| {
        SpectrumError::new(
            ErrorKind::QuotaExceeded,
            "not enough address space for the cropped image",
        )
    })?;
    for y in region.y..region.y + region.height {
        let start = (y as usize)
            .checked_mul(stride)
            .and_then(|offset| {
                (region.x as usize)
                    .checked_mul(4)
                    .and_then(|x| offset.checked_add(x))
            })
            .ok_or_else(|| unsupported("crop row offset overflowed"))?;
        let end = start
            .checked_add(row)
            .ok_or_else(|| unsupported("crop row end overflowed"))?;
        let source = image
            .pixels
            .get(start..end)
            .ok_or_else(|| unsupported("crop row is outside the image pixel buffer"))?;
        pixels.extend_from_slice(source);
    }
    Ok(Image {
        source: image.source,
        region,
        format: image.format,
        pixels,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(windows)]
    static NATIVE_FIXTURE: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn failed_freshness_barrier_stops_before_ocr() {
        let mut frame = image(8, 8);
        let pixels = frame.pixels.clone();
        let error = redact_at(&mut frame, true, None, None, || {
            Err("fixture barrier".into())
        })
        .unwrap_err();
        assert_eq!(error, "fixture barrier");
        assert_eq!(frame.pixels, pixels);
    }
    use spectrum_contracts::{
        FrameId, FrameMeta, Generation, MonotonicNanos, PixelFormat, SurfaceId, TimeSource,
    };

    #[test]
    fn screen_text_is_not_read_when_privacy_checks_fail() {
        for report in [
            Report {
                mandatory_failures: vec!["inventory failed".into()],
                ..Report::default()
            },
            Report {
                failures: vec!["masking failed".into()],
                ..Report::default()
            },
        ] {
            assert!(checked_screen_text::<()>(report, || panic!("OCR must not run")).is_err());
        }
        assert_eq!(checked_screen_text(Report::default(), || Ok(7)), Ok(7));
    }

    #[test]
    fn cancelled_screen_field_checks_stop_before_the_second_read() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        };

        let window = targets::WindowInfo {
            id: 7,
            title: String::new(),
            process: "fixture".into(),
            pid: Some(1),
            process_start: Some(1),
            owner: None,
            bounds: targets::Bounds {
                x: 0,
                y: 0,
                width: 4,
                height: 4,
            },
            blocked: false,
        };
        let cancelled = Arc::new(AtomicBool::new(false));
        let field_reads = AtomicUsize::new(0);
        let mut frame = image(4, 4);
        frame.pixels.fill(200);
        let original_pixels = frame.pixels.clone();

        let result = paint_screen_windows_parallel_checked(
            &mut frame,
            (0, 0),
            &[window],
            |_| {
                field_reads.fetch_add(1, Ordering::AcqRel);
                cancelled.store(true, Ordering::Release);
                Ok(Vec::new())
            },
            true,
            || {
                if cancelled.load(Ordering::Acquire) {
                    Err("cancelled: display image request was cancelled".into())
                } else {
                    Ok(())
                }
            },
        );

        assert_eq!(
            result.unwrap_err(),
            "cancelled: display image request was cancelled"
        );
        assert_eq!(field_reads.load(Ordering::Acquire), 1);
        assert_eq!(frame.pixels, original_pixels);
    }

    #[test]
    fn text_reader_region_masks_the_whole_frame_then_reads_only_the_region() {
        let mut frame = image(8, 8);
        frame.pixels.fill(255);
        let region = Rect {
            x: 4,
            y: 4,
            width: 4,
            height: 4,
        };
        let lines = read_text_with_fields_in(
            &mut frame,
            true,
            Some((42, Some((0, 0)))),
            Some(region),
            || Ok(()),
            |_| Ok(vec![field("Edit", "Password", "secret", true, 4)]),
            |cropped| {
                assert_eq!((cropped.width(), cropped.height()), (4, 4));
                // The secret field at 4..8 is painted before the crop is read.
                assert_eq!(&cropped.pixels[..4], &[0, 0, 0, 255]);
                Ok(vec![ocr::Line {
                    words: vec![ocr::Word {
                        text: "hi".into(),
                        bounds: (1.0, 2.0, 3.0, 1.0),
                    }],
                    also: Vec::new(),
                }])
            },
        )
        .unwrap();
        assert_eq!(lines[0].words[0].bounds, (5.0, 6.0, 3.0, 1.0));

        let outside = Rect {
            x: 6,
            y: 6,
            width: 4,
            height: 4,
        };
        let error = read_text_with_fields_in(
            &mut frame,
            true,
            None,
            Some(outside),
            || Ok(()),
            |_| Ok(Vec::new()),
            |_| panic!("an out-of-frame region must not reach OCR"),
        )
        .unwrap_err();
        assert!(error.contains("not inside"), "{error}");
    }

    #[test]
    fn text_reader_masks_after_two_stable_field_reads_before_ocr() {
        let mut frame = image(8, 8);
        frame.pixels.fill(255);
        let mut field_reads = 0;
        let mut ocr_ran = false;
        let lines = read_text_with_fields(
            &mut frame,
            true,
            Some((42, Some((0, 0)))),
            || Ok(()),
            |id| {
                assert_eq!(id, 42);
                field_reads += 1;
                Ok(vec![field("Edit", "Password", "secret", true, 0)])
            },
            |masked| {
                ocr_ran = true;
                assert_eq!(&masked.pixels[..4], &[0, 0, 0, 255]);
                Ok(Vec::new())
            },
        )
        .unwrap();

        assert_eq!(field_reads, 2);
        assert!(ocr_ran);
        assert!(lines.is_empty());
    }

    #[test]
    fn text_reader_cancellation_between_field_reads_skips_second_read_and_ocr() {
        let mut frame = image(8, 8);
        let mut checks = 0;
        let mut field_reads = 0;
        let mut ocr_ran = false;
        let error = read_text_with_fields(
            &mut frame,
            true,
            Some((42, Some((0, 0)))),
            || {
                checks += 1;
                if checks == 3 {
                    Err("cancelled: text request was cancelled".into())
                } else {
                    Ok(())
                }
            },
            |_| {
                field_reads += 1;
                Ok(vec![field("Edit", "Password", "secret", true, 0)])
            },
            |_| {
                ocr_ran = true;
                Ok(vec![ocr::Line::default()])
            },
        )
        .unwrap_err();

        assert_eq!(error, "cancelled: text request was cancelled");
        assert_eq!(field_reads, 1);
        assert!(!ocr_ran);
    }

    fn field(kind: &'static str, name: &str, id: &str, password: bool, at: i32) -> Field {
        Field {
            kind,
            name: name.into(),
            id: id.into(),
            password,
            offscreen: false,
            bounds: Some((at, at, 5, 5)),
        }
    }

    #[test]
    fn window_field_redaction_paints_secret_fields_without_ocr() {
        let mut frame = image(16, 16);
        frame.pixels.fill(200);
        let mut barrier_ran = false;
        let report = redact_at_with_fields_and_cancel(
            &mut frame,
            true,
            false,
            Some((7, Some((0, 0)))),
            None,
            |id| {
                assert_eq!(id, 7);
                Ok(vec![
                    field("edit", "API key", "", false, 2),
                    field("edit", "Search", "", false, 9),
                ])
            },
            || Ok(()),
            || {
                barrier_ran = true;
                Ok(())
            },
        )
        .unwrap();
        assert!(barrier_ran);
        assert!(report.error().is_none());
        assert_eq!(report.painted, 1);
        assert!(report.notes.iter().any(|n| n.contains("not OCR-masked")));
        let px = |x: usize, y: usize| &frame.pixels[(y * 16 + x) * 4..(y * 16 + x + 1) * 4];
        assert_eq!(px(4, 4), [0, 0, 0, 255]);
        assert_eq!(px(11, 11), [200; 4]);
    }

    #[test]
    fn blocked_windows_are_covered_by_screen_redaction() {
        let mut frame = image(2, 2);
        frame.pixels.fill(200);
        let window = targets::WindowInfo {
            id: 1,
            title: String::new(),
            process: String::new(),
            pid: None,
            process_start: None,
            owner: None,
            bounds: targets::Bounds {
                x: 0,
                y: 0,
                width: 2,
                height: 2,
            },
            blocked: true,
        };

        assert_eq!(paint_blocked(&mut frame, (0, 0), Ok(vec![window])), Ok(1));
        assert_eq!(frame.pixels, [0, 0, 0, 255].repeat(4));
    }

    #[cfg(windows)]
    #[test]
    fn screen_fields_are_masked_and_uncheckable_windows_are_covered() {
        let mut frame = image(8, 4);
        frame.pixels.fill(200);
        let window = |id, x, blocked| targets::WindowInfo {
            id,
            title: String::new(),
            process: String::new(),
            pid: None,
            process_start: None,
            owner: None,
            bounds: targets::Bounds {
                x,
                y: 0,
                width: 2,
                height: 4,
            },
            blocked,
        };
        let windows = [
            window(1, 0, false),
            window(2, 2, false),
            window(3, 4, true),
            window(4, 100, false),
        ];
        let mut reordered = windows.clone();
        reordered.reverse();
        assert!(same_screen_windows(&windows, &reordered));
        reordered[0].bounds.x += 1;
        assert!(!same_screen_windows(&windows, &reordered));
        assert!(!same_screen_windows(&windows, &windows[..3]));
        let mut checked = Vec::new();
        let count = paint_screen_windows(
            &mut frame,
            (0, 0),
            &windows,
            |id| {
                checked.push(id);
                if id == 1 {
                    let mut secret = field("edit", "password", "", true, 0);
                    secret.bounds = Some((0, 1, 1, 1));
                    Ok(vec![secret])
                } else {
                    Err("unavailable".into())
                }
            },
            false,
        );
        assert_eq!(checked, [1, 1, 2]);
        assert_eq!(count, 3);
        let px = |x: usize, y: usize| &frame.pixels[(y * 8 + x) * 4..(y * 8 + x + 1) * 4];
        assert_eq!(px(0, 1), [0, 0, 0, 255]);
        assert_eq!(px(1, 1), [0, 0, 0, 255]); // field masking adds a two-pixel margin
        assert_eq!(px(2, 0), [0, 0, 0, 255]);
        assert_eq!(px(4, 3), [0, 0, 0, 255]);
        assert_eq!(px(6, 1), [200; 4]);
    }

    #[cfg(windows)]
    #[test]
    fn parallel_screen_checks_match_serial_and_cover_panicked_workers() {
        use std::sync::Mutex;
        let window = |id, x, blocked| targets::WindowInfo {
            id,
            title: String::new(),
            process: "fixture".into(),
            pid: Some(1),
            process_start: Some(1),
            owner: None,
            bounds: targets::Bounds {
                x,
                y: 0,
                width: 4,
                height: 4,
            },
            blocked,
        };
        let windows = [
            window(1, 0, false),
            window(2, 4, false),
            window(3, 8, true),
            window(4, 100, false),
        ];
        let fields = |id| {
            if id == 1 {
                let mut secret = field("edit", "password", "", true, 0);
                secret.bounds = Some((0, 1, 1, 1));
                Ok(vec![secret])
            } else {
                Err("unavailable".into())
            }
        };
        let mut serial = image(16, 4);
        serial.pixels.fill(200);
        let mut parallel = serial.clone();
        let expected = paint_screen_windows(&mut serial, (0, 0), &windows, fields, true);
        let calls = Mutex::new(Vec::new());
        let actual = paint_screen_windows_parallel(
            &mut parallel,
            (0, 0),
            &windows,
            |id| {
                calls.lock().unwrap().push(id);
                fields(id)
            },
            true,
        );
        assert_eq!(actual, expected);
        assert_eq!(parallel.pixels, serial.pixels);
        let mut calls = calls.into_inner().unwrap();
        calls.sort_unstable();
        assert_eq!(calls, [1, 1, 2]);

        let mut panicked = image(16, 4);
        panicked.pixels.fill(200);
        paint_screen_windows_parallel(
            &mut panicked,
            (0, 0),
            &[window(5, 4, false)],
            |_| -> Result<Vec<Field>, String> { panic!("fixture failure") },
            true,
        );
        assert_eq!(&panicked.pixels[4 * 4..5 * 4], &[0, 0, 0, 255]);
        assert_eq!(&panicked.pixels[0..4], &[200; 4]);

        let mut moving = image(16, 4);
        moving.pixels.fill(200);
        let sequence = Mutex::new(0);
        paint_screen_windows_parallel(
            &mut moving,
            (0, 0),
            &[window(6, 4, false)],
            |_| {
                let mut count = sequence.lock().unwrap();
                *count += 1;
                let mut secret = field("edit", "password", "", true, 0);
                secret.bounds = Some((4 + *count, 1, 1, 1));
                Ok(vec![secret])
            },
            true,
        );
        assert_eq!(&moving.pixels[4 * 4..5 * 4], &[0, 0, 0, 255]);
    }

    #[cfg(windows)]
    #[test]
    fn screen_secret_fields_use_negative_physical_origin() {
        let mut frame = image(12, 8);
        frame.pixels.fill(200);
        let window = targets::WindowInfo {
            id: 1,
            title: String::new(),
            process: "fixture.exe".into(),
            pid: Some(1),
            process_start: Some(1),
            owner: None,
            bounds: targets::Bounds {
                x: -1920,
                y: -100,
                width: 12,
                height: 8,
            },
            blocked: false,
        };
        let painted = paint_screen_windows(
            &mut frame,
            (-1920, -100),
            &[window],
            |_| {
                let mut secret = field("edit", "password", "", true, 0);
                secret.bounds = Some((-1916, -98, 2, 2));
                Ok(vec![secret])
            },
            false,
        );
        assert_eq!(painted, 1);
        let pixel = |x: usize, y: usize| &frame.pixels[(y * 12 + x) * 4..(y * 12 + x + 1) * 4];
        assert_eq!(pixel(4, 2), [0, 0, 0, 255]);
        assert_eq!(pixel(11, 7), [200; 4]);
    }

    #[cfg(windows)]
    #[test]
    fn screen_covers_window_when_secret_field_moves_during_check() {
        let mut frame = image(8, 4);
        frame.pixels.fill(200);
        let window = targets::WindowInfo {
            id: 1,
            title: String::new(),
            process: "fixture".into(),
            pid: Some(1),
            process_start: Some(1),
            owner: None,
            blocked: false,
            bounds: targets::Bounds {
                x: 0,
                y: 0,
                width: 8,
                height: 4,
            },
        };
        let mut calls = 0;
        let count = paint_screen_windows(
            &mut frame,
            (0, 0),
            &[window],
            |_| {
                calls += 1;
                let mut secret = field("edit", "", "", true, 0);
                secret.bounds = Some((calls, 1, 1, 1));
                Ok(vec![secret])
            },
            false,
        );
        assert_eq!(calls, 2);
        assert_eq!(count, 1);
        assert!(
            frame
                .pixels
                .as_chunks::<4>()
                .0
                .iter()
                .all(|px| *px == [0, 0, 0, 255])
        );
    }

    #[cfg(windows)]
    #[test]
    fn password_control_used_as_observation_root_is_masked() {
        let _fixture = NATIVE_FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
            mpsc,
        };
        use std::time::Duration;
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, DispatchMessageW, MSG, PM_REMOVE, PeekMessageW,
            TranslateMessage, WINDOW_EX_STYLE, WINDOW_STYLE, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
        };
        use windows::core::w;

        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&stop);
        let (tx, rx) = mpsc::channel();
        let worker = std::thread::spawn(move || unsafe {
            let root = CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("EDIT"),
                w!("fixture-value"),
                WS_OVERLAPPEDWINDOW | WS_VISIBLE | WINDOW_STYLE(0x20),
                200,
                200,
                180,
                80,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            tx.send(root.0 as usize as u64).unwrap();
            let mut msg = MSG::default();
            while !worker_stop.load(Ordering::Acquire) {
                while PeekMessageW(&raw mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&raw const msg);
                    DispatchMessageW(&raw const msg);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            let _ = DestroyWindow(root);
        });
        let root = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let result = std::panic::catch_unwind(|| {
            let fields = access::input_fields(root).unwrap();
            let field = fields
                .iter()
                .find(|field| field.password)
                .expect("root password field");
            let (x, y, width, height) = field.bounds.unwrap();
            let mut frame = image(width as u32, height as u32);
            frame.pixels.fill(200);
            assert!(paint_fields(&mut frame, root, (x, y), false).unwrap() > 0);
            assert_eq!(&frame.pixels[..4], &[0, 0, 0, 255]);
        });
        stop.store(true, Ordering::Release);
        worker.join().unwrap();
        result.unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn screen_fields_use_real_windows_accessibility() {
        let _fixture = NATIVE_FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
        use spectrum_horizon::{CaptureSource, wgc::WgcSource};
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
            mpsc,
        };
        use std::time::Duration;
        use windows::Win32::Foundation::HWND;
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, DispatchMessageW, MSG, PM_REMOVE, PeekMessageW,
            SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SetWindowPos, TranslateMessage,
            WINDOW_EX_STYLE, WINDOW_STYLE, WS_CHILD, WS_EX_TOPMOST, WS_OVERLAPPEDWINDOW,
            WS_VISIBLE,
        };
        use windows::core::w;

        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = Arc::clone(&stop);
        let (tx, rx) = mpsc::channel();
        let thread = std::thread::spawn(move || unsafe {
            let parent = CreateWindowExW(
                WS_EX_TOPMOST,
                w!("STATIC"),
                w!("Spectrum field fixture"),
                WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                200,
                200,
                260,
                160,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            // ES_PASSWORD is 0x20; the fixed fixture contains no real secret.
            let child = CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("EDIT"),
                w!("fixture-value"),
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
            tx.send((parent.0 as usize as u64, child.0 as usize as u64))
                .unwrap();
            let mut msg = MSG::default();
            while !stop_thread.load(Ordering::Acquire) {
                while PeekMessageW(&raw mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&raw const msg);
                    DispatchMessageW(&raw const msg);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            let _ = DestroyWindow(parent);
        });
        let (parent, child) = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let result = || {
            let windows = targets::list_for_redaction().unwrap();
            let window = windows.iter().find(|w| w.id == parent).unwrap();
            let found = access::input_fields(parent).unwrap();
            let password = found.iter().find(|f| f.password).expect("password field");
            let (x, y, width, height) = password.bounds.unwrap();
            assert!(width > 0 && height > 0);
            let origin = (window.bounds.x, window.bounds.y);
            let mut frame = image(window.bounds.width, window.bounds.height);
            frame.pixels.fill(200);
            assert!(
                paint_screen_windows(
                    &mut frame,
                    origin,
                    std::slice::from_ref(window),
                    access::input_fields,
                    false
                ) > 0
            );
            let px = usize::try_from(x - origin.0 + width / 2).unwrap();
            let py = usize::try_from(y - origin.1 + height / 2).unwrap();
            let i = (py * frame.width() as usize + px) * 4;
            assert_eq!(&frame.pixels[i..i + 4], &[0, 0, 0, 255]);

            let mut translated = image(window.bounds.width, window.bounds.height);
            translated.pixels.fill(200);
            let report = redact_screen_at(&mut translated, false, origin);
            assert!(report.mandatory_failures.is_empty(), "{report:?}");
            assert_eq!(&translated.pixels[i..i + 4], &[0, 0, 0, 255]);

            let display = spectrum_horizon::displays::list()
                .unwrap()
                .displays
                .into_iter()
                .find(|display| display.primary)
                .expect("primary display");
            let mut source = WgcSource::connect_display(display).expect("selected primary capture");
            let deadline = std::time::Instant::now() + Duration::from_secs(8);
            let mut captured = loop {
                assert!(std::time::Instant::now() < deadline, "no monitor frame");
                if let Some(captured) = source.poll_frame().expect("monitor poll") {
                    break captured;
                }
                std::thread::sleep(Duration::from_millis(20));
            };
            let screen_x = usize::try_from(x + width / 2).unwrap();
            let screen_y = usize::try_from(y + height / 2).unwrap();
            assert!(screen_x < captured.width as usize && screen_y < captured.height as usize);
            let screen_index = (screen_y * captured.width as usize + screen_x) * 4;
            assert_ne!(
                &captured.pixels[screen_index..screen_index + 4],
                &[0, 0, 0, 255],
                "fixture field must be visible before masking"
            );
            let bounds = captured.bounds();
            let mut screen_image = Image {
                source: captured.meta,
                region: bounds,
                format: captured.format,
                pixels: std::mem::take(&mut captured.pixels),
            };
            let mut moving_image = screen_image.clone();
            let report = redact_screen_at(
                &mut screen_image,
                false,
                (display.bounds.x, display.bounds.y),
            );
            assert!(report.mandatory_failures.is_empty(), "{report:?}");
            assert_eq!(
                &screen_image.pixels[screen_index..screen_index + 4],
                &[0, 0, 0, 255]
            );
            let wx = usize::try_from(window.bounds.x + 2).unwrap();
            let wy = usize::try_from(window.bounds.y + 2).unwrap();
            let wi = (wy * moving_image.width() as usize + wx) * 4;
            assert_ne!(&moving_image.pixels[wi..wi + 4], &[0, 0, 0, 255]);
            let mut seen_bounds = Vec::new();
            let painted = paint_screen_windows(
                &mut moving_image,
                (0, 0),
                std::slice::from_ref(window),
                |id| {
                    let found = access::input_fields(id)?;
                    seen_bounds.push(found.iter().find(|f| f.password).and_then(|f| f.bounds));
                    if seen_bounds.len() == 1 {
                        // SAFETY: child belongs to the live test window; only its position changes.
                        unsafe {
                            SetWindowPos(
                                HWND(child as usize as *mut core::ffi::c_void),
                                None,
                                70,
                                55,
                                0,
                                0,
                                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                            )
                        }
                        .map_err(|e| format!("fixture move failed: {e}"))?;
                    }
                    Ok(found)
                },
                false,
            );
            assert_eq!(seen_bounds.len(), 2);
            assert_ne!(
                seen_bounds[0], seen_bounds[1],
                "native field must actually move"
            );
            assert_eq!(painted, 1);
            assert_eq!(&moving_image.pixels[wi..wi + 4], &[0, 0, 0, 255]);
        };
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(result));
        stop.store(true, Ordering::Release);
        thread.join().unwrap();
        outcome.unwrap();
    }

    #[test]
    fn password_fields_are_always_painted_and_labelled_inputs_with_masking() {
        let fields = [
            field("edit", "API key", "", false, 1),
            field("combobox", "", "token-select", false, 2),
            field("edit", "Note", "", false, 3),
            field("edit", "", "", true, 4),
            // A page or a pane named so is not an input: its area stays readable.
            field("document", "Token settings", "", false, 5),
        ];
        let at =
            |masking| -> Vec<i32> { field_boxes(&fields, masking).iter().map(|b| b.0).collect() };
        assert_eq!(at(true), [1, 2, 4]);
        assert_eq!(at(false), [4]);
    }

    #[test]
    fn window_secret_field_changes_refuse_masking() {
        let first = [
            field("edit", "Password", "", true, 1),
            field("edit", "API key", "", false, 4),
        ];
        let reordered = [first[1].clone(), first[0].clone()];
        assert!(stable_field_boxes(&first, &reordered, (0, 0), true).is_ok());
        let mut moved = first.clone();
        moved[0].bounds = Some((2, 1, 5, 5));
        assert!(stable_field_boxes(&first, &moved, (0, 0), true).is_err());
        assert!(stable_field_boxes(&first, &first[..1], (0, 0), true).is_err());
        let mut unknown = first.clone();
        unknown[0].bounds = None;
        assert!(stable_field_boxes(&first, &unknown, (0, 0), true).is_err());
        let mut calls = 0;
        let mut frame = image(10, 10);
        frame.pixels.fill(200);
        let before = frame.pixels.clone();
        let result = paint_fields_with(&mut frame, (0, 0), true, || {
            calls += 1;
            Ok(if calls == 1 {
                first.to_vec()
            } else {
                moved.to_vec()
            })
        });
        assert!(result.is_err());
        assert_eq!(calls, 2);
        assert_eq!(
            frame.pixels, before,
            "failed check must not produce a partially masked image"
        );
    }

    #[test]
    fn matching_post_capture_uia_reads_do_not_attest_capture_time_pixels() {
        // Model a frame captured while a secret control is visible, followed by two
        // UIA reads after that control disappeared. Equal post-capture snapshots pass
        // the movement check, but they do not establish what the frame contained.
        let mut frame = image(10, 10);
        frame.source.captured_at = MonotonicNanos(20);
        let captured_at = frame.source.captured_at.0;
        frame.pixels.fill(200);
        let pixels_at_capture = frame.pixels.clone();
        let query_times = [30, 40].into_iter();
        let mut query_times = query_times;
        let mut reads = 0;

        let result = paint_fields_with(&mut frame, (0, 0), true, || {
            let queried_at = query_times.next().expect("two UIA reads");
            assert!(queried_at > captured_at);
            reads += 1;
            Ok(Vec::new())
        });

        assert_eq!(reads, 2);
        assert_eq!(result.unwrap(), 0);
        assert_eq!(frame.pixels, pixels_at_capture);
    }

    #[test]
    fn only_isolated_field_movement_is_retryable() {
        let mut report = Report {
            unstable_fields: true,
            mandatory_failures: vec![FIELD_MOVEMENT_FAILURE.into()],
            ..Report::default()
        };
        assert!(report.retryable_field_movement());
        assert_eq!(report.error().unwrap().kind(), ErrorKind::Busy);
        report.failures.push("OCR failed".into());
        assert!(!report.retryable_field_movement());
        assert_eq!(report.error().unwrap().kind(), ErrorKind::PermissionDenied);
        assert_eq!(text_error(FIELDS_CHANGED.into()).kind(), ErrorKind::Busy);
        assert!(is_field_movement_error(FIELDS_CHANGED));
        assert!(!is_field_movement_error("busy: UIA did not answer"));
        assert!(!is_field_movement_error("no answer within 2 s"));
        assert_eq!(
            text_error("unavailable".into()).kind(),
            ErrorKind::Unsupported
        );
    }

    #[test]
    fn visible_secret_fields_require_valid_bounds_before_pixels_or_text_are_read() {
        let mut secret = field("edit", "Password", "", true, 1);
        secret.bounds = None;
        assert!(checked_field_boxes(&[secret.clone()], (0, 0), false).is_err());
        secret.bounds = Some((0, 0, 0, 5));
        assert!(checked_field_boxes(&[secret.clone()], (0, 0), true).is_err());
        secret.offscreen = true;
        assert!(checked_field_boxes(&[secret.clone()], (0, 0), true).is_err());
        secret.offscreen = false;
        secret.bounds = Some((i32::MAX, i32::MIN, 2, 3));
        let boxes = checked_field_boxes(&[secret], (i32::MIN, i32::MAX), true).unwrap();
        assert_eq!(boxes[0], (4294967295.0, -4294967295.0, 2.0, 3.0));
    }

    fn image(width: u32, height: u32) -> Image {
        Image {
            source: FrameMeta {
                id: FrameId(1),
                surface: SurfaceId(1),
                generation: Generation(1),
                captured_at: MonotonicNanos(0),
                time_source: TimeSource::Capture,
            },
            region: Rect {
                x: 0,
                y: 0,
                width,
                height,
            },
            format: PixelFormat::Bgra8,
            pixels: (0..width * height * 4).map(|i| i as u8).collect(),
        }
    }

    #[test]
    fn a_region_is_cut_exactly_and_must_lie_inside() {
        let whole = image(10, 6);
        let part = crop(
            &whole,
            Rect {
                x: 2,
                y: 3,
                width: 4,
                height: 2,
            },
        )
        .unwrap();
        assert_eq!((part.width(), part.height()), (4, 2));
        assert_eq!(part.pixels[..16], whole.pixels[(3 * 10 + 2) * 4..][..16]);
        assert_eq!(part.pixels[16..], whole.pixels[(4 * 10 + 2) * 4..][..16]);
        for (x, y, width, height) in [
            (0, 0, 0, 1),
            (7, 0, 4, 1),
            (0, 5, 1, 2),
            (u32::MAX, 0, 2, 1),
        ] {
            let region = Rect {
                x,
                y,
                width,
                height,
            };
            assert_eq!(
                crop(&whole, region).unwrap_err().kind(),
                ErrorKind::InvalidArgument,
                "{region:?}"
            );
        }
    }

    #[test]
    fn crop_rejects_malformed_image_buffers_and_overflowing_dimensions() {
        let region = Rect {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
        };

        let mut truncated = image(2, 2);
        truncated.pixels.pop();
        assert_eq!(
            crop(&truncated, region).unwrap_err().kind(),
            ErrorKind::Unsupported
        );

        let mut overflowing = image(1, 1);
        overflowing.region.width = u32::MAX;
        overflowing.region.height = u32::MAX;
        overflowing.pixels.clear();
        assert_eq!(
            crop(&overflowing, region).unwrap_err().kind(),
            ErrorKind::Unsupported
        );
    }

    #[test]
    fn blocked_areas_are_painted_black_in_screen_images() {
        let mut image = Image {
            source: spectrum_contracts::FrameMeta {
                id: spectrum_contracts::FrameId(1),
                surface: spectrum_contracts::SurfaceId(1),
                generation: spectrum_contracts::Generation(1),
                captured_at: spectrum_contracts::MonotonicNanos(0),
                time_source: spectrum_contracts::TimeSource::Capture,
            },
            region: Rect {
                x: 0,
                y: 0,
                width: 4,
                height: 2,
            },
            format: spectrum_contracts::PixelFormat::Bgra8,
            pixels: vec![200; 4 * 2 * 4],
        };
        // The image shows the screen region from (10, 10); the window covers (12, 9) to
        // (20, 11), so its part in the image is x 2..4, y 0..1.
        let window = targets::Bounds {
            x: 12,
            y: 9,
            width: 8,
            height: 2,
        };
        let outside = targets::Bounds {
            x: 0,
            y: 0,
            width: 5,
            height: 5,
        };
        assert_eq!(paint_areas(&mut image, (10, 10), &[window, outside]), 1);
        let px = |x: usize, y: usize| image.pixels[(y * 4 + x) * 4..(y * 4 + x) * 4 + 4].to_vec();
        assert_eq!(px(2, 0), [0, 0, 0, 255]);
        assert_eq!(px(3, 0), [0, 0, 0, 255]);
        assert_eq!(px(1, 0), [200; 4]);
        assert_eq!(px(2, 1), [200; 4]);
    }

    #[test]
    fn blocked_area_uses_negative_display_origin_and_clips_edges() {
        let mut frame = image(4, 2);
        frame.pixels.fill(200);
        let areas = [
            targets::Bounds {
                x: -1921,
                y: -101,
                width: 3,
                height: 2,
            },
            targets::Bounds {
                x: -1917,
                y: -100,
                width: 2,
                height: 2,
            },
            targets::Bounds {
                x: 0,
                y: 0,
                width: 100,
                height: 100,
            },
        ];
        assert_eq!(paint_areas(&mut frame, (-1920, -100), &areas), 2);
        let px = |x: usize, y: usize| &frame.pixels[(y * 4 + x) * 4..(y * 4 + x + 1) * 4];
        assert_eq!(px(0, 0), [0, 0, 0, 255]);
        assert_eq!(px(1, 0), [0, 0, 0, 255]);
        assert_eq!(px(2, 0), [200; 4]);
        assert_eq!(px(3, 1), [0, 0, 0, 255]);
        assert_eq!(px(1, 1), [200; 4]);
    }

    #[test]
    fn blocked_window_enumeration_failure_is_not_an_empty_list() {
        let mut frame = image(2, 2);
        let origin = (0, 0);
        let original = frame.pixels.clone();
        assert_eq!(
            paint_blocked(&mut frame, origin, Err("enumeration failed".into())).unwrap_err(),
            "enumeration failed"
        );
        assert_eq!(frame.pixels, original);
        assert_eq!(
            paint_blocked(&mut frame, origin, Ok(Vec::new())).unwrap(),
            0
        );
    }
}
