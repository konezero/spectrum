//! Measured facts about the pixels of an image: its colours, and where anything stands
//! out from its background. Composited pixels as captured: nothing is inferred about
//! how an application styled them. See `docs/phase2-canvas-design.md`, "Measuring".

use std::collections::HashMap;

use spectrum_contracts::{ErrorKind, Image, PixelFormat, Rect, SpectrumError};

/// The most colours listed.
pub const MOST_COLORS: usize = 8;
/// The most spans listed along each axis.
pub const MOST_SPANS: usize = 32;
/// The most connected high-contrast regions returned by the opt-in segmentation helper.
pub const MOST_CONTRAST_COMPONENTS: usize = 32;
/// Maximum source pixels scanned for optional connected-component output.
pub const MAX_CONTRAST_COMPONENT_PIXELS: usize = 4_194_304;

/// A colour as red, green and blue.
pub type Rgb = [u8; 3];

/// Where something stands out along one axis: from the first pixel that does, up to
/// the first after it that does not, so the gap between two spans is the second's
/// `from` less the first's `to`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Span {
    pub from: u32,
    pub to: u32,
}

/// What an image's pixels are. Positions are in the source frame's pixels, as the
/// image's region is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Measurement {
    /// The commonest colours with how many pixels have each, at most `MOST_COLORS`.
    pub colors: Vec<(Rgb, u64)>,
    /// How many different colours there are.
    pub distinct: usize,
    /// The commonest colour of the outermost pixels looked at.
    pub background: Rgb,
    /// The box around the pixels looked at that differ from the background.
    pub content: Option<Rect>,
    /// The content touches the edge of what was looked at, so it may go on past it, or
    /// be something else there: a rounded corner, a border.
    pub reaches_edge: bool,
    /// The columns that hold such a pixel, left to right.
    pub x_spans: Vec<Span>,
    /// The rows that hold one, top to bottom.
    pub y_spans: Vec<Span>,
    /// More spans than listed.
    pub spans_truncated: bool,
}

/// One 8-connected group of pixels that stands out from the measured background.
/// Bounds are in the source image's physical-pixel coordinate space.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContrastComponent {
    pub bounds: Rect,
    pub pixels: u64,
    /// True when any component pixel touches the edge of the analyzed area after inset.
    pub touches_analysis_boundary: bool,
}

/// Optional inferred pixel regions, capped independently from the measurement's spans.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContrastComponents {
    pub items: Vec<ContrastComponent>,
    pub truncated: bool,
}

fn check_measure_cancelled(is_cancelled: &mut impl FnMut() -> bool) -> Result<(), SpectrumError> {
    if is_cancelled() {
        Err(SpectrumError::new(
            ErrorKind::Busy,
            "cancelled: measurement pixel scan was cancelled",
        ))
    } else {
        Ok(())
    }
}

/// The most common colours first; ties use ascending RGB, as before. Keeping only the
/// requested prefix avoids sorting every distinct source colour.
fn commonest_cancellable(
    counts: HashMap<Rgb, u64>,
    limit: usize,
    is_cancelled: &mut impl FnMut() -> bool,
) -> Result<Vec<(Rgb, u64)>, SpectrumError> {
    let mut commonest: Vec<(Rgb, u64)> = Vec::with_capacity(limit.min(counts.len()));
    for (index, (color, count)) in counts.into_iter().enumerate() {
        if index % 1024 == 0 {
            check_measure_cancelled(is_cancelled)?;
        }
        let position = commonest
            .iter()
            .position(|(existing, existing_count)| {
                count > *existing_count || (count == *existing_count && color < *existing)
            })
            .unwrap_or(commonest.len());
        if position < limit {
            commonest.insert(position, (color, count));
            commonest.truncate(limit);
        }
    }
    check_measure_cancelled(is_cancelled)?;
    Ok(commonest)
}

/// The runs of `true`, as spans starting at `offset`.
fn spans_cancellable(
    held: &[bool],
    offset: u32,
    is_cancelled: &mut impl FnMut() -> bool,
) -> Result<Vec<Span>, SpectrumError> {
    let mut found: Vec<Span> = Vec::new();
    for (i, &is_held) in held.iter().enumerate() {
        if i % 1024 == 0 {
            check_measure_cancelled(is_cancelled)?;
        }
        if !is_held {
            continue;
        }
        let at = offset + i as u32;
        match found.last_mut() {
            Some(span) if span.to == at => span.to += 1,
            _ => found.push(Span {
                from: at,
                to: at + 1,
            }),
        }
    }
    check_measure_cancelled(is_cancelled)?;
    Ok(found)
}

/// Measures `image`. A pixel stands out when any of its red, green or blue differs
/// from the background's by more than `tolerance`. Alpha is not looked at. Colours are
/// counted over the whole image; the background, content and spans leave out the pixels
/// less than `inset` from its edges.
///
/// Errors: `unsupported` if the pixel buffer does not match the image's size, and
/// `invalid_argument` if the inset leaves no pixel.
pub fn measure(image: &Image, tolerance: u8, inset: u32) -> Result<Measurement, SpectrumError> {
    measure_cancellable(image, tolerance, inset, || false)
}

/// Cancellable form of [`measure`]. Cancellation is checked periodically while
/// visiting source pixels, ranking the bounded color prefix and collecting spans.
pub fn measure_cancellable(
    image: &Image,
    tolerance: u8,
    inset: u32,
    mut is_cancelled: impl FnMut() -> bool,
) -> Result<Measurement, SpectrumError> {
    check_measure_cancelled(&mut is_cancelled)?;
    let (width, height) = (image.width() as usize, image.height() as usize);
    let bpp = image.format.bytes_per_pixel();
    let expected_len = width
        .checked_mul(height)
        .and_then(|pixels| pixels.checked_mul(bpp));
    let region_end = image
        .region
        .x
        .checked_add(image.width())
        .zip(image.region.y.checked_add(image.height()));
    if width == 0 || height == 0 || region_end.is_none() {
        return Err(SpectrumError::new(
            ErrorKind::Unsupported,
            "image dimensions or coordinates are unsupported",
        ));
    }
    let Some(expected_len) = expected_len else {
        return Err(SpectrumError::new(
            ErrorKind::Unsupported,
            "image dimensions overflow the pixel buffer length",
        ));
    };
    if image.pixels.len() != expected_len {
        return Err(SpectrumError::new(
            ErrorKind::Unsupported,
            "pixel buffer length does not match the image dimensions",
        ));
    }
    let inset = inset as usize;
    if inset >= width.div_ceil(2) || inset >= height.div_ceil(2) {
        return Err(SpectrumError::new(
            ErrorKind::InvalidArgument,
            format!("an inset of {inset} leaves nothing of a {width}x{height} region"),
        ));
    }
    // The part looked at for what stands out: first and last column and row.
    let (left, right) = (inset, width - 1 - inset);
    let (top, bottom) = (inset, height - 1 - inset);
    let looked_at = |x: usize, y: usize| (left..=right).contains(&x) && (top..=bottom).contains(&y);
    let rgb = |p: &[u8]| -> Rgb {
        match image.format {
            PixelFormat::Rgba8 => [p[0], p[1], p[2]],
            PixelFormat::Bgra8 => [p[2], p[1], p[0]],
        }
    };
    let pixels = || image.pixels.chunks_exact(bpp).map(rgb).enumerate();

    let mut all = HashMap::new();
    let mut edge = HashMap::new();
    for (i, color) in pixels() {
        if i % 1024 == 0 {
            check_measure_cancelled(&mut is_cancelled)?;
        }
        *all.entry(color).or_insert(0u64) += 1;
        let (x, y) = (i % width, i / width);
        if looked_at(x, y) && (x == left || y == top || x == right || y == bottom) {
            *edge.entry(color).or_insert(0u64) += 1;
        }
    }
    let distinct = all.len();
    let colors = commonest_cancellable(all, MOST_COLORS, &mut is_cancelled)?;
    let background = commonest_cancellable(edge, 1, &mut is_cancelled)?[0].0;
    check_measure_cancelled(&mut is_cancelled)?;

    let (mut columns, mut rows) = (vec![false; width], vec![false; height]);
    for (i, color) in pixels() {
        if i % 1024 == 0 {
            check_measure_cancelled(&mut is_cancelled)?;
        }
        let differs = color
            .iter()
            .zip(background)
            .any(|(&a, b)| a.abs_diff(b) > tolerance);
        let (x, y) = (i % width, i / width);
        if differs && looked_at(x, y) {
            columns[x] = true;
            rows[y] = true;
        }
    }
    let reaches_edge = columns[left] || columns[right] || rows[top] || rows[bottom];
    let mut x_spans = spans_cancellable(&columns, image.region.x, &mut is_cancelled)?;
    let mut y_spans = spans_cancellable(&rows, image.region.y, &mut is_cancelled)?;
    let around = |s: &[Span]| Some((s.first()?.from, s.last()?.to));
    let content = around(&x_spans)
        .zip(around(&y_spans))
        .map(|((left, right), (top, bottom))| Rect {
            x: left,
            y: top,
            width: right - left,
            height: bottom - top,
        });
    let spans_truncated = x_spans.len() > MOST_SPANS || y_spans.len() > MOST_SPANS;
    x_spans.truncate(MOST_SPANS);
    y_spans.truncate(MOST_SPANS);
    check_measure_cancelled(&mut is_cancelled)?;
    Ok(Measurement {
        colors,
        distinct,
        background,
        content,
        reaches_edge,
        x_spans,
        y_spans,
        spans_truncated,
    })
}

/// Finds bounded 8-connected groups using the same RGB threshold and inset as
/// `measure`. These are inferred pixel regions, not application controls or semantic
/// objects. Components are returned in top-to-bottom, then left-to-right discovery
/// order; when more than `MOST_CONTRAST_COMPONENTS` exist, later regions are omitted.
pub fn contrast_components(
    image: &Image,
    background: Rgb,
    tolerance: u8,
    inset: u32,
) -> Result<ContrastComponents, SpectrumError> {
    contrast_components_cancellable(image, background, tolerance, inset, || false)
}

/// Cancellable form of [`contrast_components`]. The pixel and scratch bounds are
/// enforced here so callers outside MCP receive the same resource limit.
pub fn contrast_components_cancellable(
    image: &Image,
    background: Rgb,
    tolerance: u8,
    inset: u32,
    mut is_cancelled: impl FnMut() -> bool,
) -> Result<ContrastComponents, SpectrumError> {
    if is_cancelled() {
        return Err(SpectrumError::new(
            ErrorKind::Busy,
            "cancelled: contrast-region scan was cancelled",
        ));
    }
    let width = image.width() as usize;
    let height = image.height() as usize;
    let bpp = image.format.bytes_per_pixel();
    let Some(pixel_count) = width.checked_mul(height) else {
        return Err(SpectrumError::new(
            ErrorKind::Unsupported,
            "image dimensions overflow the pixel buffer length",
        ));
    };
    let Some(expected_len) = pixel_count.checked_mul(bpp) else {
        return Err(SpectrumError::new(
            ErrorKind::Unsupported,
            "image dimensions overflow the pixel buffer length",
        ));
    };
    if width == 0 || height == 0 || image.pixels.len() != expected_len {
        return Err(SpectrumError::new(
            ErrorKind::Unsupported,
            "pixel buffer length does not match the image dimensions",
        ));
    }
    if image.region.x.checked_add(image.width()).is_none()
        || image.region.y.checked_add(image.height()).is_none()
    {
        return Err(SpectrumError::new(
            ErrorKind::Unsupported,
            "image dimensions or coordinates are unsupported",
        ));
    }
    if pixel_count > MAX_CONTRAST_COMPONENT_PIXELS {
        return Err(SpectrumError::new(
            ErrorKind::QuotaExceeded,
            format!(
                "contrast-region scan has {pixel_count} pixels, above the limit of {MAX_CONTRAST_COMPONENT_PIXELS}"
            ),
        ));
    }
    let inset = inset as usize;
    if inset >= width.div_ceil(2) || inset >= height.div_ceil(2) {
        return Err(SpectrumError::new(
            ErrorKind::InvalidArgument,
            format!("an inset of {inset} leaves nothing of a {width}x{height} region"),
        ));
    }

    let (left, right) = (inset, width - 1 - inset);
    let (top, bottom) = (inset, height - 1 - inset);
    let rgb = |p: &[u8]| -> Rgb {
        match image.format {
            PixelFormat::Rgba8 => [p[0], p[1], p[2]],
            PixelFormat::Bgra8 => [p[2], p[1], p[0]],
        }
    };
    let stands_out = |index: usize| {
        let offset = index * bpp;
        rgb(&image.pixels[offset..offset + bpp])
            .iter()
            .zip(background)
            .any(|(&value, base)| value.abs_diff(base) > tolerance)
    };

    let mut visited = vec![false; pixel_count];
    // Every accepted index is below the 4,194,304-pixel cap, so a u32 stack bounds
    // worst-case traversal scratch to 16 MiB rather than machine-word indices.
    let mut pending = Vec::<u32>::new();
    let mut items = Vec::with_capacity(MOST_CONTRAST_COMPONENTS);
    let mut truncated = false;
    let mut scan_steps = 0usize;

    'rows: for y in top..=bottom {
        if is_cancelled() {
            return Err(SpectrumError::new(
                ErrorKind::Busy,
                "cancelled: contrast-region scan was cancelled",
            ));
        }
        for x in left..=right {
            scan_steps += 1;
            if scan_steps.is_multiple_of(1024) && is_cancelled() {
                return Err(SpectrumError::new(
                    ErrorKind::Busy,
                    "cancelled: contrast-region scan was cancelled",
                ));
            }
            let start = y * width + x;
            if visited[start] {
                continue;
            }
            visited[start] = true;
            if !stands_out(start) {
                continue;
            }
            if items.len() == MOST_CONTRAST_COMPONENTS {
                truncated = true;
                break 'rows;
            }

            pending.push(start as u32);
            let (mut min_x, mut max_x, mut min_y, mut max_y) = (x, x, y, y);
            let mut pixels = 0u64;
            while let Some(index) = pending.pop() {
                if pixels.is_multiple_of(1024) && is_cancelled() {
                    return Err(SpectrumError::new(
                        ErrorKind::Busy,
                        "cancelled: contrast-region scan was cancelled",
                    ));
                }
                let index = index as usize;
                let px = index % width;
                let py = index / width;
                min_x = min_x.min(px);
                max_x = max_x.max(px);
                min_y = min_y.min(py);
                max_y = max_y.max(py);
                pixels += 1;

                let y0 = py.saturating_sub(1).max(top);
                let y1 = (py + 1).min(bottom);
                let x0 = px.saturating_sub(1).max(left);
                let x1 = (px + 1).min(right);
                for ny in y0..=y1 {
                    for nx in x0..=x1 {
                        if nx == px && ny == py {
                            continue;
                        }
                        let next = ny * width + nx;
                        if visited[next] {
                            continue;
                        }
                        visited[next] = true;
                        if stands_out(next) {
                            pending.push(next as u32);
                        }
                    }
                }
            }

            items.push(ContrastComponent {
                bounds: Rect {
                    x: image.region.x + min_x as u32,
                    y: image.region.y + min_y as u32,
                    width: (max_x - min_x + 1) as u32,
                    height: (max_y - min_y + 1) as u32,
                },
                pixels,
                touches_analysis_boundary: min_x == left
                    || max_x == right
                    || min_y == top
                    || max_y == bottom,
            });
        }
    }

    if is_cancelled() {
        return Err(SpectrumError::new(
            ErrorKind::Busy,
            "cancelled: contrast-region scan was cancelled",
        ));
    }
    Ok(ContrastComponents { items, truncated })
}

/// Measures the same inset-edge background used by [`measure_cancellable`] and then
/// finds bounded connected components. This avoids constructing colour rankings and
/// axis spans when a caller needs only a background and pixel groups.
pub fn contrast_components_with_measured_background_cancellable(
    image: &Image,
    tolerance: u8,
    inset: u32,
    mut is_cancelled: impl FnMut() -> bool,
) -> Result<(Rgb, ContrastComponents), SpectrumError> {
    check_measure_cancelled(&mut is_cancelled)?;
    let width = image.width() as usize;
    let height = image.height() as usize;
    let bpp = image.format.bytes_per_pixel();
    let Some(pixel_count) = width.checked_mul(height) else {
        return Err(SpectrumError::new(
            ErrorKind::Unsupported,
            "image dimensions overflow the pixel buffer length",
        ));
    };
    let expected_len = pixel_count.checked_mul(bpp);
    let region_end = image
        .region
        .x
        .checked_add(image.width())
        .zip(image.region.y.checked_add(image.height()));
    if width == 0 || height == 0 || region_end.is_none() {
        return Err(SpectrumError::new(
            ErrorKind::Unsupported,
            "image dimensions or coordinates are unsupported",
        ));
    }
    let Some(expected_len) = expected_len else {
        return Err(SpectrumError::new(
            ErrorKind::Unsupported,
            "image dimensions overflow the pixel buffer length",
        ));
    };
    if image.pixels.len() != expected_len {
        return Err(SpectrumError::new(
            ErrorKind::Unsupported,
            "pixel buffer length does not match the image dimensions",
        ));
    }
    if pixel_count > MAX_CONTRAST_COMPONENT_PIXELS {
        return Err(SpectrumError::new(
            ErrorKind::QuotaExceeded,
            format!(
                "contrast-region scan has {pixel_count} pixels, above the limit of {MAX_CONTRAST_COMPONENT_PIXELS}"
            ),
        ));
    }
    let inset = inset as usize;
    if inset >= width.div_ceil(2) || inset >= height.div_ceil(2) {
        return Err(SpectrumError::new(
            ErrorKind::InvalidArgument,
            format!("an inset of {inset} leaves nothing of a {width}x{height} region"),
        ));
    }

    let (left, right) = (inset, width - 1 - inset);
    let (top, bottom) = (inset, height - 1 - inset);
    let rgb = |pixel: &[u8]| -> Rgb {
        match image.format {
            PixelFormat::Rgba8 => [pixel[0], pixel[1], pixel[2]],
            PixelFormat::Bgra8 => [pixel[2], pixel[1], pixel[0]],
        }
    };
    let mut edge_counts = HashMap::<Rgb, u64>::new();
    let mut edge_pixels = 0usize;
    let mut count_edge_pixel = |x: usize, y: usize| -> Result<(), SpectrumError> {
        if edge_pixels.is_multiple_of(1024) && is_cancelled() {
            return Err(SpectrumError::new(
                ErrorKind::Busy,
                "cancelled: measurement pixel scan was cancelled",
            ));
        }
        edge_pixels += 1;
        let offset = (y * width + x) * bpp;
        *edge_counts
            .entry(rgb(&image.pixels[offset..offset + bpp]))
            .or_insert(0) += 1;
        Ok(())
    };
    for x in left..=right {
        count_edge_pixel(x, top)?;
        if bottom != top {
            count_edge_pixel(x, bottom)?;
        }
    }
    for y in top + 1..bottom {
        count_edge_pixel(left, y)?;
        if right != left {
            count_edge_pixel(right, y)?;
        }
    }
    drop(count_edge_pixel);
    let mut background = None::<(Rgb, u64)>;
    for (index, (color, count)) in edge_counts.into_iter().enumerate() {
        if index % 1024 == 0 && is_cancelled() {
            return Err(SpectrumError::new(
                ErrorKind::Busy,
                "cancelled: measurement pixel scan was cancelled",
            ));
        }
        if background.is_none_or(|(current, current_count)| {
            count > current_count || (count == current_count && color < current)
        }) {
            background = Some((color, count));
        }
    }
    let Some((background, _)) = background else {
        return Err(SpectrumError::new(
            ErrorKind::Unsupported,
            "image has no measurable inset edge",
        ));
    };
    check_measure_cancelled(&mut is_cancelled)?;
    let components =
        contrast_components_cancellable(image, background, tolerance, inset as u32, || {
            is_cancelled()
        })?;
    Ok((background, components))
}

#[cfg(test)]
mod tests {
    use super::*;
    use spectrum_contracts::{
        FrameId, FrameMeta, Generation, MonotonicNanos, SurfaceId, TimeSource,
    };

    /// A `width`x`height` image at (100, 50) of its frame, `background` with each of
    /// `boxes` (x, y, width, height, colour) painted on it.
    fn image(
        format: PixelFormat,
        (width, height): (u32, u32),
        background: Rgb,
        boxes: &[(u32, u32, u32, u32, Rgb)],
    ) -> Image {
        let mut pixels = Vec::new();
        for y in 0..height {
            for x in 0..width {
                let inside = |b: &&(u32, u32, u32, u32, Rgb)| {
                    (b.0..b.0 + b.2).contains(&x) && (b.1..b.1 + b.3).contains(&y)
                };
                let [r, g, b] = boxes.iter().rev().find(inside).map_or(background, |b| b.4);
                pixels.extend(match format {
                    PixelFormat::Rgba8 => [r, g, b, 255],
                    PixelFormat::Bgra8 => [b, g, r, 255],
                });
            }
        }
        Image {
            source: FrameMeta {
                id: FrameId(1),
                surface: SurfaceId(1),
                generation: Generation(1),
                captured_at: MonotonicNanos(0),
                time_source: TimeSource::Capture,
            },
            region: Rect {
                x: 100,
                y: 50,
                width,
                height,
            },
            format,
            pixels,
        }
    }

    const GREY: Rgb = [240, 240, 240];
    const RED: Rgb = [200, 10, 20];
    const BLUE: Rgb = [10, 20, 200];

    fn span(from: u32, to: u32) -> Span {
        Span { from, to }
    }

    #[test]
    fn colours_content_and_gaps_are_measured_in_frame_pixels() {
        for format in [PixelFormat::Rgba8, PixelFormat::Bgra8] {
            // Two boxes side by side, 8 pixels apart.
            let m = measure(
                &image(
                    format,
                    (60, 30),
                    GREY,
                    &[(4, 5, 20, 10, RED), (32, 5, 12, 20, BLUE)],
                ),
                8,
                0,
            )
            .unwrap();
            assert_eq!(m.background, GREY);
            assert_eq!(m.colors, [(GREY, 1360), (BLUE, 240), (RED, 200)]);
            assert_eq!(m.distinct, 3);
            assert_eq!(
                m.content,
                Some(Rect {
                    x: 104,
                    y: 55,
                    width: 40,
                    height: 20
                })
            );
            assert_eq!(m.x_spans, [span(104, 124), span(132, 144)]);
            assert_eq!(m.y_spans, [span(55, 75)]);
            assert!(!m.spans_truncated);
        }
    }

    #[test]
    fn measurement_scan_stops_when_cancelled_during_pixel_pass() {
        let picture = image(PixelFormat::Rgba8, (64, 64), GREY, &[(8, 8, 20, 20, RED)]);
        let mut checks = 0;
        let error = measure_cancellable(&picture, 8, 0, || {
            checks += 1;
            checks >= 3
        })
        .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Busy);
        assert_eq!(checks, 3);
    }

    #[test]
    fn color_prefix_ranking_checks_cancellation_for_many_unique_colors() {
        let counts = (0..4096u32)
            .map(|index| {
                (
                    [
                        ((index >> 16) & 0xff) as u8,
                        ((index >> 8) & 0xff) as u8,
                        index as u8,
                    ],
                    1,
                )
            })
            .collect();
        let mut checks = 0;
        let error = commonest_cancellable(counts, MOST_COLORS, &mut || {
            checks += 1;
            checks >= 3
        })
        .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Busy);
        assert_eq!(checks, 3);
    }

    #[test]
    fn span_collection_checks_cancellation_for_long_axes() {
        let held = vec![true; 4096];
        let mut checks = 0;
        let error = spans_cancellable(&held, 0, &mut || {
            checks += 1;
            checks >= 3
        })
        .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Busy);
        assert_eq!(checks, 3);
    }

    #[test]
    fn what_is_within_the_tolerance_is_background() {
        let faint = [248, 240, 240];
        let picture = image(PixelFormat::Rgba8, (10, 10), GREY, &[(2, 2, 3, 3, faint)]);
        let m = measure(&picture, 8, 0).unwrap();
        assert_eq!((m.content, m.x_spans.len(), m.distinct), (None, 0, 2));
        assert!(measure(&picture, 7, 0).unwrap().content.is_some());
    }

    #[test]
    fn the_background_is_the_edge_s_colour_however_much_lies_inside() {
        let picture = image(PixelFormat::Rgba8, (10, 10), GREY, &[(1, 1, 8, 8, RED)]);
        let m = measure(&picture, 0, 0).unwrap();
        assert_eq!((m.background, m.colors[0].0), (GREY, RED));
        assert_eq!(m.content.map(|r| (r.x, r.width)), Some((101, 8)));
    }

    #[test]
    fn component_only_scan_matches_measure_background_and_groups() {
        for format in [PixelFormat::Rgba8, PixelFormat::Bgra8] {
            let cases = [
                image(
                    format,
                    (12, 8),
                    GREY,
                    &[(1, 1, 1, 1, RED), (2, 2, 1, 1, RED), (6, 4, 2, 2, BLUE)],
                ),
                image(
                    format,
                    (2, 1),
                    GREY,
                    &[(0, 0, 1, 1, [2, 0, 0]), (1, 0, 1, 1, [1, 0, 0])],
                ),
            ];
            for picture in cases {
                for inset in [0, 1] {
                    if inset >= picture.width().div_ceil(2) || inset >= picture.height().div_ceil(2)
                    {
                        continue;
                    }
                    let measured = measure(&picture, 8, inset).unwrap();
                    let (background, components) =
                        contrast_components_with_measured_background_cancellable(
                            &picture,
                            8,
                            inset,
                            || false,
                        )
                        .unwrap();
                    assert_eq!(background, measured.background);
                    assert_eq!(
                        components,
                        contrast_components(&picture, measured.background, 8, inset).unwrap()
                    );
                }
            }
        }
    }

    #[test]
    fn many_colours_and_spans_are_cut_and_said_to_be() {
        let boxes: Vec<_> = (0..40)
            .map(|i| (2 * i + 1, 1, 1, 1, [i as u8, 0, 0]))
            .collect();
        let m = measure(&image(PixelFormat::Rgba8, (82, 3), GREY, &boxes), 0, 0).unwrap();
        assert_eq!((m.colors.len(), m.distinct), (MOST_COLORS, 41));
        assert_eq!((m.x_spans.len(), m.spans_truncated), (MOST_SPANS, true));
        // The content still reaches the last of them.
        assert_eq!(m.content.map(|r| r.width), Some(79));
    }

    #[test]
    fn bounded_color_prefix_and_edge_background_keep_exact_tie_order() {
        let source_colors = [
            [12, 0, 0],
            [1, 2, 0],
            [1, 0, 2],
            [1, 0, 1],
            [2, 0, 0],
            [3, 0, 0],
            [4, 0, 0],
            [5, 0, 0],
            [6, 0, 0],
            [7, 0, 0],
            [8, 0, 0],
            [9, 0, 0],
        ];
        let boxes: Vec<_> = source_colors
            .iter()
            .enumerate()
            .map(|(x, color)| (x as u32, 0, 1, 1, *color))
            .collect();
        let picture = image(
            PixelFormat::Rgba8,
            (source_colors.len() as u32, 1),
            GREY,
            &boxes,
        );
        let measurement = measure(&picture, 0, 0).unwrap();

        let mut expected = source_colors.to_vec();
        expected.sort_unstable();
        expected.truncate(MOST_COLORS);
        assert_eq!(measurement.background, expected[0]);
        assert_eq!(
            measurement.colors,
            expected
                .into_iter()
                .map(|color| (color, 1))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn contrast_components_use_eight_connectivity_and_source_region_coordinates() {
        let picture = image(
            PixelFormat::Rgba8,
            (12, 8),
            GREY,
            &[(1, 1, 1, 1, RED), (2, 2, 1, 1, RED), (6, 4, 2, 2, BLUE)],
        );
        let measurement = measure(&picture, 8, 0).unwrap();
        let components = contrast_components(&picture, measurement.background, 8, 0).unwrap();
        assert!(!components.truncated);
        assert_eq!(
            components.items,
            [
                ContrastComponent {
                    bounds: Rect {
                        x: 101,
                        y: 51,
                        width: 2,
                        height: 2,
                    },
                    pixels: 2,
                    touches_analysis_boundary: false,
                },
                ContrastComponent {
                    bounds: Rect {
                        x: 106,
                        y: 54,
                        width: 2,
                        height: 2,
                    },
                    pixels: 4,
                    touches_analysis_boundary: false,
                },
            ]
        );
    }

    #[test]
    fn contrast_components_respect_inset_and_flag_the_analyzed_edge() {
        let picture = image(
            PixelFormat::Rgba8,
            (8, 8),
            GREY,
            &[(1, 3, 2, 1, RED), (0, 0, 1, 1, BLUE)],
        );
        let components = contrast_components(&picture, GREY, 8, 1).unwrap();

        assert_eq!(components.items.len(), 1);
        assert_eq!(
            components.items[0],
            ContrastComponent {
                bounds: Rect {
                    x: 101,
                    y: 53,
                    width: 2,
                    height: 1,
                },
                pixels: 2,
                touches_analysis_boundary: true,
            }
        );
        assert!(!components.truncated);
    }

    #[test]
    fn contrast_components_report_bounded_output_and_pixel_quota() {
        let boxes: Vec<_> = (0..=MOST_CONTRAST_COMPONENTS)
            .map(|index| (2 * index as u32 + 1, 1, 1, 1, RED))
            .collect();
        let picture = image(
            PixelFormat::Rgba8,
            (2 * (MOST_CONTRAST_COMPONENTS as u32 + 1) + 2, 3),
            GREY,
            &boxes,
        );
        let measurement = measure(&picture, 8, 0).unwrap();
        let components = contrast_components(&picture, measurement.background, 8, 0).unwrap();
        assert_eq!(components.items.len(), MOST_CONTRAST_COMPONENTS);
        assert!(components.truncated);

        let width = 2048;
        let height = 2049;
        let over_limit = Image {
            source: image(PixelFormat::Rgba8, (1, 1), GREY, &[]).source,
            region: Rect {
                x: 0,
                y: 0,
                width,
                height,
            },
            format: PixelFormat::Rgba8,
            pixels: vec![240; width as usize * height as usize * 4],
        };
        assert_eq!(
            contrast_components(&over_limit, GREY, 8, 0)
                .unwrap_err()
                .kind(),
            ErrorKind::QuotaExceeded
        );
        assert_eq!(
            contrast_components_with_measured_background_cancellable(&over_limit, 8, 0, || false,)
                .unwrap_err()
                .kind(),
            ErrorKind::QuotaExceeded
        );
    }

    #[test]
    fn component_only_scan_checks_cancellation_during_edge_background_counting() {
        let picture = image(PixelFormat::Rgba8, (1, 2048), GREY, &[]);
        let mut checks = 0;
        let result =
            contrast_components_with_measured_background_cancellable(&picture, 8, 0, || {
                checks += 1;
                checks >= 3
            });
        assert_eq!(result.unwrap_err().kind(), ErrorKind::Busy);
        assert_eq!(checks, 3);
    }

    #[test]
    fn contrast_components_stop_when_cancelled_during_the_scan() {
        let picture = image(PixelFormat::Rgba8, (64, 64), GREY, &[(1, 1, 62, 62, RED)]);
        let mut checks = 0;
        let result = contrast_components_cancellable(&picture, GREY, 8, 0, || {
            checks += 1;
            checks > 4
        });
        assert_eq!(result.unwrap_err().kind(), ErrorKind::Busy);
        assert!(checks > 4);
    }

    #[test]
    fn an_inset_leaves_out_round_corners_and_keeps_margins_to_the_box() {
        // A button 40x20 with its four corners showing what is behind it, and a label 6
        // pixels in from the left and right, 5 from the top and bottom.
        let (behind, label) = ([30, 30, 30], BLUE);
        let corners = [(0, 0), (37, 0), (0, 17), (37, 17)];
        let mut boxes: Vec<_> = corners.map(|(x, y)| (x, y, 3, 3, behind)).to_vec();
        boxes.push((6, 5, 28, 10, label));
        let picture = image(PixelFormat::Rgba8, (40, 20), RED, &boxes);

        // As the box is: the corners are what stands out furthest.
        let whole = measure(&picture, 8, 0).unwrap();
        assert_eq!((whole.background, whole.reaches_edge), (RED, true));
        assert_eq!(whole.content.map(|r| (r.width, r.height)), Some((40, 20)));

        let inner = measure(&picture, 8, 3).unwrap();
        assert_eq!((inner.background, inner.reaches_edge), (RED, false));
        assert_eq!(
            inner.content,
            Some(Rect {
                x: 106,
                y: 55,
                width: 28,
                height: 10
            })
        );
        assert_eq!(inner.x_spans, [span(106, 134)]);
        // Colours are of the whole box.
        assert_eq!(inner.colors, whole.colors);
        // An inset that cuts through something says so.
        let block = image(PixelFormat::Rgba8, (20, 20), RED, &[(2, 8, 4, 4, BLUE)]);
        let cut = measure(&block, 8, 4).unwrap();
        assert_eq!((cut.background, cut.reaches_edge), (RED, true));
        assert_eq!(cut.content.map(|r| (r.x, r.width)), Some((104, 2)));

        for inset in [10, 400] {
            assert_eq!(
                measure(&picture, 8, inset).unwrap_err().kind(),
                ErrorKind::InvalidArgument,
                "{inset}"
            );
        }
        assert!(measure(&picture, 8, 9).is_ok());
    }

    #[test]
    fn a_buffer_of_another_size_is_refused() {
        let mut picture = image(PixelFormat::Rgba8, (4, 4), GREY, &[]);
        picture.pixels.pop();
        assert_eq!(
            measure(&picture, 0, 0).unwrap_err().kind(),
            ErrorKind::Unsupported
        );
    }

    #[test]
    fn overflowing_pixel_lengths_are_refused_without_panicking() {
        let mut picture = image(PixelFormat::Rgba8, (1, 1), GREY, &[]);
        picture.region.width = u32::MAX;
        picture.region.height = u32::MAX;
        picture.pixels.clear();

        assert_eq!(
            measure(&picture, 0, 0).unwrap_err().kind(),
            ErrorKind::Unsupported
        );
    }

    #[test]
    fn overflowing_region_coordinates_are_refused_without_panicking() {
        let mut picture = image(PixelFormat::Rgba8, (1, 1), GREY, &[]);
        picture.region.x = u32::MAX;
        assert_eq!(
            measure(&picture, 0, 0).unwrap_err().kind(),
            ErrorKind::Unsupported
        );

        picture.region.x = 100;
        picture.region.y = u32::MAX;
        assert_eq!(
            measure(&picture, 0, 0).unwrap_err().kind(),
            ErrorKind::Unsupported
        );
    }
}
