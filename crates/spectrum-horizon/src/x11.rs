//! X11 capture backend (Linux). Frames are read with `GetImage` on every poll
//! (`Delivery::Polled`). X11 reports no capture time, so timestamps are receive times.
//!
//! Supported: depth 24 TrueColor with 24 or 32 bits per pixel, little-endian, red/green/blue
//! masks 0xff0000/0xff00/0xff. Anything else is reported as `unsupported`; pixels are
//! never silently converted from an unknown layout. The unused byte of a 32-bit depth-24
//! pixel carries no alpha, so frames are marked opaque.
//!
//! A window that is not viewable (unmapped, or inside an unmapped parent) delivers no
//! frame and is not an error: `poll_frame` returns `Ok(None)` and frames resume when it
//! is shown again, as on Windows. Only a window that no longer exists ends the session.
//!
//! Limits: expected padded replies and converted BGRA frames are each capped at 128 MiB
//! before `GetImage`; oversized geometry returns `quota_exceeded`. This bounds client-side
//! frame buffers, not X-server allocations, Runtime history, or process RSS. Without a
//! compositor, `GetImage` of a window returns undefined contents for parts hidden by other
//! windows. That is a Phase 0 probe item.
#![forbid(unsafe_code)]

use std::time::Instant;

use spectrum_contracts::{
    Capabilities, Delivery, ErrorKind, Frame, FrameId, FrameMeta, Generation, MonotonicNanos,
    PixelFormat, SpectrumError, Surface, SurfaceId, TimeSource, Visibility,
};
use x11rb::connection::Connection;
use x11rb::errors::{ConnectError, ConnectionError, ReplyError};
use x11rb::protocol::ErrorKind as XErrorKind;
use x11rb::protocol::xproto::{
    ConnectionExt, ImageFormat, ImageOrder, MapState, VisualClass, Window,
};
use x11rb::rust_connection::RustConnection;

use crate::CaptureSource;

pub mod headless;
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;

const RED_MASK: u32 = 0x00ff_0000;
const GREEN_MASK: u32 = 0x0000_ff00;
const BLUE_MASK: u32 = 0x0000_00ff;
const MAX_FRAME_BYTES: usize = 128 * 1024 * 1024;

fn connection_failed(e: ConnectionError) -> SpectrumError {
    SpectrumError::new(
        ErrorKind::Unsupported,
        format!("the X connection failed: {e}"),
    )
}

fn reply_failed(e: ReplyError) -> SpectrumError {
    match e {
        ReplyError::ConnectionError(c) => connection_failed(c),
        ReplyError::X11Error(x) => match x.error_kind {
            XErrorKind::Window | XErrorKind::Drawable => SpectrumError::new(
                ErrorKind::StaleReference,
                "the observed window no longer exists",
            ),
            XErrorKind::Access => SpectrumError::new(
                ErrorKind::PermissionDenied,
                "the X server denied access to the window contents",
            ),
            XErrorKind::Match => SpectrumError::new(
                ErrorKind::Unsupported,
                "the window is not viewable (unmapped, or the region is outside the window)",
            ),
            other => SpectrumError::new(
                ErrorKind::Unsupported,
                format!("the X server reported an error: {other:?}"),
            ),
        },
    }
}

fn connect_failed(e: ConnectError) -> SpectrumError {
    match e {
        ConnectError::SetupAuthenticate(_) | ConnectError::SetupFailed(_) => SpectrumError::new(
            ErrorKind::PermissionDenied,
            "the X server refused the connection",
        ),
        other => SpectrumError::new(
            ErrorKind::Unsupported,
            format!("cannot connect to the X display: {other}"),
        ),
    }
}

/// Connects to exactly `display` with the given X authorization, ignoring `DISPLAY` and
/// the `XAUTHORITY` file. Returns the connection and the screen number.
pub(crate) fn connect_with_auth(
    display: &str,
    auth_name: &[u8],
    auth_data: &[u8],
) -> Result<(RustConnection, usize), SpectrumError> {
    use x11rb::reexports::x11rb_protocol::parse_display::parse_display;
    use x11rb::rust_connection::DefaultStream;

    let parsed = parse_display(Some(display)).map_err(|e| {
        SpectrumError::new(
            ErrorKind::Unsupported,
            format!("cannot parse the X display name: {e}"),
        )
    })?;
    let screen = usize::from(parsed.screen);
    let mut failure = None;
    for address in parsed.connect_instruction() {
        match DefaultStream::connect(&address) {
            Ok((stream, _)) => {
                let conn = RustConnection::connect_to_stream_with_auth_info(
                    stream,
                    screen,
                    auth_name.to_vec(),
                    auth_data.to_vec(),
                )
                .map_err(connect_failed)?;
                if conn.setup().roots.len() <= screen {
                    return Err(SpectrumError::new(
                        ErrorKind::Unsupported,
                        "the X display has no such screen",
                    ));
                }
                return Ok((conn, screen));
            }
            Err(e) => failure = Some(e),
        }
    }
    Err(SpectrumError::new(
        ErrorKind::Unsupported,
        format!(
            "cannot connect to the X display: {}",
            failure.map_or_else(|| "no address".to_owned(), |e| e.to_string())
        ),
    ))
}

fn unsupported_layout(why: impl Into<String>) -> SpectrumError {
    SpectrumError::new(
        ErrorKind::Unsupported,
        format!("unsupported X11 pixel layout: {}", why.into()),
    )
}

fn check_image_order(order: ImageOrder) -> Result<(), SpectrumError> {
    if u8::from(order) != u8::from(ImageOrder::LSB_FIRST) {
        return Err(unsupported_layout("big-endian image byte order"));
    }
    Ok(())
}

fn checked_image_layout(
    width: u16,
    height: u16,
    bits_per_pixel: usize,
    scanline_pad_bits: usize,
) -> Result<(usize, usize, usize), SpectrumError> {
    if !matches!(bits_per_pixel, 24 | 32) {
        return Err(unsupported_layout("expected 24 or 32 bits per pixel"));
    }
    if !matches!(scanline_pad_bits, 8 | 16 | 32) {
        return Err(unsupported_layout(
            "scanline padding must be 8, 16, or 32 bits",
        ));
    }

    let width = usize::from(width);
    let height = usize::from(height);
    let row_bits = width
        .checked_mul(bits_per_pixel)
        .ok_or_else(oversized_frame)?;
    let stride_bits = row_bits
        .div_ceil(scanline_pad_bits)
        .checked_mul(scanline_pad_bits)
        .ok_or_else(oversized_frame)?;
    if stride_bits % 8 != 0 {
        return Err(unsupported_layout("scanline padding is not byte-aligned"));
    }
    let stride = stride_bits / 8;
    let reply_bytes = stride.checked_mul(height).ok_or_else(oversized_frame)?;
    let protocol_reply_bytes = checked_x11_reply_data_bytes(reply_bytes)?;
    let pixel_bytes = width
        .checked_mul(height)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(oversized_frame)?;
    if protocol_reply_bytes > MAX_FRAME_BYTES || pixel_bytes > MAX_FRAME_BYTES {
        return Err(oversized_frame());
    }
    Ok((stride, reply_bytes, pixel_bytes))
}

fn checked_x11_reply_data_bytes(image_bytes: usize) -> Result<usize, SpectrumError> {
    image_bytes
        .checked_add(3)
        .map(|bytes| bytes & !3)
        .ok_or_else(oversized_frame)
}

fn convert_image_rows(
    data: &[u8],
    width: u16,
    height: u16,
    bits_per_pixel: usize,
    stride: usize,
    reply_bytes: usize,
    pixel_bytes: usize,
) -> Result<Vec<u8>, SpectrumError> {
    let protocol_reply_bytes = checked_x11_reply_data_bytes(reply_bytes)?;
    if data.len() > MAX_FRAME_BYTES {
        return Err(oversized_frame());
    }
    if data.len() < protocol_reply_bytes {
        return Err(unsupported_layout("the server returned a short image"));
    }
    if data.len() > protocol_reply_bytes {
        return Err(unsupported_layout(
            "the server returned an unexpected image length",
        ));
    }

    let width = usize::from(width);
    let height = usize::from(height);
    let packed_row_bytes = width
        .checked_mul(bits_per_pixel / 8)
        .ok_or_else(oversized_frame)?;
    let expected_pixel_bytes = width
        .checked_mul(height)
        .and_then(|count| count.checked_mul(4))
        .ok_or_else(oversized_frame)?;
    if stride < packed_row_bytes || pixel_bytes != expected_pixel_bytes {
        return Err(unsupported_layout("inconsistent image row layout"));
    }

    let mut pixels = Vec::new();
    pixels.try_reserve_exact(pixel_bytes).map_err(|_| {
        SpectrumError::new(
            ErrorKind::QuotaExceeded,
            "could not allocate the bounded X11 frame buffer",
        )
    })?;
    pixels.resize(pixel_bytes, 0);
    let output_row_bytes = width * 4;
    for y in 0..height {
        let source = y * stride;
        let destination = y * output_row_bytes;
        let source_row = &data[source..source + packed_row_bytes];
        let destination_row = &mut pixels[destination..destination + output_row_bytes];
        match bits_per_pixel {
            24 => {
                let (source_pixels, _) = source_row.as_chunks::<3>();
                let (destination_pixels, _) = destination_row.as_chunks_mut::<4>();
                for (source_pixel, destination_pixel) in
                    source_pixels.iter().zip(destination_pixels.iter_mut())
                {
                    destination_pixel.copy_from_slice(&[
                        source_pixel[0],
                        source_pixel[1],
                        source_pixel[2],
                        255,
                    ]);
                }
            }
            32 => {
                destination_row.copy_from_slice(source_row);
                let (pixels, _) = destination_row.as_chunks_mut::<4>();
                for pixel in pixels {
                    pixel[3] = 255;
                }
            }
            _ => return Err(unsupported_layout("expected 24 or 32 bits per pixel")),
        }
    }
    Ok(pixels)
}

fn oversized_frame() -> SpectrumError {
    SpectrumError::new(
        ErrorKind::QuotaExceeded,
        "X11 frame exceeds the 128 MiB raw-frame limit",
    )
}

/// Captures one X11 window, or the whole screen (the root window).
pub struct X11Source {
    conn: RustConnection,
    window: Window,
    bits_per_pixel: usize,
    scanline_pad_bits: usize,
    surface: Surface,
    origin: Instant,
    next_id: FrameId,
    /// As found by the last poll.
    visibility: Visibility,
}

impl X11Source {
    /// Captures the whole screen of `display` (default display if `None`).
    pub fn connect_screen(display: Option<&str>) -> Result<Self, SpectrumError> {
        let (conn, screen) = RustConnection::connect(display).map_err(connect_failed)?;
        let root = conn.setup().roots[screen].root;
        Self::from_connection(conn, root)
    }

    /// Captures the whole screen of `display`, authenticating with the given X
    /// authorization instead of the `XAUTHORITY` file. Used for a runtime-owned server.
    pub(crate) fn connect_screen_with_auth(
        display: &str,
        auth_name: &[u8],
        auth_data: &[u8],
    ) -> Result<Self, SpectrumError> {
        let (conn, screen) = connect_with_auth(display, auth_name, auth_data)?;
        let root = conn.setup().roots[screen].root;
        Self::from_connection(conn, root)
    }

    /// Captures an existing window by its X11 id. Only the selected window is read.
    pub fn connect_window(display: Option<&str>, window: u32) -> Result<Self, SpectrumError> {
        let (conn, _) = RustConnection::connect(display).map_err(connect_failed)?;
        Self::from_connection(conn, window)
    }

    fn from_connection(conn: RustConnection, window: Window) -> Result<Self, SpectrumError> {
        let geometry = conn
            .get_geometry(window)
            .map_err(connection_failed)?
            .reply()
            .map_err(reply_failed)?;
        let attributes = conn
            .get_window_attributes(window)
            .map_err(connection_failed)?
            .reply()
            .map_err(reply_failed)?;
        let (bits_per_pixel, scanline_pad_bits) =
            check_layout(&conn, geometry.depth, attributes.visual)?;

        Ok(Self {
            conn,
            window,
            bits_per_pixel,
            scanline_pad_bits,
            surface: Surface {
                id: SurfaceId(u64::from(window)),
                generation: Generation(1),
                width: u32::from(geometry.width),
                height: u32::from(geometry.height),
                format: PixelFormat::Bgra8,
                capabilities: Capabilities {
                    delivery: Delivery::Polled,
                    time_source: TimeSource::Receive,
                },
            },
            origin: Instant::now(),
            next_id: FrameId(1),
            visibility: Visibility::Unknown,
        })
    }
}

/// Validates the pixel layout and returns bits-per-pixel and scanline padding.
fn check_layout(
    conn: &RustConnection,
    depth: u8,
    visual: u32,
) -> Result<(usize, usize), SpectrumError> {
    if depth != 24 {
        return Err(unsupported_layout(format!("depth {depth}, expected 24")));
    }
    let setup = conn.setup();
    check_image_order(setup.image_byte_order)?;
    let format = setup
        .pixmap_formats
        .iter()
        .find(|f| f.depth == depth)
        .ok_or_else(|| unsupported_layout("no pixmap format for depth 24"))?;
    if !matches!(format.bits_per_pixel, 24 | 32) {
        return Err(unsupported_layout(format!(
            "{} bits per pixel, expected 24 or 32",
            format.bits_per_pixel
        )));
    }
    let visual = setup
        .roots
        .iter()
        .flat_map(|s| &s.allowed_depths)
        .flat_map(|d| &d.visuals)
        .find(|v| v.visual_id == visual)
        .ok_or_else(|| unsupported_layout("the window has no usable visual"))?;
    check_visual_layout(
        visual.class,
        (visual.red_mask, visual.green_mask, visual.blue_mask),
    )?;
    Ok((
        usize::from(format.bits_per_pixel),
        usize::from(format.scanline_pad),
    ))
}

fn check_visual_layout(class: VisualClass, masks: (u32, u32, u32)) -> Result<(), SpectrumError> {
    if u8::from(class) != u8::from(VisualClass::TRUE_COLOR) {
        return Err(unsupported_layout("visual class is not TrueColor"));
    }
    if masks != (RED_MASK, GREEN_MASK, BLUE_MASK) {
        return Err(unsupported_layout("non-standard color masks"));
    }
    Ok(())
}

impl X11Source {
    /// Whether the window can be read now. A hidden window is paused, not broken.
    fn viewable(&mut self) -> Result<bool, SpectrumError> {
        let attributes = self
            .conn
            .get_window_attributes(self.window)
            .map_err(connection_failed)?
            .reply()
            .map_err(reply_failed)?;
        let viewable = attributes.map_state == MapState::VIEWABLE;
        self.visibility = if viewable {
            Visibility::Visible
        } else {
            Visibility::Hidden
        };
        Ok(viewable)
    }
}

impl CaptureSource for X11Source {
    fn surface(&self) -> &Surface {
        &self.surface
    }

    fn now(&self) -> MonotonicNanos {
        MonotonicNanos(u64::try_from(self.origin.elapsed().as_nanos()).unwrap_or(u64::MAX))
    }

    fn visibility(&self) -> Visibility {
        self.visibility
    }

    fn poll_frame(&mut self) -> Result<Option<Frame>, SpectrumError> {
        // A resize between the geometry query and the image request makes GetImage
        // fail with BadMatch. Retry once with fresh geometry before giving up.
        for _ in 0..2 {
            if !self.viewable()? {
                return Ok(None);
            }
            let geometry = self
                .conn
                .get_geometry(self.window)
                .map_err(connection_failed)?
                .reply()
                .map_err(reply_failed)?;
            let (width, height) = (geometry.width, geometry.height);
            if width == 0 || height == 0 {
                return Err(SpectrumError::new(
                    ErrorKind::Unsupported,
                    "the window has no visible area",
                ));
            }
            // Refuse oversized geometry before GetImage can allocate its reply buffer.
            let (stride, reply_bytes, pixel_bytes) =
                checked_image_layout(width, height, self.bits_per_pixel, self.scanline_pad_bits)?;

            let image = match self
                .conn
                .get_image(
                    ImageFormat::Z_PIXMAP,
                    self.window,
                    0,
                    0,
                    width,
                    height,
                    u32::MAX,
                )
                .map_err(connection_failed)?
                .reply()
            {
                Ok(image) => image,
                Err(ReplyError::X11Error(x)) if x.error_kind == XErrorKind::Match => {
                    // Hidden between the check and the read, or resized: the next
                    // iteration tells them apart.
                    continue;
                }
                Err(e) => return Err(reply_failed(e)),
            };

            let pixels = convert_image_rows(
                &image.data,
                width,
                height,
                self.bits_per_pixel,
                stride,
                reply_bytes,
                pixel_bytes,
            )?;

            if (u32::from(width), u32::from(height)) != (self.surface.width, self.surface.height) {
                self.surface.width = u32::from(width);
                self.surface.height = u32::from(height);
                self.surface.generation = self.surface.generation.next();
            }
            let id = self.next_id;
            self.next_id = id.next();
            let captured_at = self.now().0;
            return Ok(Some(Frame {
                meta: FrameMeta {
                    id,
                    surface: self.surface.id,
                    generation: self.surface.generation,
                    captured_at: MonotonicNanos(captured_at),
                    time_source: TimeSource::Receive,
                },
                width: u32::from(width),
                height: u32::from(height),
                format: PixelFormat::Bgra8,
                pixels,
            }));
        }
        Err(SpectrumError::new(
            ErrorKind::Unsupported,
            "the window kept changing size while it was being read",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{TestWindow, XvfbServer};
    use super::*;
    use crate::conformance::check_frames;

    const GRAY_BLUE: u32 = 0x0033_6699;
    /// `GRAY_BLUE` as BGRA bytes.
    const GRAY_BLUE_BGRA: [u8; 4] = [0x99, 0x66, 0x33, 0xff];

    #[test]
    fn frame_geometry_is_bounded_before_image_readback() {
        let exact_limit = checked_image_layout(8192, 4096, 32, 32).unwrap();
        assert_eq!(exact_limit, (8192 * 4, MAX_FRAME_BYTES, MAX_FRAME_BYTES));

        let too_large = checked_image_layout(8192, 4097, 32, 32).unwrap_err();
        assert_eq!(too_large.kind(), ErrorKind::QuotaExceeded);
    }

    #[test]
    fn scanline_padding_is_included_in_the_readback_bound() {
        assert_eq!(checked_image_layout(3, 1, 24, 8).unwrap().0, 9);
        assert_eq!(checked_image_layout(3, 1, 24, 16).unwrap().0, 10);
        assert_eq!(checked_image_layout(3, 1, 24, 32).unwrap().0, 12);
        assert_eq!(
            checked_image_layout(3, 1, 24, 64).unwrap_err().kind(),
            ErrorKind::Unsupported
        );
    }

    #[test]
    fn get_image_reply_accepts_only_required_protocol_padding() {
        let layout = checked_image_layout(3, 1, 24, 8).unwrap();
        assert_eq!(layout, (9, 9, 12));
        assert_eq!(checked_x11_reply_data_bytes(layout.1).unwrap(), 12);

        let padded = [1, 2, 3, 4, 5, 6, 7, 8, 9, 0xee, 0xee, 0xee];
        assert_eq!(
            convert_image_rows(&padded, 3, 1, 24, layout.0, layout.1, layout.2).unwrap(),
            [1, 2, 3, 255, 4, 5, 6, 255, 7, 8, 9, 255]
        );
        assert_eq!(
            convert_image_rows(&padded[..9], 3, 1, 24, layout.0, layout.1, layout.2)
                .unwrap_err()
                .kind(),
            ErrorKind::Unsupported
        );

        let mut excessive = padded.to_vec();
        excessive.push(0xff);
        assert_eq!(
            convert_image_rows(&excessive, 3, 1, 24, layout.0, layout.1, layout.2)
                .unwrap_err()
                .kind(),
            ErrorKind::Unsupported
        );
    }

    #[test]
    fn converts_padded_24_bit_rows_to_opaque_bgra() {
        let layout = checked_image_layout(3, 2, 24, 32).unwrap();
        assert_eq!(layout, (12, 24, 24));
        let data = [
            1, 2, 3, 4, 5, 6, 7, 8, 9, 0xee, 0xee, 0xee, 10, 11, 12, 13, 14, 15, 16, 17, 18, 0xdd,
            0xdd, 0xdd,
        ];

        let pixels = convert_image_rows(&data, 3, 2, 24, layout.0, layout.1, layout.2).unwrap();
        assert_eq!(
            pixels,
            [
                1, 2, 3, 255, 4, 5, 6, 255, 7, 8, 9, 255, 10, 11, 12, 255, 13, 14, 15, 255, 16, 17,
                18, 255,
            ]
        );

        let legacy = checked_image_layout(3, 1, 32, 32).unwrap();
        let legacy_pixels = convert_image_rows(
            &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12],
            3,
            1,
            32,
            legacy.0,
            legacy.1,
            legacy.2,
        )
        .unwrap();
        assert_eq!(legacy_pixels, [1, 2, 3, 255, 5, 6, 7, 255, 9, 10, 11, 255]);
    }

    #[test]
    fn rejects_non_truecolor_visuals_and_unexpected_masks() {
        let masks = (RED_MASK, GREEN_MASK, BLUE_MASK);
        assert!(check_visual_layout(VisualClass::TRUE_COLOR, masks).is_ok());
        assert_eq!(
            check_visual_layout(VisualClass::DIRECT_COLOR, masks)
                .unwrap_err()
                .kind(),
            ErrorKind::Unsupported
        );
        assert_eq!(
            check_visual_layout(VisualClass::TRUE_COLOR, (BLUE_MASK, GREEN_MASK, RED_MASK))
                .unwrap_err()
                .kind(),
            ErrorKind::Unsupported
        );
    }

    #[test]
    fn rejects_big_endian_image_order() {
        assert!(check_image_order(ImageOrder::LSB_FIRST).is_ok());
        assert_eq!(
            check_image_order(ImageOrder::MSB_FIRST).unwrap_err().kind(),
            ErrorKind::Unsupported
        );
    }

    fn pixel(f: &Frame, x: usize, y: usize) -> [u8; 4] {
        let i = (y * f.width as usize + x) * 4;
        [
            f.pixels[i],
            f.pixels[i + 1],
            f.pixels[i + 2],
            f.pixels[i + 3],
        ]
    }

    #[test]
    fn captures_window_pixels_as_opaque_bgra() {
        let Some(xvfb) = XvfbServer::start(64, 64) else {
            return;
        };
        let win = TestWindow::create(xvfb.display(), 8, 8, 32, 24, GRAY_BLUE);
        let mut source = X11Source::connect_window(Some(xvfb.display()), win.id()).unwrap();

        let caps = source.surface().capabilities;
        assert_eq!(caps.delivery, Delivery::Polled);
        assert_eq!(caps.time_source, TimeSource::Receive);

        let frame = source.poll_frame().unwrap().unwrap();
        assert_eq!((frame.width, frame.height), (32, 24));
        assert_eq!(frame.format, PixelFormat::Bgra8);
        assert_eq!(frame.meta.time_source, TimeSource::Receive);
        assert_eq!(pixel(&frame, 0, 0), GRAY_BLUE_BGRA);
        assert_eq!(pixel(&frame, 31, 23), GRAY_BLUE_BGRA);
    }

    #[test]
    fn sees_a_change_in_a_region_and_nowhere_else() {
        let Some(xvfb) = XvfbServer::start(64, 64) else {
            return;
        };
        let win = TestWindow::create(xvfb.display(), 0, 0, 32, 32, GRAY_BLUE);
        let mut source = X11Source::connect_window(Some(xvfb.display()), win.id()).unwrap();
        let before = source.poll_frame().unwrap().unwrap();

        win.fill_rect(10, 10, 4, 4, 0x00ff_0000);
        let after = source.poll_frame().unwrap().unwrap();

        assert_eq!(pixel(&before, 10, 10), GRAY_BLUE_BGRA);
        assert_eq!(pixel(&after, 10, 10), [0x00, 0x00, 0xff, 0xff]);
        assert_eq!(pixel(&after, 13, 13), [0x00, 0x00, 0xff, 0xff]);
        assert_eq!(pixel(&after, 14, 14), GRAY_BLUE_BGRA);
        assert_eq!(pixel(&after, 9, 9), GRAY_BLUE_BGRA);
        assert!(after.meta.id > before.meta.id);
        assert!(after.meta.captured_at >= before.meta.captured_at);
    }

    #[test]
    fn passes_the_conformance_checks() {
        let Some(xvfb) = XvfbServer::start(64, 64) else {
            return;
        };
        let win = TestWindow::create(xvfb.display(), 0, 0, 40, 30, GRAY_BLUE);
        let mut source = X11Source::connect_window(Some(xvfb.display()), win.id()).unwrap();
        // Polled delivery: every poll yields a frame.
        assert_eq!(check_frames(&mut source, 5), Ok(5));
    }

    #[test]
    fn a_resize_bumps_the_generation_and_keeps_ids_increasing() {
        let Some(xvfb) = XvfbServer::start(64, 64) else {
            return;
        };
        let win = TestWindow::create(xvfb.display(), 0, 0, 32, 32, GRAY_BLUE);
        let mut source = X11Source::connect_window(Some(xvfb.display()), win.id()).unwrap();
        let a = source.poll_frame().unwrap().unwrap();

        win.resize(48, 16);
        let b = source.poll_frame().unwrap().unwrap();

        assert_eq!((b.width, b.height), (48, 16));
        assert_eq!(b.meta.generation, a.meta.generation.next());
        assert_eq!(source.surface().generation, b.meta.generation);
        assert!(b.meta.id > a.meta.id);
        assert_eq!(check_frames(&mut source, 3), Ok(3));
    }

    #[test]
    fn a_destroyed_window_is_reported_as_stale() {
        let Some(xvfb) = XvfbServer::start(64, 64) else {
            return;
        };
        let win = TestWindow::create(xvfb.display(), 0, 0, 32, 32, GRAY_BLUE);
        let mut source = X11Source::connect_window(Some(xvfb.display()), win.id()).unwrap();
        source.poll_frame().unwrap().unwrap();

        win.destroy();
        let err = source.poll_frame().unwrap_err();
        assert_eq!(err.kind(), ErrorKind::StaleReference);
    }

    #[test]
    fn captures_the_whole_screen() {
        let Some(xvfb) = XvfbServer::start(64, 48) else {
            return;
        };
        let mut source = X11Source::connect_screen(Some(xvfb.display())).unwrap();
        let frame = source.poll_frame().unwrap().unwrap();
        assert_eq!((frame.width, frame.height), (64, 48));
        assert_eq!(check_frames(&mut source, 3), Ok(3));
    }

    #[test]
    fn an_unknown_window_is_stale_not_a_crash() {
        let Some(xvfb) = XvfbServer::start(64, 64) else {
            return;
        };
        let err = X11Source::connect_window(Some(xvfb.display()), 0x7fff_ffff)
            .err()
            .unwrap();
        assert_eq!(err.kind(), ErrorKind::StaleReference);
    }

    #[test]
    fn a_16_bit_screen_is_unsupported_not_misread() {
        let Some(xvfb) = XvfbServer::start_with_depth(64, 64, 16) else {
            return;
        };
        let win = TestWindow::create(xvfb.display(), 0, 0, 32, 32, 0);
        let err = X11Source::connect_window(Some(xvfb.display()), win.id())
            .err()
            .unwrap();
        assert_eq!(err.kind(), ErrorKind::Unsupported);
        assert!(err.detail().contains("depth 16"), "{}", err.detail());
    }

    #[test]
    fn an_unmapped_window_pauses_and_resumes_instead_of_ending() {
        let Some(xvfb) = XvfbServer::start(64, 64) else {
            return;
        };
        let win = TestWindow::create(xvfb.display(), 0, 0, 32, 32, GRAY_BLUE);
        let mut source = X11Source::connect_window(Some(xvfb.display()), win.id()).unwrap();
        let before = source.poll_frame().unwrap().unwrap();

        // Hidden: no frame, and no error either. The window still exists, so the
        // session must not end (Windows behaves the same, see the probes).
        assert_eq!(source.visibility(), Visibility::Visible);
        win.unmap();
        for _ in 0..3 {
            assert!(source.poll_frame().unwrap().is_none());
        }
        assert_eq!(source.visibility(), Visibility::Hidden);
        assert!(source.now() >= before.meta.captured_at);

        // Shown again: frames resume with the current content.
        win.map();
        win.fill(0x00ff_0000);
        let after = source.poll_frame().unwrap().unwrap();
        assert_eq!(source.visibility(), Visibility::Visible);
        assert_eq!(pixel(&after, 0, 0), [0x00, 0x00, 0xff, 0xff]);
        assert!(after.meta.id > before.meta.id);
        assert_eq!(after.meta.generation, before.meta.generation);
    }

    #[test]
    fn a_destroyed_window_is_still_a_stale_reference() {
        let Some(xvfb) = XvfbServer::start(64, 64) else {
            return;
        };
        let win = TestWindow::create(xvfb.display(), 0, 0, 32, 32, GRAY_BLUE);
        let mut source = X11Source::connect_window(Some(xvfb.display()), win.id()).unwrap();
        source.poll_frame().unwrap().unwrap();
        win.destroy();
        let err = source.poll_frame().unwrap_err();
        assert_eq!(err.kind(), ErrorKind::StaleReference);
    }

    #[test]
    fn an_unreachable_display_is_unsupported() {
        let err = X11Source::connect_screen(Some(":9999")).err().unwrap();
        assert_eq!(err.kind(), ErrorKind::Unsupported);
    }
}
