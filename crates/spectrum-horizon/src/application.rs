//! Explicitly launched local processes. This capability does not grant observation
//! or input scope and never terminates a process when its handle is dropped.
use std::ffi::OsString;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};

/// A direct child launched by the caller, not an attached or discovered process.
pub struct LaunchedApplication {
    child: Child,
    creation: Option<u64>,
}

impl LaunchedApplication {
    /// Launch an explicit executable with an argument vector and no shell.
    /// Authorization, argument policy and environment isolation belong to the caller.
    pub fn launch(executable: &Path, arguments: &[OsString]) -> Result<Self, String> {
        Self::launch_with_environment(executable, arguments, &[], &[])
    }

    /// As `launch`, with environment variables set and removed for the child only.
    /// Used to start a process inside a runtime-owned headless display.
    pub(crate) fn launch_with_environment(
        executable: &Path,
        arguments: &[OsString],
        set: &[(&str, &std::ffi::OsStr)],
        remove: &[&str],
    ) -> Result<Self, String> {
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
        let mut command = Command::new(executable);
        for name in remove {
            command.env_remove(name);
        }
        for (name, value) in set {
            command.env(name, value);
        }
        let child = command
            .args(arguments)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("unsupported: application launch failed: {e}"))?;
        let creation = process_creation(&child);
        Ok(Self { child, creation })
    }

    /// The direct child PID; not a claim about its windows or descendants.
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// Native creation identity for this direct child, if the platform verified it.
    /// It is not an assertion about windows or processes started by the child.
    pub fn identity(&self) -> Option<(u32, u64)> {
        self.creation.map(|creation| (self.pid(), creation))
    }

    /// Observe whether the direct child has exited, without terminating it.
    pub fn try_wait(&mut self) -> Result<Option<ExitStatus>, String> {
        self.child
            .try_wait()
            .map_err(|e| format!("unsupported: application status failed: {e}"))
    }
}

#[cfg(windows)]
fn process_creation(child: &Child) -> Option<u64> {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::{FILETIME, HANDLE};
    use windows::Win32::System::Threading::GetProcessTimes;
    let (mut created, mut exited, mut kernel, mut user) = (
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
    );
    // SAFETY: Child owns this process handle for the duration of the call and
    // the four FILETIME values are valid writable output buffers.
    unsafe {
        GetProcessTimes(
            HANDLE(child.as_raw_handle()),
            &raw mut created,
            &raw mut exited,
            &raw mut kernel,
            &raw mut user,
        )
        .ok()?;
    }
    Some((u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime))
}

#[cfg(not(windows))]
fn process_creation(_: &Child) -> Option<u64> {
    None
}
