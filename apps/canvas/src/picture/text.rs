//! Text on a picture, in the system's font so that any script the person types in
//! comes out. Only Windows draws it; elsewhere the message note still says what it says.

#![cfg_attr(not(windows), allow(dead_code))]

use spectrum_contracts::Image;

/// Where a run of lines goes on the picture, in its pixels.
pub enum Place {
    /// A text object: the first line hangs from `y` and starts at `x`.
    From(f64, f64),
    /// A shape's label: centred on the point.
    Around(f64, f64),
}

/// How far to move something `width` wide at `x` so that it lies within 0..`limit`, as
/// the Canvas window shows it (`shiftInto` in scene.js).
pub fn shift_into(x: f64, width: f64, limit: f64) -> f64 {
    if x > limit || x + width < 0.0 {
        0.0
    } else if x + width > limit {
        -(x + width - limit).min(x.max(0.0))
    } else if x < 0.0 {
        (-x).min((limit - x - width).max(0.0))
    } else {
        0.0
    }
}

#[cfg(not(windows))]
pub fn paint(_: &mut Image, _: &str, _: Place, _: f64, _: [u8; 3]) {}

/// Paints `text` onto `image` with letters `size` pixels high.
#[cfg(windows)]
pub fn paint(image: &mut Image, text: &str, place: Place, size: f64, rgb: [u8; 3]) {
    use spectrum_contracts::PixelFormat;
    use windows::Win32::Foundation::SIZE;
    use windows::Win32::Graphics::Gdi::*;
    use windows::core::w;

    let size = size.clamp(4.0, 512.0);
    let lines: Vec<Vec<u16>> = text
        .split('\n')
        .map(|l| l.encode_utf16().take(2048).collect())
        .collect();
    let (iw, ih) = (
        i64::from(image.region.width),
        i64::from(image.region.height),
    );
    // SAFETY: every handle is made here, used on this thread and released below; the
    // bitmap's bits are read only while it lives, within the size it was made with.
    unsafe {
        let dc = CreateCompatibleDC(None);
        if dc.is_invalid() {
            return;
        }
        let font = CreateFontW(
            -(size.round() as i32),
            0,
            0,
            0,
            FW_NORMAL.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            ANTIALIASED_QUALITY,
            0,
            w!("Segoe UI"),
        );
        let old_font = SelectObject(dc, font.into());
        let mut metrics = TEXTMETRICW::default();
        let _ = GetTextMetricsW(dc, &mut metrics);
        let step = 1.2 * size;
        let mut width = 0;
        for line in &lines {
            let mut extent = SIZE::default();
            let _ = GetTextExtentPoint32W(dc, line, &mut extent);
            width = width.max(extent.cx);
        }
        // Room for letters that lean out of their advance.
        let pad = (size / 3.0).ceil() as i32;
        let w = i64::from(width + 2 * pad).min(2 * iw + 64);
        let h = ((lines.len() as f64 * step).ceil() as i64 + i64::from(metrics.tmHeight))
            .min(2 * ih + 256);
        let header = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w as i32,
                biHeight: -(h as i32),
                biPlanes: 1,
                biBitCount: 32,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        if let Ok(bitmap) = CreateDIBSection(Some(dc), &header, DIB_RGB_COLORS, &mut bits, None, 0)
        {
            let old_bitmap = SelectObject(dc, bitmap.into());
            SetBkMode(dc, TRANSPARENT);
            SetTextColor(dc, windows::Win32::Foundation::COLORREF(0x00ff_ffff));
            SetTextAlign(dc, TA_BASELINE);
            let centred = matches!(place, Place::Around(..));
            for (i, line) in lines.iter().enumerate() {
                let mut extent = SIZE::default();
                let _ = GetTextExtentPoint32W(dc, line, &mut extent);
                let x = if centred {
                    pad + (width - extent.cx) / 2
                } else {
                    pad
                };
                let baseline = f64::from(metrics.tmAscent) + i as f64 * step;
                let _ = TextOutW(dc, x, baseline.round() as i32, line);
            }
            let _ = GdiFlush();
            // The top left of the bitmap on the picture, as a browser places the text.
            let (left, baseline) = match place {
                Place::From(x, y) => (x, y + 0.8 * f64::from(metrics.tmAscent)),
                Place::Around(x, y) => (x - f64::from(width) / 2.0, y + 0.25 * size),
            };
            let left = left + shift_into(left, f64::from(width), iw as f64);
            let (x0, y0) = (
                left.round() as i64 - i64::from(pad),
                (baseline - f64::from(metrics.tmAscent)).round() as i64,
            );
            let mask = std::slice::from_raw_parts(bits as *const u8, (w * h * 4) as usize);
            let ink = match image.format {
                PixelFormat::Rgba8 => rgb,
                PixelFormat::Bgra8 => [rgb[2], rgb[1], rgb[0]],
            };
            for y in (-y0).max(0)..h.min(ih - y0) {
                for x in (-x0).max(0)..w.min(iw - x0) {
                    let cover = u32::from(mask[((y * w + x) * 4 + 1) as usize]);
                    if cover == 0 {
                        continue;
                    }
                    let at = (((y0 + y) * iw + x0 + x) * 4) as usize;
                    let Some(p) = image.pixels.get_mut(at..at + 4) else {
                        continue;
                    };
                    for c in 0..3 {
                        p[c] = ((u32::from(p[c]) * (255 - cover) + u32::from(ink[c]) * cover + 127)
                            / 255) as u8;
                    }
                    p[3] = 255;
                }
            }
            SelectObject(dc, old_bitmap);
            let _ = DeleteObject(bitmap.into());
        }
        SelectObject(dc, old_font);
        let _ = DeleteObject(font.into());
        let _ = DeleteDC(dc);
    }
}
