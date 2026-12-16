//! Helpers for tests that need a real X server. Compiled for this crate's own tests
//! and, with the `test-support` feature, for tests in other crates.
//!
//! If Xvfb is not installed the helpers return `None` and the test is skipped with a
//! message. When `SPECTRUM_REQUIRE_X11` is set (CI does this) a missing Xvfb panics
//! instead, so a skipped test can never pass as green there.

use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    ChangeGCAux, ChangeWindowAttributesAux, ConfigureWindowAux, ConnectionExt, CreateGCAux,
    CreateWindowAux, Rectangle, WindowClass,
};
use x11rb::protocol::xtest::ConnectionExt as _;
use x11rb::rust_connection::RustConnection;

/// Test-only synthetic pointer input on an isolated X server.
pub struct TestPointer {
    conn: RustConnection,
    root: u32,
}

impl TestPointer {
    pub fn connect(display: &str) -> Self {
        let (conn, screen) = RustConnection::connect(Some(display)).expect("connect to Xvfb");
        let root = conn.setup().roots[screen].root;
        Self { conn, root }
    }

    pub fn buttons(&self) -> u16 {
        u16::from(
            self.conn
                .query_pointer(self.root)
                .unwrap()
                .reply()
                .unwrap()
                .mask,
        ) & 0x1f00
    }

    pub fn button(&self, number: u8, pressed: bool) {
        self.conn
            .xtest_fake_input(if pressed { 4 } else { 5 }, number, 0, self.root, 0, 0, 0)
            .unwrap()
            .check()
            .unwrap();
    }
}

/// A private virtual X server, stopped when dropped.
pub struct XvfbServer {
    child: Child,
    display: String,
}

impl XvfbServer {
    /// A 24-bit screen. `None` if Xvfb is unavailable and not required.
    pub fn start(width: u16, height: u16) -> Option<Self> {
        Self::start_with_depth(width, height, 24)
    }

    pub fn start_with_depth(width: u16, height: u16, depth: u8) -> Option<Self> {
        let spawned = Command::new("Xvfb")
            .args([
                "-displayfd",
                "1",
                "-screen",
                "0",
                &format!("{width}x{height}x{depth}"),
                "-nolisten",
                "tcp",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn();
        let mut child = match spawned {
            Ok(child) => child,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Self::unavailable("Xvfb is not installed");
            }
            Err(e) => panic!("cannot start Xvfb: {e}"),
        };

        // Xvfb writes the display number it chose to the given fd once it is ready.
        let stdout = child.stdout.take().expect("stdout is piped");
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let mut line = String::new();
            let read = BufReader::new(stdout).read_line(&mut line);
            let _ = tx.send((read, line));
        });
        match rx.recv_timeout(Duration::from_secs(20)) {
            Ok((Ok(n), line)) if n > 0 => Some(Self {
                child,
                display: format!(":{}", line.trim()),
            }),
            other => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("Xvfb did not report a display: {other:?}");
            }
        }
    }

    fn unavailable(why: &str) -> Option<Self> {
        if std::env::var_os("SPECTRUM_REQUIRE_X11").is_some() {
            panic!("{why}, but SPECTRUM_REQUIRE_X11 is set");
        }
        eprintln!("skipping X11 test: {why}");
        None
    }

    /// The display name, for example `:0`.
    pub fn display(&self) -> &str {
        &self.display
    }
}

impl Drop for XvfbServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A window drawn by the test, standing in for an application.
pub struct TestWindow {
    conn: RustConnection,
    window: u32,
    gc: u32,
}

impl TestWindow {
    /// Creates and maps a window filled with `color` (0xRRGGBB on a 24-bit screen).
    pub fn create(display: &str, x: i16, y: i16, width: u16, height: u16, color: u32) -> Self {
        let (conn, screen_num) = RustConnection::connect(Some(display)).expect("connect to Xvfb");
        let screen = &conn.setup().roots[screen_num];
        let (root, depth, visual) = (screen.root, screen.root_depth, screen.root_visual);
        let window = conn.generate_id().expect("window id");
        conn.create_window(
            depth,
            window,
            root,
            x,
            y,
            width,
            height,
            0,
            WindowClass::INPUT_OUTPUT,
            visual,
            &CreateWindowAux::new().background_pixel(color),
        )
        .expect("create window");
        let gc = conn.generate_id().expect("gc id");
        conn.create_gc(gc, window, &CreateGCAux::new())
            .expect("create gc");
        conn.map_window(window).expect("map window");
        let this = Self { conn, window, gc };
        this.sync();
        this
    }

    pub fn id(&self) -> u32 {
        self.window
    }

    /// Fills the whole window.
    pub fn fill(&self, color: u32) {
        self.conn
            .change_window_attributes(
                self.window,
                &ChangeWindowAttributesAux::new().background_pixel(color),
            )
            .expect("set background");
        self.conn
            .clear_area(false, self.window, 0, 0, 0, 0)
            .expect("clear area");
        self.sync();
    }

    pub fn fill_rect(&self, x: i16, y: i16, width: u16, height: u16, color: u32) {
        self.conn
            .change_gc(self.gc, &ChangeGCAux::new().foreground(color))
            .expect("set foreground");
        self.conn
            .poly_fill_rectangle(
                self.window,
                self.gc,
                &[Rectangle {
                    x,
                    y,
                    width,
                    height,
                }],
            )
            .expect("fill rectangle");
        self.sync();
    }

    pub fn resize(&self, width: u16, height: u16) {
        self.conn
            .configure_window(
                self.window,
                &ConfigureWindowAux::new()
                    .width(u32::from(width))
                    .height(u32::from(height)),
            )
            .expect("resize window");
        self.sync();
    }

    /// Hides the window (it keeps existing), as a minimized or closed-to-tray window is.
    pub fn unmap(&self) {
        self.conn.unmap_window(self.window).expect("unmap window");
        self.sync();
    }

    /// Shows a hidden window again.
    pub fn map(&self) {
        self.conn.map_window(self.window).expect("map window");
        self.sync();
    }

    pub fn destroy(&self) {
        self.conn
            .destroy_window(self.window)
            .expect("destroy window");
        self.sync();
    }

    /// Waits until the server has processed every request sent so far.
    fn sync(&self) {
        self.conn
            .get_input_focus()
            .expect("sync request")
            .reply()
            .expect("sync reply");
    }
}

/// Colors of `run_input_probe`'s window (0xRRGGBB).
pub const PROBE_IDLE: u32 = 0x0080_8080;
pub const PROBE_CLICKED: u32 = 0x0000_c000;
pub const PROBE_TYPED_X: u32 = 0x0000_00c0;
pub const PROBE_OTHER_KEY: u32 = 0x00c0_0000;

/// A small X client standing in for an application under input: it maps a `width`x`height`
/// window at (`x`, `y`) on the display named by `DISPLAY` (authenticated through
/// `XAUTHORITY`), then for `seconds` turns `PROBE_CLICKED` on a button press inside it,
/// `PROBE_TYPED_X` on the key that types `x`, and `PROBE_OTHER_KEY` on any other key.
pub fn run_input_probe(x: i16, y: i16, width: u16, height: u16, seconds: u64) {
    use x11rb::protocol::Event;
    use x11rb::protocol::xproto::{EventMask, InputFocus};

    let display = std::env::var("DISPLAY").expect("DISPLAY names the display");
    let window = TestWindow::create(&display, x, y, width, height, PROBE_IDLE);
    let conn = &window.conn;
    conn.change_window_attributes(
        window.window,
        &ChangeWindowAttributesAux::new()
            .event_mask(EventMask::BUTTON_PRESS | EventMask::KEY_PRESS | EventMask::EXPOSURE),
    )
    .expect("select input");
    window.sync();
    let setup = conn.setup();
    let min = setup.min_keycode;
    let mapping = conn
        .get_keyboard_mapping(min, setup.max_keycode - min + 1)
        .expect("keyboard mapping")
        .reply()
        .expect("keyboard mapping reply");
    let deadline = std::time::Instant::now() + Duration::from_secs(seconds);
    while std::time::Instant::now() < deadline {
        match conn.poll_for_event().expect("X events") {
            Some(Event::ButtonPress(_)) => {
                conn.set_input_focus(InputFocus::PARENT, window.window, 0u32)
                    .expect("focus");
                window.fill(PROBE_CLICKED);
            }
            Some(Event::KeyPress(key)) => {
                let index =
                    usize::from(key.detail - min) * usize::from(mapping.keysyms_per_keycode);
                let typed_x = mapping.keysyms.get(index) == Some(&u32::from(b'x'));
                window.fill(if typed_x {
                    PROBE_TYPED_X
                } else {
                    PROBE_OTHER_KEY
                });
            }
            Some(_) => {}
            None => thread::sleep(Duration::from_millis(5)),
        }
    }
}
