//! Session-owned records for direct launches; discovered windows are never adopted.
use spectrum_horizon::application::LaunchedApplication;
use spectrum_horizon::targets::WindowInfo;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const MAX_LAUNCHES: usize = 8;

/// Runtime-owned launch records. Dropping this table does not close applications.
pub struct Applications {
    launches: Vec<LaunchedApplication>,
    allowed: Vec<(PathBuf, Vec<OsString>)>,
    session: u64,
}

/// Session-local launch record, not an OS process or window identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LaunchId {
    session: u64,
    index: usize,
}

/// Relationship between an observed window and a directly launched process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowRelation {
    DirectProcess,
    DifferentProcess,
    Unknown,
}

fn compare_identity(launched: Option<(u32, u64)>, window: &WindowInfo) -> WindowRelation {
    match (launched, window.pid.zip(window.process_start)) {
        (Some(a), Some(b)) if a == b => WindowRelation::DirectProcess,
        (Some(_), Some(_)) => WindowRelation::DifferentProcess,
        _ => WindowRelation::Unknown,
    }
}

static NEXT_SESSION: AtomicU64 = AtomicU64::new(1);

impl Default for Applications {
    fn default() -> Self {
        let session = NEXT_SESSION
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
            .expect("application session IDs exhausted");
        Self {
            launches: Vec::new(),
            allowed: Vec::new(),
            session,
        }
    }
}

impl Applications {
    /// Register a complete executable and argument vector from a trusted caller.
    /// Registration does not start it or grant observation scope.
    pub fn allow_launch(
        &mut self,
        executable: &Path,
        arguments: &[OsString],
    ) -> Result<usize, String> {
        if self.allowed.len() >= MAX_LAUNCHES {
            return Err("quota_exceeded: launch allowlist limit reached".into());
        }
        if !executable.is_absolute() || !executable.is_file() {
            return Err("invalid_argument: executable must be an absolute file path".into());
        }
        #[cfg(windows)]
        if !executable
            .extension()
            .is_some_and(|s| s.eq_ignore_ascii_case("exe"))
        {
            return Err("unsupported: only native executable files are supported".into());
        }
        if arguments.len() > 64 {
            return Err("quota_exceeded: application argument limit reached".into());
        }
        self.allowed
            .push((executable.to_path_buf(), arguments.to_vec()));
        Ok(self.allowed.len() - 1)
    }

    /// Start a previously authorized exact command by slot, never caller-supplied arguments.
    pub fn launch_allowed(&mut self, slot: usize) -> Result<LaunchId, String> {
        let (path, args) = self
            .allowed
            .get(slot)
            .cloned()
            .ok_or("permission_denied: launch slot is not authorized")?;
        self.launch(&path, &args)
    }

    pub fn allowed_count(&self) -> usize {
        self.allowed.len()
    }

    /// Start a direct child. The caller must authorize executable and arguments.
    /// A successful PID identifies only the child, not any delegated process or window.
    pub fn launch(
        &mut self,
        executable: &Path,
        arguments: &[OsString],
    ) -> Result<LaunchId, String> {
        if self.launches.len() >= MAX_LAUNCHES {
            return Err("quota_exceeded: application launch record limit reached".into());
        }
        let application = LaunchedApplication::launch(executable, arguments)?;
        self.launches.push(application);
        Ok(LaunchId {
            session: self.session,
            index: self.launches.len() - 1,
        })
    }

    /// Original direct-child PID, which may be reused after exit; not an identity.
    pub fn pid(&self, id: LaunchId) -> Option<u32> {
        (id.session == self.session)
            .then(|| self.launches.get(id.index))
            .flatten()
            .map(LaunchedApplication::pid)
    }

    /// Verified OS identity of the direct child, if available for this record.
    /// Caller must still check visibility, policy and current window ownership.
    pub fn identity(&self, id: LaunchId) -> Option<(u32, u64)> {
        (id.session == self.session)
            .then(|| self.launches.get(id.index))
            .flatten()
            .and_then(LaunchedApplication::identity)
    }

    /// Compare a current OS window observation against a launch record. This
    /// reports identity only; it does not authorize or capture the window.
    /// An invalid record is distinct from an unverifiable process identity.
    pub fn window_relation(&self, id: LaunchId, window: &WindowInfo) -> Option<WindowRelation> {
        if id.session != self.session {
            return None;
        }
        let app = self.launches.get(id.index)?;
        Some(compare_identity(app.identity(), window))
    }

    /// Request close only for a window verified as belonging to this direct
    /// child. The caller must separately authorize the close operation.
    pub fn request_window_close(&self, id: LaunchId, window: &WindowInfo) -> Result<(), String> {
        match self.window_relation(id, window) {
            Some(WindowRelation::DirectProcess) => spectrum_horizon::targets::request_close(window),
            Some(WindowRelation::DifferentProcess | WindowRelation::Unknown) => Err(
                "permission_denied: window is not verified as belonging to the launched process"
                    .into(),
            ),
            None => Err("stale_reference: launch record is unavailable".into()),
        }
    }

    /// Report direct-child exit for this launch record, without terminating it.
    pub fn exited(&mut self, id: LaunchId) -> Result<Option<bool>, String> {
        if id.session != self.session {
            return Ok(None);
        }
        let Some(app) = self.launches.get_mut(id.index) else {
            return Ok(None);
        };
        app.try_wait().map(|status| Some(status.is_some()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn launch_tracks_only_its_own_record_and_observes_exit() {
        let mut apps = Applications::default();
        assert!(apps.launch(Path::new("relative-program"), &[]).is_err());
        assert_eq!(
            apps.exited(LaunchId {
                session: apps.session,
                index: 0
            })
            .unwrap(),
            None
        );
        let executable = std::env::current_exe().unwrap();
        let id = apps
            .launch(&executable, &[OsString::from("--list")])
            .unwrap();
        assert!(apps.pid(id).is_some_and(|pid| pid > 0));
        #[cfg(windows)]
        assert_eq!(apps.identity(id).map(|value| value.0), apps.pid(id));
        #[cfg(not(windows))]
        assert_eq!(apps.identity(id), None);
        assert_eq!(
            apps.exited(LaunchId {
                session: apps.session,
                index: 1
            })
            .unwrap(),
            None
        );
        let mut other = Applications::default();
        assert_eq!(other.pid(id), None);
        assert_eq!(other.identity(id), None);
        assert_eq!(other.exited(id).unwrap(), None);
        let deadline = Instant::now() + Duration::from_secs(10);
        while apps.exited(id).unwrap() != Some(true) {
            assert!(Instant::now() < deadline, "launched fixture did not exit");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(apps.exited(id).unwrap(), Some(true));
    }

    #[cfg(windows)]
    #[test]
    fn visible_child_fixture() {
        if !std::env::args().any(|arg| arg == "--exact") {
            return;
        }
        let _window = spectrum_horizon::wgc::test_support::TestWindow::create(
            100,
            100,
            220,
            160,
            spectrum_horizon::wgc::test_support::rgb(20, 30, 40),
        )
        .expect("interactive desktop required for fixture");
        std::thread::sleep(Duration::from_secs(3));
    }

    #[cfg(windows)]
    #[test]
    fn launched_identity_matches_a_real_child_window() {
        let mut apps = Applications::default();
        let executable = std::env::current_exe().unwrap();
        let id = apps
            .launch(
                &executable,
                &[
                    "--exact".into(),
                    "applications::tests::visible_child_fixture".into(),
                ],
            )
            .unwrap();
        let identity = apps
            .identity(id)
            .expect("Windows process creation identity");
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let found = spectrum_horizon::targets::list_task()
                .unwrap()
                .into_iter()
                .find(|w| w.pid.zip(w.process_start) == Some(identity));
            if let Some(window) = found {
                assert_eq!(
                    apps.window_relation(id, &window),
                    Some(WindowRelation::DirectProcess)
                );
                let mut reused = window.clone();
                reused.process_start = reused.process_start.and_then(|n| n.checked_add(1));
                assert_eq!(
                    apps.window_relation(id, &reused),
                    Some(WindowRelation::DifferentProcess)
                );
                reused.process_start = None;
                assert_eq!(
                    apps.window_relation(id, &reused),
                    Some(WindowRelation::Unknown)
                );
                assert_eq!(Applications::default().window_relation(id, &window), None);
                break;
            }
            assert!(
                apps.exited(id).unwrap() != Some(true) && Instant::now() < deadline,
                "child window did not appear"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        while apps.exited(id).unwrap() != Some(true) {
            assert!(Instant::now() < deadline, "child did not exit");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}
