//! Pump one Spectrum session until the MCP server is dropped.
use spectrum_contracts::Delivery;
use spectrum_runtime::{Pump, Session};
use std::sync::{
    Arc, Mutex, MutexGuard,
    atomic::{AtomicBool, Ordering},
};
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// Time between pump ticks.
const TICK: Duration = Duration::from_millis(20);

/// Most frames one tick records from a change-driven source. WGC queues at most 4, so
/// this only bounds a tick if a backend queues more; the lock is released between frames.
const MAX_FRAMES_PER_TICK: usize = 16;

/// Records what the source has ready. A change-driven source (WGC) queues frames that
/// arrived since the last tick in a small bounded queue, so they are all taken now:
/// taking one per tick let a display repainting faster than one frame per tick (a
/// 240 Hz panel, a burst after an input) overflow the queue and lose frames. A polled
/// source reads the surface on every poll, so it is read once per tick as before.
fn pump_tick(session: &Mutex<Session>) {
    for _ in 0..MAX_FRAMES_PER_TICK {
        let mut session = session.lock().unwrap_or_else(|e| e.into_inner());
        let drain = session
            .surface()
            .is_ok_and(|surface| surface.capabilities.delivery == Delivery::ChangeDriven);
        match session.pump() {
            Ok(Pump::Recorded { .. } | Pump::Rejected(_)) if drain => {}
            _ => return,
        }
    }
}

pub struct CaptureWorker {
    session: Arc<Mutex<Session>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl CaptureWorker {
    pub fn start(session: Session) -> Self {
        Self::try_start(session).unwrap_or_else(|error| panic!("{error}"))
    }

    pub fn try_start(session: Session) -> Result<Self, String> {
        let session = Arc::new(Mutex::new(session));
        let stop = Arc::new(AtomicBool::new(false));
        let worker_session = Arc::clone(&session);
        let worker_stop = Arc::clone(&stop);
        let thread = thread::Builder::new()
            .spawn(move || {
                while !worker_stop.load(Ordering::Acquire) {
                    pump_tick(&worker_session);
                    thread::sleep(TICK);
                }
                worker_session
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .close();
            })
            .map_err(|error| format!("busy: capture worker could not start: {error}"))?;
        Ok(Self {
            session,
            stop,
            thread: Some(thread),
        })
    }

    /// A worker that never pumps, for tests that must not race the pump thread for
    /// the session lock (request preflight `try_lock`s it and answers `busy`).
    #[cfg(test)]
    pub fn without_pump(session: Session) -> Self {
        Self {
            session: Arc::new(Mutex::new(session)),
            stop: Arc::new(AtomicBool::new(true)),
            thread: None,
        }
    }

    pub fn session(&self) -> MutexGuard<'_, Session> {
        self.session.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn shared_session(&self) -> Arc<Mutex<Session>> {
        Arc::clone(&self.session)
    }
}

impl Drop for CaptureWorker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use spectrum_contracts::Delivery;
    use spectrum_contracts::{
        Capabilities, Frame, FrameId, FrameMeta, Generation, MonotonicNanos, PixelFormat,
        SpectrumError, Surface, SurfaceId, TimeSource,
    };
    use spectrum_horizon::synthetic::SyntheticSource;
    use spectrum_horizon::{CaptureDrops, CaptureSource};
    use spectrum_runtime::SessionConfig;
    use std::collections::VecDeque;

    /// A change-driven source modelled on the WGC queue: frames arrive every
    /// `period_ns` on a simulated clock into a queue of `capacity`, which evicts the
    /// oldest and counts it as overflow; a poll takes the oldest queued frame.
    struct Model {
        now: u64,
        period_ns: u64,
        next_arrival: u64,
        capacity: usize,
        queue: VecDeque<u64>,
        overflow: u64,
        next_id: u64,
    }

    impl Model {
        fn advance_to(&mut self, t: u64) {
            while self.next_arrival <= t {
                if self.queue.len() == self.capacity {
                    self.queue.pop_front();
                    self.overflow += 1;
                }
                self.queue.push_back(self.next_arrival);
                self.next_arrival += self.period_ns;
            }
            self.now = t;
        }
    }

    struct QueuedSource {
        model: Arc<Mutex<Model>>,
        surface: Surface,
    }

    impl QueuedSource {
        fn new(period_ns: u64) -> (Self, Arc<Mutex<Model>>) {
            let model = Arc::new(Mutex::new(Model {
                now: 0,
                period_ns,
                next_arrival: period_ns,
                capacity: 4,
                queue: VecDeque::new(),
                overflow: 0,
                next_id: 1,
            }));
            let surface = Surface {
                id: SurfaceId(1),
                generation: Generation(1),
                width: 4,
                height: 4,
                format: PixelFormat::Bgra8,
                capabilities: Capabilities {
                    delivery: Delivery::ChangeDriven,
                    time_source: TimeSource::Capture,
                },
            };
            (
                Self {
                    model: Arc::clone(&model),
                    surface,
                },
                model,
            )
        }
    }

    impl CaptureSource for QueuedSource {
        fn surface(&self) -> &Surface {
            &self.surface
        }
        fn capture_drops(&self) -> Option<CaptureDrops> {
            Some(CaptureDrops {
                queue_overflow: self.model.lock().unwrap().overflow,
                queue_overflow_evicted: None,
                queue_overflow_rejected: None,
                queue_expired: 0,
                queue_oversize: 0,
                cropped: 0,
                retired_callbacks: 0,
            })
        }
        fn now(&self) -> MonotonicNanos {
            MonotonicNanos(self.model.lock().unwrap().now)
        }
        fn poll_frame(&mut self) -> Result<Option<Frame>, SpectrumError> {
            let mut model = self.model.lock().unwrap();
            let Some(captured_at) = model.queue.pop_front() else {
                return Ok(None);
            };
            let id = model.next_id;
            model.next_id += 1;
            Ok(Some(Frame {
                meta: FrameMeta {
                    id: FrameId(id),
                    surface: SurfaceId(1),
                    generation: Generation(1),
                    captured_at: MonotonicNanos(captured_at),
                    time_source: TimeSource::Capture,
                },
                width: 4,
                height: 4,
                format: PixelFormat::Bgra8,
                pixels: vec![id as u8; 64],
            }))
        }
    }

    /// Runs 2 s of simulated 20 ms ticks with `tick` as the per-tick pump and returns
    /// (frames recorded, frames the queue lost, the loss the session reports).
    fn run_ticks(period_ns: u64, tick: impl Fn(&Mutex<Session>)) -> (u64, u64, u64) {
        let (source, model) = QueuedSource::new(period_ns);
        let session = Mutex::new(Session::attach(source, SessionConfig::default()));
        for n in 1..=100u64 {
            model.lock().unwrap().advance_to(n * TICK.as_nanos() as u64);
            tick(&session);
        }
        let session = session.lock().unwrap();
        let reported = session.capture_drops().unwrap().queue_overflow;
        let recorded = session.diagnostics().session.frames_recorded;
        let lost = model.lock().unwrap().overflow;
        (recorded, lost, reported)
    }

    #[test]
    fn a_tick_takes_every_queued_frame_so_a_60_hz_display_loses_none() {
        // 60 frames a second against a 4-frame queue and 20 ms ticks. Taking one frame
        // per tick (the previous worker) falls behind and the queue overflows.
        let period = 16_666_666;
        let (_, lost_one_per_tick, reported) = run_ticks(period, |session| {
            let _ = session.lock().unwrap().pump();
        });
        assert!(lost_one_per_tick > 0);
        assert_eq!(reported, lost_one_per_tick);

        let (recorded, lost, reported) = run_ticks(period, pump_tick);
        assert_eq!(lost, 0);
        assert_eq!(reported, 0);
        assert_eq!(recorded, 120);
    }

    #[test]
    fn frames_arriving_faster_than_the_queue_holds_per_tick_are_still_reported_lost() {
        // 240 frames a second without the OS rate cap: about 5 arrive per 20 ms tick,
        // more than the queue holds. Draining cannot recover them; the loss is reported.
        let (recorded, lost, reported) = run_ticks(4_166_667, pump_tick);
        assert!(lost > 0);
        assert_eq!(reported, lost);
        assert!(recorded > 0);
    }

    #[test]
    fn a_polled_source_is_read_once_per_tick() {
        let source = SyntheticSource::new(4, 4, Delivery::Polled);
        let session = Mutex::new(Session::attach(source, SessionConfig::default()));
        pump_tick(&session);
        pump_tick(&session);
        assert_eq!(
            session
                .lock()
                .unwrap()
                .diagnostics()
                .session
                .frames_recorded,
            2
        );
    }

    #[test]
    fn pumps_without_a_request_and_closes_when_dropped() {
        let source = SyntheticSource::new(32, 32, Delivery::Polled);
        let worker = CaptureWorker::start(Session::attach(source, SessionConfig::default()));
        let held = Arc::clone(&worker.session);
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        loop {
            if worker.session().newest_observation().is_some() {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "capture did not start"
            );
            thread::sleep(Duration::from_millis(10));
        }
        drop(worker);
        assert!(held.lock().unwrap().is_closed());
    }
}
