//! Headless capture on Linux: a runtime-owned Xvfb server whose screen is read through the
//! existing X11 backend. This is the Phase 5 "Headless" capture mode, not a security
//! boundary: Xvfb has no compositor, no GPU acceleration and shares the machine's user
//! account with every process launched into it.
//!
//! The server only accepts clients that present a random MIT-MAGIC-COOKIE-1 created for it
//! (`-auth`), listens on no TCP port, and does not reset when its last client leaves.
//! The cookie lives in a private (0700) directory, in a 0600 file passed to processes
//! launched into the display as `XAUTHORITY`; `WAYLAND_DISPLAY` is removed for them so
//! toolkits do not pick another session.
//!
//! Lifecycle: dropping a `HeadlessDisplay` (or the `HeadlessScreenSource` that owns it)
//! stops the server and removes the cookie directory. X clients launched into it then lose
//! their display; Spectrum does not otherwise terminate them. Xvfb is also started with a
//! parent-death signal (`SIGTERM`), so it stops when this process dies without unwinding;
//! the cookie directory is then left behind. The signal follows the thread that called
//! `start`: start the display on a thread that outlives it (Spectrum uses the main thread).
//!
//! Capture (`screen_source`) and input (`screen_input`) connect to exactly this display
//! with its cookie, never through `DISPLAY` or the `XAUTHORITY` file, so neither can
//! reach another X server.
//!
//! When Xvfb is not installed, or does not report a display, `start` returns
//! `unsupported`. Nothing falls back to capturing the person's own desktop: a caller
//! that wants attached capture must ask for it explicitly.

use std::ffi::{OsStr, OsString};
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use spectrum_contracts::{ErrorKind, Frame, MonotonicNanos, SpectrumError, Surface, Visibility};

use super::X11Source;
use crate::CaptureSource;
use crate::application::LaunchedApplication;
use crate::input::x11::X11Input;

const AUTH_NAME: &[u8] = b"MIT-MAGIC-COOKIE-1";
const START_TIMEOUT: Duration = Duration::from_secs(10);
/// Xvfb allocates its framebuffer up front; keep it within the X11 backend's frame limit.
const MAX_SCREEN_PIXELS: u64 = 32 * 1024 * 1024;

fn unsupported(why: impl Into<String>) -> SpectrumError {
    SpectrumError::new(ErrorKind::Unsupported, why.into())
}

fn io_failed(what: &str, e: &std::io::Error) -> SpectrumError {
    unsupported(format!("headless display: {what}: {e}"))
}

/// A private virtual X server owned by this process.
pub struct HeadlessDisplay {
    child: Child,
    display: String,
    size: (u16, u16),
    cookie: [u8; 16],
    auth_dir: PathBuf,
    auth_file: PathBuf,
}

impl HeadlessDisplay {
    /// Starts Xvfb with one `width`×`height` 24-bit screen.
    pub fn start(width: u16, height: u16) -> Result<Self, SpectrumError> {
        if width == 0 || height == 0 {
            return Err(SpectrumError::new(
                ErrorKind::InvalidArgument,
                "headless display size must be at least 1x1",
            ));
        }
        if u64::from(width) * u64::from(height) > MAX_SCREEN_PIXELS {
            return Err(SpectrumError::new(
                ErrorKind::QuotaExceeded,
                "headless display exceeds 32 Mpixel",
            ));
        }
        let cookie = random_cookie()?;
        let auth_dir = private_dir()?;
        let auth_file = auth_dir.join("Xauthority");
        let written = write_xauthority(&auth_file, &cookie);
        if let Err(e) = written {
            let _ = fs::remove_dir_all(&auth_dir);
            return Err(e);
        }
        match spawn_xvfb(width, height, &auth_file) {
            Ok((child, display)) => Ok(Self {
                child,
                display,
                size: (width, height),
                cookie,
                auth_dir,
                auth_file,
            }),
            Err(e) => {
                let _ = fs::remove_dir_all(&auth_dir);
                Err(e)
            }
        }
    }

    /// The display name, for example `:3`.
    pub fn display(&self) -> &str {
        &self.display
    }

    /// The screen size in pixels, as started.
    pub fn size(&self) -> (u16, u16) {
        self.size
    }

    /// The private X authority file (one MIT-MAGIC-COOKIE-1 entry) for this display.
    pub fn auth_file(&self) -> &Path {
        &self.auth_file
    }

    /// The Xvfb process id.
    pub fn server_pid(&self) -> u32 {
        self.child.id()
    }

    /// A new capture of this display's whole screen, authenticated with its cookie.
    /// The source does not keep the server alive; once the server stops it fails.
    pub fn screen_source(&self) -> Result<X11Source, SpectrumError> {
        X11Source::connect_screen_with_auth(&self.display, AUTH_NAME, &self.cookie)
    }

    /// XTEST input for this display's whole screen, authenticated with its cookie.
    /// Points are screen pixels of this display; the connection cannot reach another one.
    pub fn screen_input(&self) -> Result<X11Input, SpectrumError> {
        X11Input::connect_screen_with_auth(&self.display, AUTH_NAME, &self.cookie)
    }

    /// Launches an explicit executable into this display: `DISPLAY` and `XAUTHORITY`
    /// point at it and `WAYLAND_DISPLAY` is removed. No shell is used.
    pub fn launch(
        &self,
        executable: &Path,
        arguments: &[OsString],
    ) -> Result<LaunchedApplication, String> {
        LaunchedApplication::launch_with_environment(
            executable,
            arguments,
            &[
                ("DISPLAY", OsStr::new(&self.display)),
                ("XAUTHORITY", self.auth_file.as_os_str()),
            ],
            &["WAYLAND_DISPLAY"],
        )
    }

    /// Captures this display's whole screen. The source keeps the server alive.
    pub fn into_screen_source(self) -> Result<HeadlessScreenSource, SpectrumError> {
        let source = self.screen_source()?;
        Ok(HeadlessScreenSource {
            source,
            _server: self,
        })
    }
}

impl Drop for HeadlessDisplay {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.auth_dir);
    }
}

/// The screen of a runtime-owned headless display. Field order matters: the X connection
/// is closed before the server is stopped.
pub struct HeadlessScreenSource {
    source: X11Source,
    _server: HeadlessDisplay,
}

impl HeadlessScreenSource {
    /// The display name, for example `:3`.
    pub fn display(&self) -> &str {
        self._server.display()
    }
}

impl CaptureSource for HeadlessScreenSource {
    fn surface(&self) -> &Surface {
        self.source.surface()
    }

    fn now(&self) -> MonotonicNanos {
        self.source.now()
    }

    fn poll_frame(&mut self) -> Result<Option<Frame>, SpectrumError> {
        self.source.poll_frame()
    }

    fn visibility(&self) -> Visibility {
        self.source.visibility()
    }
}

fn random_cookie() -> Result<[u8; 16], SpectrumError> {
    let mut cookie = [0u8; 16];
    fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut cookie))
        .map_err(|e| io_failed("cannot read /dev/urandom", &e))?;
    Ok(cookie)
}

fn private_dir() -> Result<PathBuf, SpectrumError> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let base = std::env::temp_dir();
    for _ in 0..16 {
        let tag = u64::from_le_bytes(random_cookie()?[..8].try_into().unwrap_or_default());
        let dir = base.join(format!(
            "spectrum-headless-{}-{}-{tag:016x}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        match DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(io_failed("cannot create the private directory", &e)),
        }
    }
    Err(unsupported(
        "headless display: no unused private directory name",
    ))
}

/// One Xauthority entry for any address and display number (FamilyWild, empty number),
/// in the libXau file format: big-endian u16 lengths before each field.
fn xauthority_entry(cookie: &[u8; 16]) -> Vec<u8> {
    let mut entry = Vec::with_capacity(48);
    entry.extend_from_slice(&0xffff_u16.to_be_bytes());
    for field in [&[][..], &[][..], AUTH_NAME, &cookie[..]] {
        entry.extend_from_slice(&u16::try_from(field.len()).unwrap_or(0).to_be_bytes());
        entry.extend_from_slice(field);
    }
    entry
}

fn write_xauthority(path: &Path, cookie: &[u8; 16]) -> Result<(), SpectrumError> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .and_then(|mut f| f.write_all(&xauthority_entry(cookie)))
        .map_err(|e| io_failed("cannot write the X authority file", &e))
}

fn spawn_xvfb(width: u16, height: u16, auth: &Path) -> Result<(Child, String), SpectrumError> {
    let mut command = Command::new("Xvfb");
    crate::parent_death::terminate_with_parent(&mut command);
    let spawned = command
        .arg("-displayfd")
        .arg("1")
        .arg("-screen")
        .arg("0")
        .arg(format!("{width}x{height}x24"))
        .arg("-auth")
        .arg(auth)
        .args(["-nolisten", "tcp", "-noreset"])
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn();
    let mut child = match spawned {
        Ok(child) => child,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(unsupported(
                "headless display needs Xvfb, which is not installed",
            ));
        }
        Err(e) => return Err(io_failed("cannot start Xvfb", &e)),
    };
    // Xvfb writes the display number it chose to the given fd once it accepts clients.
    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(unsupported("headless display: Xvfb has no output pipe"));
    };
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut line = String::new();
        let read = BufReader::new(stdout).read_line(&mut line);
        let _ = tx.send(read.map(|_| line));
    });
    match rx.recv_timeout(START_TIMEOUT) {
        Ok(Ok(line)) if !line.trim().is_empty() && line.trim().parse::<u32>().is_ok() => {
            Ok((child, format!(":{}", line.trim())))
        }
        other => {
            let _ = child.kill();
            let _ = child.wait();
            Err(unsupported(format!(
                "headless display: Xvfb did not report a display ({})",
                match other {
                    Ok(Ok(_)) => "it exited or printed nothing".to_owned(),
                    Ok(Err(e)) => e.to_string(),
                    Err(_) => "timed out".to_owned(),
                }
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xauthority_entry_matches_the_libxau_layout() {
        let cookie = [7u8; 16];
        let entry = xauthority_entry(&cookie);
        let mut expected = vec![0xff, 0xff, 0, 0, 0, 0, 0, 18];
        expected.extend_from_slice(b"MIT-MAGIC-COOKIE-1");
        expected.extend_from_slice(&[0, 16]);
        expected.extend_from_slice(&cookie);
        assert_eq!(entry, expected);
    }

    #[test]
    fn invalid_or_oversized_sizes_are_refused_before_starting() {
        assert_eq!(
            HeadlessDisplay::start(0, 10).err().unwrap().kind(),
            ErrorKind::InvalidArgument
        );
        assert_eq!(
            HeadlessDisplay::start(8192, 8192).err().unwrap().kind(),
            ErrorKind::QuotaExceeded
        );
    }

    /// `None` when Xvfb is missing and `SPECTRUM_REQUIRE_X11` is unset (the test skips).
    fn start(width: u16, height: u16) -> Option<HeadlessDisplay> {
        match HeadlessDisplay::start(width, height) {
            Ok(display) => Some(display),
            Err(e)
                if e.kind() == ErrorKind::Unsupported
                    && e.detail().contains("not installed")
                    && std::env::var_os("SPECTRUM_REQUIRE_X11").is_none() =>
            {
                eprintln!("skipping headless test: {}", e.detail());
                None
            }
            Err(e) => panic!("headless display failed: {e:?}"),
        }
    }

    #[test]
    fn captures_the_headless_screen_and_cleans_up() {
        let Some(server) = start(320, 200) else {
            return;
        };
        let auth_dir = server.auth_dir.clone();
        let mode = fs::metadata(&auth_dir).unwrap().permissions();
        assert_eq!(
            std::os::unix::fs::PermissionsExt::mode(&mode) & 0o777,
            0o700
        );
        let mut source = server.into_screen_source().unwrap();
        let frame = source.poll_frame().unwrap().expect("a polled frame");
        assert_eq!((frame.width, frame.height), (320, 200));
        assert_eq!(frame.pixels.len(), 320 * 200 * 4);
        drop(source);
        assert!(!auth_dir.exists(), "the cookie directory is removed");
    }

    #[test]
    fn a_client_without_the_cookie_is_refused() {
        let Some(server) = start(64, 64) else {
            return;
        };
        let err = X11Source::connect_screen_with_auth(server.display(), b"", b"")
            .err()
            .expect("no cookie, no connection");
        assert_eq!(err.kind(), ErrorKind::PermissionDenied);
        let wrong = X11Source::connect_screen_with_auth(server.display(), AUTH_NAME, &[0u8; 16])
            .err()
            .expect("wrong cookie, no connection");
        assert_eq!(wrong.kind(), ErrorKind::PermissionDenied);
    }

    const CHILD_COLOR: u32 = 0x0033_6699;

    /// Runs only as the child of `a_launched_client_is_captured`: an ordinary X client that
    /// finds the display through `DISPLAY` and `XAUTHORITY`, maps a window, then exits.
    #[test]
    #[ignore = "helper process for a_launched_client_is_captured"]
    fn headless_child_draws_a_window() {
        let Some(auth) = std::env::var_os("XAUTHORITY") else {
            return;
        };
        if !auth.to_string_lossy().contains("spectrum-headless-") {
            return;
        }
        let display = std::env::var("DISPLAY").unwrap();
        let _window =
            super::super::test_support::TestWindow::create(&display, 10, 20, 50, 40, CHILD_COLOR);
        std::thread::sleep(Duration::from_secs(5));
    }

    #[test]
    fn a_launched_client_is_captured() {
        let Some(server) = start(160, 120) else {
            return;
        };
        let exe = std::env::current_exe().unwrap();
        let mut app = server
            .launch(
                &exe,
                &[
                    "--exact".into(),
                    "x11::headless::tests::headless_child_draws_a_window".into(),
                    "--ignored".into(),
                ],
            )
            .unwrap();
        let mut source = server.into_screen_source().unwrap();
        let bgra = [0x99, 0x66, 0x33, 0xff];
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        let seen = loop {
            let frame = source.poll_frame().unwrap().expect("a polled frame");
            let at = |x: usize, y: usize| {
                let i = (y * 160 + x) * 4;
                [
                    frame.pixels[i],
                    frame.pixels[i + 1],
                    frame.pixels[i + 2],
                    frame.pixels[i + 3],
                ]
            };
            if at(30, 40) == bgra {
                assert_ne!(at(5, 5), bgra, "only the child's window has its color");
                break true;
            }
            if std::time::Instant::now() > deadline {
                break false;
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        assert!(seen, "the launched client's window appeared in the capture");
        drop(source);
        let _ = app.try_wait();
    }

    #[test]
    fn screen_input_moves_the_pointer_of_this_display_only() {
        use crate::input::{InputSink, ScreenAction};
        use x11rb::connection::Connection;
        use x11rb::protocol::xproto::ConnectionExt as _;

        let Some(server) = start(200, 100) else {
            return;
        };
        let mut input = server.screen_input().unwrap();
        assert_eq!(input.origin().unwrap(), (0, 0));
        assert!(
            input.is_foreground().unwrap(),
            "the whole screen is the target"
        );
        assert!(input.is_at(150, 90).unwrap());
        input
            .deliver(&ScreenAction::Hover { x: 40, y: 30 })
            .map_err(|e| e.error)
            .unwrap();
        let (conn, screen) =
            super::super::connect_with_auth(server.display(), AUTH_NAME, &server.cookie).unwrap();
        let root = conn.setup().roots[screen].root;
        let pointer = conn.query_pointer(root).unwrap().reply().unwrap();
        assert_eq!((pointer.root_x, pointer.root_y), (40, 30));
        assert_eq!(input.cursor().unwrap(), (40, 30));
        let refused = super::super::connect_with_auth(server.display(), AUTH_NAME, &[1u8; 16]);
        assert_eq!(refused.err().unwrap().kind(), ErrorKind::PermissionDenied);
    }

    const PDEATH_HELPER: &str = "SPECTRUM_HEADLESS_PDEATH_HELPER";

    /// Runs only as the child of `xvfb_stops_when_its_owner_is_killed`: starts a headless
    /// display, reports the Xvfb pid and cookie directory, then waits to be killed.
    #[test]
    #[ignore = "helper process for xvfb_stops_when_its_owner_is_killed"]
    fn headless_owner_waits_to_be_killed() {
        if std::env::var_os(PDEATH_HELPER).is_none() {
            return;
        }
        let Some(server) = start(64, 64) else {
            println!("SKIP");
            return;
        };
        println!("XVFB {} {}", server.server_pid(), server.auth_dir.display());
        std::io::stdout().flush().unwrap();
        std::thread::sleep(Duration::from_secs(60));
    }

    fn process_running(pid: u32) -> bool {
        // A zombie has exited; it only waits for its new parent to reap it.
        fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|stat| {
                let state = stat.rsplit_once(") ")?.1.chars().next()?;
                Some(state != 'Z' && state != 'X')
            })
            .unwrap_or(false)
    }

    #[test]
    fn xvfb_stops_when_its_owner_is_killed() {
        if HeadlessDisplay::start(1, 1).is_err_and(|e| e.detail().contains("not installed"))
            && std::env::var_os("SPECTRUM_REQUIRE_X11").is_none()
        {
            eprintln!("skipping headless test: Xvfb is not installed");
            return;
        }
        let mut owner = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "x11::headless::tests::headless_owner_waits_to_be_killed",
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(PDEATH_HELPER, "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(owner.stdout.take().unwrap()).lines();
        let report = lines
            .by_ref()
            .map_while(Result::ok)
            // libtest prints the test name on the same line first.
            .find_map(|line| {
                line.split_once("XVFB ")
                    .map(|(_, report)| report.to_owned())
            });
        let Some(report) = report else {
            let _ = owner.kill();
            let _ = owner.wait();
            panic!("the helper did not start a headless display");
        };
        let (pid, auth_dir) = report.split_once(' ').unwrap();
        let pid: u32 = pid.parse().unwrap();
        assert!(process_running(pid), "Xvfb runs while its owner lives");
        // SIGKILL: no destructor runs in the owner.
        owner.kill().unwrap();
        owner.wait().unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while process_running(pid) && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        let stopped = !process_running(pid);
        // The killed owner could not remove its cookie directory.
        let _ = fs::remove_dir_all(auth_dir);
        assert!(stopped, "Xvfb {pid} stopped after its owner was killed");
    }

    #[test]
    fn launched_processes_get_the_display_and_cookie_only() {
        let Some(server) = start(64, 64) else {
            return;
        };
        let script = format!(
            "test \"$DISPLAY\" = '{}' && test \"$XAUTHORITY\" = '{}' && test -z \"${{WAYLAND_DISPLAY+x}}\"",
            server.display(),
            server.auth_file.display()
        );
        let mut app = server
            .launch(Path::new("/bin/sh"), &["-c".into(), script.into()])
            .unwrap();
        let status = loop {
            if let Some(status) = app.try_wait().unwrap() {
                break status;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        assert!(status.success(), "the child saw the headless environment");
    }
}
