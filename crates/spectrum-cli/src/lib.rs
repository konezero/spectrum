//! The `spectrum` command: runs one bounded observation session in-process and prints
//! its diagnostics as one JSON object. The binary also serves a read-only MCP session
//! directly over stdio, for one window designated at startup.
//!
//! ```text
//! spectrum run --source <SOURCE> [--seconds N] [--interval-ms M] [--sample-seconds K]
//!               [--display NAME]
//! ```
//!
//! Sources: `synthetic` (anywhere), `screen` (the X11 screen on Linux, the primary
//! monitor on Windows), `x11-screen` and `x11-window:ID` (Linux),
//! `window:HWND` (Windows), and `headless[:WxH]` (Linux: a private Xvfb display this
//! process starts and stops). A source that does not exist on this platform is reported
//! as `unsupported`, not hidden, and nothing falls back to another source.

pub mod json;
pub mod memory;

use std::time::{Duration, Instant};

use spectrum_contracts::{Delivery, SpectrumError, Visibility};
use spectrum_horizon::CaptureSource;
use spectrum_horizon::synthetic::SyntheticSource;
use spectrum_runtime::{CaptureState, Session, SessionConfig};

use crate::json::Json;

pub const USAGE: &str = "\
usage: spectrum run --source <SOURCE> [--seconds N] [--interval-ms M] [--sample-seconds K]
                    [--display NAME] [--launch PATH [--arg VALUE]...]
       spectrum snapshot --source <SOURCE> --out FILE.png [--seconds N] [--display NAME]
                         [--launch PATH [--arg VALUE]...]
       spectrum mcp [OPTIONS]
       spectrum version
       spectrum diagnose

`run` observes for N seconds (default 5, at most 3600), polling every M milliseconds
(default 16), and prints its diagnostics as one JSON object. `snapshot` waits up to N
seconds for a frame, writes it losslessly as a PNG file, and prints the frame it came
from as one JSON object. `mcp` serves MCP over stdio (see the README). `version`
prints the version and build identifier. `diagnose` prints one JSON object describing
this build and the optional Canvas endpoint; it captures nothing, sends no input,
enumerates no windows and never sends or prints a token.

sources:
  synthetic          a generated test pattern (any platform)
  screen             the whole screen: the X11 screen on Linux, the primary
                     monitor on Windows
  x11-screen         the whole X11 screen (Linux)
  x11-window:ID      one X11 window by id, decimal or 0x hex (Linux)
  window:HWND        one window by handle, decimal or 0x hex (Windows)
  headless[:WxH]     the screen of a private Xvfb display started for this run and
                     stopped after it, 1280x800 by default (Linux, needs Xvfb)
  test-window        a 640x480 window this process creates and repaints about 30
                     times a second, for soak tests (Windows, built with the
                     test-window feature)

--sample-seconds records memory every K seconds (process RSS, history and pool bytes)
and reports how much the RSS peak grew from the first half of the run to the second,
to see whether memory plateaus. --display selects the X11 display (default: $DISPLAY).
--launch starts an executable (absolute path, no shell) inside the headless display
before capture, with each --arg as one argument; it needs a headless source.
Exit status: 0 on success, 1 when capture failed (or no frame arrived), 2 for bad usage.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceSpec {
    Synthetic,
    /// The whole screen: the X11 screen on Linux, the primary monitor on Windows.
    Screen,
    /// A window this process creates and repaints (Windows, `test-window` feature).
    TestWindow,
    X11Screen,
    X11Window(u32),
    Window(isize),
    /// A runtime-owned headless display (Linux Xvfb), optionally with one process
    /// launched into it before capture.
    Headless {
        width: u16,
        height: u16,
        launch: Option<(std::path::PathBuf, Vec<std::ffi::OsString>)>,
    },
}

const DEFAULT_HEADLESS_SIZE: (u16, u16) = (1280, 800);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Options {
    pub source: SourceSpec,
    pub duration: Duration,
    pub interval: Duration,
    /// Record memory this often; `None` records nothing.
    pub sample_every: Option<Duration>,
    pub display: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Help,
    Run(Options),
    /// Capture one frame and write it as a PNG file.
    Snapshot(Options, std::path::PathBuf),
    /// Print the version and build identifier.
    Version,
    /// Print a local diagnostics report; observes nothing and sends no input.
    Diagnose,
}

fn number(text: &str) -> Option<u64> {
    match text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
        Some(hex) => u64::from_str_radix(hex, 16).ok(),
        None => text.parse().ok(),
    }
}

fn parse_source(text: &str) -> Result<SourceSpec, String> {
    match text {
        "synthetic" => return Ok(SourceSpec::Synthetic),
        "test-window" => return Ok(SourceSpec::TestWindow),
        "x11-screen" => return Ok(SourceSpec::X11Screen),
        "screen" => return Ok(SourceSpec::Screen),
        _ => {}
    }
    if let Some(id) = text.strip_prefix("x11-window:") {
        return number(id)
            .and_then(|n| u32::try_from(n).ok())
            .map(SourceSpec::X11Window)
            .ok_or_else(|| format!("not an X11 window id: {id}"));
    }
    if text == "headless" {
        let (width, height) = DEFAULT_HEADLESS_SIZE;
        return Ok(SourceSpec::Headless {
            width,
            height,
            launch: None,
        });
    }
    if let Some(size) = text.strip_prefix("headless:") {
        let parsed = size
            .split_once('x')
            .and_then(|(w, h)| Some((w.parse::<u16>().ok()?, h.parse::<u16>().ok()?)));
        return match parsed {
            Some((width, height)) if width > 0 && height > 0 => Ok(SourceSpec::Headless {
                width,
                height,
                launch: None,
            }),
            _ => Err(format!("not a headless size WxH: {size}")),
        };
    }
    if let Some(handle) = text.strip_prefix("window:") {
        return number(handle)
            .and_then(|n| isize::try_from(n).ok())
            .filter(|&n| n != 0)
            .map(SourceSpec::Window)
            .ok_or_else(|| format!("not a window handle: {handle}"));
    }
    Err(format!("unknown source: {text}"))
}

/// Parses the arguments after the program name. An error is a message for the user.
pub fn parse(args: &[String]) -> Result<Command, String> {
    let mut args = args.iter();
    let snapshot = match args.next().map(String::as_str) {
        None | Some("help" | "--help" | "-h") => return Ok(Command::Help),
        Some(name @ ("version" | "--version" | "diagnose")) => {
            if let Some(extra) = args.next() {
                return Err(format!("{name} takes no options, got {extra}"));
            }
            return Ok(if name == "diagnose" {
                Command::Diagnose
            } else {
                Command::Version
            });
        }
        Some("run") => false,
        Some("snapshot") => true,
        Some(other) => return Err(format!("unknown command: {other}")),
    };
    let mut out = None;
    let mut source = None;
    let mut seconds = 5;
    let mut interval_ms = 16;
    let mut display = None;
    let mut sample_every = None;
    let mut launch = None;
    let mut launch_args = Vec::new();
    while let Some(flag) = args.next() {
        let mut value = || {
            args.next()
                .ok_or_else(|| format!("{flag} needs a value"))
                .cloned()
        };
        match flag.as_str() {
            "--source" => source = Some(parse_source(&value()?)?),
            "--seconds" => {
                let v = value()?;
                seconds = v
                    .parse()
                    .ok()
                    .filter(|s| (1..=3600).contains(s))
                    .ok_or_else(|| format!("--seconds must be 1 to 3600, got {v}"))?;
            }
            "--interval-ms" => {
                let v = value()?;
                interval_ms = v
                    .parse()
                    .ok()
                    .filter(|m| (1..=10_000).contains(m))
                    .ok_or_else(|| format!("--interval-ms must be 1 to 10000, got {v}"))?;
            }
            "--sample-seconds" => {
                let v = value()?;
                let secs: u64 = v
                    .parse()
                    .ok()
                    .filter(|s| (1..=3600).contains(s))
                    .ok_or_else(|| format!("--sample-seconds must be 1 to 3600, got {v}"))?;
                sample_every = Some(Duration::from_secs(secs));
            }
            "--display" => display = Some(value()?),
            "--launch" => launch = Some(std::path::PathBuf::from(value()?)),
            "--arg" => launch_args.push(std::ffi::OsString::from(value()?)),
            "--out" if snapshot => out = Some(std::path::PathBuf::from(value()?)),
            other => return Err(format!("unknown option: {other}")),
        }
    }
    let mut source = source.ok_or("--source is required")?;
    match (&mut source, launch) {
        (SourceSpec::Headless { launch: slot, .. }, Some(path)) => {
            *slot = Some((path, launch_args));
        }
        (_, Some(_)) => return Err("--launch needs a headless source".into()),
        (_, None) if !launch_args.is_empty() => return Err("--arg needs --launch".into()),
        _ => {}
    }
    let options = Options {
        source,
        duration: Duration::from_secs(seconds),
        interval: Duration::from_millis(interval_ms),
        sample_every,
        display,
    };
    if snapshot {
        Ok(Command::Snapshot(
            options,
            out.ok_or("snapshot needs --out FILE")?,
        ))
    } else {
        Ok(Command::Run(options))
    }
}

/// Set by the packaging script (`scripts/package-release.ps1`) at build time; absent in
/// an ordinary development build.
pub const BUILD_ID: Option<&str> = option_env!("SPECTRUM_BUILD_ID");

/// Overrides where the optional Canvas app writes its local API endpoint.
pub const CANVAS_DISCOVERY_ENV: &str = "SPECTRUM_CANVAS_API";

/// One line: the package version and build identifier.
pub fn version_line() -> String {
    format!(
        "spectrum {} ({})",
        env!("CARGO_PKG_VERSION"),
        BUILD_ID.unwrap_or("development build")
    )
}

/// The `diagnose` report for this process's environment.
pub fn diagnose() -> serde_json::Value {
    diagnose_with(
        spectrum_local_ipc::discovery_path(CANVAS_DISCOVERY_ENV, "spectrum-canvas"),
        std::env::vars_os().map(|(name, _)| name),
    )
}

/// A diagnostics report an integrating host (or a person) can collect before starting
/// `spectrum mcp` or after it failed. It only reads this build's facts, the names of set
/// `SPECTRUM_*` variables and whether something listens on the Canvas port. It does not
/// capture, send input, enumerate windows, print paths or values, or send the token.
pub fn diagnose_with(
    canvas_discovery: Option<std::path::PathBuf>,
    environment_names: impl Iterator<Item = std::ffi::OsString>,
) -> serde_json::Value {
    use spectrum_local_ipc::{Endpoint, IpcErrorKind};
    let canvas = match canvas_discovery {
        None => serde_json::json!({"discovery":"location_unavailable","listening":null}),
        Some(path) => match Endpoint::read(&path) {
            Err(error) if error.kind == IpcErrorKind::InvalidDiscovery => {
                serde_json::json!({"discovery":"invalid","listening":null})
            }
            Err(_) => serde_json::json!({"discovery":"absent","listening":null}),
            Ok(endpoint) => {
                // Connect and close without writing: the token stays in the file.
                let address =
                    std::net::SocketAddrV4::new(std::net::Ipv4Addr::LOCALHOST, endpoint.port);
                let listening =
                    std::net::TcpStream::connect_timeout(&address.into(), Duration::from_secs(1))
                        .is_ok();
                serde_json::json!({"discovery":"present","listening":listening})
            }
        },
    };
    let mut set: Vec<String> = environment_names
        .filter_map(|name| name.into_string().ok())
        .filter(|name| name.starts_with("SPECTRUM_"))
        .collect();
    set.sort();
    set.dedup();
    let (capture, input): (&[&str], &[&str]) = if cfg!(windows) {
        (&["windows_graphics_capture"], &["windows_send_input"])
    } else if cfg!(target_os = "linux") {
        (&["x11"], &["x11_xtest"])
    } else {
        (&[], &[])
    };
    serde_json::json!({
        "name": "spectrum",
        "version": env!("CARGO_PKG_VERSION"),
        "build": BUILD_ID,
        "target": {"os": std::env::consts::OS, "arch": std::env::consts::ARCH},
        "compiled_backends": {"capture": capture, "input": input},
        "window_targets": if cfg!(windows) { "native" } else { "unsupported" },
        "canvas": {
            "discovery_override": set.iter().any(|name| name == CANVAS_DISCOVERY_ENV),
            "endpoint": canvas,
        },
        "environment_set": set,
        "performed": "read build facts, variable names and the Canvas discovery file; one TCP connect to its loopback port without sending data",
        "not_performed": ["capture", "input", "window_enumeration", "token_transmission", "provider_registration_changes"],
    })
}

/// The outcome of one run: the report to print, and whether capture failed.
pub struct Outcome {
    pub report: Json,
    pub failed: bool,
}

fn error_json(e: &SpectrumError) -> Json {
    Json::obj()
        .with("kind", e.kind().as_str())
        .with("detail", e.detail())
}

fn ms(nanos: Option<u64>) -> Option<f64> {
    nanos.map(|n| n as f64 / 1e6)
}

fn visibility(v: Visibility) -> &'static str {
    match v {
        Visibility::Visible => "visible",
        Visibility::Hidden => "hidden",
        Visibility::Unknown => "unknown",
    }
}

fn source_label(spec: &SourceSpec) -> String {
    match spec {
        SourceSpec::Synthetic => "synthetic".into(),
        SourceSpec::Screen => "screen".into(),
        SourceSpec::TestWindow => "test-window".into(),
        SourceSpec::X11Screen => "x11-screen".into(),
        SourceSpec::X11Window(id) => format!("x11-window:{id:#x}"),
        SourceSpec::Window(h) => format!("window:{h:#x}"),
        SourceSpec::Headless { width, height, .. } => format!("headless:{width}x{height}"),
    }
}

/// Pumps `source` until the duration is over or capture fails, then reports.
/// `tick` runs after each sleep; the synthetic source uses it to advance its clock.
fn observe<S: CaptureSource + Send + 'static>(
    source: S,
    opts: &Options,
    mut tick: impl FnMut(Duration),
) -> Outcome {
    let started = Instant::now();
    let mut session = Session::attach(source, SessionConfig::default());
    let mut failure = None;
    let mut samples = Vec::new();
    let mut next_sample = Duration::ZERO;
    let mut sample = |session: &Session, at: Duration| {
        let d = session.diagnostics();
        samples.push(Sample {
            at,
            rss: memory::rss_bytes(),
            history_bytes: d.history_bytes,
            pool_bytes: d.pool_bytes,
            frames_recorded: d.session.frames_recorded,
        });
    };
    while started.elapsed() < opts.duration {
        if let Err(e) = session.pump() {
            failure = Some(e);
            break;
        }
        if let Some(every) = opts.sample_every
            && started.elapsed() >= next_sample
        {
            sample(&session, started.elapsed());
            next_sample += every;
        }
        std::thread::sleep(opts.interval);
        tick(opts.interval);
    }
    if opts.sample_every.is_some() {
        sample(&session, started.elapsed());
    }
    let elapsed = started.elapsed().as_secs_f64();

    let d = session.diagnostics();
    let f = session.freshness();
    let surface = session.surface().ok();
    let capture = match &f.capture {
        CaptureState::Starting => Json::from("starting"),
        CaptureState::Alive => Json::from("alive"),
        CaptureState::Closed => Json::from("closed"),
        CaptureState::Failed(e) => Json::obj().with("failed", error_json(e)),
    };
    let report = Json::obj()
        .with("source", source_label(&opts.source))
        .with("seconds", elapsed)
        .with(
            "ended",
            failure.as_ref().map_or(Json::from("completed"), |e| {
                Json::obj().with("error", error_json(e))
            }),
        )
        .with(
            "surface",
            surface.map_or(Json::Null, |s| {
                Json::obj()
                    .with("width", s.width)
                    .with("height", s.height)
                    .with("generation", s.generation.0)
                    .with(
                        "delivery",
                        match s.capabilities.delivery {
                            Delivery::ChangeDriven => "change_driven",
                            Delivery::Polled => "polled",
                        },
                    )
            }),
        )
        .with(
            "freshness",
            Json::obj()
                .with("capture", capture)
                .with("surface", visibility(f.surface))
                .with("newest_frame", f.newest_frame.map(|id| id.0))
                .with("newest_frame_age_ms", ms(f.newest_frame_age_nanos))
                .with("since_last_poll_ms", ms(f.since_last_poll_nanos)),
        )
        .with(
            "session",
            Json::obj()
                .with("polls", d.session.polls)
                .with("idle_polls", d.session.idle_polls)
                .with("frames_recorded", d.session.frames_recorded)
                .with("frames_rejected", d.session.frames_rejected)
                .with("generation_changes", d.session.generation_changes),
        )
        .with(
            "latency",
            Json::obj()
                .with("measured", d.latency.measured)
                .with("unmeasurable", d.latency.unmeasurable)
                .with("window", d.latency.window)
                .with("p50_ms", ms(d.latency.p50_nanos))
                .with("p95_ms", ms(d.latency.p95_nanos))
                .with("max_ms", ms(d.latency.max_nanos)),
        )
        .with(
            "memory",
            Json::obj()
                .with("history_bytes", d.history_bytes)
                .with("pool_bytes", d.pool_bytes)
                .with("pixel_frames", d.history.pixel_frames)
                .with("pixels_evicted", d.history.pixels_evicted),
        )
        .with(
            "pool",
            Json::obj()
                .with("accepted", d.pool.accepted)
                .with("dropped_all_leased", d.pool.dropped_all_leased)
                .with("dropped_stale", d.pool.dropped_stale),
        );
    let report = if opts.sample_every.is_some() {
        report.with("memory_over_time", memory_report(&samples, elapsed))
    } else {
        report
    };
    session.close();
    Outcome {
        report,
        failed: failure.is_some(),
    }
}

struct Sample {
    at: Duration,
    rss: Option<u64>,
    history_bytes: usize,
    pool_bytes: usize,
    frames_recorded: u64,
}

/// The samples, and the growth of the RSS peak from the first half of the run to the
/// second: after the history has filled, a plateau shows as no growth (zero or less).
/// A peak is used rather than a fitted slope because the allocator returns memory now
/// and then, and one such dip at the start of the second half makes a slope look like
/// growth (it did in the first 5-minute run).
fn memory_report(samples: &[Sample], elapsed: f64) -> Json {
    let kib = |b: u64| b / 1024;
    let peak = |second: bool| {
        samples
            .iter()
            .filter(|s| (s.at.as_secs_f64() >= elapsed / 2.0) == second)
            .filter_map(|s| s.rss)
            .max()
    };
    let growth = match (peak(false), peak(true)) {
        (Some(first), Some(second)) => Some(i128::from(kib(second)) - i128::from(kib(first))),
        _ => None,
    };
    let rss: Vec<u64> = samples.iter().filter_map(|s| s.rss).collect();
    Json::obj()
        .with("samples", samples.len())
        .with("rss_first_kib", rss.first().map(|&b| kib(b)))
        .with("rss_last_kib", rss.last().map(|&b| kib(b)))
        .with("rss_max_kib", rss.iter().max().map(|&b| kib(b)))
        .with("rss_peak_growth_second_half_kib", growth.map(Json::Int))
        .with(
            "series",
            Json::Arr(
                samples
                    .iter()
                    .map(|s| {
                        Json::obj()
                            .with("t_s", s.at.as_secs_f64())
                            .with("rss_kib", s.rss.map(kib))
                            .with("history_bytes", s.history_bytes)
                            .with("pool_bytes", s.pool_bytes)
                            .with("frames_recorded", s.frames_recorded)
                    })
                    .collect(),
            ),
        )
}

fn not_connected(opts: &Options, e: &SpectrumError) -> Outcome {
    Outcome {
        report: Json::obj()
            .with("source", source_label(&opts.source))
            .with("ended", Json::obj().with("error", error_json(e))),
        failed: true,
    }
}

fn unavailable(what: &str) -> SpectrumError {
    SpectrumError::new(
        spectrum_contracts::ErrorKind::Unsupported,
        format!("{what} capture is not available on this platform"),
    )
}

/// What to do with an opened source.
enum Job<'a> {
    Run,
    Snapshot(&'a std::path::Path),
}

/// Waits for one frame, writes it as a PNG and reports where it came from.
fn snapshot<S: CaptureSource + Send + 'static>(
    source: S,
    opts: &Options,
    out: &std::path::Path,
    mut tick: impl FnMut(Duration),
) -> Outcome {
    let started = Instant::now();
    let mut session = Session::attach(source, SessionConfig::default());
    let failed = |e: &SpectrumError| Outcome {
        report: Json::obj()
            .with("source", source_label(&opts.source))
            .with("ended", Json::obj().with("error", error_json(e))),
        failed: true,
    };
    let image = loop {
        if let Err(e) = session.pump() {
            return failed(&e);
        }
        // A window that has not painted yet can deliver an all-zero first frame on
        // Windows; it is still what was captured, so it is written as it is.
        match session.image(None, None, None) {
            Ok(image) => break image,
            Err(e) if e.kind() == spectrum_contracts::ErrorKind::Busy => {}
            Err(e) => return failed(&e),
        }
        if started.elapsed() >= opts.duration {
            return failed(&SpectrumError::new(
                spectrum_contracts::ErrorKind::Busy,
                "no frame arrived in time (a change-driven source on a hidden window delivers none)",
            ));
        }
        std::thread::sleep(opts.interval);
        tick(opts.interval);
    };
    let png = match spectrum_photon::encode_png(&image) {
        Ok(png) => png,
        Err(e) => return failed(&e),
    };
    if let Err(e) = std::fs::write(out, &png) {
        return failed(&SpectrumError::new(
            spectrum_contracts::ErrorKind::InvalidArgument,
            format!("cannot write {}: {e}", out.display()),
        ));
    }
    let time_source = match image.source.time_source {
        spectrum_contracts::TimeSource::Capture => "capture",
        spectrum_contracts::TimeSource::Receive => "receive",
    };
    Outcome {
        report: Json::obj()
            .with("source", source_label(&opts.source))
            .with("ended", "completed")
            .with("file", out.display().to_string())
            .with("png_bytes", png.len())
            .with("width", image.width())
            .with("height", image.height())
            .with(
                "frame",
                Json::obj()
                    .with("id", image.source.id.0)
                    .with("generation", image.source.generation.0)
                    .with("captured_at_ns", image.source.captured_at.0)
                    .with("time_source", time_source),
            ),
        failed: false,
    }
}

fn dispatch<S: CaptureSource + Send + 'static>(
    source: S,
    opts: &Options,
    job: &Job<'_>,
    tick: impl FnMut(Duration),
) -> Outcome {
    match job {
        Job::Run => observe(source, opts, tick),
        Job::Snapshot(out) => snapshot(source, opts, out, tick),
    }
}

/// Captures one frame as described by `opts` and writes it to `out` as a PNG.
pub fn snapshot_to(opts: &Options, out: &std::path::Path) -> Outcome {
    execute(opts, &Job::Snapshot(out))
}

/// Runs one session as described by `opts`.
pub fn run(opts: &Options) -> Outcome {
    execute(opts, &Job::Run)
}

fn execute(opts: &Options, job: &Job<'_>) -> Outcome {
    match &opts.source {
        SourceSpec::Synthetic => {
            let source = SyntheticSource::new(320, 240, Delivery::Polled);
            let clock = source.control();
            dispatch(source, opts, job, |d| {
                clock.advance(u64::try_from(d.as_nanos()).unwrap_or(u64::MAX));
            })
        }
        SourceSpec::TestWindow => run_test_window(opts, job),
        SourceSpec::X11Screen | SourceSpec::X11Window(_) => run_x11(opts, job),
        #[cfg(windows)]
        SourceSpec::Screen => run_monitor(opts, job),
        #[cfg(not(windows))]
        SourceSpec::Screen => run_x11(opts, job),
        SourceSpec::Window(handle) => run_window(opts, job, *handle),
        SourceSpec::Headless {
            width,
            height,
            launch,
        } => run_headless(opts, job, *width, *height, launch.as_ref()),
    }
}

#[cfg(target_os = "linux")]
fn run_headless(
    opts: &Options,
    job: &Job<'_>,
    width: u16,
    height: u16,
    launch: Option<&(std::path::PathBuf, Vec<std::ffi::OsString>)>,
) -> Outcome {
    use spectrum_horizon::x11::headless::HeadlessDisplay;
    let server = match HeadlessDisplay::start(width, height) {
        Ok(server) => server,
        Err(e) => return not_connected(opts, &e),
    };
    if let Some((path, arguments)) = launch
        && let Err(e) = server.launch(path, arguments)
    {
        // The message starts with its typed kind, as `LaunchedApplication` reports it.
        let (kind, detail) = e.split_once(": ").unwrap_or(("unsupported", e.as_str()));
        let kind = match kind {
            "invalid_argument" => spectrum_contracts::ErrorKind::InvalidArgument,
            _ => spectrum_contracts::ErrorKind::Unsupported,
        };
        return not_connected(opts, &SpectrumError::new(kind, detail));
    }
    match server.into_screen_source() {
        Ok(source) => dispatch(source, opts, job, |_| {}),
        Err(e) => not_connected(opts, &e),
    }
}

#[cfg(not(target_os = "linux"))]
fn run_headless(
    opts: &Options,
    _job: &Job<'_>,
    _width: u16,
    _height: u16,
    _launch: Option<&(std::path::PathBuf, Vec<std::ffi::OsString>)>,
) -> Outcome {
    not_connected(
        opts,
        &SpectrumError::new(
            spectrum_contracts::ErrorKind::Unsupported,
            "headless capture is implemented only on Linux (Xvfb); \
             attach an existing window or display instead",
        ),
    )
}

#[cfg(target_os = "linux")]
fn run_x11(opts: &Options, job: &Job<'_>) -> Outcome {
    use spectrum_horizon::x11::X11Source;
    let display = opts.display.as_deref();
    let connected = match opts.source {
        SourceSpec::X11Window(id) => X11Source::connect_window(display, id),
        _ => X11Source::connect_screen(display),
    };
    match connected {
        Ok(source) => dispatch(source, opts, job, |_| {}),
        Err(e) => not_connected(opts, &e),
    }
}

#[cfg(not(target_os = "linux"))]
fn run_x11(opts: &Options, _job: &Job<'_>) -> Outcome {
    not_connected(opts, &unavailable("X11"))
}

#[cfg(windows)]
fn run_window(opts: &Options, job: &Job<'_>, handle: isize) -> Outcome {
    match spectrum_horizon::wgc::WgcSource::connect_window_with_config(
        handle,
        spectrum_horizon::wgc::WgcQueueConfig::default(),
    ) {
        Ok(source) => dispatch(source, opts, job, |_| {}),
        Err(e) => not_connected(opts, &e),
    }
}

#[cfg(windows)]
fn run_monitor(opts: &Options, job: &Job<'_>) -> Outcome {
    match spectrum_horizon::wgc::WgcSource::connect_primary_monitor_with_config(
        spectrum_horizon::wgc::WgcQueueConfig::default(),
    ) {
        Ok(source) => dispatch(source, opts, job, |_| {}),
        Err(e) => not_connected(opts, &e),
    }
}

#[cfg(not(windows))]
fn run_window(opts: &Options, _job: &Job<'_>, _handle: isize) -> Outcome {
    not_connected(opts, &unavailable("Windows window"))
}

/// Creates a window, repaints it on another thread for the whole run, and captures it.
#[cfg(all(windows, feature = "test-window"))]
fn run_test_window(opts: &Options, job: &Job<'_>) -> Outcome {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use spectrum_horizon::wgc::WgcSource;
    use spectrum_horizon::wgc::test_support::{TestWindow, rgb};

    let Some(window) = TestWindow::create(100, 100, 640, 480, rgb(0x33, 0x66, 0x99)) else {
        return not_connected(
            opts,
            &SpectrumError::new(
                spectrum_contracts::ErrorKind::Unsupported,
                "no desktop window could be created",
            ),
        );
    };
    let window = Arc::new(window);
    let stop = Arc::new(AtomicBool::new(false));
    let painter = {
        let (window, stop) = (Arc::clone(&window), Arc::clone(&stop));
        std::thread::spawn(move || {
            let mut i: u8 = 0;
            while !stop.load(Ordering::SeqCst) {
                window.set_color(rgb(i, i.wrapping_mul(7), 255 - i));
                i = i.wrapping_add(1);
                std::thread::sleep(Duration::from_millis(33));
            }
        })
    };
    let outcome = match WgcSource::connect_window_with_config(
        window.hwnd(),
        spectrum_horizon::wgc::WgcQueueConfig::default(),
    ) {
        Ok(source) => dispatch(source, opts, job, |_| {}),
        Err(e) => not_connected(opts, &e),
    };
    stop.store(true, Ordering::SeqCst);
    let _ = painter.join();
    outcome
}

#[cfg(not(all(windows, feature = "test-window")))]
fn run_test_window(opts: &Options, _job: &Job<'_>) -> Outcome {
    not_connected(
        opts,
        &unavailable("test-window (Windows, with the test-window feature)"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(text: &str) -> Vec<String> {
        text.split_whitespace().map(String::from).collect()
    }

    fn run_opts(text: &str) -> Options {
        match parse(&args(text)).unwrap() {
            Command::Run(o) => o,
            other => panic!("expected run, got {other:?}"),
        }
    }

    #[test]
    fn parses_version_and_diagnose_without_options() {
        assert_eq!(parse(&args("version")).unwrap(), Command::Version);
        assert_eq!(parse(&args("--version")).unwrap(), Command::Version);
        assert_eq!(parse(&args("diagnose")).unwrap(), Command::Diagnose);
        assert!(parse(&args("diagnose --probe")).is_err());
        assert!(version_line().starts_with("spectrum "));
    }

    #[test]
    fn diagnose_reports_the_canvas_endpoint_without_sending_or_printing_the_token() {
        use std::io::Read;
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("spectrum-diagnose-{}-{unique}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("api");
        let names = || {
            [
                "SPECTRUM_CANVAS_API",
                "PATH",
                "SPECTRUM_OBSERVE",
                "UNIVERSE_X",
            ]
            .into_iter()
            .map(std::ffi::OsString::from)
        };
        let absent = diagnose_with(Some(path.clone()), names());
        assert_eq!(absent["canvas"]["endpoint"]["discovery"], "absent");
        assert_eq!(absent["canvas"]["discovery_override"], true);
        assert_eq!(
            absent["environment_set"],
            serde_json::json!(["SPECTRUM_CANVAS_API", "SPECTRUM_OBSERVE"])
        );
        let none = diagnose_with(None, std::iter::empty());
        assert_eq!(
            none["canvas"]["endpoint"]["discovery"],
            "location_unavailable"
        );
        std::fs::write(&path, "port=1\ntoken=has space\n").unwrap();
        assert_eq!(
            diagnose_with(Some(path.clone()), names())["canvas"]["endpoint"]["discovery"],
            "invalid"
        );
        // Something listens: the report says so, and the listener receives no bytes.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::fs::write(&path, format!("port={port}\ntoken=diagnose-secret\n")).unwrap();
        let report = diagnose_with(Some(path.clone()), names());
        assert_eq!(report["canvas"]["endpoint"]["discovery"], "present");
        assert_eq!(report["canvas"]["endpoint"]["listening"], true);
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut received = Vec::new();
        let _ = stream.read_to_end(&mut received);
        assert!(received.is_empty(), "{received:?}");
        let text = report.to_string();
        assert!(!text.contains("diagnose-secret"), "{text}");
        assert!(!text.contains(&dir.display().to_string()), "{text}");
        drop(stream);
        drop(listener);
        // Nothing listens any more.
        assert_eq!(
            diagnose_with(Some(path), names())["canvas"]["endpoint"]["listening"],
            false
        );
        assert_eq!(report["build"], serde_json::Value::from(BUILD_ID));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn parses_sources_and_defaults() {
        let o = run_opts("run --source synthetic");
        assert_eq!(o.source, SourceSpec::Synthetic);
        assert_eq!(o.duration, Duration::from_secs(5));
        assert_eq!(o.interval, Duration::from_millis(16));
        assert_eq!(
            run_opts("run --source x11-window:0x400001").source,
            SourceSpec::X11Window(0x40_0001)
        );
        assert_eq!(
            run_opts("run --source window:4242 --seconds 2 --interval-ms 5").source,
            SourceSpec::Window(4242)
        );
        assert_eq!(run_opts("run --source screen").source, SourceSpec::Screen);
        assert_eq!(
            run_opts("run --source test-window").source,
            SourceSpec::TestWindow
        );
        assert_eq!(
            run_opts("run --source x11-screen --display :3")
                .display
                .as_deref(),
            Some(":3")
        );
    }

    #[test]
    fn parses_headless_sources_and_launch() {
        assert_eq!(
            run_opts("run --source headless").source,
            SourceSpec::Headless {
                width: 1280,
                height: 800,
                launch: None
            }
        );
        assert_eq!(
            run_opts("run --source headless:640x480 --launch /usr/bin/xterm --arg -e --arg true")
                .source,
            SourceSpec::Headless {
                width: 640,
                height: 480,
                launch: Some(("/usr/bin/xterm".into(), vec!["-e".into(), "true".into()]))
            }
        );
        for bad in [
            "headless:0x10",
            "headless:640",
            "headless:axb",
            "headless:70000x10",
        ] {
            assert!(
                parse(&args(&format!("run --source {bad}"))).is_err(),
                "{bad}"
            );
        }
        assert!(parse(&args("run --source x11-screen --launch /usr/bin/xterm")).is_err());
        assert!(parse(&args("run --source headless --arg x")).is_err());
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn headless_is_reported_unsupported_off_linux_without_fallback() {
        let outcome = run(&run_opts("run --source headless:64x64 --seconds 1"));
        assert!(outcome.failed);
        let text = outcome.report.to_string();
        assert!(text.contains(r#""kind":"unsupported""#), "{text}");
        assert!(text.contains(r#""source":"headless:64x64""#), "{text}");
    }

    #[test]
    fn a_sampled_synthetic_run_reports_memory_over_time() {
        assert_eq!(
            run_opts("run --source synthetic --sample-seconds 10").sample_every,
            Some(Duration::from_secs(10))
        );
        let outcome = run(&Options {
            source: SourceSpec::Synthetic,
            duration: Duration::from_millis(300),
            interval: Duration::from_millis(5),
            sample_every: Some(Duration::from_millis(50)),
            display: None,
        });
        let text = outcome.report.to_string();
        assert!(text.contains(r#""memory_over_time":{"samples":"#), "{text}");
        #[cfg(any(target_os = "linux", windows))]
        assert!(!text.contains(r#""rss_last_kib":null"#), "{text}");
        assert!(
            text.contains(r#""rss_peak_growth_second_half_kib":"#),
            "{text}"
        );
    }

    #[test]
    fn a_synthetic_snapshot_writes_a_png_of_the_frame() {
        match parse(&args("snapshot --source synthetic --out /tmp/x.png")).unwrap() {
            Command::Snapshot(o, out) => {
                assert_eq!(o.source, SourceSpec::Synthetic);
                assert_eq!(out, std::path::PathBuf::from("/tmp/x.png"));
            }
            other => panic!("expected snapshot, got {other:?}"),
        }
        assert!(parse(&args("snapshot --source synthetic")).is_err());
        assert!(parse(&args("run --source synthetic --out x.png")).is_err());

        let out = std::env::temp_dir().join(format!("spectrum-test-{}.png", std::process::id()));
        let outcome = snapshot_to(
            &Options {
                source: SourceSpec::Synthetic,
                duration: Duration::from_secs(2),
                interval: Duration::from_millis(5),
                sample_every: None,
                display: None,
            },
            &out,
        );
        let text = outcome.report.to_string();
        assert!(!outcome.failed, "{text}");
        assert!(text.contains(r#""width":320,"height":240"#), "{text}");
        let bytes = std::fs::read(&out).unwrap();
        let _ = std::fs::remove_file(&out);
        assert_eq!(
            &bytes[..8],
            &[0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n']
        );
        assert!(
            text.contains(&format!(r#""png_bytes":{}"#, bytes.len())),
            "{text}"
        );
    }

    #[test]
    fn help_and_bad_usage() {
        assert_eq!(parse(&[]).unwrap(), Command::Help);
        assert_eq!(parse(&args("--help")).unwrap(), Command::Help);
        for bad in [
            "frobnicate",
            "run",
            "run --source",
            "run --source teapot",
            "run --source window:0",
            "run --source x11-window:zz",
            "run --source synthetic --seconds 0",
            "run --source synthetic --seconds 99999",
            "run --source synthetic --interval-ms 0",
            "run --source synthetic --bogus 1",
            "run --source synthetic --sample-seconds 0",
        ] {
            assert!(parse(&args(bad)).is_err(), "accepted: {bad}");
        }
    }

    #[test]
    fn a_synthetic_run_reports_frames_latency_and_liveness() {
        let o = Options {
            source: SourceSpec::Synthetic,
            duration: Duration::from_millis(200),
            interval: Duration::from_millis(5),
            sample_every: None,
            display: None,
        };
        let outcome = run(&o);
        assert!(!outcome.failed);
        let text = outcome.report.to_string();
        for want in [
            r#""source":"synthetic""#,
            r#""ended":"completed""#,
            r#""capture":"alive""#,
            r#""surface":"unknown""#,
            r#""delivery":"polled""#,
        ] {
            assert!(text.contains(want), "{want} missing in {text}");
        }
        assert!(!text.contains(r#""frames_recorded":0"#), "{text}");
    }

    #[cfg(windows)]
    #[test]
    fn a_real_window_runs_end_to_end_on_windows() {
        use spectrum_horizon::wgc::test_support::{TestWindow, rgb};
        let Some(window) = TestWindow::create(300, 300, 64, 48, rgb(0x33, 0x66, 0x99)) else {
            return;
        };
        let outcome = run(&Options {
            source: SourceSpec::Window(window.hwnd()),
            duration: Duration::from_secs(1),
            interval: Duration::from_millis(5),
            sample_every: None,
            display: None,
        });
        let text = outcome.report.to_string();
        assert!(!outcome.failed, "{text}");
        for want in [
            r#""ended":"completed""#,
            r#""capture":"alive""#,
            r#""surface":"visible""#,
            r#""delivery":"change_driven""#,
            r#""width":64"#,
        ] {
            assert!(text.contains(want), "{want} missing in {text}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn the_primary_monitor_runs_end_to_end_on_windows() {
        let outcome = run(&Options {
            source: SourceSpec::Screen,
            duration: Duration::from_secs(1),
            interval: Duration::from_millis(5),
            sample_every: None,
            display: None,
        });
        let text = outcome.report.to_string();
        assert!(!outcome.failed, "{text}");
        for want in [
            r#""ended":"completed""#,
            r#""capture":"alive""#,
            r#""delivery":"change_driven""#,
        ] {
            assert!(text.contains(want), "{want} missing in {text}");
        }
    }

    #[test]
    fn a_source_from_another_platform_is_unsupported_not_hidden() {
        #[cfg(not(windows))]
        let spec = SourceSpec::Window(1);
        #[cfg(windows)]
        let spec = SourceSpec::X11Screen;
        let outcome = run(&Options {
            source: spec,
            duration: Duration::from_secs(1),
            interval: Duration::from_millis(5),
            sample_every: None,
            display: None,
        });
        assert!(outcome.failed);
        assert!(
            outcome
                .report
                .to_string()
                .contains(r#""kind":"unsupported""#),
            "{}",
            outcome.report
        );
    }
}
