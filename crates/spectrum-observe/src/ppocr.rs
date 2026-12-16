//! PaddleOCR PP-OCRv5 on ONNX Runtime: the OCR engine behind secret masking when it is
//! installed. Measured in docs/measurements/ocr-secret-masking-2026-12-10.md and
//! ocr-engine-portability-2026-12-10.md; installed by `scripts/install-ocr-engine.*`.
//!
//! The engine is opt-in by installation: without its directory (or with
//! `SPECTRUM_OCR_ENGINE=off`) nothing here runs and [`crate::ocr`] behaves as before.
//! When configured, it loads on the first read, once per process, on its own worker
//! thread; a failed load is remembered until the process restarts, so a broken install
//! costs one attempt, not one per frame. What an unavailable engine means is decided by
//! [`crate::ocr`]: Windows reads that frame with Windows OCR, other platforms have no OCR.
//!
//! Historical frames (older `filmstrip` cells, `interaction_batch` intermediate frames)
//! are still refused by the MCP server; masking them with this engine is a later change.
//! [`configured`] and [`crate::ocr::read`] are the seam it would use.

mod pipeline;
mod runtime;

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

pub use runtime::{CUDA_VAR, Config, ENGINE_VAR};

use crate::ocr::Line;

/// How long one read may take, including the first read's load.
const TIMEOUT: Duration = Duration::from_secs(10);
/// Reads waiting or running at once; more are `busy`.
const MOST_PENDING: usize = 2;
/// How often a waiting caller checks for cancellation.
const POLL: Duration = Duration::from_millis(50);

/// Why the engine gave no lines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ReadError {
    /// Not loaded, failed, or too slow: the caller's fallback applies.
    Unavailable(String),
    /// Too many reads are pending: retryable.
    Busy,
    /// The caller cancelled while waiting.
    Cancelled,
}

/// The engine's state, for logs and notes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    /// Not installed or turned off.
    NotConfigured,
    /// Configured; loads on the first read.
    NotLoaded,
    /// Loaded, with its description.
    Ready(String),
    /// Loading failed; the engine is unavailable until the process restarts.
    Failed(String),
}

/// One recognizer for a frame, behind the worker thread.
type Reader = Box<dyn FnMut(u32, u32, &[u8]) -> Result<Vec<Line>, String> + Send>;

struct Job {
    width: u32,
    height: u32,
    pixels: Vec<u8>,
    abandoned: Arc<AtomicBool>,
    reply: mpsc::Sender<Result<Vec<Line>, String>>,
}

struct Worker {
    jobs: Mutex<mpsc::Sender<Job>>,
    pending: Arc<AtomicUsize>,
    status: Arc<Mutex<Status>>,
}

impl Worker {
    /// Starts the thread; `open` runs on it at the first job.
    fn spawn(open: impl FnOnce() -> Result<(Reader, String), String> + Send + 'static) -> Self {
        let (tx, rx) = mpsc::channel::<Job>();
        let pending = Arc::new(AtomicUsize::new(0));
        let status = Arc::new(Mutex::new(Status::NotLoaded));
        let (thread_pending, thread_status) = (Arc::clone(&pending), Arc::clone(&status));
        let spawned = std::thread::Builder::new()
            .name("spectrum-ppocr".into())
            .spawn(move || {
                let set = |s: Status| *thread_status.lock().unwrap_or_else(|e| e.into_inner()) = s;
                let mut open = Some(open);
                let mut reader: Option<Reader> = None;
                let mut failure: Option<String> = None;
                for job in rx {
                    let result = if job.abandoned.load(Ordering::Acquire) {
                        Err("abandoned".to_owned())
                    } else {
                        if let Some(open) = open.take() {
                            match open() {
                                Ok((r, description)) => {
                                    eprintln!("spectrum: OCR engine ready: {description}");
                                    set(Status::Ready(description));
                                    reader = Some(r);
                                }
                                Err(e) => {
                                    eprintln!("spectrum: OCR engine unavailable: {e}");
                                    set(Status::Failed(e.clone()));
                                    failure = Some(e);
                                }
                            }
                        }
                        match (&mut reader, &failure) {
                            (Some(read), _) => read(job.width, job.height, &job.pixels),
                            (None, Some(e)) => Err(e.clone()),
                            (None, None) => Err("the OCR engine did not load".into()),
                        }
                    };
                    thread_pending.fetch_sub(1, Ordering::AcqRel);
                    let _ = job.reply.send(result);
                }
            });
        if let Err(e) = spawned {
            *status.lock().unwrap_or_else(|e| e.into_inner()) =
                Status::Failed(format!("the OCR engine thread could not start: {e}"));
        }
        Self {
            jobs: Mutex::new(tx),
            pending,
            status,
        }
    }

    fn status(&self) -> Status {
        self.status
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn read(
        &self,
        width: u32,
        height: u32,
        pixels: &[u8],
        is_cancelled: &mut dyn FnMut() -> bool,
        timeout: Duration,
    ) -> Result<Vec<Line>, ReadError> {
        if let Status::Failed(e) = self.status() {
            return Err(ReadError::Unavailable(e));
        }
        if is_cancelled() {
            return Err(ReadError::Cancelled);
        }
        if self
            .pending
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < MOST_PENDING).then_some(n + 1)
            })
            .is_err()
        {
            return Err(ReadError::Busy);
        }
        let abandoned = Arc::new(AtomicBool::new(false));
        let (reply, answer) = mpsc::channel();
        let job = Job {
            width,
            height,
            pixels: pixels.to_vec(),
            abandoned: Arc::clone(&abandoned),
            reply,
        };
        if self
            .jobs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .send(job)
            .is_err()
        {
            self.pending.fetch_sub(1, Ordering::AcqRel);
            return Err(ReadError::Unavailable(
                "the OCR engine thread is not running".into(),
            ));
        }
        let deadline = Instant::now() + timeout;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match answer.recv_timeout(left.min(POLL)) {
                Ok(result) => return result.map_err(ReadError::Unavailable),
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(ReadError::Unavailable(
                        "the OCR engine thread exited".into(),
                    ));
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    // A job not yet started is skipped; one in ONNX Runtime runs to its end.
                    if is_cancelled() {
                        abandoned.store(true, Ordering::Release);
                        return Err(ReadError::Cancelled);
                    }
                    if left.is_zero() {
                        abandoned.store(true, Ordering::Release);
                        return Err(ReadError::Unavailable(format!(
                            "the OCR engine gave no answer within {} s",
                            timeout.as_secs()
                        )));
                    }
                }
            }
        }
    }
}

/// The process's engine worker, or `None` when the engine is not configured.
fn worker() -> Option<&'static Worker> {
    static WORKER: OnceLock<Option<Worker>> = OnceLock::new();
    WORKER
        .get_or_init(|| {
            let config = runtime::config_from(|name| std::env::var_os(name), |dir| dir.is_dir())?;
            Some(Worker::spawn(move || {
                let mut engine = runtime::Engine::open(&config)?;
                let description = engine.description.clone();
                let reader: Reader = Box::new(move |w, h, px| engine.read(w, h, px));
                Ok((reader, description))
            }))
        })
        .as_ref()
}

/// Whether the engine is installed or named, so window images get OCR content masking.
/// It may still fail to load; reads then fall back as [`crate::ocr`] describes.
pub fn configured() -> bool {
    worker().is_some()
}

/// The engine's state.
pub fn status() -> Status {
    worker().map_or(Status::NotConfigured, Worker::status)
}

/// The engine's lines for a BGRA frame (already validated by the caller).
pub(crate) fn read(
    width: u32,
    height: u32,
    pixels: &[u8],
    is_cancelled: &mut dyn FnMut() -> bool,
) -> Result<Vec<Line>, ReadError> {
    match worker() {
        Some(worker) => worker.read(width, height, pixels, is_cancelled, TIMEOUT),
        None => Err(ReadError::Unavailable(
            "the OCR engine is not installed".into(),
        )),
    }
}

/// The engine's description, when it is loaded.
pub(crate) fn description() -> Option<String> {
    match status() {
        Status::Ready(description) => Some(description),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ocr::Word;

    fn line(text: &str) -> Line {
        Line {
            words: vec![Word {
                text: text.into(),
                bounds: (0.0, 0.0, 10.0, 10.0),
            }],
            also: Vec::new(),
        }
    }

    fn never() -> impl FnMut() -> bool {
        || false
    }

    #[test]
    fn a_failed_load_is_tried_once_and_then_reported_without_waiting() {
        let opens = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&opens);
        let worker = Worker::spawn(move || {
            counted.fetch_add(1, Ordering::SeqCst);
            Err("model hash mismatch".into())
        });
        assert_eq!(worker.status(), Status::NotLoaded);
        let first = worker.read(1, 1, &[0; 4], &mut never(), TIMEOUT);
        assert_eq!(
            first,
            Err(ReadError::Unavailable("model hash mismatch".into()))
        );
        assert_eq!(
            worker.status(),
            Status::Failed("model hash mismatch".into())
        );
        let second = worker.read(1, 1, &[0; 4], &mut never(), TIMEOUT);
        assert_eq!(
            second,
            Err(ReadError::Unavailable("model hash mismatch".into()))
        );
        assert_eq!(opens.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_loaded_engine_reads_frames_on_its_thread() {
        let worker = Worker::spawn(|| {
            let reader: Reader = Box::new(|w, h, px| {
                assert_eq!(px.len(), (w * h * 4) as usize);
                Ok(vec![line(&format!("{w}x{h}"))])
            });
            Ok((reader, "test engine".into()))
        });
        let lines = worker.read(2, 3, &[0; 24], &mut never(), TIMEOUT).unwrap();
        assert_eq!(lines[0].text(), "2x3");
        assert_eq!(worker.status(), Status::Ready("test engine".into()));
    }

    #[test]
    fn a_slow_read_times_out_and_a_full_queue_is_busy() {
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release_rx = Mutex::new(release_rx);
        let worker = Worker::spawn(move || {
            let reader: Reader = Box::new(move |_, _, _| {
                let _ = release_rx.lock().unwrap().recv();
                Ok(vec![line("late")])
            });
            Ok((reader, "slow".into()))
        });
        let short = Duration::from_millis(100);
        let timed_out = worker.read(1, 1, &[0; 4], &mut never(), short);
        assert!(
            matches!(&timed_out, Err(ReadError::Unavailable(e)) if e.contains("no answer")),
            "{timed_out:?}"
        );
        // The first job is still running; a second waits; a third is refused.
        let second = worker.read(1, 1, &[0; 4], &mut never(), short);
        assert!(matches!(second, Err(ReadError::Unavailable(_))));
        assert_eq!(
            worker.read(1, 1, &[0; 4], &mut never(), short),
            Err(ReadError::Busy)
        );
        // Releasing the running job lets the abandoned second one be skipped.
        release_tx.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while worker.pending.load(Ordering::Acquire) > 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(worker.pending.load(Ordering::Acquire), 0);
        release_tx.send(()).unwrap();
        let lines = worker.read(1, 1, &[0; 4], &mut never(), TIMEOUT).unwrap();
        assert_eq!(lines[0].text(), "late");
    }

    #[test]
    fn cancellation_stops_waiting() {
        let worker = Worker::spawn(|| {
            Ok((
                Box::new(|_: u32, _: u32, _: &[u8]| Ok(Vec::new())) as Reader,
                "x".into(),
            ))
        });
        assert_eq!(
            worker.read(1, 1, &[0; 4], &mut || true, TIMEOUT),
            Err(ReadError::Cancelled)
        );
    }
}
