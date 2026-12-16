//! Measures where a capture pump's time goes on a 1920x1080 display whose only change is
//! a 240x40 clock, with synthetic frames (no capture, no input). Run with
//! `cargo run --release -p spectrum-runtime --example pump_cost`.
//!
//! The frame is built before each timed pump, so the time is what `Session::pump` costs
//! the capture worker's thread while it holds the session lock: diffing against the
//! previous frame, the history and the lease pool. A real WGC backend also copies the
//! frame out of the GPU, on its own callback thread; that is not measured here.
use spectrum_contracts::{
    Capabilities, Delivery, Frame, FrameId, FrameMeta, Generation, MonotonicNanos, PixelFormat,
    SpectrumError, Surface, SurfaceId, TimeSource,
};
use spectrum_horizon::CaptureSource;
use spectrum_runtime::{Session, SessionConfig};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const WIDTH: u32 = 1920;
const HEIGHT: u32 = 1080;
const FRAME_NS: u64 = 16_666_667;

struct Prepared {
    clock: Arc<Mutex<u64>>,
    next: Arc<Mutex<Option<Frame>>>,
    surface: Surface,
}

impl CaptureSource for Prepared {
    fn surface(&self) -> &Surface {
        &self.surface
    }
    fn now(&self) -> MonotonicNanos {
        MonotonicNanos(*self.clock.lock().unwrap())
    }
    fn poll_frame(&mut self) -> Result<Option<Frame>, SpectrumError> {
        Ok(self.next.lock().unwrap().take())
    }
}

fn frame(template: &[u8], id: u64) -> Frame {
    let mut pixels = template.to_vec();
    // A clock at 128,120, 240x40, redrawn with a different value every frame.
    for y in 120..160usize {
        for x in 128..368usize {
            let i = (y * WIDTH as usize + x) * 4;
            pixels[i] = (id as u8).wrapping_mul(31).wrapping_add(x as u8);
        }
    }
    Frame {
        meta: FrameMeta {
            id: FrameId(id),
            surface: SurfaceId(1),
            generation: Generation(1),
            captured_at: MonotonicNanos(id * FRAME_NS),
            time_source: TimeSource::Capture,
        },
        width: WIDTH,
        height: HEIGHT,
        format: PixelFormat::Bgra8,
        pixels,
    }
}

fn summary(name: &str, mut samples: Vec<Duration>) {
    samples.sort_unstable();
    let at = |q: f64| samples[((samples.len() - 1) as f64 * q).round() as usize];
    println!(
        "{name}: n={} p50={:.2} ms p95={:.2} ms max={:.2} ms",
        samples.len(),
        at(0.5).as_secs_f64() * 1e3,
        at(0.95).as_secs_f64() * 1e3,
        samples.last().unwrap().as_secs_f64() * 1e3
    );
}

fn main() {
    let frames: u64 = std::env::args()
        .nth(1)
        .and_then(|n| n.parse().ok())
        .unwrap_or(600);
    let template: Vec<u8> = (0..WIDTH as usize * HEIGHT as usize * 4)
        .map(|i| (i % 251) as u8)
        .collect();
    let clock = Arc::new(Mutex::new(0));
    let next = Arc::new(Mutex::new(None));
    let source = Prepared {
        clock: Arc::clone(&clock),
        next: Arc::clone(&next),
        surface: Surface {
            id: SurfaceId(1),
            generation: Generation(1),
            width: WIDTH,
            height: HEIGHT,
            format: PixelFormat::Bgra8,
            capabilities: Capabilities {
                delivery: Delivery::ChangeDriven,
                time_source: TimeSource::Capture,
            },
        },
    };
    let mut session = Session::attach(source, SessionConfig::default());

    let mut pumps = Vec::new();
    let mut diffs = Vec::new();
    let mut previous: Option<Frame> = None;
    for id in 1..=frames {
        let f = frame(&template, id);
        if let Some(prev) = &previous {
            let started = Instant::now();
            std::hint::black_box(spectrum_photon::diff_tiles(prev, &f, 64).unwrap());
            diffs.push(started.elapsed());
        }
        previous = Some(f.clone());
        *clock.lock().unwrap() = id * FRAME_NS;
        *next.lock().unwrap() = Some(f);
        let started = Instant::now();
        session.pump().unwrap();
        pumps.push(started.elapsed());
    }
    // The first frames fill the pixel history; report the steady state separately.
    let steady = pumps.split_off(pumps.len().min(60));
    summary("pump, first 60 frames", pumps);
    summary("pump, steady state", steady);
    summary("diff_tiles alone", diffs);

    // What a wait's poll costs while it holds the lock: an action sent 2 s before the
    // newest frame, so 2 s of history after its baseline and 2 s of lookback before it.
    let newest = frames;
    let before = FrameId(newest.saturating_sub(120).max(1));
    let sent = MonotonicNanos(before.0 * FRAME_NS + 1);
    let mut responses = Vec::new();
    let mut outside = Vec::new();
    for _ in 0..50 {
        let started = Instant::now();
        std::hint::black_box(
            session
                .response_to(before, sent, None, 300_000_000)
                .unwrap(),
        );
        responses.push(started.elapsed());
        let started = Instant::now();
        std::hint::black_box(
            session
                .response_outside_prior_activity(before, sent, 300_000_000, 2_000_000_000)
                .unwrap(),
        );
        outside.push(started.elapsed());
    }
    summary("response_to, 120 frames after baseline", responses);
    summary("response_outside_prior_activity", outside);
    let history = session.diagnostics().history;
    println!("history after run: {history:?}");
}
