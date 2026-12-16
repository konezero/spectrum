//! Keeping the drawings on what they mark when the window under them scrolls.
//!
//! About ten times a second, while the drawing layer is over a window and there is
//! something drawn, the newest frame is compared with the last one looked at. When the
//! rows that changed are explained by one vertical move of the content, the drawings move
//! with it. Anything less clear (a video, a page change, several areas moving) moves
//! nothing: a drawing left behind is better than one that wanders.

use std::sync::Arc;
use std::time::Duration;

use spectrum_contracts::{Image, ObservationRef};
use tauri::Manager;

use crate::api::Shared;
use crate::layer::Layer;

/// Values taken from each row, across the middle of the window.
const COLUMNS: usize = 48;
/// How far two rows' values may differ and still be the same row.
const SAME: u8 = 6;

/// A frame reduced to what the comparison needs: a few brightness values per row.
struct Rows {
    size: (u32, u32),
    rows: Vec<[u8; COLUMNS]>,
}

impl Rows {
    fn of(image: &Image) -> Option<Self> {
        let (width, height) = (image.width() as usize, image.height() as usize);
        let bytes = image.pixels.len().checked_div(width * height)?;
        if bytes < 3 || width < COLUMNS * 2 {
            return None;
        }
        // The edges are left out: scrollbars move against the content.
        let (left, span) = (width / 10, width * 8 / 10);
        let rows = (0..height)
            .map(|y| {
                let mut row = [0u8; COLUMNS];
                for (c, value) in row.iter_mut().enumerate() {
                    let (from, to) = (left + span * c / COLUMNS, left + span * (c + 1) / COLUMNS);
                    let mut sum = 0usize;
                    for x in from..to {
                        let p = (y * width + x) * bytes;
                        let px = &image.pixels[p..p + 3];
                        sum += usize::from(px[0]) + usize::from(px[1]) + usize::from(px[2]);
                    }
                    *value = (sum / (3 * (to - from).max(1))) as u8;
                }
                row
            })
            .collect();
        Some(Self {
            size: (image.width(), image.height()),
            rows,
        })
    }
}

fn same(a: &[u8; COLUMNS], b: &[u8; COLUMNS]) -> bool {
    a.iter().zip(b).all(|(a, b)| a.abs_diff(*b) <= SAME)
}

/// Whether a row has anything on it to recognise it by.
fn textured(row: &[u8; COLUMNS]) -> bool {
    let (min, max) = row
        .iter()
        .fold((255, 0), |(lo, hi), &v| (v.min(lo), v.max(hi)));
    max - min > SAME * 3
}

/// How many pixels down the content of `before` moved to become `after` (negative: up),
/// if one move explains the change.
fn vertical_move(before: &Rows, after: &Rows) -> Option<i32> {
    if before.size != after.size {
        return None;
    }
    let n = after.rows.len();
    let changed: Vec<usize> = (0..n)
        .filter(|&y| textured(&after.rows[y]) && !same(&before.rows[y], &after.rows[y]))
        .collect();
    if changed.len() < 24 {
        return None;
    }
    let reach = (n as i32) * 3 / 4;
    let (mut best, mut best_score, mut runner_up) = (0, 0.0f64, 0.0f64);
    for d in -reach..=reach {
        if d == 0 {
            continue;
        }
        let (mut seen, mut matched) = (0usize, 0usize);
        for &y in &changed {
            let from = y as i32 - d;
            if from < 0 || from >= n as i32 {
                continue;
            }
            seen += 1;
            matched += usize::from(same(&before.rows[from as usize], &after.rows[y]));
        }
        if seen < 16 {
            continue;
        }
        let score = matched as f64 / seen as f64;
        if score > best_score {
            if (d - best).abs() > 2 {
                runner_up = best_score;
            }
            (best, best_score) = (d, score);
        } else if score > runner_up && (d - best).abs() > 2 {
            runner_up = score;
        }
    }
    (best != 0 && best_score >= 0.6 && best_score - runner_up >= 0.15).then_some(best)
}

/// Watches for the observed window scrolling, for as long as the app runs.
pub fn run(app: tauri::AppHandle, shared: Arc<Shared>) {
    std::thread::spawn(move || {
        let mut last: Option<(ObservationRef, Rows)> = None;
        loop {
            std::thread::sleep(Duration::from_millis(100));
            let watching =
                app.state::<Layer>().is_on() && !shared.workspace().scene().objects().is_empty();
            let found = shared
                .observer()
                .filter(|_| watching)
                .and_then(|o| Some((o.newest()?, o)));
            let (Some((newest, observer)), Some(units)) = (found, shared.over_width()) else {
                last = None;
                continue;
            };
            if last.as_ref().is_some_and(|(seen, _)| *seen == newest) {
                continue;
            }
            let Some(rows) = observer
                .image(Some(newest.frame.0), None)
                .ok()
                .and_then(|image| Rows::of(&image))
            else {
                continue;
            };
            if let Some(pixels) = last
                .as_ref()
                .filter(|(seen, _)| seen.surface == newest.surface)
                .and_then(|(_, before)| vertical_move(before, &rows))
            {
                // Frame pixels to the layer's units.
                let by = f64::from(pixels) * units / f64::from(rows.size.0.max(1));
                shared.shift_scene(0.0, by);
            }
            last = Some((newest, rows));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A page of rows that are all different, seen from `top` on, under a fixed header.
    fn page(top: usize) -> Rows {
        let rows = (0..400)
            .map(|y| {
                let line = if y < 40 { y } else { y + top + 1000 };
                let mut row = [0u8; COLUMNS];
                let mut x = (line as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
                for v in &mut row {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    *v = x as u8;
                }
                row
            })
            .collect();
        Rows {
            size: (800, 400),
            rows,
        }
    }

    #[test]
    fn scrolling_is_read_as_the_distance_the_content_moved() {
        assert_eq!(vertical_move(&page(0), &page(57)), Some(-57));
        assert_eq!(vertical_move(&page(120), &page(30)), Some(90));
    }

    #[test]
    fn a_still_window_or_an_unrelated_picture_moves_nothing() {
        assert_eq!(vertical_move(&page(0), &page(0)), None);
        assert_eq!(vertical_move(&page(0), &page(50_000)), None);
    }

    #[test]
    fn a_small_change_in_place_moves_nothing() {
        let mut typed = page(0);
        typed.rows[200..218].copy_from_slice(&page(9999).rows[200..218]);
        assert_eq!(vertical_move(&page(0), &typed), None);
    }

    #[test]
    fn a_resized_window_moves_nothing() {
        let mut resized = page(57);
        resized.size = (810, 400);
        assert_eq!(vertical_move(&page(0), &resized), None);
    }
}
