//! Paints a window's own pop-ups into its image. Each pop-up is captured by itself, so
//! no other window's pixels can come along, and is masked by its own fields before it
//! is painted in.

#[cfg(windows)]
use std::time::Duration;

use spectrum_contracts::Image;

use crate::access;
#[cfg(windows)]
use crate::redact;
use crate::redact::Window;

/// A pop-up of the window, in the image's pixels.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Shown {
    /// `[x, y, width, height]`; it may reach outside the image.
    pub area: [i64; 4],
    /// `shown`, `masked_whole` (its fields could not be checked, so it is painted over)
    /// or `not_captured` (the image shows what is under it).
    pub state: &'static str,
}

/// How long one pop-up may take to deliver its picture.
#[cfg(windows)]
const CAPTURE_WAIT: Duration = Duration::from_millis(500);

/// Lays `popup` over `image` with its top-left pixel at `(x, y)`, or paints that area
/// black when there is no usable picture. What falls outside `image` is left out. A
/// capture's colors are already multiplied by their alpha, so the see-through margin
/// around a menu leaves the window as it was.
#[cfg(any(windows, test))]
fn put(image: &mut Image, (x, y, w, h): (i64, i64, i64, i64), popup: Option<&Image>) {
    let (iw, ih) = (i64::from(image.width()), i64::from(image.height()));
    let (x0, x1) = (x.clamp(0, iw), (x + w).clamp(0, iw));
    let (y0, y1) = (y.clamp(0, ih), (y + h).clamp(0, ih));
    for row in y0..y1 {
        for col in x0..x1 {
            let to = ((row * iw + col) * 4) as usize;
            let from = (((row - y) * w + (col - x)) * 4) as usize;
            let over: [u8; 4] = popup
                .and_then(|p| p.pixels.get(from..from + 4)?.try_into().ok())
                .unwrap_or([0, 0, 0, 255]);
            let through = 255 - u32::from(over[3]);
            for (under, over) in image.pixels[to..to + 4].iter_mut().zip(over) {
                let kept = (u32::from(*under) * through + 127) / 255;
                *under = (u32::from(over) + kept).min(255) as u8;
            }
        }
    }
}

/// Paints the pop-ups of `window` into `image`, a picture of that whole window that was
/// already masked. They are captured now, not when the window's frame was.
#[cfg(windows)]
pub fn overlay(
    image: &mut Image,
    (window, origin): Window,
    register_worker: impl Fn(access::WorkerCompletion) + Sync,
    check_cancelled: impl Fn() -> Result<(), String> + Sync,
) -> Result<Vec<Shown>, String> {
    use spectrum_contracts::Rect;
    use spectrum_horizon::popups;

    let Some(origin) = origin else {
        return Ok(Vec::new());
    };
    let mut all = Vec::new();
    for popup in popups::of_window(window) {
        check_cancelled()?;
        let x = i64::from(popup.bounds.x) - i64::from(origin.0);
        let y = i64::from(popup.bounds.y) - i64::from(origin.1);
        let Ok(frame) = popups::capture(popup.id, CAPTURE_WAIT) else {
            all.push(Shown {
                area: [x, y, popup.bounds.width.into(), popup.bounds.height.into()],
                state: "not_captured",
            });
            continue;
        };
        let (w, h) = (i64::from(frame.width), i64::from(frame.height));
        let mut picture = Image {
            source: frame.meta,
            region: Rect {
                x: 0,
                y: 0,
                width: frame.width,
                height: frame.height,
            },
            format: frame.format,
            pixels: frame.pixels,
        };
        let report = redact::redact_fields_tracked(
            &mut picture,
            (popup.id, Some((popup.bounds.x, popup.bounds.y))),
            &register_worker,
            &check_cancelled,
        )?;
        let usable = report.error().is_none() && picture.format == image.format;
        put(image, (x, y, w, h), usable.then_some(&picture));
        all.push(Shown {
            area: [x, y, w, h],
            state: if usable { "shown" } else { "masked_whole" },
        });
    }
    Ok(all)
}

/// Only Windows pop-ups are painted in so far.
#[cfg(not(windows))]
pub fn overlay(
    _image: &mut Image,
    _window: Window,
    _register_worker: impl Fn(access::WorkerCompletion) + Sync,
    _check_cancelled: impl Fn() -> Result<(), String> + Sync,
) -> Result<Vec<Shown>, String> {
    Ok(Vec::new())
}

#[cfg(test)]
mod tests {
    use super::put;
    use spectrum_contracts::{
        FrameId, FrameMeta, Generation, Image, MonotonicNanos, PixelFormat, Rect, SurfaceId,
        TimeSource,
    };

    fn image(width: u32, height: u32, value: u8) -> Image {
        Image {
            source: FrameMeta {
                id: FrameId(1),
                surface: SurfaceId(1),
                generation: Generation(1),
                captured_at: MonotonicNanos(1),
                time_source: TimeSource::Capture,
            },
            region: Rect {
                x: 0,
                y: 0,
                width,
                height,
            },
            format: PixelFormat::Bgra8,
            pixels: vec![value; (width * height * 4) as usize],
        }
    }

    fn at(image: &Image, x: u32, y: u32) -> u8 {
        image.pixels[((y * image.width() + x) * 4) as usize]
    }

    #[test]
    fn a_popup_is_clipped_blended_and_painted_over_when_unusable() {
        let mut window = image(4, 4, 1);
        window
            .pixels
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .for_each(|p| p[3] = 255);
        let mut popup = image(3, 3, 7);
        popup
            .pixels
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .for_each(|p| p[3] = 255);
        let marked = (3 + 2) * 4; // pixel (2, 1)
        popup.pixels[marked..marked + 4].copy_from_slice(&[9, 9, 9, 255]);
        popup.pixels[(3 + 1) * 4..(3 + 2) * 4].fill(0); // a see-through pixel (1, 1)
        put(&mut window, (-1, 2, 3, 3), Some(&popup));
        assert_eq!(at(&window, 0, 2), 7);
        assert_eq!(at(&window, 0, 3), 1, "see-through");
        assert_eq!(at(&window, 1, 3), 9);
        assert_eq!(at(&window, 2, 2), 1);
        assert_eq!(at(&window, 0, 1), 1);
        put(&mut window, (3, 0, 3, 3), None);
        assert_eq!(at(&window, 3, 0), 0);
        assert_eq!(at(&window, 2, 0), 1);
    }
}
