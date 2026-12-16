//! Contract checks every capture backend must pass, including the synthetic one.
//! Backends run the same checks so differences show up as declared capabilities,
//! not as silent behavior changes.

use spectrum_contracts::{FrameId, MonotonicNanos};

use crate::CaptureSource;

/// Polls `max_polls` times and validates every frame received. Returns how many
/// frames were checked, or a description of the first violation.
///
/// Checks: surface and generation match the source at poll time, dimensions and
/// format match, pixel buffer length matches, frame ids strictly increase, frame
/// timestamps do not go backwards, and `now()` neither goes backwards nor runs
/// behind a delivered frame. Receiving fewer frames than polls is valid (a
/// change-driven source is silent on a static screen).
pub fn check_frames<S: CaptureSource>(source: &mut S, max_polls: usize) -> Result<usize, String> {
    let mut last_id: Option<FrameId> = None;
    let mut last_time: Option<MonotonicNanos> = None;
    let mut last_now: Option<MonotonicNanos> = None;
    let mut checked = 0;

    for poll in 0..max_polls {
        let now = source.now();
        if last_now.is_some_and(|prev| now < prev) {
            return Err(format!("poll {poll}: now() went backwards"));
        }
        last_now = Some(now);

        let frame = match source.poll_frame() {
            Ok(Some(f)) => f,
            Ok(None) => continue,
            Err(e) => return Err(format!("poll {poll}: backend error: {e}")),
        };
        let surface = source.surface();

        if frame.meta.surface != surface.id {
            return Err(format!("poll {poll}: frame belongs to another surface"));
        }
        if frame.meta.generation != surface.generation {
            return Err(format!(
                "poll {poll}: frame generation differs from surface"
            ));
        }
        if (frame.width, frame.height) != (surface.width, surface.height) {
            return Err(format!("poll {poll}: frame dimensions differ from surface"));
        }
        if frame.format != surface.format {
            return Err(format!("poll {poll}: frame format differs from surface"));
        }
        if frame.expected_len() != Some(frame.pixels.len()) {
            return Err(format!("poll {poll}: pixel buffer length is wrong"));
        }
        if last_id.is_some_and(|prev| frame.meta.id <= prev) {
            return Err(format!("poll {poll}: frame id did not increase"));
        }
        if last_time.is_some_and(|prev| frame.meta.captured_at < prev) {
            return Err(format!("poll {poll}: timestamp went backwards"));
        }

        // `now` is the clock the runtime expires history by: it must not run behind
        // the frames the source has already delivered.
        if source.now() < frame.meta.captured_at {
            return Err(format!(
                "poll {poll}: now() is earlier than the frame it just delivered"
            ));
        }

        last_id = Some(frame.meta.id);
        last_time = Some(frame.meta.captured_at);
        checked += 1;
    }
    Ok(checked)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::synthetic::SyntheticSource;
    use spectrum_contracts::{Delivery, Frame, FrameId, Generation, SpectrumError, Surface};

    #[derive(Clone, Copy)]
    enum Fault {
        ShortBuffer,
        OverflowDimensions,
        RepeatedId,
        WrongGeneration,
    }

    /// Wraps a synthetic source and corrupts what it delivers.
    struct Faulty {
        inner: SyntheticSource,
        fault: Fault,
        surface: Surface,
    }

    impl CaptureSource for Faulty {
        fn surface(&self) -> &Surface {
            &self.surface
        }

        fn now(&self) -> MonotonicNanos {
            self.inner.now()
        }

        fn poll_frame(&mut self) -> Result<Option<Frame>, SpectrumError> {
            let mut frame = self.inner.poll_frame()?;
            if let Some(f) = frame.as_mut() {
                match self.fault {
                    Fault::ShortBuffer => {
                        f.pixels.pop();
                    }
                    Fault::OverflowDimensions => {
                        f.width = u32::MAX;
                        f.height = u32::MAX;
                        f.pixels.clear();
                    }
                    Fault::RepeatedId => f.meta.id = FrameId(1),
                    Fault::WrongGeneration => f.meta.generation = Generation(99),
                }
            }
            Ok(frame)
        }
    }

    #[test]
    fn checker_rejects_each_violation() {
        for fault in [
            Fault::ShortBuffer,
            Fault::OverflowDimensions,
            Fault::RepeatedId,
            Fault::WrongGeneration,
        ] {
            let mut s = Faulty {
                inner: SyntheticSource::new(4, 4, Delivery::Polled),
                fault,
                surface: Surface {
                    width: if matches!(fault, Fault::OverflowDimensions) {
                        u32::MAX
                    } else {
                        4
                    },
                    height: if matches!(fault, Fault::OverflowDimensions) {
                        u32::MAX
                    } else {
                        4
                    },
                    ..SyntheticSource::new(4, 4, Delivery::Polled)
                        .surface()
                        .clone()
                },
            };
            assert!(check_frames(&mut s, 3).is_err());
        }
    }
}
