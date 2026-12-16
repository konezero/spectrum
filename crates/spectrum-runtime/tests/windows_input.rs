//! Input on Windows, through the lease checks to real windows. It moves the real cursor,
//! so it runs on a desktop; skipped when there is none unless `SPECTRUM_REQUIRE_WGC`
//! is set.
#![cfg(windows)]

use std::time::Duration;

use spectrum_contracts::{
    Button, DeliveryStatus, ErrorKind, Generation, InputAction, MonotonicNanos, SurfaceId,
};
use spectrum_horizon::input::windows::WindowsInput;
use spectrum_horizon::wgc::test_support::{Received, TestWindow, rgb};
use spectrum_runtime::{InputControl, MAX_LEASE_NS, Target};

#[test]
fn a_click_on_a_point_another_window_covers_is_not_sent() {
    let Some(target) = TestWindow::create_topmost(200, 420, 320, 200, rgb(10, 80, 10)) else {
        return;
    };
    // Created later, so it lies above the target's left half.
    let Some(cover) = TestWindow::create_topmost(200, 420, 160, 200, rgb(80, 10, 10)) else {
        return;
    };
    std::thread::sleep(Duration::from_millis(300));
    let surface = Target {
        surface: SurfaceId(1),
        generation: Generation(1),
        width: 320,
        height: 200,
    };
    let click = |x: f64| InputAction::Click {
        x,
        y: 100.0,
        button: Button::Left,
        count: 1,
    };
    let mut sink = WindowsInput::new(target.hwnd());
    let mut control = InputControl::new();
    control
        .grant(&mut sink, surface, MAX_LEASE_NS, MonotonicNanos(0))
        .unwrap();

    let covered = control.act(
        &mut sink,
        surface,
        surface.generation,
        &click(40.0),
        None,
        MonotonicNanos(1),
    );
    std::thread::sleep(Duration::from_millis(300));
    // The pointer may pass over it; nothing is pressed there.
    assert!(
        cover
            .received()
            .iter()
            .all(|r| matches!(r, Received::Moved(..))),
        "the covering window got {:?}; receipt {:?}",
        cover.received(),
        covered.delivery
    );
    assert!(
        matches!(
            covered.delivery,
            DeliveryStatus::Refused {
                kind: ErrorKind::NotFocused,
                ..
            }
        ),
        "{:?}",
        covered.delivery
    );

    let clear = control.act(
        &mut sink,
        surface,
        surface.generation,
        &click(240.0),
        None,
        MonotonicNanos(2),
    );
    assert_eq!(clear.delivery, DeliveryStatus::Sent);
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        target.received().contains(&Received::LeftDown(240, 100)),
        "{:?}",
        target.received()
    );
}
