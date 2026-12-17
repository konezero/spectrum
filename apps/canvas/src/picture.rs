//! The picture of the window on the drawing area, with what is drawn on it: what the
//! person is looking at when they talk about it, and so what the model is given.
//!
//! The picture is kept as it was given to the Canvas window, masked. What is drawn is
//! painted onto a copy: shapes and strokes everywhere, text and labels on Windows.

use canvas_core::Author;
use canvas_core::scene::{Shape, VisualObject};
use spectrum_contracts::{Image, PixelFormat};

mod text;

/// A captured picture, masked, with how it was masked.
#[derive(Clone)]
pub struct Picture {
    pub image: Image,
    pub masking: &'static str,
    pub painted: usize,
    pub unverified_past: bool,
}

type Point = (f64, f64);

fn colour(hex: &str) -> [u8; 3] {
    let part = |i: usize| {
        hex.get(i..i + 2)
            .and_then(|v| u8::from_str_radix(v, 16).ok())
    };
    match (hex.len(), part(1), part(3), part(5)) {
        (7, Some(r), Some(g), Some(b)) => [r, g, b],
        _ => [0xef, 0x44, 0x44],
    }
}

/// The lines an object is made of, in canvas units.
fn outline(object: &VisualObject, objects: &[VisualObject]) -> Vec<Point> {
    match &object.shape {
        Shape::Rect {
            x,
            y,
            width,
            height,
        } => vec![
            (*x, *y),
            (x + width, *y),
            (x + width, y + height),
            (*x, y + height),
            (*x, *y),
        ],
        Shape::Ellipse {
            x,
            y,
            width,
            height,
        } => (0..=72)
            .map(|i| {
                let a = f64::from(i) * std::f64::consts::TAU / 72.0;
                (
                    x + width / 2.0 * (1.0 + a.cos()),
                    y + height / 2.0 * (1.0 + a.sin()),
                )
            })
            .collect(),
        Shape::Stroke { points } => points.clone(),
        Shape::Text { .. } => Vec::new(),
        Shape::Connector { from, to } => [from, to]
            .into_iter()
            .filter_map(|id| objects.iter().find(|o| o.id == *id))
            .filter_map(|o| bounds(o).map(|(l, t, r, b)| ((l + r) / 2.0, (t + b) / 2.0)))
            .collect(),
    }
}

/// Left, top, right and bottom of an object in canvas units; a text is where it starts.
pub fn bounds(object: &VisualObject) -> Option<(f64, f64, f64, f64)> {
    let points = match &object.shape {
        Shape::Text { x, y } => vec![(*x, *y)],
        Shape::Connector { .. } => return None,
        _ => outline(object, &[]),
    };
    points.into_iter().fold(None, |b, (x, y)| {
        Some(
            b.map_or((x, y, x, y), |(l, t, r, m): (f64, f64, f64, f64)| {
                (l.min(x), t.min(y), r.max(x), m.max(y))
            }),
        )
    })
}

fn line(image: &mut Image, from: Point, to: Point, width: f64, rgb: [u8; 3]) {
    let (w, h) = (
        i64::from(image.region.width),
        i64::from(image.region.height),
    );
    let pixel = match image.format {
        PixelFormat::Rgba8 => [rgb[0], rgb[1], rgb[2], 255],
        PixelFormat::Bgra8 => [rgb[2], rgb[1], rgb[0], 255],
    };
    let r = (width / 2.0).clamp(0.75, 64.0);
    let (dx, dy) = (to.0 - from.0, to.1 - from.1);
    let length = dx * dx + dy * dy;
    let edge = |a: f64, b: f64, most: i64| {
        (
            ((a.min(b) - r).floor() as i64).clamp(0, most),
            ((a.max(b) + r).ceil() as i64 + 1).clamp(0, most),
        )
    };
    let ((x0, x1), (y0, y1)) = (edge(from.0, to.0, w), edge(from.1, to.1, h));
    for y in y0..y1 {
        for x in x0..x1 {
            let (px, py) = (x as f64 + 0.5 - from.0, y as f64 + 0.5 - from.1);
            let t = if length > 0.0 {
                ((px * dx + py * dy) / length).clamp(0.0, 1.0)
            } else {
                0.0
            };
            if (px - t * dx).powi(2) + (py - t * dy).powi(2) <= r * r {
                let at = ((y * w + x) * 4) as usize;
                if let Some(p) = image.pixels.get_mut(at..at + 4) {
                    p.copy_from_slice(&pixel);
                }
            }
        }
    }
}

/// The height of the Canvas window's letters, in canvas units (`#scene text`).
const LETTERS: f64 = 14.0;

/// Paints `objects` onto `image`, `scale` image pixels to a canvas unit.
pub fn draw(image: &mut Image, objects: &[VisualObject], scale: f64) {
    for object in objects {
        let points = outline(object, objects);
        let rgb = colour(&object.style.stroke);
        let width = object.style.width * scale;
        let at = |p: Point| (p.0 * scale, p.1 * scale);
        if let [only] = points[..] {
            line(image, at(only), at(only), width, rgb);
        }
        for pair in points.windows(2) {
            line(image, at(pair[0]), at(pair[1]), width, rgb);
        }
        if object.text.is_empty() {
            continue;
        }
        let place = match &object.shape {
            Shape::Text { x, y } => text::Place::From(x * scale, y * scale),
            Shape::Connector { .. } => continue,
            _ => {
                let Some((l, t, r, b)) = bounds(object) else {
                    continue;
                };
                text::Place::Around((l + r) / 2.0 * scale, (t + b) / 2.0 * scale)
            }
        };
        // A label is one line in the window; a text object keeps its lines.
        match &object.shape {
            Shape::Text { .. } => text::paint(image, &object.text, place, LETTERS * scale, rgb),
            _ => {
                let one = object.text.replace('\n', " ");
                text::paint(image, &one, place, LETTERS * scale, rgb);
            }
        }
    }
}

/// The most drawings of the person's that a message describes, and the most of one
/// text that it quotes.
const DESCRIBED: usize = 6;
const QUOTED: usize = 120;

fn quoted(text: &str) -> String {
    let mut out: String = text.chars().take(QUOTED).collect();
    if out.len() < text.len() {
        out.push('…');
    }
    format!("{out:?}")
}

/// What the person drew and where, in the picture's pixels, for the note that goes with
/// a message. Nothing when they drew nothing.
pub fn describe(objects: &[VisualObject], scale: f64, size: (u32, u32)) -> Option<String> {
    let theirs: Vec<String> = objects
        .iter()
        .rev()
        .filter(|o| o.author == Author::Human)
        .filter_map(|o| {
            let (l, t, r, b) = bounds(o)?;
            let x = |v: f64| (v * scale).round().clamp(0.0, f64::from(size.0));
            let y = |v: f64| (v * scale).round().clamp(0.0, f64::from(size.1));
            let ink = &o.style.stroke;
            Some(match o.shape.kind() {
                "text" => format!(
                    "a {ink} text {} starting at ({}, {})",
                    quoted(&o.text),
                    x(l),
                    y(t)
                ),
                kind => format!(
                    "a {ink} {kind} covering ({}, {}) to ({}, {})",
                    x(l),
                    y(t),
                    x(r),
                    y(b)
                ),
            })
        })
        .take(DESCRIBED)
        .collect();
    (!theirs.is_empty()).then(|| {
        format!(
            "the person drew on it, newest first: {} (picture pixels)",
            theirs.join("; ")
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use canvas_core::scene::{NewObject, Op, Scene, SceneConfig, Style};
    use spectrum_contracts::{
        FrameId, FrameMeta, Generation, MonotonicNanos, Rect, SurfaceId, TimeSource,
    };

    fn scene(author: Author, shape: Shape) -> Scene {
        let mut scene = Scene::new("t".into(), SceneConfig::default());
        let op = Op::Create(NewObject {
            shape,
            style: Style {
                stroke: "#ef4444".into(),
                fill: None,
                width: 3.0,
            },
            text: String::new(),
        });
        scene.apply(author, 0, &[op]).unwrap();
        scene
    }

    fn blank(format: PixelFormat) -> Image {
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
                width: 100,
                height: 80,
            },
            format,
            pixels: vec![0; 100 * 80 * 4],
        }
    }

    fn at(image: &Image, x: usize, y: usize) -> &[u8] {
        &image.pixels[(y * 100 + x) * 4..][..4]
    }

    #[test]
    fn a_stroke_is_painted_where_it_was_drawn_at_the_pictures_scale() {
        let s = scene(
            Author::Human,
            Shape::Stroke {
                points: vec![(10.0, 20.0), (30.0, 20.0)],
            },
        );
        let mut image = blank(PixelFormat::Rgba8);
        draw(&mut image, s.objects(), 2.0);
        assert_eq!(at(&image, 40, 40), [0xef, 0x44, 0x44, 255]);
        assert_eq!(at(&image, 40, 10), [0, 0, 0, 0]);
        let mut image = blank(PixelFormat::Bgra8);
        draw(&mut image, s.objects(), 2.0);
        assert_eq!(at(&image, 40, 40), [0x44, 0x44, 0xef, 255]);
    }

    #[test]
    fn shapes_are_outlines_and_may_reach_past_the_picture() {
        let s = scene(
            Author::Human,
            Shape::Rect {
                x: 20.0,
                y: 20.0,
                width: 500.0,
                height: 30.0,
            },
        );
        let mut image = blank(PixelFormat::Rgba8);
        draw(&mut image, s.objects(), 1.0);
        assert_eq!(at(&image, 60, 20)[3], 255);
        assert_eq!(at(&image, 60, 35)[3], 0);
    }

    fn written(shape: Shape, text: &str) -> Scene {
        let mut scene = Scene::new("t".into(), SceneConfig::default());
        let op = Op::Create(NewObject {
            shape,
            style: Style {
                stroke: "#ef4444".into(),
                fill: None,
                width: 1.0,
            },
            text: text.into(),
        });
        scene.apply(Author::Human, 0, &[op]).unwrap();
        scene
    }

    /// Left, top, right and bottom of the pixels that are no longer blank.
    #[cfg(windows)]
    fn inked(image: &Image) -> Option<(usize, usize, usize, usize)> {
        let mut found: Option<(usize, usize, usize, usize)> = None;
        for y in 0..80 {
            for x in 0..100 {
                if at(image, x, y)[3] != 0 {
                    let b = found.get_or_insert((x, y, x, y));
                    *b = (b.0.min(x), b.1.min(y), b.2.max(x), b.3.max(y));
                }
            }
        }
        found
    }

    #[cfg(windows)]
    #[test]
    fn a_text_is_painted_from_where_it_was_put_in_any_script() {
        for words in ["Here", "여기"] {
            let s = written(Shape::Text { x: 10.0, y: 30.0 }, words);
            let mut image = blank(PixelFormat::Rgba8);
            draw(&mut image, s.objects(), 1.0);
            let (l, t, r, b) = inked(&image).expect(words);
            assert!((8..16).contains(&l), "{words}: left {l}");
            assert!((27..38).contains(&t), "{words}: top {t}");
            assert!(r < 60 && b < 50, "{words}: to ({r}, {b})");
        }
    }

    #[cfg(windows)]
    #[test]
    fn each_line_of_a_text_is_painted_below_the_last() {
        let height = |words: &str| {
            let s = written(Shape::Text { x: 10.0, y: 10.0 }, words);
            let mut image = blank(PixelFormat::Rgba8);
            draw(&mut image, s.objects(), 1.0);
            let (_, t, _, b) = inked(&image).unwrap();
            b - t
        };
        assert!(height("H\nH") >= height("H") + 14);
    }

    #[cfg(windows)]
    #[test]
    fn a_text_that_would_run_off_the_picture_is_moved_in_as_the_window_shows_it() {
        let s = written(Shape::Text { x: 92.0, y: 30.0 }, "Here");
        let mut image = blank(PixelFormat::Rgba8);
        draw(&mut image, s.objects(), 1.0);
        let (l, _, r, _) = inked(&image).unwrap();
        assert!((60..80).contains(&l) && r >= 90, "{l}..{r}");
    }

    #[cfg(windows)]
    #[test]
    fn a_shapes_label_is_painted_in_its_middle() {
        let s = written(
            Shape::Rect {
                x: 0.0,
                y: 0.0,
                width: 100.0,
                height: 80.0,
            },
            "ok",
        );
        let mut image = blank(PixelFormat::Rgba8);
        draw(&mut image, s.objects(), 1.0);
        let middle = (25..55).any(|y| (35..65).any(|x| at(&image, x, y)[3] != 0));
        assert!(middle);
    }

    #[test]
    fn shifting_text_into_the_picture_follows_the_window() {
        assert_eq!(text::shift_into(92.0, 30.0, 100.0), -22.0);
        assert_eq!(text::shift_into(10.0, 200.0, 100.0), -10.0);
        assert_eq!(text::shift_into(-5.0, 30.0, 100.0), 5.0);
        assert_eq!(text::shift_into(120.0, 30.0, 100.0), 0.0);
    }

    #[test]
    fn what_the_person_wrote_is_quoted_in_the_description() {
        let s = written(Shape::Text { x: 5.0, y: 6.0 }, "여기 이상함");
        assert_eq!(
            describe(s.objects(), 1.0, (100, 80)).unwrap(),
            "the person drew on it, newest first: a #ef4444 text \"여기 이상함\" starting \
             at (5, 6) (picture pixels)"
        );
    }

    #[test]
    fn only_the_persons_drawings_are_described_in_picture_pixels() {
        let circle = Shape::Stroke {
            points: vec![(0.0, 412.0), (216.0, 595.0)],
        };
        assert_eq!(
            describe(
                scene(Author::Human, circle.clone()).objects(),
                1142.0 / 868.0,
                (1142, 841)
            )
            .unwrap(),
            "the person drew on it, newest first: a #ef4444 stroke covering (0, 542) to \
             (284, 783) (picture pixels)"
        );
        assert_eq!(
            describe(scene(Author::Assistant, circle).objects(), 1.0, (1142, 841)),
            None
        );
    }
}
