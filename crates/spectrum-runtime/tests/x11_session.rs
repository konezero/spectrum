//! End to end on a real X server: X11 capture -> session -> lease pool -> history -> diff.
//! Skipped when Xvfb is missing, unless `SPECTRUM_REQUIRE_X11` is set (CI sets it).
#![cfg(target_os = "linux")]

use spectrum_contracts::{ErrorKind, FrameId, Generation, Rect, TimeSource};
use spectrum_horizon::x11::X11Source;
use spectrum_horizon::x11::test_support::{TestWindow, XvfbServer};
use spectrum_runtime::{HistoryConfig, Pump, Session, SessionConfig};

const DARK: u32 = 0x0020_2020;
const WHITE: u32 = 0x00ff_ffff;

#[test]
fn covered_x11_click_is_refused_before_pointer_moves() {
    use spectrum_contracts::{Button, DeliveryStatus, InputAction, MonotonicNanos, SurfaceId};
    use spectrum_horizon::input::{InputSink, x11::X11Input};
    use spectrum_runtime::{InputControl, MAX_LEASE_NS, Target};

    let Some(xvfb) = XvfbServer::start(400, 300) else {
        return;
    };
    let window = TestWindow::create(xvfb.display(), 50, 50, 200, 150, DARK);
    let _cover = TestWindow::create(xvfb.display(), 50, 50, 100, 150, WHITE);
    let mut sink = X11Input::connect(Some(xvfb.display()), window.id()).unwrap();
    let target = Target {
        surface: SurfaceId(1),
        generation: Generation(1),
        width: 200,
        height: 150,
    };
    let mut control = InputControl::new();
    control
        .grant(&mut sink, target, MAX_LEASE_NS, MonotonicNanos(0))
        .unwrap();
    let before = sink.cursor().unwrap();
    let receipt = control.act(
        &mut sink,
        target,
        target.generation,
        &InputAction::Click {
            x: 20.0,
            y: 20.0,
            button: Button::Left,
            count: 1,
        },
        None,
        MonotonicNanos(1),
    );
    assert!(matches!(
        receipt.delivery,
        DeliveryStatus::Refused {
            kind: ErrorKind::NotFocused,
            ..
        }
    ));
    assert_eq!(sink.cursor().unwrap(), before);
    let clear = control.act(
        &mut sink,
        target,
        target.generation,
        &InputAction::Click {
            x: 150.0,
            y: 20.0,
            button: Button::Left,
            count: 1,
        },
        None,
        MonotonicNanos(2),
    );
    assert_eq!(clear.delivery, DeliveryStatus::Sent);
    assert_eq!(sink.cursor().unwrap(), (200, 70));
}

#[test]
fn extra_button_during_x11_drag_ends_lease_and_preserves_partial_receipt() {
    use spectrum_contracts::{Button, DeliveryStatus, InputAction, MonotonicNanos, SurfaceId};
    use spectrum_horizon::input::x11::X11Input;
    use spectrum_horizon::x11::test_support::TestPointer;
    use spectrum_runtime::{InputControl, MAX_LEASE_NS, Target};

    let Some(xvfb) = XvfbServer::start(400, 300) else {
        return;
    };
    let window = TestWindow::create(xvfb.display(), 50, 50, 200, 150, DARK);
    let mut sink = X11Input::connect(Some(xvfb.display()), window.id()).unwrap();
    let target = Target {
        surface: SurfaceId(1),
        generation: Generation(1),
        width: 200,
        height: 150,
    };
    let mut control = InputControl::new();
    control
        .grant(&mut sink, target, MAX_LEASE_NS, MonotonicNanos(0))
        .unwrap();
    let display = xvfb.display().to_owned();
    let (release, wait) = std::sync::mpsc::channel();
    let other = std::thread::spawn(move || {
        let pointer = TestPointer::connect(&display);
        let end = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while pointer.buttons() & 0x100 == 0 {
            assert!(std::time::Instant::now() < end, "drag did not begin");
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        pointer.button(3, true);
        wait.recv_timeout(std::time::Duration::from_secs(3))
            .unwrap();
        pointer.button(3, false);
    });
    let receipt = control.act(
        &mut sink,
        target,
        target.generation,
        &InputAction::Drag {
            x: 20.0,
            y: 40.0,
            to_x: 180.0,
            to_y: 40.0,
            button: Button::Left,
        },
        None,
        MonotonicNanos(1),
    );
    assert!(matches!(
        receipt.delivery,
        DeliveryStatus::Partial {
            kind: ErrorKind::Busy,
            ..
        }
    ));
    assert!(control.lease(MonotonicNanos(2)).is_none());
    assert!(control.receipt_of(receipt.action).is_some());
    assert_eq!(TestPointer::connect(xvfb.display()).buttons(), 0x400);
    release.send(()).unwrap();
    other.join().unwrap();
}

fn recorded(pump: Pump) -> FrameId {
    match pump {
        Pump::Recorded { frame, .. } => frame,
        other => panic!("expected a recorded frame, got {other:?}"),
    }
}

#[test]
fn a_hidden_window_idles_the_session_and_resumes_without_ending_it() {
    let Some(xvfb) = XvfbServer::start(160, 120) else {
        return;
    };
    let win = TestWindow::create(xvfb.display(), 0, 0, 64, 48, DARK);
    let source = X11Source::connect_window(Some(xvfb.display()), win.id()).unwrap();
    let mut session = Session::attach(source, SessionConfig::default());
    assert_eq!(recorded(session.pump().unwrap()), FrameId(1));

    win.unmap();
    assert!(matches!(session.pump().unwrap(), Pump::Idle));
    assert!(matches!(session.pump().unwrap(), Pump::Idle));
    // The last frame stays retrievable while paused.
    assert!(session.image(None, None, None).is_ok());

    win.map();
    win.fill(WHITE);
    assert_eq!(recorded(session.pump().unwrap()), FrameId(2));
}

#[test]
fn real_frames_flow_through_the_session_and_the_diff() {
    let Some(xvfb) = XvfbServer::start(160, 120) else {
        return;
    };
    let win = TestWindow::create(xvfb.display(), 0, 0, 128, 96, DARK);
    let source = X11Source::connect_window(Some(xvfb.display()), win.id()).unwrap();
    let mut session = Session::attach(
        source,
        SessionConfig {
            history: HistoryConfig {
                tile: 32,
                ..HistoryConfig::default()
            },
            ..SessionConfig::default()
        },
    );

    // First frame: nothing to compare against.
    assert_eq!(recorded(session.pump().unwrap()), FrameId(1));
    assert!(
        session
            .history()
            .summary(FrameId(1))
            .unwrap()
            .diff
            .is_none()
    );

    // A 10x10 square at (40, 40) lies entirely inside tile (1, 1) of 32 px tiles.
    win.fill_rect(40, 40, 10, 10, WHITE);
    assert_eq!(recorded(session.pump().unwrap()), FrameId(2));
    let diff = session
        .history()
        .summary(FrameId(2))
        .unwrap()
        .diff
        .as_ref()
        .unwrap();
    assert_eq!(diff.changed_count(), 1);
    assert!(diff.is_changed(1, 1));
    let square = Rect {
        x: 40,
        y: 40,
        width: 10,
        height: 10,
    };
    let activity = session
        .history()
        .motion_since(Some(FrameId(1)), Some(square), 200_000_000)
        .unwrap();
    assert_eq!(activity.motions.len(), 1);
    let motion = activity.motions[0];
    let previous = session.history().summary(FrameId(1)).unwrap();
    assert_eq!(
        motion.comparison_frame,
        Some((FrameId(1), previous.captured_at, TimeSource::Receive))
    );
    assert_eq!(motion.started_time_source, TimeSource::Receive);
    assert_eq!(motion.ended_time_source, TimeSource::Receive);

    // What the user pointed at: the square is white in frame 2 and was dark in frame 1.
    let now = session.image(Some(FrameId(2)), Some(square), None).unwrap();
    assert_eq!(now.source.time_source, TimeSource::Receive);
    assert!(
        now.pixels
            .as_chunks::<4>()
            .0
            .iter()
            .all(|p| *p == [0xff, 0xff, 0xff, 0xff])
    );
    let before = session.image(Some(FrameId(1)), Some(square), None).unwrap();
    assert!(
        before
            .pixels
            .as_chunks::<4>()
            .0
            .iter()
            .all(|p| *p == [0x20, 0x20, 0x20, 0xff])
    );
    // Elsewhere nothing changed.
    let corner = Rect {
        x: 0,
        y: 0,
        width: 10,
        height: 10,
    };
    let untouched = session.image(Some(FrameId(2)), Some(corner), None).unwrap();
    assert!(
        untouched
            .pixels
            .as_chunks::<4>()
            .0
            .iter()
            .all(|p| *p == [0x20, 0x20, 0x20, 0xff])
    );
    // An oversized request is refused, not silently scaled down.
    assert_eq!(
        session.image(None, None, Some(100)).unwrap_err().kind(),
        ErrorKind::QuotaExceeded
    );

    // Nothing drew: the diff must say so (a polled source still delivers a frame).
    assert_eq!(recorded(session.pump().unwrap()), FrameId(3));
    let still = session.history().summary(FrameId(3)).unwrap();
    assert!(still.diff.as_ref().unwrap().is_identical());

    // The on-demand diff over retained pixels agrees with the stored summary.
    let across = session.history().diff(FrameId(1), FrameId(3)).unwrap();
    assert_eq!(across.changed_count(), 1);

    // A resize starts a new generation: old leases go stale, the diff chain restarts.
    let held = session
        .latest_for(std::time::Duration::from_secs(60))
        .unwrap()
        .unwrap();
    win.resize(64, 48);
    win.fill(DARK);
    assert_eq!(recorded(session.pump().unwrap()), FrameId(4));
    assert_eq!(session.diagnostics().session.generation_changes, 1);
    assert_eq!(
        held.with_frame(|_| ()).unwrap_err().kind(),
        ErrorKind::StaleReference
    );
    assert!(
        session
            .history()
            .summary(FrameId(4))
            .unwrap()
            .diff
            .is_none()
    );
    let surface = session.surface().unwrap();
    assert_eq!((surface.width, surface.height), (64, 48));
    assert_eq!(surface.generation, Generation(2));
    assert_eq!(
        session
            .history()
            .diff(FrameId(3), FrameId(4))
            .unwrap_err()
            .kind(),
        ErrorKind::StaleReference
    );

    // The observed window disappears: the session reports it instead of inventing frames.
    win.destroy();
    assert_eq!(
        session.pump().unwrap_err().kind(),
        ErrorKind::StaleReference
    );

    // Closing releases everything and leaves the X server and its windows alone.
    session.close();
    assert!(session.is_closed());
    assert_eq!(session.diagnostics().history_bytes, 0);
    drop(held);
    assert_eq!(session.diagnostics().pool_bytes, 0);
}
