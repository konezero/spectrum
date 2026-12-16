//! The PP-OCRv5 engine on its real models, through the product's OCR and masking path.
//! Ignored by default: it needs an installed engine directory (see
//! scripts/install-ocr-engine.*) named by `SPECTRUM_OCR_ENGINE`, and on Windows a GPU with
//! the inbox DirectML (or `SPECTRUM_OCR_CUDA`). It reads a synthetic image drawn here; it
//! captures nothing and sends no input.
//!
//! ```text
//! SPECTRUM_OCR_ENGINE=<dir> cargo test -p spectrum-observe --test ppocr_models -- --ignored
//! ```

use spectrum_contracts::{
    FrameId, FrameMeta, Generation, Image, MonotonicNanos, PixelFormat, Rect, SurfaceId, TimeSource,
};
use spectrum_observe::ocr;

/// 5x7 glyphs, one string of five 0/1 cells per row.
fn glyph(c: char) -> [&'static str; 7] {
    match c {
        'A' => [
            "01110", "10001", "10001", "11111", "10001", "10001", "10001",
        ],
        'D' => [
            "11100", "10010", "10001", "10001", "10001", "10010", "11100",
        ],
        'E' => [
            "11111", "10000", "10000", "11110", "10000", "10000", "11111",
        ],
        'H' => [
            "10001", "10001", "10001", "11111", "10001", "10001", "10001",
        ],
        'K' => [
            "10001", "10010", "10100", "11000", "10100", "10010", "10001",
        ],
        'L' => [
            "10000", "10000", "10000", "10000", "10000", "10000", "11111",
        ],
        'M' => [
            "10001", "11011", "10101", "10101", "10001", "10001", "10001",
        ],
        'O' => [
            "01110", "10001", "10001", "10001", "10001", "10001", "01110",
        ],
        'P' => [
            "11110", "10001", "10001", "11110", "10000", "10000", "10000",
        ],
        'Q' => [
            "01110", "10001", "10001", "10001", "10101", "10010", "01101",
        ],
        'R' => [
            "11110", "10001", "10001", "11110", "10100", "10010", "10001",
        ],
        'S' => [
            "01111", "10000", "10000", "01110", "00001", "00001", "11110",
        ],
        'T' => [
            "11111", "00100", "00100", "00100", "00100", "00100", "00100",
        ],
        'W' => [
            "10001", "10001", "10001", "10101", "10101", "10101", "01010",
        ],
        'X' => [
            "10001", "10001", "01010", "00100", "01010", "10001", "10001",
        ],
        'Z' => [
            "11111", "00001", "00010", "00100", "01000", "10000", "11111",
        ],
        '2' => [
            "01110", "10001", "00001", "00010", "00100", "01000", "11111",
        ],
        '4' => [
            "00010", "00110", "01010", "10010", "11111", "00010", "00010",
        ],
        '7' => [
            "11111", "00001", "00010", "00100", "01000", "01000", "01000",
        ],
        '9' => [
            "01110", "10001", "10001", "01111", "00001", "00010", "01100",
        ],
        ':' => [
            "00000", "01100", "01100", "00000", "01100", "01100", "00000",
        ],
        ' ' => ["00000"; 7],
        other => panic!("no glyph for {other:?}"),
    }
}

const SCALE: u32 = 3;
const ADVANCE: u32 = 6 * SCALE;

/// Draws `text` in black at (x, y); returns the x after its last glyph.
fn draw(pixels: &mut [u8], width: u32, x: u32, y: u32, text: &str) -> u32 {
    let mut left = x;
    for c in text.chars() {
        for (row, bits) in glyph(c).iter().enumerate() {
            for (col, bit) in bits.chars().enumerate() {
                if bit == '1' {
                    for dy in 0..SCALE {
                        for dx in 0..SCALE {
                            let px = left + col as u32 * SCALE + dx;
                            let py = y + row as u32 * SCALE + dy;
                            let i = ((py * width + px) * 4) as usize;
                            pixels[i..i + 3].copy_from_slice(&[0, 0, 0]);
                        }
                    }
                }
            }
        }
        // A space is half a glyph wide, as in proportional UI fonts; a wider gap than the
        // line is tall makes the detector split the line there.
        left += if c == ' ' { ADVANCE / 2 } else { ADVANCE };
    }
    left
}

fn image(width: u32, height: u32, pixels: Vec<u8>) -> Image {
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
        pixels,
    }
}

/// Ink (non-white) pixels in a box, and how many of them are painted black after masking.
fn ink(before: &Image, after: &Image, (x0, y0, x1, y1): (u32, u32, u32, u32)) -> (usize, usize) {
    let (mut ink, mut painted) = (0, 0);
    for y in y0..y1 {
        for x in x0..x1 {
            let i = ((y * before.width() + x) * 4) as usize;
            if before.pixels[i] == 0 {
                ink += 1;
            }
            if after.pixels[i..i + 3] == [0, 0, 0] && before.pixels[i] != 0 {
                painted += 1;
            }
        }
    }
    (ink, painted)
}

#[test]
#[ignore = "needs an installed PP-OCRv5 engine named by SPECTRUM_OCR_ENGINE"]
fn the_engine_reads_and_the_product_rules_paint_a_labelled_secret() {
    assert!(
        std::env::var_os("SPECTRUM_OCR_ENGINE").is_some(),
        "set SPECTRUM_OCR_ENGINE to an installed engine directory"
    );
    assert!(spectrum_observe::ppocr::configured());
    let (width, height) = (520, 120);
    let mut pixels = [255u8, 255, 255, 255].repeat((width * height) as usize);
    draw(&mut pixels, width, 20, 20, "HELLO WORLD");
    let label_end = draw(&mut pixels, width, 20, 70, "PASSWORD: ");
    let value_end = draw(&mut pixels, width, label_end, 70, "Q7X2K9M4ZT");
    let before = image(width, height, pixels);

    let started = std::time::Instant::now();
    let (lines, engine) = ocr::read_reporting(&before, || false).expect("OCR");
    let first = started.elapsed();
    let started = std::time::Instant::now();
    ocr::read_reporting(&before, || false).expect("second OCR");
    let second = started.elapsed();
    eprintln!("engine: {engine}; first read {first:?}, second {second:?}");
    let texts: Vec<String> = lines.iter().map(ocr::Line::text).collect();
    eprintln!("lines: {texts:?}");
    assert!(
        matches!(&engine, ocr::Engine::PpOcr(d) if d.starts_with("PP-OCRv5")),
        "{engine}"
    );
    let joined: String = texts.concat().split_whitespace().collect();
    assert!(joined.contains("HELLOWORLD"), "{texts:?}");
    assert!(joined.contains("PASSWORD:"), "{texts:?}");

    let mut after = before.clone();
    ocr::paint(&mut after, &ocr::secret_boxes(&lines));
    let (value_ink, value_painted) = ink(&before, &after, (label_end, 70, value_end, 91));
    assert!(value_ink > 0);
    assert!(
        value_painted * 100 >= value_ink * 98,
        "the value is not masked: {value_painted}/{value_ink} ink pixels painted"
    );
    let (plain_ink, plain_painted) = ink(&before, &after, (20, 20, 220, 41));
    assert!(plain_ink > 0);
    assert_eq!(plain_painted, 0, "an ordinary line was painted");
}
