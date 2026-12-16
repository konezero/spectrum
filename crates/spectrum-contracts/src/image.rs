//! A copy of part of a retained frame, handed out in memory.

use crate::{Frame, FrameMeta, PixelFormat, Rect};

/// Pixels exactly as captured: never converted, scaled, interpolated or compressed,
/// so measurements on an image agree with measurements on the frame. `source` says
/// which frame it came from, including when it was captured and where that time
/// comes from, so an answer can cite its evidence and its uncertainty.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Image {
    pub source: FrameMeta,
    /// The copied area, in the source frame's own pixel coordinates.
    pub region: Rect,
    pub format: PixelFormat,
    /// Row-major, tightly packed (no row padding).
    pub pixels: Vec<u8>,
}

impl Image {
    pub fn width(&self) -> u32 {
        self.region.width
    }

    pub fn height(&self) -> u32 {
        self.region.height
    }
}

impl Frame {
    /// The whole frame as a region.
    pub fn bounds(&self) -> Rect {
        Rect {
            x: 0,
            y: 0,
            width: self.width,
            height: self.height,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FrameId, Generation, MonotonicNanos, SurfaceId, TimeSource};

    #[test]
    fn bounds_cover_the_whole_frame() {
        let f = Frame {
            meta: FrameMeta {
                id: FrameId(1),
                surface: SurfaceId(1),
                generation: Generation(1),
                captured_at: MonotonicNanos(0),
                time_source: TimeSource::Capture,
            },
            width: 5,
            height: 3,
            format: PixelFormat::Bgra8,
            pixels: vec![0; 60],
        };
        let b = f.bounds();
        assert_eq!((b.x, b.y, b.width, b.height), (0, 0, 5, 3));
    }
}
