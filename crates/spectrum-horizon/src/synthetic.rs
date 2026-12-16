//! Deterministic synthetic source for tests. Uses a simulated clock, never wall time.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use spectrum_contracts::{
    Capabilities, Delivery, Frame, FrameId, FrameMeta, Generation, MonotonicNanos, PixelFormat,
    SpectrumError, Surface, SurfaceId, TimeSource,
};

use crate::CaptureSource;

const TICK_NS: u64 = 33_333_333;

/// Controls a synthetic source's simulated clock and screen content. Cloning gives
/// another handle to the same state, so a test can let time pass or change the
/// screen after the source has been handed to a session.
#[derive(Clone)]
pub struct SyntheticControl {
    clock_ns: Arc<AtomicU64>,
    dirty: Arc<AtomicBool>,
}

impl SyntheticControl {
    fn new() -> Self {
        Self {
            clock_ns: Arc::new(AtomicU64::new(0)),
            // The first poll always has something to deliver.
            dirty: Arc::new(AtomicBool::new(true)),
        }
    }

    pub fn now(&self) -> MonotonicNanos {
        MonotonicNanos(self.clock_ns.load(Ordering::SeqCst))
    }

    /// Lets `nanos` pass without producing a frame (for example on a static screen).
    pub fn advance(&self, nanos: u64) {
        self.clock_ns.fetch_add(nanos, Ordering::SeqCst);
    }

    /// Simulates content changing. A change-driven source delivers a frame only after this.
    pub fn mark_changed(&self) {
        self.dirty.store(true, Ordering::SeqCst);
    }
}

pub struct SyntheticSource {
    surface: Surface,
    next_id: FrameId,
    control: SyntheticControl,
}

impl SyntheticSource {
    pub fn new(width: u32, height: u32, delivery: Delivery) -> Self {
        Self {
            surface: Surface {
                id: SurfaceId(1),
                generation: Generation(1),
                width,
                height,
                format: PixelFormat::Rgba8,
                capabilities: Capabilities {
                    delivery,
                    time_source: TimeSource::Capture,
                },
            },
            next_id: FrameId(1),
            control: SyntheticControl::new(),
        }
    }

    /// A handle to this source's clock and content, usable after the source is moved.
    pub fn control(&self) -> SyntheticControl {
        self.control.clone()
    }

    /// Simulate content changing. A change-driven source delivers a frame only after this.
    pub fn mark_changed(&mut self) {
        self.control.mark_changed();
    }

    /// Recreate the surface at a new size. Bumps the generation; frame ids keep increasing.
    pub fn resize(&mut self, width: u32, height: u32) {
        self.surface.width = width;
        self.surface.height = height;
        self.surface.generation = self.surface.generation.next();
        self.control.mark_changed();
    }
}

impl CaptureSource for SyntheticSource {
    fn surface(&self) -> &Surface {
        &self.surface
    }

    fn now(&self) -> MonotonicNanos {
        self.control.now()
    }

    fn poll_frame(&mut self) -> Result<Option<Frame>, SpectrumError> {
        let changed = self.control.dirty.swap(false, Ordering::SeqCst);
        if self.surface.capabilities.delivery == Delivery::ChangeDriven && !changed {
            return Ok(None);
        }

        let id = self.next_id;
        self.next_id = id.next();
        self.control.advance(TICK_NS);

        let len = self.surface.width as usize
            * self.surface.height as usize
            * self.surface.format.bytes_per_pixel();
        let mut pixels = vec![0u8; len];
        let (chunks, _) = pixels.as_chunks_mut::<4>();
        for px in chunks {
            px[0] = id.0 as u8;
            px[1] = (id.0 >> 8) as u8;
            px[2] = (id.0 >> 16) as u8;
            px[3] = 255;
        }

        Ok(Some(Frame {
            meta: FrameMeta {
                id,
                surface: self.surface.id,
                generation: self.surface.generation,
                captured_at: self.control.now(),
                time_source: TimeSource::Capture,
            },
            width: self.surface.width,
            height: self.surface.height,
            format: self.surface.format,
            pixels,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conformance::check_frames;

    #[test]
    fn change_driven_is_silent_until_changed() {
        let mut s = SyntheticSource::new(4, 4, Delivery::ChangeDriven);
        assert!(s.poll_frame().unwrap().is_some());
        assert!(s.poll_frame().unwrap().is_none());
        s.mark_changed();
        assert!(s.poll_frame().unwrap().is_some());
    }

    #[test]
    fn polled_delivers_every_poll() {
        let mut s = SyntheticSource::new(4, 4, Delivery::Polled);
        for _ in 0..3 {
            assert!(s.poll_frame().unwrap().is_some());
        }
    }

    #[test]
    fn resize_bumps_generation_and_keeps_ids_increasing() {
        let mut s = SyntheticSource::new(4, 4, Delivery::Polled);
        let a = s.poll_frame().unwrap().unwrap();
        s.resize(8, 2);
        let b = s.poll_frame().unwrap().unwrap();
        assert_eq!(b.meta.generation, a.meta.generation.next());
        assert!(b.meta.id > a.meta.id);
        assert_eq!((b.width, b.height), (8, 2));
    }

    #[test]
    fn passes_conformance_in_both_delivery_modes() {
        // A static change-driven source yields only its first frame; a polled one every poll.
        let mut change_driven = SyntheticSource::new(16, 9, Delivery::ChangeDriven);
        assert_eq!(check_frames(&mut change_driven, 10), Ok(1));
        let mut polled = SyntheticSource::new(16, 9, Delivery::Polled);
        assert_eq!(check_frames(&mut polled, 10), Ok(10));
    }

    #[test]
    fn conformance_survives_a_resize() {
        let mut s = SyntheticSource::new(8, 8, Delivery::Polled);
        assert_eq!(check_frames(&mut s, 3), Ok(3));
        s.resize(4, 4);
        assert_eq!(check_frames(&mut s, 3), Ok(3));
    }
}
