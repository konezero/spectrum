//! Frame computation. Phase 1 so far: the CPU reference diff, lossless crops, PNG
//! encoding and measured colours and extents (`measure`). A GPU diff is deferred until a
//! measured bottleneck exists; see `docs/phase1-design.md`.
#![forbid(unsafe_code)]

pub mod measure;
mod png;

pub use png::encode_png;

use spectrum_contracts::{ErrorKind, Frame, Image, Rect, SpectrumError, TileDiff};

/// Default tile edge in pixels (a hypothesis until measured).
pub const DEFAULT_TILE: u32 = 64;

/// Compares two frames of the same surface and generation tile by tile.
///
/// Errors: `stale_reference` if the generations differ (a resize or recreation
/// makes the frames incomparable), `unsupported` if the surfaces, sizes, formats
/// or buffer lengths do not match.
pub fn diff_tiles(prev: &Frame, next: &Frame, tile: u32) -> Result<TileDiff, SpectrumError> {
    if prev.meta.surface != next.meta.surface {
        return Err(SpectrumError::new(
            ErrorKind::Unsupported,
            "frames are from different surfaces",
        ));
    }
    if prev.meta.generation != next.meta.generation {
        return Err(SpectrumError::new(
            ErrorKind::StaleReference,
            format!(
                "cannot compare generation {} with generation {}",
                prev.meta.generation.0, next.meta.generation.0
            ),
        ));
    }
    if (prev.width, prev.height) != (next.width, next.height) || prev.format != next.format {
        return Err(SpectrumError::new(
            ErrorKind::Unsupported,
            "frames differ in size or format",
        ));
    }
    if prev.width == 0
        || prev.height == 0
        || prev.expected_len() != Some(prev.pixels.len())
        || next.expected_len() != Some(next.pixels.len())
    {
        return Err(SpectrumError::new(
            ErrorKind::Unsupported,
            "pixel buffer length does not match the frame dimensions",
        ));
    }

    let (width, height) = (next.width, next.height);
    let bpp = next.format.bytes_per_pixel();
    let stride = width as usize * bpp;
    let mut diff = TileDiff::new(width, height, tile)?;
    let (tiles_x, tiles_y) = diff.tiles();
    let tile = diff.tile_size();

    for ty in 0..tiles_y {
        let (y0, y1) = (ty * tile, (ty * tile + tile).min(height));
        for tx in 0..tiles_x {
            let (x0, x1) = (tx * tile, (tx * tile + tile).min(width));
            let (b0, b1) = (x0 as usize * bpp, x1 as usize * bpp);
            let changed = (y0..y1).any(|y| {
                let row = y as usize * stride;
                prev.pixels[row + b0..row + b1] != next.pixels[row + b0..row + b1]
            });
            if changed {
                diff.mark_changed(tx, ty);
            }
        }
    }
    Ok(diff)
}

/// Where two frames differ: for each tile [`diff_tiles`] marks as changed, the smallest
/// box around the pixels that differ inside it (not the whole tile). Boxes are in the
/// frames' pixels, in tile order; a change across a tile edge gives one box per tile.
/// Errors as [`diff_tiles`].
pub fn changed_boxes(prev: &Frame, next: &Frame, tile: u32) -> Result<Vec<Rect>, SpectrumError> {
    let diff = diff_tiles(prev, next, tile)?;
    let bpp = next.format.bytes_per_pixel();
    let stride = next.width as usize * bpp;
    let differs = |x: u32, y: u32| {
        let i = y as usize * stride + x as usize * bpp;
        prev.pixels[i..i + bpp] != next.pixels[i..i + bpp]
    };
    let mut boxes = Vec::new();
    for r in diff.changed_rects() {
        let (mut x0, mut y0, mut x1, mut y1) = (u32::MAX, u32::MAX, 0, 0);
        for y in r.y..r.y + r.height {
            for x in r.x..r.x + r.width {
                if differs(x, y) {
                    (x0, y0) = (x0.min(x), y0.min(y));
                    (x1, y1) = (x1.max(x + 1), y1.max(y + 1));
                }
            }
        }
        if x0 < x1 {
            boxes.push(Rect {
                x: x0,
                y: y0,
                width: x1 - x0,
                height: y1 - y0,
            });
        }
    }
    Ok(boxes)
}

/// Copies `region` out of `frame` without changing a pixel.
///
/// The region is in the frame's own pixel coordinates. Errors, in the order they
/// are checked: `unsupported` if the pixel buffer does not match the frame size,
/// `invalid_argument` if the region is empty or not entirely inside the frame, and
/// `quota_exceeded` if it holds more than `max_pixels` pixels. An oversized region
/// is refused rather than silently scaled down.
pub fn crop(
    frame: &Frame,
    region: Rect,
    max_pixels: Option<usize>,
) -> Result<Image, SpectrumError> {
    if frame.expected_len() != Some(frame.pixels.len()) {
        return Err(SpectrumError::new(
            ErrorKind::Unsupported,
            "pixel buffer length does not match the frame dimensions",
        ));
    }
    if region.width == 0 || region.height == 0 {
        return Err(SpectrumError::new(
            ErrorKind::InvalidArgument,
            "the region is empty",
        ));
    }
    // Widen before adding so a huge origin cannot overflow.
    let right = u64::from(region.x) + u64::from(region.width);
    let bottom = u64::from(region.y) + u64::from(region.height);
    if right > u64::from(frame.width) || bottom > u64::from(frame.height) {
        return Err(SpectrumError::new(
            ErrorKind::InvalidArgument,
            format!(
                "the {}x{} region at ({}, {}) is not inside the {}x{} frame",
                region.width, region.height, region.x, region.y, frame.width, frame.height
            ),
        ));
    }
    let count = u64::from(region.width) * u64::from(region.height);
    if let Some(limit) = max_pixels
        && count > limit as u64
    {
        return Err(SpectrumError::new(
            ErrorKind::QuotaExceeded,
            format!("the region has {count} pixels, above the limit of {limit}"),
        ));
    }

    let bpp = frame.format.bytes_per_pixel();
    let stride = frame.width as usize * bpp;
    let row_bytes = region.width as usize * bpp;
    let mut pixels = Vec::with_capacity(row_bytes * region.height as usize);
    for y in region.y..region.y + region.height {
        let start = y as usize * stride + region.x as usize * bpp;
        pixels.extend_from_slice(&frame.pixels[start..start + row_bytes]);
    }
    Ok(Image {
        source: frame.meta,
        region,
        format: frame.format,
        pixels,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use spectrum_contracts::{
        FrameId, FrameMeta, Generation, MonotonicNanos, PixelFormat, Rect, SurfaceId, TimeSource,
    };

    fn solid(width: u32, height: u32, fill: u8) -> Frame {
        Frame {
            meta: FrameMeta {
                id: FrameId(1),
                surface: SurfaceId(1),
                generation: Generation(1),
                captured_at: MonotonicNanos(0),
                time_source: TimeSource::Capture,
            },
            width,
            height,
            format: PixelFormat::Rgba8,
            pixels: vec![fill; width as usize * height as usize * 4],
        }
    }

    fn set_pixel(f: &mut Frame, x: u32, y: u32, value: u8) {
        let i = (y as usize * f.width as usize + x as usize) * 4;
        f.pixels[i] = value;
    }

    #[test]
    fn identical_frames_report_no_change() {
        let a = solid(70, 70, 3);
        let d = diff_tiles(&a, &a.clone(), 64).unwrap();
        assert!(d.is_identical());
        assert_eq!(d.bounding_box(), None);
    }

    #[test]
    fn one_pixel_marks_exactly_its_tile() {
        let a = solid(32, 32, 0);
        let mut b = a.clone();
        set_pixel(&mut b, 9, 17, 200);
        let d = diff_tiles(&a, &b, 8).unwrap();
        assert_eq!(d.changed_count(), 1);
        assert!(d.is_changed(1, 2));
        assert_eq!(
            d.bounding_box(),
            Some(Rect {
                x: 8,
                y: 16,
                width: 8,
                height: 8
            })
        );
    }

    #[test]
    fn changed_boxes_are_tight_and_split_at_tile_edges() {
        let rect = |x, y, width, height| Rect {
            x,
            y,
            width,
            height,
        };
        let a = solid(150, 70, 0);
        assert_eq!(changed_boxes(&a, &a.clone(), 64).unwrap(), []);
        // A caret: one pixel wide, 18 tall, inside one tile.
        let mut b = a.clone();
        for y in 20..38 {
            set_pixel(&mut b, 30, y, 255);
        }
        assert_eq!(changed_boxes(&a, &b, 64).unwrap(), [rect(30, 20, 1, 18)]);
        // Across a tile edge (x 63 and 64), and two separate pixels in one tile.
        let mut c = a.clone();
        set_pixel(&mut c, 63, 5, 1);
        set_pixel(&mut c, 64, 6, 1);
        set_pixel(&mut c, 140, 60, 1);
        set_pixel(&mut c, 130, 52, 1);
        assert_eq!(
            changed_boxes(&a, &c, 64).unwrap(),
            [rect(63, 5, 1, 1), rect(64, 6, 1, 1), rect(130, 52, 11, 9)]
        );
        // Incomparable frames are refused, as by `diff_tiles`.
        assert!(changed_boxes(&a, &solid(10, 10, 0), 64).is_err());
    }

    #[test]
    fn partial_edge_tiles_are_compared() {
        // The last pixel lies in the clipped bottom-right tile.
        let a = solid(70, 70, 0);
        let mut b = a.clone();
        set_pixel(&mut b, 69, 69, 1);
        let d = diff_tiles(&a, &b, 64).unwrap();
        assert_eq!(d.changed_count(), 1);
        assert!(d.is_changed(1, 1));
        assert_eq!(
            d.tile_rect(1, 1),
            Some(Rect {
                x: 64,
                y: 64,
                width: 6,
                height: 6
            })
        );
    }

    #[test]
    fn matches_a_naive_per_pixel_reference() {
        let (w, h, tile) = (101u32, 67u32, 16u32);
        let a = solid(w, h, 0);
        let mut b = a.clone();
        // Deterministic pseudo-random sparse changes.
        let mut state = 0x2545_f491_4f6c_dd1du64;
        for _ in 0..40 {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let x = (state >> 33) as u32 % w;
            let y = (state >> 13) as u32 % h;
            set_pixel(&mut b, x, y, 77);
        }
        let d = diff_tiles(&a, &b, tile).unwrap();

        let (tiles_x, tiles_y) = d.tiles();
        for ty in 0..tiles_y {
            for tx in 0..tiles_x {
                let rect = d.tile_rect(tx, ty).unwrap();
                let mut expected = false;
                for y in rect.y..rect.y + rect.height {
                    for x in rect.x..rect.x + rect.width {
                        let i = (y as usize * w as usize + x as usize) * 4;
                        expected |= a.pixels[i..i + 4] != b.pixels[i..i + 4];
                    }
                }
                assert_eq!(d.is_changed(tx, ty), expected, "tile ({tx},{ty})");
            }
        }
    }

    #[test]
    fn different_generations_are_stale() {
        let a = solid(8, 8, 0);
        let mut b = a.clone();
        b.meta.generation = Generation(2);
        let err = diff_tiles(&a, &b, 8).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::StaleReference);
    }

    #[test]
    fn mismatched_size_or_buffer_is_unsupported() {
        let a = solid(8, 8, 0);
        let b = solid(8, 4, 0);
        assert_eq!(
            diff_tiles(&a, &b, 8).unwrap_err().kind(),
            ErrorKind::Unsupported
        );
        let mut short = a.clone();
        short.pixels.pop();
        assert_eq!(
            diff_tiles(&a, &short, 8).unwrap_err().kind(),
            ErrorKind::Unsupported
        );
    }

    #[test]
    fn overflowing_frame_dimensions_are_unsupported_without_panicking() {
        let mut malformed = solid(1, 1, 0);
        malformed.width = u32::MAX;
        malformed.height = u32::MAX;
        malformed.pixels.clear();

        assert_eq!(
            diff_tiles(&malformed, &malformed, 8).unwrap_err().kind(),
            ErrorKind::Unsupported
        );
        assert_eq!(
            crop(
                &malformed,
                Rect {
                    x: 0,
                    y: 0,
                    width: 1,
                    height: 1
                },
                None,
            )
            .unwrap_err()
            .kind(),
            ErrorKind::Unsupported
        );
    }

    #[test]
    fn empty_frame_dimensions_are_unsupported_for_diff() {
        let mut empty = solid(1, 1, 0);
        empty.width = 0;
        empty.pixels.clear();
        assert_eq!(
            diff_tiles(&empty, &empty, 8).unwrap_err().kind(),
            ErrorKind::Unsupported
        );
    }

    #[test]
    fn different_surfaces_are_unsupported() {
        let a = solid(8, 8, 0);
        let mut b = a.clone();
        b.meta.surface = SurfaceId(2);
        assert_eq!(
            diff_tiles(&a, &b, 8).unwrap_err().kind(),
            ErrorKind::Unsupported
        );
    }

    /// Every pixel is unique-ish and encodes its own position, so a misplaced copy shows.
    fn gradient(width: u32, height: u32) -> Frame {
        let mut f = solid(width, height, 0);
        for y in 0..height {
            for x in 0..width {
                let i = (y as usize * width as usize + x as usize) * 4;
                f.pixels[i..i + 4].copy_from_slice(&[x as u8, y as u8, (x + y) as u8, 255]);
            }
        }
        f.format = PixelFormat::Bgra8;
        f
    }

    fn region(x: u32, y: u32, width: u32, height: u32) -> Rect {
        Rect {
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn crop_copies_exactly_the_requested_pixels() {
        let f = gradient(37, 23);
        for r in [
            region(0, 0, 37, 23), // the whole frame
            region(0, 0, 1, 1),   // first pixel
            region(36, 22, 1, 1), // last pixel
            region(5, 7, 10, 3),  // interior
            region(30, 0, 7, 23), // right edge column block
            region(0, 20, 37, 3), // bottom rows
            region(12, 0, 1, 23), // a single column
            region(0, 11, 37, 1), // a single row
        ] {
            let img = crop(&f, r, None).unwrap();
            assert_eq!((img.width(), img.height()), (r.width, r.height));
            assert_eq!(img.pixels.len(), (r.width * r.height * 4) as usize);
            for y in 0..r.height {
                for x in 0..r.width {
                    let got = &img.pixels[((y * r.width + x) * 4) as usize..][..4];
                    let want = [
                        (r.x + x) as u8,
                        (r.y + y) as u8,
                        (r.x + x + r.y + y) as u8,
                        255,
                    ];
                    assert_eq!(got, want, "region {r:?} pixel ({x},{y})");
                }
            }
        }
    }

    #[test]
    fn crop_keeps_the_source_and_never_converts_the_format() {
        let f = gradient(8, 8);
        let img = crop(&f, region(2, 2, 4, 4), None).unwrap();
        assert_eq!(img.source, f.meta);
        assert_eq!(img.format, PixelFormat::Bgra8);
        assert_eq!(img.region, region(2, 2, 4, 4));
    }

    #[test]
    fn empty_and_out_of_bounds_regions_are_invalid_arguments() {
        let f = gradient(10, 10);
        for r in [
            region(0, 0, 0, 5),
            region(0, 0, 5, 0),
            region(6, 0, 5, 5),        // sticks out on the right
            region(0, 6, 5, 5),        // sticks out at the bottom
            region(10, 0, 1, 1),       // origin on the far edge
            region(u32::MAX, 0, 2, 1), // would overflow a 32-bit sum
            region(0, u32::MAX, 1, u32::MAX),
        ] {
            assert_eq!(
                crop(&f, r, None).unwrap_err().kind(),
                ErrorKind::InvalidArgument,
                "region {r:?}"
            );
        }
    }

    #[test]
    fn max_pixels_is_a_hard_limit_not_a_silent_downscale() {
        let f = gradient(10, 10);
        let r = region(0, 0, 4, 5); // 20 pixels
        assert!(crop(&f, r, Some(20)).is_ok());
        assert_eq!(
            crop(&f, r, Some(19)).unwrap_err().kind(),
            ErrorKind::QuotaExceeded
        );
        // A malformed region is reported as such, not as a quota problem.
        assert_eq!(
            crop(&f, region(8, 8, 5, 5), Some(1)).unwrap_err().kind(),
            ErrorKind::InvalidArgument
        );
    }

    #[test]
    fn a_wrong_buffer_length_is_unsupported() {
        let mut f = gradient(4, 4);
        f.pixels.pop();
        assert_eq!(
            crop(&f, region(0, 0, 2, 2), None).unwrap_err().kind(),
            ErrorKind::Unsupported
        );
    }
}
