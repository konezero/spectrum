//! Synthetic end-to-end checks: draw frames, measure contrast components with Photon
//! and track them across frames. No capture, OS input or files. See
//! `docs/phase3-perception-design.md#synthetic-evidence`.

use spectrum_contracts::{
    FrameId, FrameMeta, Generation, Image, MonotonicNanos, PixelFormat, Rect, SurfaceId, TimeSource,
};
use spectrum_photon::measure::{contrast_components, measure};
use spectrum_runtime::{Link, LostReason, Observed, Tracker};

const WHITE: [u8; 3] = [255, 255, 255];

fn image(frame: u64, width: u32, height: u32, fills: &[(Rect, [u8; 3])]) -> Image {
    let mut pixels = vec![255u8; (width * height * 4) as usize];
    for (r, rgb) in fills {
        for y in r.y..r.y + r.height {
            for x in r.x..r.x + r.width {
                let i = ((y * width + x) * 4) as usize;
                pixels[i..i + 3].copy_from_slice(rgb);
                pixels[i + 3] = 255;
            }
        }
    }
    Image {
        source: FrameMeta {
            id: FrameId(frame),
            surface: SurfaceId(1),
            generation: Generation(1),
            captured_at: MonotonicNanos(frame * 16_000_000),
            time_source: TimeSource::Capture,
        },
        region: Rect {
            x: 0,
            y: 0,
            width,
            height,
        },
        format: PixelFormat::Rgba8,
        pixels,
    }
}

fn r(x: u32, y: u32, width: u32, height: u32) -> Rect {
    Rect {
        x,
        y,
        width,
        height,
    }
}

fn components(img: &Image) -> Vec<Rect> {
    let m = measure(img, 8, 0).unwrap();
    assert_eq!(m.background, WHITE);
    let c = contrast_components(img, m.background, 8, 0).unwrap();
    assert!(!c.truncated);
    c.items.iter().map(|c| c.bounds).collect()
}

fn observed(bounds: &[Rect]) -> Vec<Observed> {
    bounds
        .iter()
        .map(|&b| Observed {
            bounds: b,
            key: None,
        })
        .collect()
}

#[test]
fn measured_components_keep_track_ids_through_a_scroll_and_report_changes() {
    let blue = [30, 90, 200];
    let mut t = Tracker::new(SurfaceId(1), 0.3).unwrap();
    let f1 = image(
        1,
        200,
        120,
        &[
            (r(10, 10, 60, 20), blue),
            (r(10, 40, 60, 20), blue),
            (r(10, 70, 60, 20), blue),
        ],
    );
    let a = t
        .update(Generation(1), FrameId(1), &observed(&components(&f1)))
        .unwrap();
    assert_eq!(a.observations.len(), 3);
    let ids: Vec<_> = a.observations.iter().map(|o| o.track).collect();

    // Scrolled up by 4 px.
    let f2 = image(
        2,
        200,
        120,
        &[
            (r(10, 6, 60, 20), blue),
            (r(10, 36, 60, 20), blue),
            (r(10, 66, 60, 20), blue),
        ],
    );
    let b = t
        .update(Generation(1), FrameId(2), &observed(&components(&f2)))
        .unwrap();
    let ids2: Vec<_> = b.observations.iter().map(|o| o.track).collect();
    assert_eq!(ids, ids2);
    assert!(b.lost.is_empty());

    // The middle button disappears and a label appears on the right.
    let f3 = image(
        3,
        200,
        120,
        &[
            (r(10, 6, 60, 20), blue),
            (r(10, 66, 60, 20), blue),
            (r(120, 40, 50, 12), [0, 0, 0]),
        ],
    );
    let found = components(&f3);
    let c = t
        .update(Generation(1), FrameId(3), &observed(&found))
        .unwrap();
    assert_eq!(c.lost.len(), 1);
    assert_eq!(c.lost[0].track, ids[1]);
    assert_eq!(c.lost[0].reason, LostReason::Unmatched);
    let new: Vec<_> = c
        .observations
        .iter()
        .filter(|o| matches!(o.link, Link::New { .. }))
        .collect();
    assert_eq!(new.len(), 1);
    assert_eq!(found[new[0].index], r(120, 40, 50, 12));
}

#[test]
fn known_errors_antialiasing_widens_and_diagonal_contact_merges() {
    // A 1 px antialiasing fringe that differs from the background by more than the
    // tolerance becomes part of the component: bounds grow by one pixel per side.
    let fringe = [200, 200, 200];
    let img = image(
        1,
        60,
        40,
        &[(r(9, 9, 22, 12), fringe), (r(10, 10, 20, 10), [0, 0, 0])],
    );
    assert_eq!(components(&img), vec![r(9, 9, 22, 12)]);
    // A fringe within the tolerance is treated as background.
    let faint = [250, 250, 250];
    let img = image(
        1,
        60,
        40,
        &[(r(9, 9, 22, 12), faint), (r(10, 10, 20, 10), [0, 0, 0])],
    );
    assert_eq!(components(&img), vec![r(10, 10, 20, 10)]);

    // Two objects touching only at a corner are one 8-connected component; the
    // tracker then reports one track continuing and the other lost with a merge hint.
    let mut t = Tracker::new(SurfaceId(1), 0.3).unwrap();
    let apart = image(
        1,
        60,
        40,
        &[(r(5, 5, 10, 10), [0, 0, 0]), (r(17, 15, 10, 10), [0, 0, 0])],
    );
    let a = t
        .update(Generation(1), FrameId(1), &observed(&components(&apart)))
        .unwrap();
    assert_eq!(a.observations.len(), 2);
    let touching = image(
        2,
        60,
        40,
        &[(r(5, 5, 10, 10), [0, 0, 0]), (r(15, 15, 10, 10), [0, 0, 0])],
    );
    let found = components(&touching);
    assert_eq!(found, vec![r(5, 5, 20, 20)]);
    let b = t
        .update(Generation(1), FrameId(2), &observed(&found))
        .unwrap();
    // Each original square covers a quarter of the merged box, below the 0.3
    // threshold: both tracks are lost and the merged box is new.
    assert_eq!(b.lost.len(), 2);
    assert!(matches!(b.observations[0].link, Link::New { .. }));
}
