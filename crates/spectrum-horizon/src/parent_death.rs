//! Ties a child process to the thread that spawns it, with Linux `PR_SET_PDEATHSIG`:
//! when that thread ends (normally because the whole process exits or is killed), the
//! kernel sends the child `SIGTERM`. This is how a runtime-owned Xvfb stops when
//! Spectrum dies without unwinding.
//!
//! The signal follows the spawning *thread*, not the process: a child started from a
//! short-lived thread is terminated when that thread exits. Start long-lived children
//! from a thread that lives as long as they should (Spectrum uses the main thread).

use std::os::raw::{c_int, c_ulong};
use std::os::unix::process::CommandExt;
use std::process::Command;

const PR_SET_PDEATHSIG: c_int = 1;
const SIGTERM: c_ulong = 15;
const ESRCH: i32 = 3;

unsafe extern "C" {
    fn prctl(option: c_int, ...) -> c_int;
    fn getppid() -> c_int;
}

/// Makes `command`'s child receive `SIGTERM` when the spawning thread ends. If the
/// parent is already gone by the time the child runs, the spawn fails instead.
pub(crate) fn terminate_with_parent(command: &mut Command) {
    let parent = std::process::id();
    let pre_exec = move || {
        // SAFETY: prctl and getppid are async-signal-safe system calls; nothing here
        // allocates or takes a lock between fork and exec.
        if unsafe {
            prctl(
                PR_SET_PDEATHSIG,
                SIGTERM,
                0 as c_ulong,
                0 as c_ulong,
                0 as c_ulong,
            )
        } != 0
        {
            return Err(std::io::Error::last_os_error());
        }
        // The parent may have died before prctl took effect; then the signal never comes.
        // SAFETY: as above.
        if u32::try_from(unsafe { getppid() }).ok() != Some(parent) {
            return Err(std::io::Error::from_raw_os_error(ESRCH));
        }
        Ok(())
    };
    // SAFETY: the closure only makes async-signal-safe calls (see above).
    unsafe {
        command.pre_exec(pre_exec);
    }
}
