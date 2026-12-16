//! A contact sheet of a motion: frames taken from the history, evenly spread over the
//! time in which a region changed, laid out in one image with the time of each, so that
//! how something moved can be seen without video. See docs/phase4-input-design.md,
//! "Motion".
//!
//! Every frame is masked whole, like any image that leaves the app, before the region is
//! cut out of it.

use std::cmp::Reverse;
use std::collections::BTreeSet;

use spectrum_contracts::{Image, Rect};

/// Area-average downscale, in the image's own pixel format. The result's region is the
/// scaled size; it no longer names an area of the source frame.
pub fn downscale(image: &Image, width: u32, height: u32) -> Image {
    let (sw, sh) = (image.width() as usize, image.height() as usize);
    let (tw, th) = (width as usize, height as usize);
    let mut pixels = vec![0u8; tw * th * 4];
    for ty in 0..th {
        let (y0, y1) = (ty * sh / th, ((ty + 1) * sh / th).max(ty * sh / th + 1));
        for tx in 0..tw {
            let (x0, x1) = (tx * sw / tw, ((tx + 1) * sw / tw).max(tx * sw / tw + 1));
            let mut sum = [0u32; 4];
            for y in y0..y1 {
                for x in x0..x1 {
                    let i = (y * sw + x) * 4;
                    for c in 0..4 {
                        sum[c] += u32::from(image.pixels[i + c]);
                    }
                }
            }
            let n = ((y1 - y0) * (x1 - x0)) as u32;
            let o = (ty * tw + tx) * 4;
            for c in 0..4 {
                pixels[o + c] = ((sum[c] + n / 2) / n) as u8;
            }
        }
    }
    Image {
        source: image.source,
        region: Rect {
            x: 0,
            y: 0,
            width,
            height,
        },
        format: image.format,
        pixels,
    }
}

/// Frames in a sheet, unless asked otherwise, and the most.
pub const DEFAULT_FRAMES: usize = 6;
pub const MOST_FRAMES: usize = 12;

/// The widest sheet, the tallest picture in it, the space between pictures and the
/// height of the line above each, in pixels.
const SHEET_WIDTH: u32 = 1600;
const TILE_HEIGHT: u32 = 600;
const GAP: u32 = 8;
const LABEL: u32 = 21;

/// Which of the frames captured at `times` (oldest first) to show, at most `count`:
/// those nearest to evenly spread moments, the first and the last among them. With one
/// frame, choose the one nearest the temporal midpoint; ties go to the earlier frame.
/// Where there was a pause, several moments are nearest to one frame; the places left
/// over go to the frames farthest in time from those already chosen.
pub fn select(times: &[u64], count: usize) -> Vec<usize> {
    let n = times.len();
    if count == 0 {
        return Vec::new();
    }
    if n <= count {
        return (0..n).collect();
    }
    let (first, last) = (times[0], times[n - 1]);
    if count == 1 {
        let midpoint = first + (last - first) / 2;
        return vec![(0..n).min_by_key(|&k| times[k].abs_diff(midpoint)).unwrap()];
    }
    let steps = (count - 1) as u64;
    let mut chosen: BTreeSet<usize> = (0..=steps)
        .filter_map(|i| {
            let moment = interpolate(first, last, i, steps);
            (0..n).min_by_key(|&k| times[k].abs_diff(moment))
        })
        .collect();
    while chosen.len() < count {
        let apart = |k: usize| chosen.iter().map(|&c| times[c].abs_diff(times[k])).min();
        let next = (0..n)
            .filter(|k| !chosen.contains(k))
            .max_by_key(|&k| (apart(k), Reverse(k)));
        match next {
            Some(k) => chosen.insert(k),
            None => break,
        };
    }
    chosen.into_iter().collect()
}

fn interpolate(first: u64, last: u64, step: u64, steps: u64) -> u64 {
    let offset = (u128::from(last - first) * u128::from(step)) / u128::from(steps);
    (u128::from(first) + offset) as u64
}

/// The rows of a 3x5 glyph, one bit a pixel, the left one highest.
fn glyph(c: char) -> [u8; 5] {
    match c {
        '0' => [7, 5, 5, 5, 7],
        '1' => [2, 6, 2, 2, 7],
        '2' => [7, 1, 7, 4, 7],
        '3' => [7, 1, 7, 1, 7],
        '4' => [5, 5, 7, 1, 1],
        '5' => [7, 4, 7, 1, 7],
        '6' => [7, 4, 7, 5, 7],
        '7' => [7, 1, 2, 2, 2],
        '8' => [7, 5, 7, 5, 7],
        '9' => [7, 5, 7, 1, 7],
        '+' => [0, 2, 7, 2, 0],
        'm' => [0, 0, 7, 7, 5],
        's' => [0, 0, 3, 2, 6],
        _ => [0; 5],
    }
}

fn fill(sheet: &mut Image, x: u32, y: u32, width: u32, height: u32, color: [u8; 4]) {
    let (w, h) = (sheet.width(), sheet.height());
    for row in y..(y + height).min(h) {
        for col in x..(x + width).min(w) {
            let i = (row as usize * w as usize + col as usize) * 4;
            sheet.pixels[i..i + 4].copy_from_slice(&color);
        }
    }
}

/// Writes `text` (digits, `+`, `m`, `s`, spaces) in white with its top-left corner at
/// `(x, y)`, three pixels a dot.
fn write(sheet: &mut Image, x: u32, y: u32, text: &str) {
    const DOT: u32 = 3;
    for (i, c) in text.chars().enumerate() {
        let left = x + i as u32 * 4 * DOT;
        for (row, bits) in glyph(c).iter().enumerate() {
            for col in 0..3 {
                if bits & (4 >> col) != 0 {
                    let (px, py) = (left + col * DOT, y + row as u32 * DOT);
                    fill(sheet, px, py, DOT, DOT, [255; 4]);
                }
            }
        }
    }
}

/// The columns of a sheet of `count` pictures of `width` by `height`, and the size each
/// is shown at: never enlarged.
fn layout(count: u32, width: u32, height: u32) -> (u32, (u32, u32)) {
    let columns = (SHEET_WIDTH / width.max(1)).clamp(2, 4).min(count.max(1));
    let widest = (SHEET_WIDTH - GAP * (columns + 1)) / columns;
    let scale = (f64::from(widest) / f64::from(width))
        .min(f64::from(TILE_HEIGHT) / f64::from(height))
        .min(1.0);
    let shown = |side: u32| ((f64::from(side) * scale).round() as u32).max(1);
    (columns, (shown(width), shown(height)))
}

/// One image of the pictures, all of one size, left to right and top to bottom, each
/// under its number and its time. `None` without pictures.
pub fn sheet(pictures: &[(Image, u64)]) -> Option<Image> {
    let first = &pictures.first()?.0;
    let count = pictures.len() as u32;
    let (columns, (tw, th)) = layout(count, first.width(), first.height());
    // A narrow picture still leaves room for its label.
    let cell = tw.max(150);
    let rows = count.div_ceil(columns);
    let width = columns * cell + (columns + 1) * GAP;
    let height = rows * (LABEL + th) + (rows + 1) * GAP;
    let mut out = Image {
        source: pictures.last()?.0.source,
        region: Rect {
            x: 0,
            y: 0,
            width,
            height,
        },
        format: first.format,
        pixels: [96, 96, 96, 255].repeat(width as usize * height as usize),
    };
    for (i, (picture, at_ms)) in pictures.iter().enumerate() {
        let (column, row) = (i as u32 % columns, i as u32 / columns);
        let x = GAP + column * (cell + GAP);
        let y = GAP + row * (LABEL + th + GAP);
        fill(&mut out, x, y, cell, LABEL, [0, 0, 0, 255]);
        write(&mut out, x + 4, y + 3, &format!("{}  +{at_ms}ms", i + 1));
        let small;
        let shown = if (picture.width(), picture.height()) == (tw, th) {
            picture
        } else {
            small = downscale(picture, tw, th);
            &small
        };
        let line = tw as usize * 4;
        for dy in 0..th {
            let from = dy as usize * line;
            let to = ((y + LABEL + dy) as usize * width as usize + x as usize) * 4;
            out.pixels[to..to + line].copy_from_slice(&shown.pixels[from..from + line]);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use spectrum_contracts::{
        FrameId, FrameMeta, Generation, MonotonicNanos, PixelFormat, SurfaceId, TimeSource,
    };

    #[test]
    fn frames_are_spread_evenly_over_the_time() {
        assert_eq!(select(&[], 6), Vec::<usize>::new());
        assert_eq!(select(&[5, 9], 6), [0, 1]);
        assert_eq!(select(&[5, 9], 0), Vec::<usize>::new());
        assert_eq!(select(&[0, 10, 100], 1), [1]);
        assert_eq!(select(&[0, 10], 1), [0]);
        let even: Vec<u64> = (0..21).map(|i| i * 50).collect();
        assert_eq!(select(&even, 5), [0, 5, 10, 15, 20]);
        // A pause: what was left over goes to where there are frames.
        let paused = [0, 5000, 5250, 5400, 5500, 5750, 6000];
        assert_eq!(select(&paused, 6), [0, 1, 2, 4, 5, 6]);
        let bunched = [0, 1, 2, 3, 4, 1000];
        assert_eq!(select(&bunched, 4), [0, 2, 4, 5]);
        assert_eq!(select(&bunched, 2), [0, 5]);
        let late = [0, 996, 997, 998, 999, 1000];
        assert_eq!(select(&late, 4), [0, 1, 3, 5]);
    }

    #[test]
    fn temporal_interpolation_handles_extreme_timestamps() {
        assert_eq!(interpolate(0, u64::MAX, 2, 3), u64::MAX / 3 * 2);
        assert_eq!(interpolate(u64::MAX - 2, u64::MAX, 1, 2), u64::MAX - 1);
    }

    #[test]
    fn selection_handles_extreme_timestamps() {
        let third = u64::MAX / 3;
        let times = [0, third, third + 1, 2 * third, 2 * third + 1, u64::MAX];
        assert_eq!(select(&times, 4), [0, 1, 3, 5]);
    }

    fn solid(width: u32, height: u32, value: u8) -> Image {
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
            pixels: vec![value; (width * height * 4) as usize],
        }
    }

    #[test]
    fn a_sheet_lays_the_pictures_out_in_order_under_their_labels() {
        assert!(sheet(&[]).is_none());
        let pictures: Vec<(Image, u64)> = (0..6)
            .map(|i| (solid(300, 100, 10 * i + 10), u64::from(i) * 100))
            .collect();
        let out = sheet(&pictures).unwrap();
        // Four across fit at their own size; two rows.
        assert_eq!(
            (out.width(), out.height()),
            (4 * 300 + 5 * GAP, 2 * (LABEL + 100) + 3 * GAP)
        );
        let at = |x: u32, y: u32| out.pixels[((y * out.width() + x) * 4) as usize];
        for i in 0..6u32 {
            let x = GAP + (i % 4) * (300 + GAP) + 150;
            let y = GAP + (i / 4) * (LABEL + 100 + GAP) + LABEL + 50;
            assert_eq!(at(x, y), 10 * i as u8 + 10, "picture {i}");
        }
        // The label has white dots on black.
        let label: Vec<u8> = (GAP..GAP + 60).map(|x| at(x, GAP + 4)).collect();
        assert!(label.contains(&255) && label.contains(&0), "{label:?}");
        // Wide and tall pictures are shrunk to fit, never enlarged.
        let (columns, size) = layout(6, 1468, 954);
        assert_eq!((columns, size.0), (2, 788));
        assert!(size.1 <= TILE_HEIGHT);
        assert_eq!(layout(3, 40, 40), (3, (40, 40)));
    }
}
