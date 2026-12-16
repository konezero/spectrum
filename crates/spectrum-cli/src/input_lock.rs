//! One input lock shared by every Spectrum process of an OS user's interactive
//! session, so that two `spectrum mcp` processes never send input at the same time.
//!
//! The lock is an OS file lock (`File::try_lock`, `LockFileEx` on Windows, `flock` on
//! Unix) on a per-user, per-session file. The OS releases it when the holding process
//! exits or dies. A holder also gives it up after [`IDLE_HOLD`] with no input action
//! starting or ending, and after [`MAX_HOLD`] in all, so a process that keeps running
//! but stops acting, or never ends its interaction, cannot block the others for longer.
//! See `docs/phase4-input-design.md#cross-process-input-lock`.
use serde_json::{Value, json};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// How long `interaction_start` waits for another process to let go. A hypothesis: long
/// enough for a short interaction of another agent to finish, short enough that a
/// caller is told quickly.
pub(crate) const WAIT: Duration = Duration::from_secs(5);
/// The longest one process holds the lock for one interaction, however active. A
/// hypothesis.
pub(crate) const MAX_HOLD: Duration = Duration::from_secs(600);
/// How long the lock stays held with no input action starting or ending. Each action
/// renews it; an action still running this long counts as hung. A hypothesis: longer
/// than an agent's usual think-and-observe pause between actions.
pub(crate) const IDLE_HOLD: Duration = Duration::from_secs(60);
/// How often a waiter tries again.
const POLL: Duration = Duration::from_millis(25);
/// At expiry, how long the holder waits for an action it asked to stop to return.
const EXPIRY_GRACE: Duration = Duration::from_secs(2);

/// Where the lock of this user's session is, and how long to wait for it and hold it.
pub(crate) struct InputLock {
    location: Result<PathBuf, String>,
    wait: Duration,
    idle_hold: Duration,
    max_hold: Duration,
    /// Remove the lock files when this is dropped (unit tests only).
    ephemeral: bool,
}

/// The outcome of [`InputLock::acquire`] other than `busy` or `cancelled`.
pub(crate) enum Acquired {
    Held(HeldInputLock),
    /// No lock file could be used; input goes ahead, and receipts say so.
    Unavailable(String),
}

impl Acquired {
    pub(crate) fn report(&self) -> Value {
        match self {
            Acquired::Held(held) => held.report(),
            Acquired::Unavailable(reason) => json!({"state":"unavailable","reason":reason}),
        }
    }
}

impl InputLock {
    /// The lock of this OS user's interactive session. Unit tests get a private file
    /// instead, so that they never wait for, or block, a real Spectrum on the same PC.
    pub(crate) fn for_session() -> Self {
        if cfg!(test) {
            return Self::ephemeral();
        }
        Self {
            location: session_lock_path(),
            wait: WAIT,
            idle_hold: IDLE_HOLD,
            max_hold: MAX_HOLD,
            ephemeral: false,
        }
    }

    /// A lock at `path` whose idle limit is the default one, or `max_hold` if shorter.
    #[cfg(test)]
    pub(crate) fn at(path: PathBuf, wait: Duration, max_hold: Duration) -> Self {
        Self::at_with_idle(path, wait, IDLE_HOLD.min(max_hold), max_hold)
    }

    #[cfg(test)]
    pub(crate) fn at_with_idle(
        path: PathBuf,
        wait: Duration,
        idle_hold: Duration,
        max_hold: Duration,
    ) -> Self {
        Self {
            location: Ok(path),
            wait,
            idle_hold,
            max_hold,
            ephemeral: false,
        }
    }

    #[cfg(test)]
    pub(crate) fn unavailable(reason: &str) -> Self {
        Self {
            location: Err(reason.into()),
            wait: WAIT,
            idle_hold: IDLE_HOLD,
            max_hold: MAX_HOLD,
            ephemeral: false,
        }
    }

    fn ephemeral() -> Self {
        use std::sync::atomic::AtomicU64;
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        Self {
            location: Ok(std::env::temp_dir().join(format!(
                "spectrum-test-input-{}-{n}.lock",
                std::process::id()
            ))),
            wait: WAIT,
            idle_hold: IDLE_HOLD,
            max_hold: MAX_HOLD,
            ephemeral: true,
        }
    }

    pub(crate) fn wait(&self) -> Duration {
        self.wait
    }

    pub(crate) fn max_hold(&self) -> Duration {
        self.max_hold
    }

    pub(crate) fn idle_hold(&self) -> Duration {
        self.idle_hold
    }

    /// Takes the lock, waiting up to `wait` while another process holds it. Returns
    /// `busy` when it is still held then, and `cancelled` when `cancelled` is set while
    /// waiting. A lock file that cannot be opened or locked is `Unavailable`.
    pub(crate) fn acquire(&self, cancelled: &AtomicBool) -> Result<Acquired, String> {
        let path = match &self.location {
            Ok(path) => path,
            Err(reason) => return Ok(Acquired::Unavailable(reason.clone())),
        };
        let file = match open_lock_file(path) {
            Ok(file) => file,
            Err(error) => {
                return Ok(Acquired::Unavailable(format!(
                    "the input lock file could not be opened: {}",
                    error.kind()
                )));
            }
        };
        let started = Instant::now();
        loop {
            if cancelled.load(Ordering::Acquire) {
                return Err(
                    "cancelled: interaction start was cancelled while waiting for the input lock"
                        .into(),
                );
            }
            match file.try_lock() {
                Ok(()) => {
                    let waited = started.elapsed();
                    write_holder(path);
                    return Ok(Acquired::Held(HeldInputLock::new(
                        file,
                        waited,
                        self.idle_hold,
                        self.max_hold,
                    )));
                }
                Err(std::fs::TryLockError::WouldBlock) => {}
                Err(std::fs::TryLockError::Error(error)) => {
                    return Ok(Acquired::Unavailable(format!(
                        "the input lock file could not be locked: {}",
                        error.kind()
                    )));
                }
            }
            let waited = started.elapsed();
            if waited >= self.wait {
                return Err(busy_error(path, waited, self.idle_hold, self.max_hold));
            }
            thread::sleep(POLL.min(self.wait - waited));
        }
    }
}

impl Drop for InputLock {
    fn drop(&mut self) {
        if self.ephemeral
            && let Ok(path) = &self.location
        {
            let _ = std::fs::remove_file(holder_path(path));
            let _ = std::fs::remove_file(path);
        }
    }
}

fn open_lock_file(path: &Path) -> std::io::Result<File> {
    if let Some(parent) = path.parent() {
        create_private_dir(parent)?;
    }
    // Never truncated or written: the holder's details go to a separate file, because
    // a locked range on Windows cannot be read by other processes.
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
}

#[cfg(unix)]
fn create_private_dir(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
}

#[cfg(not(unix))]
fn create_private_dir(path: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(path)
}

fn holder_path(path: &Path) -> PathBuf {
    path.with_extension("holder")
}

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis().try_into().unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// Records who holds the lock: the process id and the wall-clock time it took it.
/// Best effort; a waiter that cannot read it reports the holder as unknown.
fn write_holder(path: &Path) {
    let record = format!("{} {}\n", std::process::id(), unix_ms());
    if let Ok(mut file) = File::create(holder_path(path)) {
        let _ = file.write_all(record.as_bytes());
    }
}

/// The holder's process id and how long ago it took the lock, if recorded. The record
/// can be a previous holder's when the current one has not written it yet.
fn read_holder(path: &Path) -> Option<(u32, u64)> {
    let text = std::fs::read_to_string(holder_path(path)).ok()?;
    let mut parts = text.split_whitespace();
    let pid = parts.next()?.parse().ok()?;
    let since = parts.next()?.parse::<u64>().ok()?;
    Some((pid, unix_ms().saturating_sub(since)))
}

fn busy_error(path: &Path, waited: Duration, idle_hold: Duration, max_hold: Duration) -> String {
    let holder = match read_holder(path) {
        Some((pid, held_ms)) => format!("pid {pid}, held about {held_ms} ms"),
        None => "holder unknown".into(),
    };
    format!(
        "busy: another Spectrum process holds the input lock for this user session ({holder}); waited {} ms. It is released when that interaction ends or its process exits, after {} s without an input action, and after at most {} s",
        waited.as_millis(),
        idle_hold.as_secs(),
        max_hold.as_secs()
    )
}

#[cfg(windows)]
fn session_id() -> Option<u32> {
    use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
    let mut session = 0u32;
    // SAFETY: `session` is a valid, writable u32 for the duration of the call.
    unsafe { ProcessIdToSessionId(std::process::id(), &mut session) }.ok()?;
    Some(session)
}

/// `%LOCALAPPDATA%\spectrum\input-session-<id>.lock` on Windows (per user, per
/// interactive session); `$XDG_RUNTIME_DIR/spectrum/input-<display>.lock` elsewhere
/// (per user, per X display), with `~/.local/state` when there is no runtime dir.
fn session_lock_path() -> Result<PathBuf, String> {
    #[cfg(windows)]
    {
        let base = std::env::var_os("LOCALAPPDATA")
            .ok_or("LOCALAPPDATA is not set, so there is no per-user lock location")?;
        let session = session_id().ok_or("the interactive session id could not be read")?;
        Ok(PathBuf::from(base)
            .join("spectrum")
            .join(format!("input-session-{session}.lock")))
    }
    #[cfg(not(windows))]
    {
        let base = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|home| Path::new(&home).join(".local/state")))
            .ok_or(
                "neither XDG_RUNTIME_DIR nor HOME is set, so there is no per-user lock location",
            )?;
        let display: String = std::env::var("DISPLAY")
            .unwrap_or_default()
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '.' {
                    c
                } else {
                    '_'
                }
            })
            .take(64)
            .collect();
        let display = if display.is_empty() {
            "none".into()
        } else {
            display
        };
        Ok(base
            .join("spectrum")
            .join(format!("input-display-{display}.lock")))
    }
}

/// Why a held lock was given up before its interaction ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Expiry {
    /// No input action started or ended for the idle limit.
    Idle,
    /// The absolute limit since the lock was taken.
    MaxHold,
}

struct Inner {
    file: Option<File>,
    dropped: bool,
    expired: Option<Expiry>,
    action: Option<Arc<AtomicBool>>,
    /// When the last input action started or ended (or the lock was taken).
    last_activity: Instant,
}

struct Shared {
    inner: Mutex<Inner>,
    changed: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|error| error.into_inner())
    }
}

/// A held lock. Dropping it releases the lock. A separate thread releases it when no
/// input action has started or ended for `idle_hold` (each action renews it, and an
/// action still running that long counts as hung), or at `max_hold` after it was
/// taken, whichever comes first. It first asks an action in progress to stop and
/// waits up to [`EXPIRY_GRACE`] for it to return. That thread does not depend on the
/// input worker's state, so a stuck action does not keep the lock past the grace.
pub(crate) struct HeldInputLock {
    shared: Arc<Shared>,
    expiry: Option<JoinHandle<()>>,
    waited: Duration,
    acquired: Instant,
    idle_hold: Duration,
    max_hold: Duration,
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

impl HeldInputLock {
    fn new(file: File, waited: Duration, idle_hold: Duration, max_hold: Duration) -> Self {
        let acquired = Instant::now();
        let shared = Arc::new(Shared {
            inner: Mutex::new(Inner {
                file: Some(file),
                dropped: false,
                expired: None,
                action: None,
                last_activity: acquired,
            }),
            changed: Condvar::new(),
        });
        let watched = Arc::clone(&shared);
        let expiry = thread::spawn(move || expire_at(&watched, idle_hold, acquired + max_hold));
        Self {
            shared,
            expiry: Some(expiry),
            waited,
            acquired,
            idle_hold,
            max_hold,
        }
    }

    #[cfg(test)]
    pub(crate) fn expired(&self) -> bool {
        self.shared.lock().expired.is_some()
    }

    /// Registers an action about to be sent, so that expiry can stop it, and renews the
    /// idle limit. Refused once a limit has passed.
    pub(crate) fn begin_action(
        &self,
        cancelled: &Arc<AtomicBool>,
    ) -> Result<ActionInProgress, String> {
        let mut inner = self.shared.lock();
        match inner.expired {
            Some(Expiry::Idle) => {
                return Err(format!(
                    "quota_exceeded: this interaction gave up the input lock after {} s without an input action; finish it and start a new interaction",
                    self.idle_hold.as_secs()
                ));
            }
            Some(Expiry::MaxHold) => {
                return Err(format!(
                    "quota_exceeded: this interaction held the input lock for its {} s limit; finish it and start a new interaction",
                    self.max_hold.as_secs()
                ));
            }
            None => {}
        }
        inner.action = Some(Arc::clone(cancelled));
        inner.last_activity = Instant::now();
        drop(inner);
        self.shared.changed.notify_all();
        Ok(ActionInProgress {
            shared: Arc::clone(&self.shared),
        })
    }

    pub(crate) fn report(&self) -> Value {
        let inner = self.shared.lock();
        let mut report = json!({
            "state": if inner.expired.is_some() {"expired"} else {"held"},
            "waited_ms": millis(self.waited),
            "held_ms": millis(self.acquired.elapsed()),
            "idle_ms": millis(inner.last_activity.elapsed()),
            "idle_limit_ms": millis(self.idle_hold),
            "max_hold_ms": millis(self.max_hold),
        });
        if let Some(expiry) = inner.expired {
            report["expired_by"] = json!(match expiry {
                Expiry::Idle => "idle_limit",
                Expiry::MaxHold => "max_hold",
            });
        }
        report
    }
}

fn expire_at(shared: &Shared, idle_hold: Duration, max_deadline: Instant) {
    let mut inner = shared.lock();
    let expiry = loop {
        if inner.dropped {
            return;
        }
        let now = Instant::now();
        if now >= max_deadline {
            break Expiry::MaxHold;
        }
        let idle_deadline = inner.last_activity + idle_hold;
        if now >= idle_deadline {
            break Expiry::Idle;
        }
        // Woken early by each action's start and end, which move the idle deadline.
        inner = shared
            .changed
            .wait_timeout(inner, idle_deadline.min(max_deadline) - now)
            .unwrap_or_else(|error| error.into_inner())
            .0;
    };
    inner.expired = Some(expiry);
    if let Some(action) = &inner.action {
        action.store(true, Ordering::Release);
    }
    let grace = Instant::now() + EXPIRY_GRACE;
    while inner.action.is_some() && !inner.dropped {
        let now = Instant::now();
        if now >= grace {
            break;
        }
        inner = shared
            .changed
            .wait_timeout(inner, grace - now)
            .unwrap_or_else(|error| error.into_inner())
            .0;
    }
    // Closing the handle releases the OS lock.
    inner.file = None;
}

impl Drop for HeldInputLock {
    fn drop(&mut self) {
        {
            let mut inner = self.shared.lock();
            inner.dropped = true;
            inner.file = None;
        }
        self.shared.changed.notify_all();
        if let Some(expiry) = self.expiry.take() {
            let _ = expiry.join();
        }
    }
}

/// An action registered with [`HeldInputLock::begin_action`]; unregisters on drop.
pub(crate) struct ActionInProgress {
    shared: Arc<Shared>,
}

impl Drop for ActionInProgress {
    fn drop(&mut self) {
        {
            let mut inner = self.shared.lock();
            inner.action = None;
            inner.last_activity = Instant::now();
        }
        self.shared.changed.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_lock(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "spectrum-input-lock-{}-{name}.lock",
            std::process::id()
        ))
    }

    fn held(acquired: Result<Acquired, String>) -> HeldInputLock {
        match acquired {
            Ok(Acquired::Held(held)) => held,
            Ok(Acquired::Unavailable(reason)) => panic!("unavailable: {reason}"),
            Err(error) => panic!("{error}"),
        }
    }

    fn never() -> AtomicBool {
        AtomicBool::new(false)
    }

    #[test]
    fn a_second_handle_waits_and_then_reports_busy_with_the_holder() {
        let path = temp_lock("busy");
        let first = InputLock::at(path.clone(), Duration::ZERO, MAX_HOLD);
        let second = InputLock::at(path.clone(), Duration::from_millis(120), MAX_HOLD);
        let holder = held(first.acquire(&never()));
        let started = Instant::now();
        let error = match second.acquire(&never()) {
            Err(error) => error,
            Ok(_) => panic!("second handle took a held lock"),
        };
        assert!(started.elapsed() >= Duration::from_millis(120));
        assert!(
            error.starts_with("busy: another Spectrum process"),
            "{error}"
        );
        assert!(
            error.contains(&format!("pid {}", std::process::id())),
            "{error}"
        );
        assert_eq!(holder.report()["state"], "held");
        drop(holder);
        let again = held(second.acquire(&never()));
        assert_eq!(again.report()["state"], "held");
        drop(again);
        let _ = std::fs::remove_file(holder_path(&path));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_waiter_gets_the_lock_once_the_holder_lets_go() {
        let path = temp_lock("handoff");
        let first = InputLock::at(path.clone(), Duration::ZERO, MAX_HOLD);
        let second = InputLock::at(path.clone(), Duration::from_secs(5), MAX_HOLD);
        let holder = held(first.acquire(&never()));
        let release = thread::spawn(move || {
            thread::sleep(Duration::from_millis(150));
            drop(holder);
        });
        let next = held(second.acquire(&never()));
        release.join().unwrap();
        let waited = next.report()["waited_ms"].as_u64().unwrap();
        assert!(waited >= 100, "waited {waited} ms");
        drop(next);
        let _ = std::fs::remove_file(holder_path(&path));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn waiting_is_cancellable() {
        let path = temp_lock("cancel");
        let first = InputLock::at(path.clone(), Duration::ZERO, MAX_HOLD);
        let second = InputLock::at(path.clone(), Duration::from_secs(30), MAX_HOLD);
        let holder = held(first.acquire(&never()));
        let cancelled = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&cancelled);
        let cancel = thread::spawn(move || {
            thread::sleep(Duration::from_millis(100));
            flag.store(true, Ordering::Release);
        });
        let started = Instant::now();
        let error = match second.acquire(&cancelled) {
            Err(error) => error,
            Ok(_) => panic!("took a held lock"),
        };
        cancel.join().unwrap();
        assert!(error.starts_with("cancelled:"), "{error}");
        assert!(started.elapsed() < Duration::from_secs(5));
        drop(holder);
        let _ = std::fs::remove_file(holder_path(&path));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn the_hold_limit_releases_the_lock_and_refuses_further_actions() {
        let path = temp_lock("expiry");
        let first = InputLock::at(path.clone(), Duration::ZERO, Duration::from_millis(100));
        let second = InputLock::at(path.clone(), Duration::from_secs(5), MAX_HOLD);
        let holder = held(first.acquire(&never()));
        let cancelled = Arc::new(AtomicBool::new(false));
        holder.begin_action(&cancelled).map(drop).unwrap();
        // The other handle gets it once the limit has passed, without the holder doing
        // anything.
        let next = held(second.acquire(&never()));
        assert!(holder.expired());
        assert_eq!(holder.report()["state"], "expired");
        let error = holder.begin_action(&cancelled).map(drop).unwrap_err();
        assert!(error.starts_with("quota_exceeded:"), "{error}");
        drop(next);
        drop(holder);
        let _ = std::fs::remove_file(holder_path(&path));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn expiry_stops_an_action_in_progress_before_releasing() {
        let path = temp_lock("expiry-action");
        let first = InputLock::at(path.clone(), Duration::ZERO, Duration::from_millis(50));
        let second = InputLock::at(path.clone(), Duration::ZERO, MAX_HOLD);
        let holder = held(first.acquire(&never()));
        let cancelled = Arc::new(AtomicBool::new(false));
        let action = holder.begin_action(&cancelled).unwrap();
        while !cancelled.load(Ordering::Acquire) {
            thread::sleep(Duration::from_millis(5));
        }
        // The action was asked to stop and has not returned: the lock is still held.
        thread::sleep(Duration::from_millis(50));
        assert!(matches!(second.acquire(&never()), Err(error) if error.starts_with("busy:")));
        drop(action);
        let mut next = None;
        for _ in 0..200 {
            if let Ok(Acquired::Held(lock)) = second.acquire(&never()) {
                next = Some(lock);
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(
            next.is_some(),
            "lock was not released after the action returned"
        );
        drop(next);
        drop(holder);
        let _ = std::fs::remove_file(holder_path(&path));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn each_action_renews_the_idle_limit_so_idle_time_does_not_accumulate() {
        let path = temp_lock("idle-renew");
        let first = InputLock::at_with_idle(
            path.clone(),
            Duration::ZERO,
            Duration::from_millis(300),
            Duration::from_secs(30),
        );
        let holder = held(first.acquire(&never()));
        let cancelled = Arc::new(AtomicBool::new(false));
        // Six actions 150 ms apart: 900 ms in all, three times the idle limit, but
        // never 300 ms without an action.
        for _ in 0..6 {
            thread::sleep(Duration::from_millis(150));
            holder.begin_action(&cancelled).map(drop).unwrap();
        }
        assert!(!holder.expired());
        let report = holder.report();
        assert_eq!(report["state"], "held");
        assert!(report["held_ms"].as_u64().unwrap() >= 900, "{report}");
        assert!(report["idle_ms"].as_u64().unwrap() < 300, "{report}");
        assert_eq!(report["idle_limit_ms"], 300);
        drop(holder);
        let _ = std::fs::remove_file(holder_path(&path));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn the_idle_limit_releases_an_unused_lock() {
        let path = temp_lock("idle-expiry");
        let first = InputLock::at_with_idle(
            path.clone(),
            Duration::ZERO,
            Duration::from_millis(100),
            Duration::from_secs(30),
        );
        let second = InputLock::at(path.clone(), Duration::from_secs(5), MAX_HOLD);
        let holder = held(first.acquire(&never()));
        let cancelled = Arc::new(AtomicBool::new(false));
        holder.begin_action(&cancelled).map(drop).unwrap();
        let started = Instant::now();
        let next = held(second.acquire(&never()));
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(holder.report()["expired_by"], "idle_limit");
        let error = holder.begin_action(&cancelled).map(drop).unwrap_err();
        assert!(error.contains("without an input action"), "{error}");
        drop(next);
        drop(holder);
        let _ = std::fs::remove_file(holder_path(&path));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_hung_action_does_not_renew_the_idle_limit() {
        let path = temp_lock("idle-hung");
        let first = InputLock::at_with_idle(
            path.clone(),
            Duration::ZERO,
            Duration::from_millis(100),
            Duration::from_secs(30),
        );
        let holder = held(first.acquire(&never()));
        let cancelled = Arc::new(AtomicBool::new(false));
        let action = holder.begin_action(&cancelled).unwrap();
        // The action never returns by itself: after the idle limit it is asked to stop.
        let started = Instant::now();
        while !cancelled.load(Ordering::Acquire) {
            assert!(started.elapsed() < Duration::from_secs(5), "never stopped");
            thread::sleep(Duration::from_millis(5));
        }
        assert!(holder.expired());
        drop(action);
        drop(holder);
        let _ = std::fs::remove_file(holder_path(&path));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn the_absolute_limit_holds_even_for_a_busy_interaction() {
        let path = temp_lock("max-busy");
        let first = InputLock::at_with_idle(
            path.clone(),
            Duration::ZERO,
            Duration::from_secs(30),
            Duration::from_millis(300),
        );
        let holder = held(first.acquire(&never()));
        let cancelled = Arc::new(AtomicBool::new(false));
        let started = Instant::now();
        let error = loop {
            assert!(started.elapsed() < Duration::from_secs(5), "never expired");
            match holder.begin_action(&cancelled).map(drop) {
                Ok(()) => thread::sleep(Duration::from_millis(20)),
                Err(error) => break error,
            }
        };
        assert!(error.contains("s limit; finish it"), "{error}");
        assert_eq!(holder.report()["expired_by"], "max_hold");
        drop(holder);
        let _ = std::fs::remove_file(holder_path(&path));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn an_unusable_location_is_reported_not_hidden() {
        let lock = InputLock::unavailable("no location");
        match lock.acquire(&never()) {
            Ok(acquired @ Acquired::Unavailable(_)) => {
                assert_eq!(acquired.report()["state"], "unavailable");
                assert_eq!(acquired.report()["reason"], "no location");
            }
            _ => panic!("expected unavailable"),
        }
    }

    #[test]
    fn the_session_path_is_per_user_and_session() {
        let path = session_lock_path().unwrap();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        assert!(
            name.starts_with("input-session-") || name.starts_with("input-display-"),
            "{name}"
        );
        assert_eq!(
            path.parent().unwrap().file_name().unwrap(),
            std::ffi::OsStr::new("spectrum")
        );
    }

    #[test]
    fn unit_tests_never_use_the_real_session_lock() {
        let lock = InputLock::for_session();
        assert!(lock.ephemeral);
        assert_ne!(
            lock.location.as_ref().ok(),
            session_lock_path().ok().as_ref()
        );
    }
}
