//! Text read from pixels, locally. Two engines:
//! - PaddleOCR PP-OCRv5 on ONNX Runtime ([`crate::ppocr`]), when it is installed. It
//!   reads one reading per frame.
//! - Otherwise, and on Windows whenever that engine is unavailable for a frame (failed to
//!   load, failed, timed out), the OCR engine that ships with Windows
//!   (`Windows.Media.Ocr`).
//!
//! Text is read for the text tools and to find secrets to paint over in images. Windows
//! OCR misses small and isolated text, so a frame is read as it is and at twice its size,
//! with the user's languages and with English. Painting uses every reading; what is given
//! as text has one line for each place (`merge`).
//!
//! Neither engine reports a confidence, so none is given. Without the PP-OCRv5 engine,
//! other platforms have no OCR: reads fail and callers report that. See
//! docs/contracts.md for which outputs use OCR.

use spectrum_contracts::{Image, PixelFormat};

use crate::mask;

/// Process-wide bound for OS OCR calls that can outlive their caller's timeout.
#[cfg(any(windows, test))]
struct WorkerGate(std::sync::atomic::AtomicBool);

#[cfg(any(windows, test))]
impl WorkerGate {
    const fn new() -> Self {
        Self(std::sync::atomic::AtomicBool::new(false))
    }

    fn acquire(&self) -> Option<WorkerPermit<'_>> {
        self.0
            .compare_exchange(
                false,
                true,
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
            )
            .ok()
            .map(|_| WorkerPermit(self))
    }
}

#[cfg(any(windows, test))]
struct WorkerPermit<'a>(&'a WorkerGate);

#[cfg(any(windows, test))]
impl Drop for WorkerPermit<'_> {
    fn drop(&mut self) {
        self.0.0.store(false, std::sync::atomic::Ordering::Release);
    }
}

/// A word and its box in the image's pixels: x, y, width, height.
#[derive(Debug, Clone, PartialEq)]
pub struct Word {
    pub text: String,
    pub bounds: (f64, f64, f64, f64),
}

/// One line of text, in reading order.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Line {
    pub words: Vec<Word>,
    /// Other readings of this place. `merge` may retain only recognized PEM
    /// markers from a discarded secret reading, without its surrounding content.
    pub also: Vec<String>,
}

impl Line {
    pub fn text(&self) -> String {
        self.words
            .iter()
            .map(|w| w.text.as_str())
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// The box around all its words.
    pub fn bounds(&self) -> (f64, f64, f64, f64) {
        let mut b = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
        for w in &self.words {
            let (x, y, ww, wh) = w.bounds;
            b = (b.0.min(x), b.1.min(y), b.2.max(x + ww), b.3.max(y + wh));
        }
        (b.0, b.1, b.2 - b.0, b.3 - b.1)
    }
}

/// The most pixels a frame may have at twice its size to be read that way as well.
const MOST_ENLARGED: u64 = 20_000_000;
pub(crate) const OCR_WORKER_LIMIT_ERROR: &str =
    "OCR worker limit reached: another native OCR worker is still active";

/// Reads the text in `image`, or says why it could not: every reading of it, the one
/// to prefer first, so a place can appear several times. Words OCR split inside a
/// secret are joined again (see `join_split_secrets`).
pub fn read(image: &Image) -> Result<Vec<Line>, String> {
    read_cancellable(image, || false)
}

/// Like [`read`], checking cancellation before and after each backend recognition pass.
/// An OS recognition already in flight cannot be interrupted.
pub fn read_cancellable(
    image: &Image,
    is_cancelled: impl FnMut() -> bool,
) -> Result<Vec<Line>, String> {
    read_reporting(image, is_cancelled).map(|(lines, _)| lines)
}

/// Which engine read a frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Engine {
    /// PP-OCRv5, with its description (runtime version and execution provider).
    PpOcr(String),
    /// The platform's own OCR (Windows OCR).
    Platform,
}

impl std::fmt::Display for Engine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::PpOcr(description) => f.write_str(description),
            Self::Platform => f.write_str("Windows OCR"),
        }
    }
}

/// Like [`read_cancellable`], also saying which engine read the frame.
pub fn read_reporting(
    image: &Image,
    mut is_cancelled: impl FnMut() -> bool,
) -> Result<(Vec<Line>, Engine), String> {
    let mut engine = |w: u32, h: u32, px: &[u8], cancel: &mut dyn FnMut() -> bool| {
        crate::ppocr::read(w, h, px, cancel)
            .map(|lines| (lines, crate::ppocr::description().unwrap_or_default()))
    };
    read_dispatch(
        image,
        crate::ppocr::configured().then_some(&mut engine as &mut EngineRead),
        cfg!(windows),
        platform::read,
        &mut is_cancelled,
    )
}

/// The PP-OCRv5 engine's read: lines and the engine's description.
type EngineRead<'a> = dyn FnMut(
        u32,
        u32,
        &[u8],
        &mut dyn FnMut() -> bool,
    ) -> Result<(Vec<Line>, String), crate::ppocr::ReadError>
    + 'a;

/// Reads with the installed engine when there is one. When it is unavailable for this
/// frame, `platform_fallback` reads it with the platform's OCR instead (Windows);
/// otherwise the read fails, so no frame is treated as checked without OCR.
fn read_dispatch(
    image: &Image,
    engine: Option<&mut EngineRead>,
    platform_fallback: bool,
    read_backend: impl FnMut(u32, u32, &[u8]) -> Result<Vec<Vec<Line>>, String>,
    is_cancelled: &mut impl FnMut() -> bool,
) -> Result<(Vec<Line>, Engine), String> {
    use crate::ppocr::ReadError;
    if let Some(engine) = engine {
        if is_cancelled() {
            return Err("cancelled: OCR request was cancelled".into());
        }
        let (width, height) = checked_bgra(image)?;
        match engine(width, height, &image.pixels, is_cancelled) {
            Ok((lines, description)) => {
                let lines = lines.into_iter().map(join_split_secrets).collect();
                return Ok((lines, Engine::PpOcr(description)));
            }
            Err(ReadError::Busy) => return Err(OCR_WORKER_LIMIT_ERROR.into()),
            Err(ReadError::Cancelled) => return Err("cancelled: OCR request was cancelled".into()),
            Err(ReadError::Unavailable(e)) if !platform_fallback => {
                return Err(format!("the OCR engine is unavailable: {e}"));
            }
            // Windows OCR reads this frame instead; the engine's load failure was logged.
            Err(ReadError::Unavailable(_)) => {}
        }
    }
    read_with_backend_cancellable(image, read_backend, is_cancelled)
        .map(|lines| (lines, Engine::Platform))
}

#[cfg(test)]
fn read_with_backend(
    image: &Image,
    read_backend: impl FnMut(u32, u32, &[u8]) -> Result<Vec<Vec<Line>>, String>,
) -> Result<Vec<Line>, String> {
    read_with_backend_cancellable(image, read_backend, &mut || false)
}

fn read_with_backend_cancellable(
    image: &Image,
    mut read_backend: impl FnMut(u32, u32, &[u8]) -> Result<Vec<Vec<Line>>, String>,
    is_cancelled: &mut impl FnMut() -> bool,
) -> Result<Vec<Line>, String> {
    if is_cancelled() {
        return Err("cancelled: OCR request was cancelled".into());
    }
    let (width, height) = checked_bgra(image)?;
    // Each reading is one engine's lines; the engines come in the order preferred.
    let plain = read_backend(width, height, &image.pixels)?;
    if is_cancelled() {
        return Err("cancelled: OCR request was cancelled".into());
    }
    let large = if u64::from(width) * u64::from(height) * 4 <= MOST_ENLARGED {
        let pixels = enlarge(width, height, &image.pixels);
        if is_cancelled() {
            return Err("cancelled: OCR request was cancelled".into());
        }
        read_backend(width * 2, height * 2, &pixels)?
    } else {
        Vec::new()
    };
    if is_cancelled() {
        return Err("cancelled: OCR request was cancelled".into());
    }
    let mut large = large.into_iter().map(|lines| {
        lines
            .into_iter()
            .map(|line| scaled(line, 0.5))
            .collect::<Vec<_>>()
    });
    let mut plain = plain.into_iter();
    let mut lines = Vec::new();
    // For each engine in turn: the enlarged reading, then the plain one.
    loop {
        let (a, b) = (large.next(), plain.next());
        if a.is_none() && b.is_none() {
            break;
        }
        lines.extend(a.into_iter().chain(b).flatten());
    }
    Ok(lines.into_iter().map(join_split_secrets).collect())
}

/// The image's size, when it is BGRA with exactly that many pixels.
fn checked_bgra(image: &Image) -> Result<(u32, u32), String> {
    if image.format != PixelFormat::Bgra8 {
        return Err("OCR needs BGRA pixels".into());
    }
    let (width, height) = (image.width(), image.height());
    let expected = usize::try_from(width)
        .ok()
        .and_then(|width| {
            usize::try_from(height)
                .ok()
                .and_then(|height| width.checked_mul(height))
        })
        .and_then(|pixels| pixels.checked_mul(PixelFormat::Bgra8.bytes_per_pixel()))
        .ok_or_else(|| "OCR image dimensions exceed the addressable BGRA buffer size".to_owned())?;
    if image.pixels.len() != expected {
        return Err(format!(
            "OCR image has {} BGRA bytes for {width}x{height} pixels; expected {expected}",
            image.pixels.len()
        ));
    }
    Ok((width, height))
}

/// `line` with its boxes multiplied by `by`.
fn scaled(mut line: Line, by: f64) -> Line {
    for word in &mut line.words {
        let (x, y, w, h) = word.bounds;
        word.bounds = (x * by, y * by, w * by, h * by);
    }
    line
}

/// A BGRA image at twice its width and height, by cubic (Catmull-Rom) interpolation.
fn enlarge(width: u32, height: u32, pixels: &[u8]) -> Vec<u8> {
    // The weights, in 128ths, of the four source pixels around a new one that lies a
    // quarter of a pixel before (even places) or after (odd places) a source pixel.
    const WEIGHTS: [[i32; 4]; 2] = [[-3, 29, 111, -9], [-9, 111, 29, -3]];
    let (w, h) = (width as usize, height as usize);
    // The first of the four source pixels for new place `i`, clamped by the caller.
    let first = |i: usize| (i as isize + 1) / 2 - 2;
    let clamp = |i: isize, n: usize| i.clamp(0, n as isize - 1) as usize;
    // Across, keeping the weighted sums.
    let mut wide = vec![0i32; w * 2 * h * 4];
    for y in 0..h {
        for x in 0..w * 2 {
            let (from, weights) = (first(x), &WEIGHTS[x % 2]);
            for (k, weight) in weights.iter().enumerate() {
                let source = (y * w + clamp(from + k as isize, w)) * 4;
                for c in 0..4 {
                    wide[(y * w * 2 + x) * 4 + c] += weight * i32::from(pixels[source + c]);
                }
            }
        }
    }
    // Then down.
    let mut out = vec![0u8; w * 2 * h * 2 * 4];
    let row = w * 2 * 4;
    for y in 0..h * 2 {
        let (from, weights) = (first(y), &WEIGHTS[y % 2]);
        let rows: [usize; 4] = std::array::from_fn(|k| clamp(from + k as isize, h) * row);
        for i in 0..row {
            let sum: i32 = (0..4).map(|k| weights[k] * wide[rows[k] + i]).sum();
            out[y * row + i] = ((sum + (1 << 13)) >> 14).clamp(0, 255) as u8;
        }
    }
    out
}

/// Whether two boxes cover mostly the same place: more than half of the smaller one.
fn same_place(a: (f64, f64, f64, f64), b: (f64, f64, f64, f64)) -> bool {
    let w = (a.0 + a.2).min(b.0 + b.2) - a.0.max(b.0);
    let h = (a.1 + a.3).min(b.1 + b.3) - a.1.max(b.1);
    w > 0.0 && h > 0.0 && w * h > 0.5 * (a.2 * a.3).min(b.2 * b.3)
}

/// One line for each place, from every reading in the order preferred, then in reading
/// order. A place where any reading holds a secret is given by that reading alone, the
/// one with the longest secret: a garbled copy that no rule matches must not stand in
/// for it. Recognized PEM markers in discarded readings are retained marker-only in
/// `also`, so multiline masking keeps its block context without retaining that reading.
/// Elsewhere differing readings are kept in `also`.
pub fn merge(readings: Vec<Line>) -> Vec<Line> {
    merge_with_sources(readings)
        .into_iter()
        .map(|(line, _)| line)
        .collect()
}

/// A merged place and every raw reading of it, the place's own first.
type MergedLine = (Line, Vec<Line>);

/// Like [`merge`], retaining every raw reading of each place with its word boxes.
fn merge_with_sources(readings: Vec<Line>) -> Vec<MergedLine> {
    let mut ranked: Vec<(usize, Line)> = readings
        .into_iter()
        .filter(|l| !l.words.is_empty())
        .map(|l| (longest_mask(&l.text()), l))
        .collect();
    // Stable: among equals the preferred reading stays first.
    ranked.sort_by_key(|(secret, _)| std::cmp::Reverse(*secret));
    let mut places: Vec<(bool, Line, Vec<Line>)> = Vec::new();
    for (secret, line) in ranked {
        let bounds = line.bounds();
        match places
            .iter_mut()
            .find(|(_, p, _)| same_place(p.bounds(), bounds))
        {
            None => {
                let source = line.clone();
                places.push((secret > 0, line, vec![source]));
            }
            Some((true, place, sources)) => {
                sources.push(line.clone());
                let place_text = place.text();
                let mut source_readings = Vec::with_capacity(line.also.len() + 1);
                source_readings.push(line.text());
                source_readings.extend(line.also);
                for reading in source_readings {
                    if let Some(markers) = mask::private_key_markers_only(&reading)
                        && markers != place_text
                        && !place.also.contains(&markers)
                    {
                        place.also.push(markers);
                    }
                }
            }
            Some((false, place, sources)) => {
                sources.push(line.clone());
                let text = line.text();
                if text != place.text() && !place.also.contains(&text) {
                    place.also.push(text);
                }
            }
        }
    }
    let mut lines: Vec<MergedLine> = places
        .into_iter()
        .map(|(_, line, sources)| (line, sources))
        .collect();
    lines.sort_by(|a, b| {
        let (a, b) = (a.0.bounds(), b.0.bounds());
        a.1.total_cmp(&b.1).then(a.0.total_cmp(&b.0))
    });
    lines
}

/// The longest span masking finds in `text`, in characters.
fn longest_mask(text: &str) -> usize {
    longest_mask_by(text, true)
}

/// Like [`longest_mask`], counting the generic high-entropy rule only if `generic`.
fn longest_mask_by(text: &str, generic: bool) -> usize {
    mask::mask(text)
        .1
        .iter()
        .filter(|m| generic || m.rule != "high entropy")
        .map(|m| m.original.chars().count())
        .max()
        .unwrap_or(0)
}

/// OCR can split a key at a space it imagines ("sk-abcdefghij klmnopqrstuvwx"), and
/// then no rule matches either half. Adjacent words (up to four) are joined when the
/// joined text holds a longer secret than any of them alone; the joined word's box
/// covers theirs.
///
/// Words that are all ordinary on their own (plain words such as `Spectrum` or `QA`,
/// numbers, dates such as `2026-12-10`, lone punctuation) are joined only for a secret
/// found by a specific rule, not by the generic high-entropy rule: glued together, a
/// title such as `Spectrum QA 2026-12-10` reads as the random-looking
/// `SpectrumQA2026-12-10`. One piece that is not ordinary is enough to join as before,
/// because OCR often reads the tail of a random value as a word (`…=23sBpQe6 dssxau`).
/// A join with any ordinary word is judged with the word after it, so a label rule
/// cannot take a plain word in a phrase for a value (`토큰 refresh 버그`).
pub fn join_split_secrets(line: Line) -> Line {
    const MAX_PARTS: usize = 4;
    let mut words = Vec::new();
    let mut i = 0;
    while i < line.words.len() {
        let mut best = i;
        let alone = longest_mask(&line.words[i].text);
        let mut longest = alone;
        for j in i + 1..line.words.len().min(i + MAX_PARTS) {
            let joined: String = line.words[i..=j].iter().map(|w| w.text.as_str()).collect();
            let parts = line.words[i..=j]
                .iter()
                .map(|w| longest_mask(&w.text))
                .max()
                .unwrap_or(0);
            let words = &line.words[i..=j];
            let any_ordinary = words.iter().any(|w| mask::is_ordinary_word(&w.text));
            let all_ordinary =
                words.iter().all(|w| mask::is_ordinary_word(&w.text)) && !joined.contains("-----");
            let mut found = longest_mask_by(&joined, !all_ordinary);
            if any_ordinary && let Some(next) = line.words.get(j + 1) {
                // A label rule may read a plain word as a value only at the end of the
                // text (`토큰 refresh 버그`): judge the join with the word after it.
                found = found.min(longest_mask_by(
                    &format!("{joined} {}", next.text),
                    !all_ordinary,
                ));
            }
            if found > parts && found > longest {
                best = j;
                longest = found;
            }
        }
        if best == i {
            words.push(line.words[i].clone());
        } else {
            let group = &line.words[i..=best];
            let merged = Line {
                words: group.to_vec(),
                ..Line::default()
            };
            words.push(Word {
                text: group.iter().map(|w| w.text.as_str()).collect(),
                bounds: merged.bounds(),
            });
        }
        i = best + 1;
    }
    Line {
        words,
        also: line.also,
    }
}

/// Whether the line touches the region (both in the image's pixels).
pub fn touches(line: &Line, region: spectrum_contracts::Rect) -> bool {
    let (x, y, w, h) = line.bounds();
    x < f64::from(region.x) + f64::from(region.width)
        && x + w > f64::from(region.x)
        && y < f64::from(region.y) + f64::from(region.height)
        && y + h > f64::from(region.y)
}

/// The note about the text near the pointer: lines nearest to `pointer` first, with
/// boxes offset by `origin` (the image's place in the window's pixels). At most
/// `max_lines` lines. `None` when there is no text.
pub fn describe_near(
    lines: &[Line],
    origin: (u32, u32),
    pointer: (f64, f64),
    max_lines: usize,
) -> Option<String> {
    let mut placed: Vec<(f64, String)> = lines
        .iter()
        .filter(|l| !l.words.is_empty())
        .map(|l| {
            let (x, y, w, h) = l.bounds();
            let (x, y) = (x + f64::from(origin.0), y + f64::from(origin.1));
            let dx = (pointer.0 - (x + w / 2.0)).abs();
            let dy = (pointer.1 - (y + h / 2.0)).abs();
            let text = format!(
                "\"{}\" at x={x:.0} y={y:.0} width={w:.0} height={h:.0}",
                l.text()
            );
            (dx * dx + dy * dy, text)
        })
        .collect();
    if placed.is_empty() {
        return None;
    }
    placed.sort_by(|a, b| a.0.total_cmp(&b.0));
    let shown: Vec<String> = placed.into_iter().take(max_lines).map(|p| p.1).collect();
    Some(format!(
        "Text read near the pointer (OCR of the frame, nearest first; the engine gives no confidence): {}.",
        shown.join("; ")
    ))
}

/// The boxes to paint over in an image: the words of each line in which masking finds
/// a secret. A word is painted if it is part of a masked span, or a masked span is part
/// of it. If no word can be matched, the whole line is.
///
/// Every reading of a place is checked, not only the one `merge` keeps, so a secret
/// read correctly by any reading is painted (fail closed). A generic high-entropy match
/// of a benign shape (UUID, hex digest, integrity hash, word-like text) is painted only
/// where some reading of the same place found a secret by another rule. Lines that are
/// one numbered lowercase word each (`7. walnut`, a seed grid read cell by cell) are
/// painted when a frame holds six or more of them.
pub fn secret_boxes(lines: &[Line]) -> Vec<(f64, f64, f64, f64)> {
    // `read` concatenates per-scale and per-engine output. Merge it first so block
    // context follows source-space order and duplicate markers count only once.
    let lines = merge_with_sources(lines.to_vec());
    let mut boxes = Vec::new();
    let mut private_key_depth = 0usize;
    let mut seed_cells = Vec::new();
    for (line, sources) in &lines {
        let text = line.text();
        let (begins_key, next_private_key_depth) = mask::private_key_line_state(
            private_key_depth,
            std::iter::once(text.as_str()).chain(line.also.iter().map(String::as_str)),
        );
        if private_key_depth > 0 || begins_key {
            // Alternate readings have no per-word geometry. Mask the whole place,
            // including every raw reading's box and a marker recognized only by an alternate.
            boxes.extend(sources.iter().map(Line::bounds));
        } else {
            let found: Vec<Vec<mask::Mask>> = sources
                .iter()
                .map(|source| mask::mask_for_painting(&source.text()))
                .collect();
            let is_secret = |m: &mask::Mask| m.rule != mask::BENIGN_HIGH_ENTROPY;
            let also_secret = line
                .also
                .iter()
                .any(|reading| !mask::mask(reading).1.is_empty());
            let any_secret = also_secret || found.iter().flatten().any(is_secret);
            let mut place_boxes = Vec::new();
            for (source, masks) in sources.iter().zip(&found) {
                let masks: Vec<&mask::Mask> = masks
                    .iter()
                    .filter(|m| any_secret || is_secret(m))
                    .collect();
                if masks.is_empty() {
                    continue;
                }
                let words: Vec<&Word> = source
                    .words
                    .iter()
                    .filter(|w| {
                        masks.iter().any(|m| {
                            m.original.contains(w.text.as_str())
                                || w.text.contains(m.original.as_str())
                        })
                    })
                    .collect();
                if words.is_empty() {
                    place_boxes.push(source.bounds());
                } else {
                    place_boxes.extend(words.into_iter().map(|w| w.bounds));
                }
            }
            if also_secret {
                // A secret in an alternate cannot be mapped to the primary's words.
                place_boxes.extend(sources.iter().map(Line::bounds));
            }
            for bounds in place_boxes {
                if !boxes.contains(&bounds) {
                    boxes.push(bounds);
                }
            }
            if sources.iter().any(|source| is_seed_cell(&source.text())) {
                seed_cells.push(sources.iter().map(Line::bounds).collect::<Vec<_>>());
            }
        }
        private_key_depth = next_private_key_depth;
    }
    if seed_cells.len() >= SEED_CELLS {
        for bounds in seed_cells.into_iter().flatten() {
            if !boxes.contains(&bounds) {
                boxes.push(bounds);
            }
        }
    }
    boxes
}

/// How many one-word numbered lines a frame must hold to be taken as a seed grid.
const SEED_CELLS: usize = 6;

/// Whether `text` is one numbered lowercase word, a cell of a seed phrase grid.
fn is_seed_cell(text: &str) -> bool {
    static CELL: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"^\s*\d{1,2}\s*[.)]\s*[a-z]{3,8}\s*$").expect("a valid cell pattern")
    });
    CELL.is_match(text)
}

/// Paints boxes black in `image`, a little larger than the boxes so no edge of a glyph
/// is left. Returns how many were painted.
pub fn paint(image: &mut Image, boxes: &[(f64, f64, f64, f64)]) -> usize {
    let (iw, ih) = (i64::from(image.width()), i64::from(image.height()));
    let mut painted = 0;
    for &(x, y, w, h) in boxes {
        let x0 = ((x - 2.0).floor() as i64).clamp(0, iw);
        let y0 = ((y - 2.0).floor() as i64).clamp(0, ih);
        let x1 = ((x + w + 2.0).ceil() as i64).clamp(0, iw);
        let y1 = ((y + h + 2.0).ceil() as i64).clamp(0, ih);
        if x0 >= x1 || y0 >= y1 {
            continue;
        }
        painted += 1;
        for row in y0..y1 {
            for col in x0..x1 {
                let i = ((row * iw + col) * 4) as usize;
                image.pixels[i..i + 4].copy_from_slice(&[0, 0, 0, 255]);
            }
        }
    }
    painted
}

#[cfg(windows)]
mod platform {
    use super::{Line, OCR_WORKER_LIMIT_ERROR, Word, WorkerGate};
    use std::sync::mpsc;
    use std::time::Duration;
    use windows::Globalization::Language;
    use windows::Graphics::Imaging::{BitmapPixelFormat, SoftwareBitmap};
    use windows::Media::Ocr::OcrEngine;
    use windows::Security::Cryptography::CryptographicBuffer;
    use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
    use windows::core::HSTRING;

    struct ComApartment {
        initialized: bool,
    }

    impl ComApartment {
        fn initialize() -> Self {
            // SAFETY: the matching CoUninitialize is handled by Drop on this worker thread.
            Self {
                initialized: unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).is_ok() },
            }
        }
    }

    impl Drop for ComApartment {
        fn drop(&mut self) {
            if self.initialized {
                // SAFETY: balances a successful CoInitializeEx on this same thread.
                unsafe { CoUninitialize() };
            }
        }
    }

    /// How long recognition of one image may take, by all engines.
    const TIMEOUT: Duration = Duration::from_secs(10);
    static OCR_WORKER: WorkerGate = WorkerGate::new();

    /// The engine for the user's languages and, when that is not one for English and
    /// Windows has it, an English one.
    fn engines() -> Result<Vec<OcrEngine>, String> {
        let user = OcrEngine::TryCreateFromUserProfileLanguages()
            .map_err(|e| format!("no OCR engine for the user's languages: {e}"))?;
        let english = user
            .RecognizerLanguage()
            .and_then(|l| l.LanguageTag())
            .is_ok_and(|tag| tag.to_string().starts_with("en"));
        let mut engines = vec![user];
        if !english
            && let Ok(engine) = Language::CreateLanguage(&HSTRING::from("en-US"))
                .and_then(|l| OcrEngine::TryCreateFromLanguage(&l))
        {
            engines.push(engine);
        }
        Ok(engines)
    }

    fn recognize(width: u32, height: u32, pixels: &[u8]) -> Result<Vec<Vec<Line>>, String> {
        let max = OcrEngine::MaxImageDimension().map_err(|e| e.to_string())?;
        if width > max || height > max {
            return Err(format!(
                "the image is larger than OCR accepts ({max} px a side)"
            ));
        }
        let buffer = CryptographicBuffer::CreateFromByteArray(pixels).map_err(|e| e.to_string())?;
        let bitmap = SoftwareBitmap::CreateCopyFromBuffer(
            &buffer,
            BitmapPixelFormat::Bgra8,
            width as i32,
            height as i32,
        )
        .map_err(|e| e.to_string())?;
        engines()?
            .iter()
            .map(|engine| lines_of(engine, &bitmap))
            .collect()
    }

    fn lines_of(engine: &OcrEngine, bitmap: &SoftwareBitmap) -> Result<Vec<Line>, String> {
        let result = engine
            .RecognizeAsync(bitmap)
            .and_then(|op| op.join())
            .map_err(|e| format!("OCR failed: {e}"))?;
        let mut lines = Vec::new();
        for line in result.Lines().map_err(|e| e.to_string())? {
            let mut words = Vec::new();
            for word in line.Words().map_err(|e| e.to_string())? {
                let r = word.BoundingRect().map_err(|e| e.to_string())?;
                words.push(Word {
                    text: word.Text().map_err(|e| e.to_string())?.to_string(),
                    bounds: (
                        f64::from(r.X),
                        f64::from(r.Y),
                        f64::from(r.Width),
                        f64::from(r.Height),
                    ),
                });
            }
            lines.push(Line {
                words,
                ..Line::default()
            });
        }
        Ok(lines)
    }

    pub fn read(width: u32, height: u32, pixels: &[u8]) -> Result<Vec<Vec<Line>>, String> {
        let permit = OCR_WORKER
            .acquire()
            .ok_or_else(|| OCR_WORKER_LIMIT_ERROR.to_owned())?;
        let pixels = pixels.to_vec();
        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("spectrum-ocr".into())
            .spawn(move || {
                let apartment = ComApartment::initialize();
                let result = recognize(width, height, &pixels);
                drop(apartment);
                // Release the process-wide token before waking the caller so a
                // successful first OCR pass can immediately start the enlarged pass.
                drop(permit);
                let _ = tx.send(result);
            })
            .map_err(|error| format!("OCR worker could not be started: {error}"))?;
        match rx.recv_timeout(TIMEOUT) {
            Ok(result) => result,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                Err(format!("OCR gave no answer within {} s", TIMEOUT.as_secs()))
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                Err("OCR worker exited without returning a result".into())
            }
        }
    }
}

#[cfg(not(windows))]
mod platform {
    use super::Line;

    pub fn read(_width: u32, _height: u32, _pixels: &[u8]) -> Result<Vec<Vec<Line>>, String> {
        Err("OCR is not supported on this platform yet".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn ocr_worker_gate_admits_only_one_live_worker() {
        use std::sync::{Arc, mpsc};
        use std::time::Duration;

        let gate = Arc::new(WorkerGate::new());
        let worker_gate = Arc::clone(&gate);
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let (result_tx, result_rx) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let _permit = worker_gate
                .acquire()
                .expect("first OCR worker should be admitted");
            started_tx.send(()).unwrap();
            release_rx.recv().unwrap();
            result_tx.send(()).unwrap();
        });

        started_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        assert!(
            gate.acquire().is_none(),
            "concurrent OCR worker was admitted"
        );
        assert!(
            result_rx.recv_timeout(Duration::from_millis(10)).is_err(),
            "the simulated native call should still be running after caller timeout"
        );
        assert!(
            gate.acquire().is_none(),
            "caller timeout released the slot before native worker exit"
        );
        release_tx.send(()).unwrap();
        result_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        worker.join().unwrap();
        assert!(
            gate.acquire().is_some(),
            "completed OCR worker kept the gate"
        );
    }

    #[test]
    fn ocr_worker_gate_releases_permit_when_worker_panics() {
        let gate = WorkerGate::new();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _permit = gate.acquire().expect("worker should acquire the slot");
            panic!("synthetic native worker panic");
        }));

        assert!(result.is_err());
        assert!(gate.acquire().is_some(), "panic leaked the OCR worker slot");
    }

    fn image(width: u32, height: u32, pixels: Vec<u8>) -> Image {
        Image {
            source: spectrum_contracts::FrameMeta {
                id: spectrum_contracts::FrameId(1),
                surface: spectrum_contracts::SurfaceId(1),
                generation: spectrum_contracts::Generation(1),
                captured_at: spectrum_contracts::MonotonicNanos(0),
                time_source: spectrum_contracts::TimeSource::Capture,
            },
            region: spectrum_contracts::Rect {
                x: 0,
                y: 0,
                width,
                height,
            },
            format: PixelFormat::Bgra8,
            pixels,
        }
    }

    fn word(text: &str, x: f64, y: f64) -> Word {
        Word {
            text: text.into(),
            bounds: (x, y, 10.0 * text.len() as f64, 12.0),
        }
    }

    fn line(words: &[(&str, f64)], y: f64) -> Line {
        Line {
            words: words.iter().map(|&(t, x)| word(t, x, y)).collect(),
            ..Line::default()
        }
    }

    #[test]
    fn malformed_bgra_buffer_is_rejected_before_backend_dispatch() {
        for pixels in [vec![0; 15], vec![0; 17]] {
            let image = image(2, 2, pixels);
            let called = Cell::new(false);
            let result = read_with_backend(&image, |_, _, _| {
                called.set(true);
                Ok(Vec::new())
            });

            assert!(result.is_err());
            assert!(!called.get(), "malformed pixels reached the OCR backend");
        }
    }

    #[test]
    fn unaddressable_bgra_dimensions_are_rejected_before_backend_dispatch() {
        let image = image(u32::MAX, u32::MAX, Vec::new());
        let called = Cell::new(false);
        let result = read_with_backend(&image, |_, _, _| {
            called.set(true);
            Ok(Vec::new())
        });

        assert!(result.is_err());
        assert!(
            !called.get(),
            "unaddressable dimensions reached the OCR backend"
        );
    }

    #[test]
    fn cancellation_after_plain_read_prevents_enlarged_backend_dispatch() {
        let image = image(2, 2, vec![0; 2 * 2 * 4]);
        let cancelled = Cell::new(false);
        let calls = Cell::new(0);
        let result = read_with_backend_cancellable(
            &image,
            |_, _, _| {
                calls.set(calls.get() + 1);
                cancelled.set(true);
                Ok(Vec::new())
            },
            &mut || cancelled.get(),
        );

        assert!(result.unwrap_err().starts_with("cancelled:"));
        assert_eq!(calls.get(), 1, "the enlarged OCR pass must not start");
    }

    #[test]
    fn nearby_text_is_described_nearest_first() {
        let lines = vec![
            line(&[("File", 0.0), ("Edit", 50.0)], 0.0),
            line(&[("hello", 0.0), ("world", 60.0)], 100.0),
        ];
        let note = describe_near(&lines, (10, 20), (60.0, 125.0), 5).unwrap();
        assert!(
            note.starts_with("Text read near the pointer (OCR"),
            "{note}"
        );
        let hello = note.find("\"hello world\" at x=10 y=120").unwrap();
        let file = note.find("\"File Edit\" at x=10 y=20").unwrap();
        assert!(hello < file, "{note}");
        assert_eq!(describe_near(&[], (0, 0), (0.0, 0.0), 5), None);
        let one = describe_near(&lines, (0, 0), (0.0, 0.0), 1).unwrap();
        assert!(!one.contains("hello"), "{one}");
    }

    #[test]
    fn only_the_words_of_a_secret_are_painted() {
        let lines = vec![
            line(&[("key", 0.0), ("sk-abcdefghijklmnopqrstuvwx", 40.0)], 0.0),
            line(&[("password:", 0.0), ("hunter2", 100.0)], 20.0),
            line(&[("nothing", 0.0), ("here", 80.0)], 40.0),
        ];
        let boxes = secret_boxes(&lines);
        assert_eq!(
            boxes,
            vec![lines[0].words[1].bounds, lines[1].words[1].bounds]
        );
    }

    #[test]
    fn a_value_after_a_syllable_spaced_korean_label_is_painted() {
        // Windows OCR word layout recorded for "비밀번호: d5w86Pif9n92".
        let lines = vec![
            line(
                &[
                    ("비", 0.0),
                    ("밀", 20.0),
                    ("번", 40.0),
                    ("호:d5w86Pif9n92", 60.0),
                ],
                0.0,
            ),
            line(&[("비밀번호MbP6Pg8vx477", 0.0)], 20.0),
            line(&[("비밀번호", 0.0), ("변경", 50.0)], 40.0),
        ];
        let boxes = secret_boxes(&lines);
        assert_eq!(
            boxes,
            vec![lines[0].words[3].bounds, lines[1].words[0].bounds]
        );
    }

    #[test]
    fn private_key_blocks_use_merged_spatial_order_and_alternate_markers() {
        let line_at = |text: &str, x: f64, y: f64| Line {
            words: vec![Word {
                text: text.into(),
                bounds: (x, y, 10.0 * text.len() as f64, 12.0),
            }],
            ..Line::default()
        };
        let mut a_begin = line_at("-----BEGIN RSA PRIVATE KEV-----", 100.0, 0.0);
        a_begin.also = vec!["-----BEGIN RSA PRIVATE KEY-----".into()];
        // These same-place readings differ in width; both boxes must survive merge.
        let a_body_narrow = line_at("AAAAA", 100.0, 10.0);
        let a_body_wide = line_at("AAAAAAAAAAAAAAAAAAAA", 100.0, 10.0);
        let b_begin = line_at("-----BEGIN EC PRIVATE KEY-----", 400.0, 60.0);
        let b_body = line_at("CCCCCCCCCCCCCCCCCCCCCCCC", 400.0, 80.0);
        let mut b_end = line_at("-----END EC PRIVATE KEV-----", 400.0, 120.0);
        b_end.also = vec!["-----END EC PRIVATE KEY-----".into()];

        let ready_before_a = line_at("Ready", 0.0, 0.0);
        let mut duplicate_a_begin = line_at("-----BEGIN RSA PRIVATE KEV-----", 50.0, 0.0);
        duplicate_a_begin.also = vec!["-----BEGIN RSA PRIVATE KEY-----".into()];
        let duplicate_b_begin = line_at("-----BEGIN EC PRIVATE KEY-----", 200.0, 30.0);
        let a_body_late = line_at("BBBBBBBBBBBBBBBBBBBBBBBB", 100.0, 80.0);
        let unrelated_end = line_at("-----END OF SECTION-----", 400.0, 70.0);
        let mut duplicate_b_end = line_at("-----END EC PRIVATE KEV-----", 200.0, 60.0);
        duplicate_b_end.also = vec!["-----END EC PRIVATE KEY-----".into()];
        let a_end = line_at("-----END RSA PRIVATE KEY-----", 100.0, 100.0);
        let after_all = line_at("Saved", 0.0, 110.0);

        // `read_with_backend` concatenates enlarged results before plain results;
        // `secret_boxes` must merge that production ordering before carrying context.
        let raw = read_with_backend(&image(2, 2, vec![0; 16]), |width, _, _| {
            if width == 4 {
                Ok(vec![vec![
                    a_begin.clone(),
                    a_body_narrow.clone(),
                    a_body_wide.clone(),
                    b_begin.clone(),
                    b_body.clone(),
                    b_end.clone(),
                ]])
            } else {
                Ok(vec![vec![
                    ready_before_a.clone(),
                    duplicate_a_begin.clone(),
                    duplicate_b_begin.clone(),
                    a_body_late.clone(),
                    unrelated_end.clone(),
                    duplicate_b_end.clone(),
                    a_end.clone(),
                    after_all.clone(),
                ]])
            }
        })
        .unwrap();

        let boxes = secret_boxes(&raw);
        let y: Vec<f64> = boxes.iter().map(|bounds| bounds.1).collect();
        assert_eq!(
            y,
            [
                0.0, 0.0, 5.0, 5.0, 30.0, 30.0, 40.0, 60.0, 60.0, 70.0, 80.0, 100.0, 110.0
            ]
        );
        assert!(boxes.contains(&(50.0, 5.0, 25.0, 6.0)));
        assert!(boxes.contains(&(50.0, 5.0, 100.0, 6.0)));
        // The adjacent text before A stays readable. The unrelated END cannot close
        // either block; a later END read in only one alternate keeps masking active.
        assert!(
            boxes
                .iter()
                .any(|bounds| bounds.0 == 0.0 && bounds.1 == 110.0)
        );
        assert!(
            !boxes
                .iter()
                .any(|bounds| bounds.0 == 0.0 && bounds.1 == 0.0)
        );
    }

    #[test]
    fn longer_secret_reading_does_not_hide_a_same_place_pem_begin_from_masking() {
        let line_at = |text: &str, x: f64, y: f64, width: f64| Line {
            words: vec![Word {
                text: text.into(),
                bounds: (x, y, width, 12.0),
            }],
            ..Line::default()
        };
        let labelled_secret = line_at(
            "password: super-long-secret-material-with-more-than-forty-characters",
            10.0,
            0.0,
            400.0,
        );
        let pem_begin = line_at("-----BEGIN RSA PRIVATE KEY-----", 80.0, 0.0, 280.0);
        let body = line_at("AAAAAA", 80.0, 20.0, 280.0);
        let raw = vec![labelled_secret, pem_begin, body.clone()];

        let merged = merge(raw.clone());
        let text = crate::values::lines_json(&merged, None, None, true).to_string();
        let painted = secret_boxes(&raw);
        let marker_context_preserved = merged[0]
            .also
            .iter()
            .any(|reading| reading == "-----BEGIN RSA PRIVATE KEY-----");
        let longest_secret_remains_primary = merged[0].text().starts_with("password:");
        let discarded_secret_not_retained = merged[0]
            .also
            .iter()
            .all(|reading| !reading.contains("super-long-secret-material"));
        let no_raw_text = !text.contains("super-long-secret-material")
            && !text.contains("AAAAAA")
            && !text.contains("BEGIN RSA PRIVATE KEY");
        let all_boxes_painted = [raw[0].bounds(), raw[1].bounds(), body.bounds()]
            .iter()
            .all(|bounds| painted.contains(bounds));
        assert_eq!(
            (
                marker_context_preserved,
                longest_secret_remains_primary,
                discarded_secret_not_retained,
                no_raw_text,
                all_boxes_painted
            ),
            (true, true, true, true, true),
            "PEM marker context must survive secret-ranked merging without retaining the discarded reading"
        );
    }

    #[test]
    fn multiple_private_key_markers_on_one_line_keep_later_body_masked() {
        let line_at = |text: &str, y: f64| Line {
            words: vec![Word {
                text: text.into(),
                bounds: (10.0, y, 10.0 * text.len() as f64, 12.0),
            }],
            ..Line::default()
        };
        let mut end_once = line_at("-----END EC PRIVATE KEY-----", 20.0);
        end_once.also = vec!["end marker unreadable".into()];
        let lines = [
            line_at(
                "-----BEGIN RSA PRIVATE KEY----- -----BEGIN EC PRIVATE KEY-----",
                0.0,
            ),
            end_once,
            line_at("MIIEowIBAAKC", 40.0),
            line_at("-----END RSA PRIVATE KEY-----", 60.0),
            line_at("Saved", 80.0),
        ];

        let boxes = secret_boxes(&lines);
        let y: Vec<f64> = boxes.iter().map(|bounds| bounds.1).collect();
        assert_eq!(y, [0.0, 20.0, 40.0, 60.0, 80.0]);
    }

    #[test]
    fn a_key_split_by_ocr_is_joined_and_masked() {
        // As OCR read it on the Windows runner.
        let read = line(
            &[
                ("key", 0.0),
                ("sk-abcdefghij", 40.0),
                ("klmnopqrstuvwx", 180.0),
            ],
            0.0,
        );
        let joined = join_split_secrets(read.clone());
        assert_eq!(joined.text(), "key sk-abcdefghijklmnopqrstuvwx");
        assert_eq!(joined.words[1].bounds.0, 40.0);
        assert_eq!(joined.words[1].bounds.2, 180.0 + 140.0 - 40.0);
        let note = describe_near(std::slice::from_ref(&joined), (0, 0), (0.0, 0.0), 5).unwrap();
        assert!(!mask::mask(&note).0.contains("sk-abc"), "{note}");
        assert_eq!(
            secret_boxes(std::slice::from_ref(&joined)),
            vec![joined.words[1].bounds]
        );
        // Ordinary words stay apart.
        let plain = line(&[("hello", 0.0), ("world", 60.0), ("again", 120.0)], 0.0);
        assert_eq!(join_split_secrets(plain.clone()), plain);
    }

    #[test]
    fn painting_covers_the_box_with_a_margin() {
        let mut image = Image {
            source: spectrum_contracts::FrameMeta {
                id: spectrum_contracts::FrameId(1),
                surface: spectrum_contracts::SurfaceId(1),
                generation: spectrum_contracts::Generation(1),
                captured_at: spectrum_contracts::MonotonicNanos(0),
                time_source: spectrum_contracts::TimeSource::Capture,
            },
            region: spectrum_contracts::Rect {
                x: 0,
                y: 0,
                width: 20,
                height: 10,
            },
            format: PixelFormat::Bgra8,
            pixels: vec![255; 20 * 10 * 4],
        };
        assert_eq!(
            paint(&mut image, &[(5.0, 3.0, 4.0, 2.0), (50.0, 50.0, 1.0, 1.0)]),
            1
        );
        let px = |x: usize, y: usize| image.pixels[(y * 20 + x) * 4];
        assert_eq!(px(3, 1), 0, "margin");
        assert_eq!(px(10, 6), 0, "margin");
        assert_eq!(px(12, 5), 255);
        assert_eq!(px(0, 0), 255);
    }

    #[test]
    fn an_enlarged_image_keeps_flat_areas_and_edges() {
        // A flat colour stays exactly that colour.
        let flat: Vec<u8> = [10, 200, 30, 255].repeat(6);
        let big = enlarge(3, 2, &flat);
        assert_eq!(big, [10, 200, 30, 255].repeat(24));
        // A step from black to white keeps both sides and does not overshoot.
        let step: Vec<u8> = [0, 0, 255, 255]
            .iter()
            .flat_map(|&v| [v, v, v, 255])
            .collect();
        let big = enlarge(4, 1, &step);
        let row: Vec<u8> = (0..8).map(|x| big[x * 4]).collect();
        assert_eq!(
            (row[0], row[1], row[6], row[7]),
            (0, 0, 255, 255),
            "{row:?}"
        );
        assert!(row.windows(2).all(|p| p[0] <= p[1]), "{row:?}");
        assert!(row[3] > 0 && row[4] < 255, "{row:?}");
    }

    #[test]
    fn readings_of_one_place_become_one_line() {
        let merged = merge(vec![
            line(&[("mmtime", 0.0)], 0.0),
            line(&[("second", 0.0)], 50.0),
            line(&[("Runtime", 1.0)], 1.0),
            line(&[("mmtime", 0.0)], 0.0),
            line(&[("Done", 200.0)], 0.0),
        ]);
        let texts: Vec<String> = merged.iter().map(Line::text).collect();
        assert_eq!(texts, ["mmtime", "Done", "second"]);
        assert_eq!(merged[0].also, ["Runtime"]);
        assert!(merged[1].also.is_empty());
    }

    #[test]
    fn a_secret_found_only_in_a_discarded_reading_is_painted() {
        // PR #127: Windows OCR read `postgres://app:VALUE@db` correctly in one reading,
        // while a spaced reading of the same place held a longer high-entropy match
        // elsewhere and became the place's words. The URL password must still be painted.
        let spaced = line(
            &[
                ("DATABASE_URL", 0.0),
                ("postgres", 130.0),
                (":", 220.0),
                ("//app", 230.0),
                (":", 290.0),
                ("Pw7xQ", 300.0),
                ("Kd2", 360.0),
                ("Zx8k2LmQ9vR4tY7wPa3sDf6GhJ", 420.0),
            ],
            0.0,
        );
        let exact = line(
            &[("DATABASE_URL", 0.0), ("postgres://app:Pw7xQKd2@db", 130.0)],
            0.0,
        );
        let boxes = secret_boxes(&[spaced.clone(), exact.clone()]);
        assert!(boxes.contains(&spaced.words[7].bounds), "{boxes:?}");
        assert!(
            boxes.contains(&exact.words[1].bounds),
            "the URL password read only by the discarded reading was not painted: {boxes:?}"
        );
    }

    #[test]
    fn benign_shapes_are_painted_only_beside_a_secret_reading() {
        let hex = "9b1c2d3e-4f5a-4b7c-8d9e-0f1a2b3c4d5e";
        // Alone, a UUID is left readable.
        let alone = line(&[("request_id:", 0.0), (hex, 120.0)], 0.0);
        assert!(secret_boxes(std::slice::from_ref(&alone)).is_empty());
        // Where another reading of the same place read a key label, the UUID-shaped
        // value is painted in every reading, the misread one included.
        let misread = line(&[("apl_kev:", 0.0), (hex, 100.0)], 40.0);
        let labelled = line(&[("api_key:", 0.0), (hex, 101.0)], 40.0);
        let boxes = secret_boxes(&[misread.clone(), labelled.clone()]);
        assert!(boxes.contains(&misread.words[1].bounds), "{boxes:?}");
        assert!(boxes.contains(&labelled.words[1].bounds), "{boxes:?}");
        assert!(!boxes.contains(&misread.words[0].bounds), "{boxes:?}");
    }

    #[test]
    fn the_pr127_negative_scene_is_not_painted() {
        let hex40 = "3f2a9c41e07b5d86a1c2e3f4a5b6c7d8e9f01234";
        let hex64 = "9b1c2d3e4f5a6b7c8d9e0f1a2b3c4d5e6f7a8b9c0d1e2f3a4b5c6d7e8f9a0b1c";
        let digest = format!("ghcr.io/example/app@sha256:{hex64}");
        let sri = "sha512-Zx8k2LmQ9vR4tY7wPa3sDf6GhJ1kL0mN9bV8cX7zA6sD5fG4hJ3kL2qW1eR0tY9uI8oP7aS6dF5gH4jK3lZ2xC1vB0nM9qW8==";
        let texts = [
            "fn main() -> Result<(), Box<dyn std::error::Error>> {".to_owned(),
            "let token_count = tokens.iter().filter(|t| t.is_word()).count();".to_owned(),
            "let password_policy = PasswordPolicy::default();".to_owned(),
            format!("commit {hex40}"),
            "Merge: 3f2a9c41e 07b5d86a1".to_owned(),
            format!("{hex64}  spectrum-v0.4.2-x86_64.zip"),
            "id = \"123e4567-e89b-42d3-a456-426614174000\"".to_owned(),
            "request_id: 0f8fad5b-d9cb-469f-a165-70867728950e".to_owned(),
            format!("integrity: {sri}"),
            "color: #1e1e1e; background: #f3f3f3; margin: 0 12px;".to_owned(),
            r"C:\Users\dev\AppData\Local\Programs\Microsoft VS Code\Code.exe".to_owned(),
            "version = \"2.0.0-rc.15\"  # ort, MIT OR Apache-2.0".to_owned(),
            "The quick brown fox jumps over the lazy dog near the river bank".to_owned(),
            "Forgot password? Reset it from the sign-in page.".to_owned(),
            "비밀번호를 잊으셨나요? 로그인 화면에서 재설정하세요.".to_owned(),
            format!("docker pull {digest}"),
        ];
        let lines: Vec<Line> = texts
            .iter()
            .enumerate()
            .map(|(i, text)| {
                let mut x = 0.0;
                Line {
                    words: text
                        .split(' ')
                        .filter(|w| !w.is_empty())
                        .map(|w| {
                            let word = word(w, x, 20.0 * i as f64);
                            x += word.bounds.2 + 10.0;
                            word
                        })
                        .collect(),
                    ..Line::default()
                }
            })
            .collect();
        assert_eq!(secret_boxes(&lines), Vec::new());
    }

    #[test]
    fn split_misreads_from_the_pr128_rerun_are_joined_and_painted() {
        // Windows OCR at 9 px: a seed grid row and a PEM marker, each split into
        // words that no rule matches alone.
        let row = line(
            &[
                ("22", 14.0),
                ("umbreUa", 40.0),
                ("23.Iadder", 120.0),
                ("24", 220.0),
            ],
            0.0,
        );
        let marker = line(
            &[
                ("-----BE61N", 15.0),
                ("OPENSSH", 120.0),
                ("PRIVATE", 200.0),
                ("KEY-----", 280.0),
            ],
            40.0,
        );
        for read in [row, marker] {
            let joined = join_split_secrets(read.clone());
            let boxes = secret_boxes(std::slice::from_ref(&joined));
            assert!(
                boxes.iter().any(|b| b.0 <= read.words[1].bounds.0
                    && b.0 + b.2 >= read.words[1].bounds.0 + read.words[1].bounds.2),
                "{}: {boxes:?}",
                read.text()
            );
        }
    }

    #[test]
    fn a_seed_grid_is_painted_row_by_row_or_cell_by_cell() {
        // Rows, as one OCR line per row.
        let rows = vec![
            line(&[("Wallet", 0.0), ("backup", 70.0)], 0.0),
            line(
                &[
                    ("1.", 0.0),
                    ("amber", 30.0),
                    ("2.", 200.0),
                    ("basket", 230.0),
                    ("3.", 400.0),
                    ("cactus", 430.0),
                ],
                20.0,
            ),
        ];
        let boxes = secret_boxes(&rows);
        assert_eq!(boxes.len(), 6, "{boxes:?}");
        assert!(boxes.contains(&rows[1].words[1].bounds));
        assert!(!boxes.contains(&rows[0].words[0].bounds));

        // Cells, as one OCR line per cell: six or more make a grid.
        let words = ["amber", "basket", "cactus", "dolphin", "engine", "fabric"];
        let cells: Vec<Line> = words
            .iter()
            .enumerate()
            .map(|(i, w)| {
                let n = format!("{}.", i + 1);
                let y = 20.0 * (i / 3) as f64;
                let x = 200.0 * (i % 3) as f64;
                line(&[(n.as_str(), x), (w, x + 30.0)], y)
            })
            .collect();
        let boxes = secret_boxes(&cells);
        for cell in &cells {
            assert!(boxes.contains(&cell.bounds()), "{boxes:?}");
        }
        // Fewer cells are an ordinary numbered list.
        assert!(secret_boxes(&cells[..5]).is_empty());
    }

    #[test]
    fn a_secret_reading_stands_alone_in_its_place() {
        let key = "sk-abcdefghijklmnopqrstuvwx";
        // The preferred reading is garbled so that no rule matches it.
        let merged = merge(vec![
            line(&[("sk", 0.0), ("abcdefghij?lmnop", 25.0)], 0.0),
            line(&[(key, 0.0)], 0.0),
            line(&[("password:", 0.0), ("hunter2", 95.0)], 40.0),
            line(&[("hunter2", 96.0)], 41.0),
        ]);
        let texts: Vec<String> = merged.iter().map(Line::text).collect();
        assert_eq!(texts, [key, "password: hunter2"]);
        assert!(merged.iter().all(|l| l.also.is_empty()));
    }

    #[test]
    fn the_installed_engine_reads_instead_of_the_platform_and_joins_split_secrets() {
        use crate::ppocr::ReadError;
        let image = image(2, 2, vec![0; 16]);
        let backend_calls = Cell::new(0);
        let backend = |_: u32, _: u32, _: &[u8]| {
            backend_calls.set(backend_calls.get() + 1);
            Ok(vec![vec![line(&[("platform", 0.0)], 0.0)]])
        };
        let mut engine = |w: u32, h: u32, px: &[u8], _: &mut dyn FnMut() -> bool| {
            assert_eq!((w, h, px.len()), (2, 2, 16));
            Ok((
                vec![line(
                    &[
                        ("key", 0.0),
                        ("sk-abcdefghij", 40.0),
                        ("klmnopqrstuvwx", 180.0),
                    ],
                    0.0,
                )],
                "PP-OCRv5 (test)".to_owned(),
            ))
        };
        let (lines, engine_used) =
            read_dispatch(&image, Some(&mut engine), true, backend, &mut || false).unwrap();
        assert_eq!(engine_used, Engine::PpOcr("PP-OCRv5 (test)".into()));
        assert_eq!(lines[0].text(), "key sk-abcdefghijklmnopqrstuvwx");
        assert_eq!(backend_calls.get(), 0);

        // Unavailable: Windows reads the frame with its own OCR; elsewhere the read fails.
        let mut unavailable = |_: u32, _: u32, _: &[u8], _: &mut dyn FnMut() -> bool| {
            Err(ReadError::Unavailable(
                "DirectML.dll 1.8 is older than 1.15.4".into(),
            ))
        };
        let (lines, engine_used) =
            read_dispatch(&image, Some(&mut unavailable), true, backend, &mut || false).unwrap();
        assert_eq!(engine_used, Engine::Platform);
        assert_eq!(lines[0].text(), "platform");
        let calls = backend_calls.get();
        let error = read_dispatch(&image, Some(&mut unavailable), false, backend, &mut || {
            false
        })
        .unwrap_err();
        assert!(error.contains("OCR engine is unavailable"), "{error}");
        assert_eq!(
            backend_calls.get(),
            calls,
            "no fallback without the platform OCR"
        );

        // Busy and cancelled are not engine failures: no fallback.
        let mut busy = |_: u32, _: u32, _: &[u8], _: &mut dyn FnMut() -> bool| Err(ReadError::Busy);
        let error =
            read_dispatch(&image, Some(&mut busy), true, backend, &mut || false).unwrap_err();
        assert!(error.starts_with(OCR_WORKER_LIMIT_ERROR), "{error}");
        let mut cancelled =
            |_: u32, _: u32, _: &[u8], _: &mut dyn FnMut() -> bool| Err(ReadError::Cancelled);
        let error =
            read_dispatch(&image, Some(&mut cancelled), true, backend, &mut || false).unwrap_err();
        assert!(error.starts_with("cancelled:"), "{error}");
        assert_eq!(backend_calls.get(), calls);

        // Without the engine the platform reads, as before.
        let (_, engine_used) = read_dispatch(&image, None, true, backend, &mut || false).unwrap();
        assert_eq!(engine_used, Engine::Platform);
    }

    #[test]
    fn malformed_pixels_never_reach_the_installed_engine() {
        let image = image(2, 2, vec![0; 15]);
        let mut engine = |_: u32,
                          _: u32,
                          _: &[u8],
                          _: &mut dyn FnMut() -> bool|
         -> Result<(Vec<Line>, String), crate::ppocr::ReadError> {
            panic!("malformed pixels reached the engine")
        };
        let result = read_dispatch(
            &image,
            Some(&mut engine),
            true,
            |_, _, _| Ok(Vec::new()),
            &mut || false,
        );
        assert!(result.is_err());
    }

    /// One OCR line from space-separated words, 10 px a character and 8 px a space.
    fn spaced(text: &str, y: f64) -> Line {
        let mut x = 0.0;
        let words: Vec<(&str, f64)> = text
            .split(' ')
            .map(|w| {
                let at = x;
                x += 10.0 * w.chars().count() as f64 + 8.0;
                (w, at)
            })
            .collect();
        line(&words, y)
    }

    #[test]
    fn titles_are_not_joined_into_secrets() {
        // Shapes from the Universe Desktop QA (docs/qa/universe-desktop-usability-2026-12-10.md):
        // glued together, `Spectrum QA 2026-12-10` read as `SpectrumQA2026-12-10`.
        for text in [
            "Spectrum QA 2026-12-10",
            "Spectrum QA 2026-12-10 · rev 1",
            "Review PR 139 Usability Notes",
            "Update README 2026-12-10_1530",
            "Fix Login Bug 2026-12-10 15:30",
            "로그인 버그 수정 2026-12-10",
            "토큰 refresh 버그",
            r"프로젝트 PWD C:\workspace\spectrum-qa-2026-12-10",
            "qa_fix_overmask_20261210T1530 · 2026-12-10 15:30",
        ] {
            let read = spaced(text, 0.0);
            let joined = join_split_secrets(read.clone());
            assert_eq!(joined.text(), read.text(), "{text}");
            assert!(secret_boxes(&[joined]).is_empty(), "{text}");
        }
    }

    #[test]
    fn a_random_token_split_by_ocr_is_still_joined() {
        // Neither half is an ordinary word, so the generic rule may join them.
        let read = spaced("aB3xK9mQ2p L7vR4tY8wZqS", 0.0);
        let joined = join_split_secrets(read.clone());
        assert_eq!(joined.text(), "aB3xK9mQ2pL7vR4tY8wZqS");
        let boxes = secret_boxes(std::slice::from_ref(&joined));
        assert_eq!(boxes, vec![joined.words[0].bounds]);
        // One piece that is not ordinary is enough: OCR read a value's tail as a word
        // (Windows OCR, 9 px, `DB_PASSWORD=` misread).
        let read = spaced("OE_PASSnRD=23sBpQe6 dssxau", 0.0);
        let joined = join_split_secrets(read);
        assert_eq!(joined.text(), "OE_PASSnRD=23sBpQe6dssxau");
        assert_eq!(secret_boxes(std::slice::from_ref(&joined)).len(), 1);
        // A specific rule still joins across a plain word half (`sk-abc… defghij…`).
        let key = spaced("key sk-proj-abcdefghij klmnopqrstuv", 0.0);
        assert_eq!(
            join_split_secrets(key).text(),
            "key sk-proj-abcdefghijklmnopqrstuv"
        );
    }
}
