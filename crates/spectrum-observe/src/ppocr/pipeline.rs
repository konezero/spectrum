//! PP-OCRv5 pre- and post-processing, without ONNX Runtime: everything here is plain
//! arithmetic on pixels and model outputs, so it is unit-tested without the models.
//!
//! Ported from the measurement harness (`scripts/ocr-secret-bench/src/pp.rs`) whose
//! output gave the recall in docs/measurements/ocr-secret-masking-2026-12-10.md. Keep
//! the numbers in step with it: DB threshold 0.3, box score 0.6, unclip ratio 1.5,
//! axis-aligned boxes, recognizer height 48, batches of 6, CTC greedy decoding, word
//! boxes from CTC time steps widened by one step on each side. The one addition is
//! [`MAX_DETECTOR_SIDE`]: larger frames are scaled down for detection only.

use crate::ocr::{Line, Word};

/// A text box in image pixels: x0, y0, x1, y1 (x1, y1 exclusive).
pub(crate) type TextBox = (u32, u32, u32, u32);

/// The longest side the detector is given. The harness never scaled (its frames were at
/// most 2560 px wide, and the 2026-12-07 prototype read up to 4096 px unscaled); a larger
/// frame is sampled down to this for detection, and its boxes are mapped back.
pub(crate) const MAX_DETECTOR_SIDE: u32 = 4096;
/// The detector's probability threshold for a text pixel.
const TEXT_THRESHOLD: f32 = 0.3;
/// The mean probability a component needs to count as text.
const BOX_THRESHOLD: f64 = 0.6;
/// How far a component is grown (DB "unclip"), as area * ratio / perimeter.
const UNCLIP_RATIO: f64 = 1.5;
/// The recognizer's input height.
pub(crate) const REC_HEIGHT: usize = 48;
/// The narrowest recognizer input.
const REC_MIN_WIDTH: usize = 320;
/// Lines per recognizer run.
pub(crate) const REC_BATCH: usize = 6;

/// The detector's input: a normalized 1x3xHxW tensor padded to a multiple of 32.
#[derive(Debug)]
pub(crate) struct DetectorInput {
    pub data: Vec<f32>,
    /// Padded tensor size.
    pub width: usize,
    pub height: usize,
    /// Size of the (possibly scaled) image inside the padding.
    content: (usize, usize),
    /// Source pixels per detector pixel (1.0 when not scaled).
    scale: f64,
}

/// The detector input for a BGRA image. PaddleOCR normalizes the BGR channels with the
/// ImageNet mean and deviation, in that channel order.
pub(crate) fn detector_input(width: u32, height: u32, bgra: &[u8]) -> DetectorInput {
    const MEAN: [f32; 3] = [0.485, 0.456, 0.406];
    const STD: [f32; 3] = [0.229, 0.224, 0.225];
    let (w, h) = (width as usize, height as usize);
    let longest = width.max(height);
    let scale = if longest > MAX_DETECTOR_SIDE {
        f64::from(longest) / f64::from(MAX_DETECTOR_SIDE)
    } else {
        1.0
    };
    let (cw, ch) = if scale > 1.0 {
        (
            ((w as f64 / scale).round() as usize).max(1),
            ((h as f64 / scale).round() as usize).max(1),
        )
    } else {
        (w, h)
    };
    let (pw, ph) = (cw.div_ceil(32) * 32, ch.div_ceil(32) * 32);
    let mut data = vec![0f32; 3 * pw * ph];
    for y in 0..ch {
        for x in 0..cw {
            let mut value = [0f32; 3];
            if scale > 1.0 {
                let sx = ((x as f64 + 0.5) * scale - 0.5).clamp(0.0, (w - 1) as f64);
                let sy = ((y as f64 + 0.5) * scale - 0.5).clamp(0.0, (h - 1) as f64);
                for (c, v) in value.iter_mut().enumerate() {
                    *v = bilinear(bgra, w, h, sx, sy, c) as f32;
                }
            } else {
                let i = (y * w + x) * 4;
                for (c, v) in value.iter_mut().enumerate() {
                    *v = f32::from(bgra[i + c]);
                }
            }
            for c in 0..3 {
                data[c * pw * ph + y * pw + x] = (value[c] / 255.0 - MEAN[c]) / STD[c];
            }
        }
    }
    DetectorInput {
        data,
        width: pw,
        height: ph,
        content: (cw, ch),
        scale,
    }
}

/// One channel of a BGRA image at a fractional place, clamped to the image.
fn bilinear(bgra: &[u8], w: usize, h: usize, x: f64, y: f64, c: usize) -> f64 {
    let (fx, fy) = (x.floor(), y.floor());
    let (ax, ay) = (x - fx, y - fy);
    let at = |dx: f64, dy: f64| {
        let xx = ((fx + dx) as usize).min(w - 1);
        let yy = ((fy + dy) as usize).min(h - 1);
        f64::from(bgra[(yy * w + xx) * 4 + c])
    };
    at(0.0, 0.0) * (1.0 - ax) * (1.0 - ay)
        + at(1.0, 0.0) * ax * (1.0 - ay)
        + at(0.0, 1.0) * (1.0 - ax) * ay
        + at(1.0, 1.0) * ax * ay
}

/// DB post-processing: connected components (4-neighbour) of pixels above the text
/// threshold, kept when their mean probability reaches the box threshold, grown by the
/// unclip distance, as axis-aligned boxes in the source image's pixels.
pub(crate) fn text_boxes(
    input: &DetectorInput,
    prob: &[f32],
    width: u32,
    height: u32,
) -> Result<Vec<TextBox>, String> {
    let (pw, ph) = (input.width, input.height);
    if prob.len() < pw * ph {
        return Err(format!(
            "the detector returned {} values for a {pw}x{ph} input",
            prob.len()
        ));
    }
    let (cw, ch) = input.content;
    let mut seen = vec![false; pw * ph];
    let mut boxes = Vec::new();
    let mut stack = Vec::new();
    for start in 0..pw * ph {
        if seen[start] || prob[start] <= TEXT_THRESHOLD {
            continue;
        }
        seen[start] = true;
        stack.push(start);
        let (mut x0, mut y0, mut x1, mut y1) = (usize::MAX, usize::MAX, 0, 0);
        let (mut sum, mut n) = (0f64, 0usize);
        while let Some(p) = stack.pop() {
            let (x, y) = (p % pw, p / pw);
            x0 = x0.min(x);
            y0 = y0.min(y);
            x1 = x1.max(x);
            y1 = y1.max(y);
            sum += f64::from(prob[p]);
            n += 1;
            let mut push = |q: usize| {
                if !seen[q] && prob[q] > TEXT_THRESHOLD {
                    seen[q] = true;
                    stack.push(q);
                }
            };
            if x > 0 {
                push(p - 1);
            }
            if x + 1 < pw {
                push(p + 1);
            }
            if y > 0 {
                push(p - pw);
            }
            if y + 1 < ph {
                push(p + pw);
            }
        }
        let (bw, bh) = ((x1 - x0 + 1) as f64, (y1 - y0 + 1) as f64);
        if bw.min(bh) < 3.0 || sum / (n as f64) < BOX_THRESHOLD {
            continue;
        }
        let d = bw * bh * UNCLIP_RATIO / (2.0 * (bw + bh));
        let gx0 = (x0 as f64 - d).floor().max(0.0);
        let gy0 = (y0 as f64 - d).floor().max(0.0);
        let gx1 = (x1 as f64 + 1.0 + d).ceil().min(cw as f64);
        let gy1 = (y1 as f64 + 1.0 + d).ceil().min(ch as f64);
        // Back to source pixels (the identity when the detector saw the image unscaled).
        let s = input.scale;
        let (gx0, gy0) = ((gx0 * s).floor() as u32, (gy0 * s).floor() as u32);
        let gx1 = ((gx1 * s).ceil() as u32).min(width);
        let gy1 = ((gy1 * s).ceil() as u32).min(height);
        if gx1 > gx0 + 1 && gy1 > gy0 + 1 {
            boxes.push((gx0, gy0, gx1, gy1));
        }
    }
    Ok(boxes)
}

fn aspect(b: &TextBox) -> f64 {
    f64::from(b.2 - b.0) / f64::from(b.3 - b.1)
}

/// Box indexes in recognition order (narrowest aspect first), so a batch pads little.
pub(crate) fn recognition_order(boxes: &[TextBox]) -> Vec<usize> {
    let mut order: Vec<usize> = (0..boxes.len()).collect();
    order.sort_by(|&a, &b| aspect(&boxes[a]).total_cmp(&aspect(&boxes[b])));
    order
}

/// The recognizer input for one batch of boxes: Nx3x48xW, each crop scaled to height 48
/// (bilinear), normalized to [-1, 1] and padded with zeros to the widest. Returns the
/// tensor data and its padded width.
pub(crate) fn recognizer_input(
    width: u32,
    bgra: &[u8],
    boxes: &[TextBox],
    batch: &[usize],
) -> (Vec<f32>, usize) {
    const H: usize = REC_HEIGHT;
    let widths: Vec<usize> = batch
        .iter()
        .map(|&i| ((H as f64) * aspect(&boxes[i])).ceil().max(1.0) as usize)
        .collect();
    let pad_w = widths.iter().copied().max().unwrap_or(0).max(REC_MIN_WIDTH);
    let mut data = vec![0f32; batch.len() * 3 * H * pad_w];
    for (k, &i) in batch.iter().enumerate() {
        let (x0, y0, x1, y1) = boxes[i];
        let (cw, chh) = ((x1 - x0) as f64, (y1 - y0) as f64);
        let rw = widths[k];
        for ty in 0..H {
            for tx in 0..rw {
                let sx = ((tx as f64 + 0.5) * cw / rw as f64 - 0.5).clamp(0.0, cw - 1.0);
                let sy = ((ty as f64 + 0.5) * chh / H as f64 - 0.5).clamp(0.0, chh - 1.0);
                let (fx, fy) = (sx.floor(), sy.floor());
                let (ax, ay) = (sx - fx, sy - fy);
                let px = |dx: f64, dy: f64, c: usize| -> f64 {
                    let xx = (f64::from(x0) + (fx + dx).min(cw - 1.0)) as u32;
                    let yy = (f64::from(y0) + (fy + dy).min(chh - 1.0)) as u32;
                    f64::from(bgra[((yy * width + xx) * 4) as usize + c])
                };
                for c in 0..3 {
                    let v = px(0.0, 0.0, c) * (1.0 - ax) * (1.0 - ay)
                        + px(1.0, 0.0, c) * ax * (1.0 - ay)
                        + px(0.0, 1.0, c) * (1.0 - ax) * ay
                        + px(1.0, 1.0, c) * ax * ay;
                    data[((k * 3 + c) * H + ty) * pad_w + tx] = (v / 255.0 - 0.5) as f32 / 0.5;
                }
            }
        }
    }
    (data, pad_w)
}

/// The recognizer's character table: index 0 is the CTC blank, then the model's
/// dictionary (one entry per line of its `character` metadata), then a space.
pub(crate) fn dictionary(metadata: &str) -> Vec<String> {
    let mut chars = vec![String::new()];
    chars.extend(metadata.lines().map(str::to_owned));
    chars.push(" ".into());
    chars
}

/// CTC greedy decoding of one recognized line: `probs` holds `steps` rows of
/// `chars.len()` scores. Words are split at the dictionary's space; each word's box spans
/// the time steps of its characters, widened by one step on each side (a CTC peak can sit
/// inside its glyph) and kept within the text box. `None` when nothing was read.
pub(crate) fn decode_line(
    probs: &[f32],
    steps: usize,
    chars: &[String],
    text_box: TextBox,
    pad_w: usize,
) -> Option<Line> {
    let classes = chars.len();
    let (x0, y0, x1, y1) = text_box;
    let scale = f64::from(y1 - y0) / REC_HEIGHT as f64;
    let step_px = pad_w as f64 / steps as f64;
    // (character, first step, last step)
    let mut decoded: Vec<(usize, usize, usize)> = Vec::new();
    let mut prev = 0usize;
    for t in 0..steps {
        let row = &probs[t * classes..][..classes];
        let best = row
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.total_cmp(b.1))
            .map_or(0, |(i, _)| i);
        if best != 0 {
            if best == prev {
                if let Some(last) = decoded.last_mut() {
                    last.2 = t;
                }
            } else {
                decoded.push((best, t, t));
            }
        }
        prev = best;
    }
    let mut words = Vec::new();
    let mut current = String::new();
    let mut span: Option<(usize, usize)> = None;
    let mut flush = |current: &mut String, span: &mut Option<(usize, usize)>| {
        if let Some((a, b)) = span.take() {
            let wx0 = (f64::from(x0) + (a as f64 - 1.0) * step_px * scale).max(f64::from(x0));
            let wx1 = (f64::from(x0) + ((b + 2) as f64 * step_px * scale)).min(f64::from(x1));
            words.push(Word {
                text: std::mem::take(current),
                bounds: (wx0, f64::from(y0), (wx1 - wx0).max(1.0), f64::from(y1 - y0)),
            });
        }
    };
    for &(c, a, b) in &decoded {
        let ch = &chars[c];
        if ch.trim().is_empty() {
            flush(&mut current, &mut span);
        } else {
            current.push_str(ch);
            span = Some(span.map_or((a, b), |(s, _)| (s, b)));
        }
    }
    flush(&mut current, &mut span);
    (!words.is_empty()).then(|| Line {
        words,
        also: Vec::new(),
    })
}

/// Lines in reading order: by vertical centre, then left edge.
pub(crate) fn sort_lines(lines: &mut [Line]) {
    lines.sort_by(|a, b| {
        let (ax, ay, _, ah) = a.bounds();
        let (bx, by, _, bh) = b.bounds();
        (ay + ah / 2.0)
            .total_cmp(&(by + bh / 2.0))
            .then(ax.total_cmp(&bx))
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn white(width: u32, height: u32) -> Vec<u8> {
        vec![255; (width * height * 4) as usize]
    }

    #[test]
    fn detector_input_is_padded_normalized_bgr_planes() {
        let mut bgra = white(33, 2);
        // Pixel (1, 0): B=0, G=128, R=255.
        bgra[4..8].copy_from_slice(&[0, 128, 255, 255]);
        let input = detector_input(33, 2, &bgra);
        assert_eq!((input.width, input.height), (64, 32));
        assert_eq!(input.data.len(), 3 * 64 * 32);
        let plane = 64 * 32;
        let at = |c: usize, x: usize, y: usize| input.data[c * plane + y * 64 + x];
        assert!((at(0, 1, 0) - (0.0 - 0.485) / 0.229).abs() < 1e-6);
        assert!((at(1, 1, 0) - (128.0 / 255.0 - 0.456) / 0.224).abs() < 1e-6);
        assert!((at(2, 1, 0) - (1.0 - 0.406) / 0.225).abs() < 1e-6);
        // Padding stays zero.
        assert_eq!(at(0, 40, 0), 0.0);
        assert_eq!(at(2, 0, 10), 0.0);
    }

    #[test]
    fn a_frame_larger_than_the_detector_limit_is_scaled_and_boxes_map_back() {
        let (w, h) = (MAX_DETECTOR_SIDE * 2, 64);
        let input = detector_input(w, h, &white(w, h));
        assert_eq!(input.content, (MAX_DETECTOR_SIDE as usize, 32));
        assert_eq!(input.width, MAX_DETECTOR_SIDE as usize);
        // A 20x8 block of text pixels at (100, 10) in detector space.
        let mut prob = vec![0f32; input.width * input.height];
        for y in 10..18 {
            for x in 100..120 {
                prob[y * input.width + x] = 0.9;
            }
        }
        let boxes = text_boxes(&input, &prob, w, h).unwrap();
        assert_eq!(boxes.len(), 1);
        let (x0, y0, x1, y1) = boxes[0];
        // Unclipped by 20*8*1.5/56 = 4.29 detector px (95, 5, 125, 23), then doubled.
        assert_eq!((x0, y0, x1, y1), (190, 10, 250, 46));
    }

    #[test]
    fn db_boxes_keep_confident_components_and_grow_them() {
        let input = detector_input(64, 32, &white(64, 32));
        let mut prob = vec![0f32; 64 * 32];
        // A confident 10x4 component.
        for y in 10..14 {
            for x in 5..15 {
                prob[y * 64 + x] = 0.9;
            }
        }
        // Above the text threshold but below the box score.
        for y in 10..14 {
            for x in 30..40 {
                prob[y * 64 + x] = 0.5;
            }
        }
        // Too thin.
        for x in 45..60 {
            prob[20 * 64 + x] = 0.9;
        }
        let boxes = text_boxes(&input, &prob, 64, 32).unwrap();
        // d = 10*4*1.5/28 = 2.14: floor(5-2.14)=2, floor(10-2.14)=7, ceil(15+2.14)=18, ceil(14+2.14)=17.
        assert_eq!(boxes, vec![(2, 7, 18, 17)]);
    }

    #[test]
    fn a_short_detector_output_is_an_error() {
        let input = detector_input(32, 32, &white(32, 32));
        assert!(text_boxes(&input, &[0.0; 10], 32, 32).is_err());
    }

    #[test]
    fn recognition_batches_narrow_lines_first_and_pad_to_the_widest() {
        let boxes = vec![(0, 0, 200, 10), (0, 0, 20, 10), (0, 0, 60, 10)];
        assert_eq!(recognition_order(&boxes), vec![1, 2, 0]);
        let bgra = white(200, 10);
        let (data, pad_w) = recognizer_input(200, &bgra, &boxes, &[1, 0]);
        // 200/10 * 48 = 960 is the widest; 20/10 * 48 = 96 for the first.
        assert_eq!(pad_w, 960);
        assert_eq!(data.len(), 2 * 3 * REC_HEIGHT * 960);
        let at = |k: usize, c: usize, y: usize, x: usize| {
            data[((k * 3 + c) * REC_HEIGHT + y) * pad_w + x]
        };
        assert_eq!(at(0, 0, 0, 0), 1.0, "white is +1");
        assert_eq!(at(0, 0, 0, 96), 0.0, "padding past the crop");
        assert_eq!(at(1, 2, 47, 959), 1.0);
        // A narrow batch still gets the minimum width.
        let (_, narrow) = recognizer_input(200, &bgra, &boxes, &[1]);
        assert_eq!(narrow, 320);
    }

    #[test]
    fn ctc_decoding_collapses_repeats_drops_blanks_and_splits_words() {
        // Dictionary: blank, a, b, then the trailing space.
        let chars = dictionary("a\nb");
        assert_eq!(chars, ["", "a", "b", " "]);
        // Steps: a a blank a b space b blank
        let best = [1, 1, 0, 1, 2, 3, 2, 0];
        let mut probs = vec![0f32; best.len() * chars.len()];
        for (t, &c) in best.iter().enumerate() {
            probs[t * chars.len() + c] = 1.0;
        }
        // An 8-step output over a 320-px input: 40 px a step; the box is 48 px high, so
        // scale 1.
        let line = decode_line(&probs, best.len(), &chars, (10, 5, 400, 53), 320).unwrap();
        assert_eq!(line.text(), "aab b");
        let (first, second) = (&line.words[0], &line.words[1]);
        // First word: steps 0..=4, widened: x from max(10, 10-40) to 10+(4+2)*40.
        assert_eq!(first.bounds, (10.0, 5.0, 240.0, 48.0));
        // Second word: step 6 only: 10+5*40 to 10+8*40.
        assert_eq!(second.bounds, (210.0, 5.0, 120.0, 48.0));
        assert!(line.also.is_empty());
    }

    #[test]
    fn an_all_blank_line_is_not_a_line() {
        let chars = dictionary("a");
        let probs = vec![1.0, 0.0, 0.0, 1.0, 0.0, 0.0];
        assert_eq!(decode_line(&probs, 2, &chars, (0, 0, 10, 10), 320), None);
    }

    #[test]
    fn lines_sort_by_centre_then_left() {
        let line = |x: f64, y: f64| Line {
            words: vec![Word {
                text: "w".into(),
                bounds: (x, y, 10.0, 10.0),
            }],
            also: Vec::new(),
        };
        let mut lines = vec![line(50.0, 20.0), line(0.0, 21.0), line(10.0, 0.0)];
        sort_lines(&mut lines);
        let order: Vec<(f64, f64)> = lines.iter().map(|l| (l.bounds().0, l.bounds().1)).collect();
        assert_eq!(order, [(10.0, 0.0), (50.0, 20.0), (0.0, 21.0)]);
    }
}
