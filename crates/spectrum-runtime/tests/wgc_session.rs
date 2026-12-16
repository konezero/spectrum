//! End to end on Windows: Windows Graphics Capture -> session, checking liveness and the
//! capture-to-available latency on a real window. Runs on the Windows CI runner;
//! skipped when no desktop is available unless `SPECTRUM_REQUIRE_WGC` is set.
#![cfg(windows)]

use std::time::{Duration, Instant};

use spectrum_horizon::wgc::WgcSource;
use spectrum_horizon::wgc::test_support::{TestWindow, required, rgb};
use spectrum_runtime::{CaptureState, Pump, Session, SessionConfig};

#[test]
fn a_real_window_reports_liveness_and_a_measured_latency() {
    let Some(window) = TestWindow::create(200, 200, 64, 48, rgb(0x33, 0x66, 0x99)) else {
        return;
    };
    let source = match WgcSource::connect_window(window.hwnd()) {
        Ok(source) => source,
        Err(e) if !required() => {
            eprintln!("skipped: {e}");
            return;
        }
        Err(e) => panic!("cannot capture the test window: {e}"),
    };
    let mut session = Session::attach(source, SessionConfig::default());

    for i in 0..20u8 {
        window.set_color(rgb(i * 10, 255 - i * 10, 0x40));
        let deadline = Instant::now() + Duration::from_secs(5);
        while !matches!(session.pump().unwrap(), Pump::Recorded { .. }) {
            assert!(Instant::now() < deadline, "no frame after change {i}");
            std::thread::sleep(Duration::from_millis(2));
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    let freshness = session.freshness();
    assert_eq!(freshness.capture, CaptureState::Alive);
    assert!(freshness.newest_frame.is_some());

    let latency = session.diagnostics().latency;
    // WGC frames carry a capture time, so every recorded frame is measured.
    assert!(latency.measured >= 20, "{latency:?}");
    assert_eq!(latency.unmeasurable, 0, "{latency:?}");
    // A sanity bound, not a target: the probes measured tens of milliseconds here.
    let p95 = latency.p95_nanos.expect("latency percentiles");
    assert!(p95 < 1_000_000_000, "{latency:?}");
}
