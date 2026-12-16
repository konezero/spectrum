//! PNG encoding of an [`Image`], for handing pixels to a model or a person.
//!
//! Lossless: the bytes decode to exactly the captured pixels. BGRA is reordered to
//! the RGBA that PNG stores; nothing else changes (no scaling, no colour conversion,
//! alpha kept). The chunk layout and CRC are written here; only deflate comes from
//! `miniz_oxide`.

use spectrum_contracts::{ErrorKind, Image, PixelFormat, SpectrumError};

const SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n'];

fn crc_table() -> &'static [u32; 256] {
    static TABLE: std::sync::OnceLock<[u32; 256]> = std::sync::OnceLock::new();
    TABLE.get_or_init(|| {
        let mut table = [0u32; 256];
        for (n, entry) in table.iter_mut().enumerate() {
            let mut c = n as u32;
            for _ in 0..8 {
                c = if c & 1 == 1 {
                    0xedb8_8320 ^ (c >> 1)
                } else {
                    c >> 1
                };
            }
            *entry = c;
        }
        table
    })
}

/// CRC-32 as PNG defines it (ISO 3309), over the chunk type and data.
fn crc32(parts: &[&[u8]]) -> u32 {
    let table = crc_table();
    let mut c = 0xffff_ffffu32;
    for part in parts {
        for &b in *part {
            c = table[((c ^ u32::from(b)) & 0xff) as usize] ^ (c >> 8);
        }
    }
    c ^ 0xffff_ffff
}

fn png_chunk_len(data_len: usize) -> Result<u32, SpectrumError> {
    u32::try_from(data_len).map_err(|_| {
        SpectrumError::new(
            ErrorKind::Unsupported,
            "a PNG chunk exceeds the format's 32-bit length limit",
        )
    })
}

fn reserve(out: &mut Vec<u8>, additional: usize) -> Result<(), SpectrumError> {
    out.try_reserve(additional).map_err(|_| {
        SpectrumError::new(
            ErrorKind::Unsupported,
            "the image is too large to encode as PNG",
        )
    })
}

fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) -> Result<(), SpectrumError> {
    let length = png_chunk_len(data.len())?;
    let additional = data.len().checked_add(12).ok_or_else(|| {
        SpectrumError::new(ErrorKind::Unsupported, "the PNG output length overflows")
    })?;
    reserve(out, additional)?;
    out.extend_from_slice(&length.to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    out.extend_from_slice(&crc32(&[kind, data]).to_be_bytes());
    Ok(())
}

fn paeth(a: u8, b: u8, c: u8) -> u8 {
    let p = i16::from(a) + i16::from(b) - i16::from(c);
    let (pa, pb, pc) = (
        (p - i16::from(a)).abs(),
        (p - i16::from(b)).abs(),
        (p - i16::from(c)).abs(),
    );
    if pa <= pb && pa <= pc {
        a
    } else if pb <= pc {
        b
    } else {
        c
    }
}

/// Filters one row with each of the five PNG filters and keeps the one whose output
/// has the smallest sum of absolute values (the usual heuristic for compressibility).
fn filter_row(row: &[u8], prev: &[u8], out: &mut Vec<u8>) -> Result<(), SpectrumError> {
    const BPP: usize = 4;
    let mut best: Option<(u64, u8, Vec<u8>)> = None;
    for kind in 0u8..5 {
        let mut filtered = Vec::new();
        reserve(&mut filtered, row.len())?;
        for i in 0..row.len() {
            let a = if i >= BPP { row[i - BPP] } else { 0 };
            let b = prev[i];
            let c = if i >= BPP { prev[i - BPP] } else { 0 };
            let predictor = match kind {
                0 => 0,
                1 => a,
                2 => b,
                3 => ((u16::from(a) + u16::from(b)) / 2) as u8,
                _ => paeth(a, b, c),
            };
            filtered.push(row[i].wrapping_sub(predictor));
        }
        let score: u64 = filtered
            .iter()
            .map(|&v| u64::from((v as i8).unsigned_abs()))
            .sum();
        if best.as_ref().is_none_or(|(s, _, _)| score < *s) {
            best = Some((score, kind, filtered));
        }
    }
    let (_, kind, filtered) = best.expect("five filters were tried");
    reserve(out, filtered.len() + 1)?;
    out.push(kind);
    out.extend_from_slice(&filtered);
    Ok(())
}

/// Encodes the image as an 8-bit RGBA PNG. Errors with `unsupported` if the pixel
/// buffer does not match the image size, the image is empty, or dimensions and PNG
/// chunk lengths cannot be represented.
pub fn encode_png(image: &Image) -> Result<Vec<u8>, SpectrumError> {
    let (w, h) = (image.width() as usize, image.height() as usize);
    let row_bytes = w.checked_mul(4).ok_or_else(|| {
        SpectrumError::new(
            ErrorKind::Unsupported,
            "image dimensions overflow PNG row size",
        )
    })?;
    let expected_len = row_bytes.checked_mul(h).ok_or_else(|| {
        SpectrumError::new(
            ErrorKind::Unsupported,
            "image dimensions overflow PNG pixel size",
        )
    })?;
    let raw_len = row_bytes
        .checked_add(1)
        .and_then(|row| row.checked_mul(h))
        .ok_or_else(|| {
            SpectrumError::new(
                ErrorKind::Unsupported,
                "image dimensions overflow PNG row data",
            )
        })?;
    if w == 0 || h == 0 || image.pixels.len() != expected_len {
        return Err(SpectrumError::new(
            ErrorKind::Unsupported,
            "the image is empty or its pixel buffer does not match its size",
        ));
    }

    let mut raw = Vec::new();
    reserve(&mut raw, raw_len)?;
    let mut prev = Vec::new();
    reserve(&mut prev, row_bytes)?;
    prev.resize(row_bytes, 0);
    let mut row = Vec::new();
    reserve(&mut row, row_bytes)?;
    row.resize(row_bytes, 0);
    for y in 0..h {
        let start = y * row_bytes;
        row.copy_from_slice(&image.pixels[start..start + row_bytes]);
        if image.format == PixelFormat::Bgra8 {
            for px in row.as_chunks_mut::<4>().0 {
                px.swap(0, 2);
            }
        }
        filter_row(&row, &prev, &mut raw)?;
        std::mem::swap(&mut prev, &mut row);
    }

    let mut header = Vec::with_capacity(13);
    header.extend_from_slice(&(w as u32).to_be_bytes());
    header.extend_from_slice(&(h as u32).to_be_bytes());
    // 8 bits per channel, colour type 6 (RGBA), deflate, adaptive filtering, no interlace.
    header.extend_from_slice(&[8, 6, 0, 0, 0]);

    let mut out = Vec::new();
    out.extend_from_slice(&SIGNATURE);
    chunk(&mut out, b"IHDR", &header)?;
    let compressed = miniz_oxide::deflate::compress_to_vec_zlib(&raw, 6);
    chunk(&mut out, b"IDAT", &compressed)?;
    chunk(&mut out, b"IEND", &[])?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use spectrum_contracts::{
        FrameId, FrameMeta, Generation, MonotonicNanos, Rect, SurfaceId, TimeSource,
    };

    fn image(w: u32, h: u32, format: PixelFormat, pixels: Vec<u8>) -> Image {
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
                width: w,
                height: h,
            },
            format,
            pixels,
        }
    }

    /// A minimal decoder for the files this encoder writes: checks the signature and
    /// every CRC, inflates the data and undoes the filters. Returns (w, h, RGBA).
    fn decode(png: &[u8]) -> (u32, u32, Vec<u8>) {
        assert_eq!(&png[..8], &SIGNATURE);
        let mut at = 8;
        let (mut w, mut h, mut idat) = (0, 0, Vec::new());
        loop {
            let len = u32::from_be_bytes(png[at..at + 4].try_into().unwrap()) as usize;
            let kind = &png[at + 4..at + 8];
            let data = &png[at + 8..at + 8 + len];
            let crc = u32::from_be_bytes(png[at + 8 + len..at + 12 + len].try_into().unwrap());
            assert_eq!(crc, crc32(&[kind, data]), "bad CRC in {kind:?}");
            match kind {
                b"IHDR" => {
                    w = u32::from_be_bytes(data[0..4].try_into().unwrap());
                    h = u32::from_be_bytes(data[4..8].try_into().unwrap());
                    assert_eq!(&data[8..], &[8, 6, 0, 0, 0]);
                }
                b"IDAT" => idat.extend_from_slice(data),
                b"IEND" => break,
                other => panic!("unexpected chunk {other:?}"),
            }
            at += 12 + len;
        }
        let raw = miniz_oxide::inflate::decompress_to_vec_zlib(&idat).unwrap();
        let rb = w as usize * 4;
        let mut out = vec![0u8; rb * h as usize];
        for y in 0..h as usize {
            let kind = raw[y * (rb + 1)];
            let src = &raw[y * (rb + 1) + 1..(y + 1) * (rb + 1)];
            for i in 0..rb {
                let a = if i >= 4 { out[y * rb + i - 4] } else { 0 };
                let b = if y > 0 { out[(y - 1) * rb + i] } else { 0 };
                let c = if y > 0 && i >= 4 {
                    out[(y - 1) * rb + i - 4]
                } else {
                    0
                };
                let p = match kind {
                    0 => 0,
                    1 => a,
                    2 => b,
                    3 => ((u16::from(a) + u16::from(b)) / 2) as u8,
                    4 => paeth(a, b, c),
                    k => panic!("bad filter {k}"),
                };
                out[y * rb + i] = src[i].wrapping_add(p);
            }
        }
        (w, h, out)
    }

    #[test]
    fn crc_matches_the_reference_value() {
        // The CRC-32 of "IEND" with no data, as found at the end of every PNG.
        assert_eq!(crc32(&[b"IEND"]), 0xae42_6082);
    }

    #[test]
    fn bgra_round_trips_losslessly_as_rgba() {
        // A noisy 37x23 image (odd sizes, varied alpha) exercises every filter.
        let (w, h) = (37u32, 23u32);
        let mut seed = 0x1234_5678u32;
        let bgra: Vec<u8> = (0..w * h * 4)
            .map(|_| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (seed >> 24) as u8
            })
            .collect();
        let png = encode_png(&image(w, h, PixelFormat::Bgra8, bgra.clone())).unwrap();
        let (dw, dh, rgba) = decode(&png);
        assert_eq!((dw, dh), (w, h));
        for (got, want) in rgba.as_chunks::<4>().0.iter().zip(bgra.as_chunks::<4>().0) {
            assert_eq!(*got, [want[2], want[1], want[0], want[3]]);
        }
    }

    #[test]
    fn rgba_is_stored_unchanged_and_flat_images_compress() {
        let pixels = [10u8, 20, 30, 255].repeat(256 * 256);
        let png = encode_png(&image(256, 256, PixelFormat::Rgba8, pixels.clone())).unwrap();
        assert_eq!(decode(&png).2, pixels);
        assert!(
            png.len() < 2_000,
            "{} bytes for a flat 256x256 image",
            png.len()
        );
    }

    #[test]
    fn a_mismatched_buffer_is_refused() {
        let err = encode_png(&image(4, 4, PixelFormat::Rgba8, vec![0; 10])).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Unsupported);
    }

    #[test]
    fn overflowing_dimensions_are_refused_without_panicking() {
        let err =
            encode_png(&image(u32::MAX, u32::MAX, PixelFormat::Rgba8, Vec::new())).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Unsupported);
    }

    #[cfg(target_pointer_width = "64")]
    #[test]
    fn filtered_row_data_overflow_is_refused_even_when_pixel_length_fits() {
        // The RGBA pixel length is usize::MAX - 3, but adding one filter byte per
        // row would exceed usize::MAX.
        let err = encode_png(&image(
            2_147_483_649,
            2_147_483_647,
            PixelFormat::Rgba8,
            Vec::new(),
        ))
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Unsupported);
    }

    #[cfg(target_pointer_width = "64")]
    #[test]
    fn png_chunk_length_must_fit_the_format_field() {
        assert_eq!(png_chunk_len(u32::MAX as usize).unwrap(), u32::MAX);
        let err = png_chunk_len(u32::MAX as usize + 1).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Unsupported);
    }
}
