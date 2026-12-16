//! Fixed-capacity pool holding the latest frame plus any frames still leased.
//!
//! Each handle has a caller-selected TTL and retains no frame pixels itself. A read
//! temporarily pins its slot for the callback's lifetime. If every slot is leased, a
//! new frame is dropped and counted rather than queued. A new generation makes
//! outstanding leases stale.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

use spectrum_contracts::{ErrorKind, Frame, Generation, SpectrumError};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PoolStats {
    pub accepted: u64,
    pub dropped_all_leased: u64,
    pub dropped_stale: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Offer {
    Accepted,
    /// Every slot is leased; the frame was dropped.
    DroppedAllLeased,
    /// The frame belongs to an older generation; it was dropped.
    DroppedStale,
    /// The pool is closed; the frame was dropped.
    Closed,
}

struct Slot {
    frame: Option<Arc<Frame>>,
    leases: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LeaseStatus {
    Active,
    Expired,
    Stale,
}

struct LeaseRecord {
    slot: usize,
    frame: spectrum_contracts::FrameId,
    generation: Generation,
    expires_at: Instant,
    readers: usize,
    status: LeaseStatus,
}

struct Inner {
    generation: Generation,
    slots: Vec<Slot>,
    latest: Option<usize>,
    next_lease_id: u64,
    leases: HashMap<u64, LeaseRecord>,
    stats: PoolStats,
    closed: bool,
}

fn lock(inner: &Mutex<Inner>) -> MutexGuard<'_, Inner> {
    // The pool holds plain data; a panic elsewhere must not wedge capture cleanup.
    inner.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Clone)]
pub struct LeasePool {
    inner: Arc<Mutex<Inner>>,
}

impl LeasePool {
    /// `slots` is clamped to at least 1.
    pub fn new(slots: usize, generation: Generation) -> Self {
        let slots = (0..slots.max(1))
            .map(|_| Slot {
                frame: None,
                leases: 0,
            })
            .collect();
        Self {
            inner: Arc::new(Mutex::new(Inner {
                generation,
                slots,
                latest: None,
                next_lease_id: 0,
                leases: HashMap::new(),
                stats: PoolStats::default(),
                closed: false,
            })),
        }
    }

    /// Offers a new frame as the latest. Never blocks and never evicts a leased frame.
    pub fn offer(&self, frame: impl Into<Arc<Frame>>) -> Offer {
        self.offer_with_time(frame.into(), Instant::now)
    }

    #[cfg(test)]
    fn offer_at(&self, frame: Arc<Frame>, now: Instant) -> Offer {
        self.offer_with_time(frame, || now)
    }

    fn offer_with_time(&self, frame: Arc<Frame>, now: impl FnOnce() -> Instant) -> Offer {
        let mut g = lock(&self.inner);
        expire_leases(&mut g, now());
        if g.closed {
            return Offer::Closed;
        }
        if frame.meta.generation != g.generation {
            g.stats.dropped_stale += 1;
            return Offer::DroppedStale;
        }

        let previous = g.latest;
        let target = match g.slots.iter().position(|s| s.frame.is_none()) {
            Some(i) => i,
            None => match previous {
                Some(l) if g.slots[l].leases == 0 => l,
                _ => {
                    g.stats.dropped_all_leased += 1;
                    return Offer::DroppedAllLeased;
                }
            },
        };

        g.slots[target].frame = Some(frame);
        // The superseded latest frame is freed at once if nobody holds it.
        if let Some(p) = previous
            && p != target
            && g.slots[p].leases == 0
        {
            g.slots[p].frame = None;
        }
        g.latest = Some(target);
        g.stats.accepted += 1;
        Offer::Accepted
    }

    /// Leases the latest frame for the caller-specified duration, if any.
    ///
    /// The caller must choose a nonzero TTL. At most `slots` lease handles may be
    /// outstanding at once, even when they refer to the same frame; further requests
    /// return `busy`. The pool uses a monotonic process clock and reclaims expired
    /// slots during subsequent pool operations. The TTL starts when the lease is
    /// registered in the pool, after acquiring its lock. A frame read that began
    /// before expiry pins its slot until that read returns, then returns
    /// `expired_frame` if the TTL elapsed during the callback.
    pub fn latest_for(&self, ttl: Duration) -> Result<Option<Lease>, SpectrumError> {
        self.latest_with_time(ttl, Instant::now)
    }

    #[cfg(test)]
    fn latest_at(&self, ttl: Duration, now: Instant) -> Result<Option<Lease>, SpectrumError> {
        self.latest_with_time(ttl, || now)
    }

    fn latest_with_time(
        &self,
        ttl: Duration,
        now: impl FnOnce() -> Instant,
    ) -> Result<Option<Lease>, SpectrumError> {
        if ttl.is_zero() {
            return Err(SpectrumError::new(
                ErrorKind::InvalidArgument,
                "frame lease TTL must be nonzero",
            ));
        }
        let mut g = lock(&self.inner);
        let now = now();
        let expires_at = now.checked_add(ttl).ok_or_else(|| {
            SpectrumError::new(
                ErrorKind::InvalidArgument,
                "frame lease TTL exceeds the monotonic clock range",
            )
        })?;
        expire_leases(&mut g, now);
        if g.closed {
            return Ok(None);
        }
        let Some(slot) = g.latest else {
            return Ok(None);
        };
        if g.leases.len() >= g.slots.len() {
            return Err(SpectrumError::new(
                ErrorKind::Busy,
                "the frame lease handle limit has been reached",
            ));
        }
        let Some(frame) = g.slots[slot].frame.as_ref() else {
            return Ok(None);
        };
        let frame_id = frame.meta.id;
        let generation = frame.meta.generation;
        let lease_id = g.next_lease_id.checked_add(1).ok_or_else(|| {
            SpectrumError::new(ErrorKind::QuotaExceeded, "frame lease ids exhausted")
        })?;
        g.next_lease_id = lease_id;
        g.slots[slot].leases += 1;
        g.leases.insert(
            lease_id,
            LeaseRecord {
                slot,
                frame: frame_id,
                generation,
                expires_at,
                readers: 0,
                status: LeaseStatus::Active,
            },
        );
        Ok(Some(Lease {
            pool: Arc::downgrade(&self.inner),
            id: lease_id,
            generation,
        }))
    }

    /// Starts a new generation (for example after a resize). There is no latest
    /// frame afterwards; outstanding leases become stale.
    pub fn begin_generation(&self, generation: Generation) {
        let mut g = lock(&self.inner);
        if g.closed {
            return;
        }
        g.generation = generation;
        g.latest = None;
        retire_leases(&mut g, LeaseStatus::Stale);
        clear_unleased_slots(&mut g);
    }

    /// Closes the pool: frees every unleased frame, rejects further offers and makes
    /// outstanding leases stale. An in-flight read keeps its frame until that read
    /// returns. Idempotent.
    pub fn close(&self) {
        let mut g = lock(&self.inner);
        g.closed = true;
        g.latest = None;
        retire_leases(&mut g, LeaseStatus::Stale);
        clear_unleased_slots(&mut g);
    }

    pub fn bytes_in_use(&self) -> usize {
        let mut g = lock(&self.inner);
        expire_leases(&mut g, Instant::now());
        g.slots
            .iter()
            .filter_map(|s| s.frame.as_ref())
            .map(|f| f.pixels.len())
            .sum()
    }

    pub fn stats(&self) -> PoolStats {
        let mut g = lock(&self.inner);
        expire_leases(&mut g, Instant::now());
        g.stats
    }
}

fn clear_unleased_slots(inner: &mut Inner) {
    for slot in inner.slots.iter_mut().filter(|slot| slot.leases == 0) {
        slot.frame = None;
    }
}

fn release_record(inner: &mut Inner, id: u64) {
    let Some(record) = inner.leases.remove(&id) else {
        return;
    };
    let latest = inner.latest;
    let slot_index = record.slot;
    let slot = &mut inner.slots[slot_index];
    debug_assert!(slot.leases > 0);
    slot.leases = slot.leases.saturating_sub(1);
    if slot.leases == 0 && latest != Some(slot_index) {
        slot.frame = None;
    }
}

fn retire_leases(inner: &mut Inner, status: LeaseStatus) {
    let ids: Vec<u64> = inner.leases.keys().copied().collect();
    for id in &ids {
        if let Some(record) = inner.leases.get_mut(id) {
            record.status = status;
        }
    }
    let releasable = ids
        .into_iter()
        .filter(|id| {
            inner
                .leases
                .get(id)
                .is_some_and(|record| record.readers == 0)
        })
        .collect::<Vec<_>>();
    for id in releasable {
        release_record(inner, id);
    }
}

fn expire_leases(inner: &mut Inner, now: Instant) {
    let expired = inner
        .leases
        .iter()
        .filter_map(|(id, record)| {
            (record.status == LeaseStatus::Active && now >= record.expires_at).then_some(*id)
        })
        .collect::<Vec<_>>();
    for id in &expired {
        if let Some(record) = inner.leases.get_mut(id) {
            record.status = LeaseStatus::Expired;
        }
    }
    let releasable = expired
        .into_iter()
        .filter(|id| {
            inner
                .leases
                .get(id)
                .is_some_and(|record| record.readers == 0)
        })
        .collect::<Vec<_>>();
    for id in releasable {
        release_record(inner, id);
    }
}

/// A bounded-lifetime handle to a pool frame. It retains no frame pixels itself.
pub struct Lease {
    pool: Weak<Mutex<Inner>>,
    id: u64,
    generation: Generation,
}

impl Lease {
    /// Reads the leased frame while holding a temporary strong reference.
    ///
    /// The higher-ranked callback cannot return a borrow of the frame. An active read
    /// pins its pool slot until it returns, even if the TTL expires meanwhile.
    pub fn with_frame<T>(
        &self,
        read: impl for<'frame> FnOnce(&'frame Frame) -> T,
    ) -> Result<T, SpectrumError> {
        self.with_frame_between(Instant::now, Instant::now, read)
    }

    #[cfg(test)]
    fn with_frame_at<T>(
        &self,
        now: Instant,
        read: impl for<'frame> FnOnce(&'frame Frame) -> T,
    ) -> Result<T, SpectrumError> {
        self.with_frame_between(|| now, || now, read)
    }

    fn with_frame_between<T>(
        &self,
        now: impl FnOnce() -> Instant,
        completed_at: impl FnOnce() -> Instant,
        read: impl for<'frame> FnOnce(&'frame Frame) -> T,
    ) -> Result<T, SpectrumError> {
        let pool = self.pool.upgrade().ok_or_else(|| {
            SpectrumError::new(ErrorKind::StaleReference, "the frame pool no longer exists")
        })?;
        let frame = {
            let mut g = lock(&pool);
            expire_leases(&mut g, now());
            if g.closed {
                return Err(SpectrumError::new(
                    ErrorKind::StaleReference,
                    "the session that owned this lease is closed",
                ));
            }
            if g.generation != self.generation {
                return Err(SpectrumError::new(
                    ErrorKind::StaleReference,
                    "the surface generation that owned this lease has ended",
                ));
            }
            let record = g.leases.get(&self.id).ok_or_else(|| {
                SpectrumError::new(ErrorKind::ExpiredFrame, "frame lease expired")
            })?;
            if record.status == LeaseStatus::Stale || record.generation != self.generation {
                return Err(SpectrumError::new(
                    ErrorKind::StaleReference,
                    "the surface generation that owned this lease has ended",
                ));
            }
            if record.status == LeaseStatus::Expired {
                return Err(SpectrumError::new(
                    ErrorKind::ExpiredFrame,
                    "frame lease expired",
                ));
            }
            let slot_index = record.slot;
            let frame_id = record.frame;
            let generation = record.generation;
            let frame = g.slots[slot_index]
                .frame
                .as_ref()
                .filter(|frame| frame.meta.id == frame_id && frame.meta.generation == generation)
                .cloned()
                .ok_or_else(|| {
                    SpectrumError::new(ErrorKind::StaleReference, "leased frame was replaced")
                })?;
            g.leases
                .get_mut(&self.id)
                .expect("lease checked above")
                .readers += 1;
            frame
        };
        let read_guard = ActiveRead {
            pool: Arc::clone(&pool),
            id: self.id,
            frame,
        };
        let result = read(&read_guard.frame);
        let completed_at = completed_at();
        let status = {
            let mut g = lock(&pool);
            expire_leases(&mut g, completed_at);
            if g.closed || g.generation != self.generation {
                Err(SpectrumError::new(
                    ErrorKind::StaleReference,
                    "the surface or session ended during the frame read",
                ))
            } else {
                match g.leases.get(&self.id) {
                    Some(record) if record.status == LeaseStatus::Active => Ok(()),
                    // Another pool operation may have swept this record after the
                    // callback returned but before this check acquired the lock. The
                    // completed callback is still valid if it finished before expiry.
                    Some(record)
                        if record.status == LeaseStatus::Expired
                            && completed_at < record.expires_at =>
                    {
                        Ok(())
                    }
                    Some(record) if record.status == LeaseStatus::Expired => {
                        Err(SpectrumError::new(
                            ErrorKind::ExpiredFrame,
                            "frame lease expired during the read",
                        ))
                    }
                    None => Err(SpectrumError::new(
                        ErrorKind::ExpiredFrame,
                        "frame lease expired during the read",
                    )),
                    Some(_) => Err(SpectrumError::new(
                        ErrorKind::StaleReference,
                        "the surface generation ended during the frame read",
                    )),
                }
            }
        };
        drop(read_guard);
        status?;
        Ok(result)
    }

    pub fn release(self) {}
}

struct ActiveRead {
    pool: Arc<Mutex<Inner>>,
    id: u64,
    frame: Arc<Frame>,
}

impl Drop for ActiveRead {
    fn drop(&mut self) {
        let mut g = lock(&self.pool);
        let Some(record) = g.leases.get_mut(&self.id) else {
            return;
        };
        debug_assert!(record.readers > 0);
        record.readers = record.readers.saturating_sub(1);
        if record.readers == 0 && record.status != LeaseStatus::Active {
            release_record(&mut g, self.id);
        }
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        let Some(pool) = self.pool.upgrade() else {
            return;
        };
        let mut g = lock(&pool);
        let Some(record) = g.leases.get(&self.id) else {
            return;
        };
        // Safe Rust cannot drop a borrowed Lease while with_frame is running.
        debug_assert_eq!(record.readers, 0);
        if record.readers == 0 {
            release_record(&mut g, self.id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use spectrum_contracts::Delivery;
    use spectrum_horizon::{CaptureSource, synthetic::SyntheticSource};
    use std::cell::Cell;

    fn source() -> SyntheticSource {
        SyntheticSource::new(8, 8, Delivery::Polled)
    }

    fn next(s: &mut SyntheticSource) -> Frame {
        s.poll_frame().unwrap().unwrap()
    }

    const FRAME_BYTES: usize = 8 * 8 * 4;
    const TEST_TTL: Duration = Duration::from_secs(60);

    #[test]
    fn latest_is_the_newest_frame() {
        let mut s = source();
        let pool = LeasePool::new(2, Generation(1));
        assert!(pool.latest_for(TEST_TTL).unwrap().is_none());
        for _ in 0..5 {
            assert_eq!(pool.offer(next(&mut s)), Offer::Accepted);
        }
        let lease = pool.latest_for(TEST_TTL).unwrap().unwrap();
        assert_eq!(lease.with_frame(|frame| frame.meta.id.0).unwrap(), 5);
    }

    #[test]
    fn ttl_clock_is_sampled_after_the_pool_lock_is_acquired() {
        let mut s = source();
        let pool = LeasePool::new(1, Generation(1));
        assert_eq!(pool.offer(next(&mut s)), Offer::Accepted);

        let lease = pool
            .latest_with_time(Duration::from_secs(1), || {
                assert!(matches!(
                    pool.inner.try_lock(),
                    Err(std::sync::TryLockError::WouldBlock)
                ));
                Instant::now()
            })
            .unwrap()
            .unwrap();
        assert_eq!(lease.with_frame(|frame| frame.meta.id.0).unwrap(), 1);
    }

    #[test]
    fn offer_clock_is_sampled_after_the_pool_lock_is_acquired() {
        let mut s = source();
        let pool = LeasePool::new(1, Generation(1));
        let started = Instant::now();
        assert_eq!(
            pool.offer_at(Arc::new(next(&mut s)), started),
            Offer::Accepted
        );
        let ttl = Duration::from_millis(10);
        let lease = pool.latest_at(ttl, started).unwrap().unwrap();
        let expired_at = started + ttl;

        let offer = pool.offer_with_time(Arc::new(next(&mut s)), || {
            assert!(matches!(
                pool.inner.try_lock(),
                Err(std::sync::TryLockError::WouldBlock)
            ));
            expired_at
        });

        assert_eq!(offer, Offer::Accepted);
        assert_eq!(
            lease.with_frame_at(expired_at, |_| ()).unwrap_err().kind(),
            ErrorKind::ExpiredFrame
        );
    }

    #[test]
    fn expired_read_clock_is_sampled_under_lock_before_callback_runs() {
        let mut s = source();
        let pool = LeasePool::new(1, Generation(1));
        let started = Instant::now();
        assert_eq!(
            pool.offer_at(Arc::new(next(&mut s)), started),
            Offer::Accepted
        );
        let ttl = Duration::from_secs(1);
        let lease = pool.latest_at(ttl, started).unwrap().unwrap();
        let expired_at = started + ttl;
        let callback_ran = Cell::new(false);

        let result = lease.with_frame_between(
            || {
                assert!(matches!(
                    pool.inner.try_lock(),
                    Err(std::sync::TryLockError::WouldBlock)
                ));
                expired_at
            },
            || expired_at,
            |_| callback_ran.set(true),
        );

        assert_eq!(result.unwrap_err().kind(), ErrorKind::ExpiredFrame);
        assert!(!callback_ran.get());
    }

    #[test]
    fn callback_completed_at_deadline_expires_without_an_intermediate_sweep() {
        let mut s = source();
        let pool = LeasePool::new(1, Generation(1));
        let started = Instant::now();
        assert_eq!(
            pool.offer_at(Arc::new(next(&mut s)), started),
            Offer::Accepted
        );
        let ttl = Duration::from_millis(10);
        let lease = pool.latest_at(ttl, started).unwrap().unwrap();
        let expires_at = started + ttl;

        let result = lease.with_frame_between(|| started, || expires_at, |_| 1);

        assert_eq!(result.unwrap_err().kind(), ErrorKind::ExpiredFrame);
        assert_eq!(
            lease.with_frame_at(expires_at, |_| ()).unwrap_err().kind(),
            ErrorKind::ExpiredFrame
        );
    }

    #[test]
    fn callback_completed_before_expiry_survives_a_later_pool_sweep() {
        let mut s = source();
        let pool = LeasePool::new(1, Generation(1));
        let started = Instant::now();
        assert_eq!(
            pool.offer_at(Arc::new(next(&mut s)), started),
            Offer::Accepted
        );
        let ttl = Duration::from_millis(10);
        let lease = pool.latest_at(ttl, started).unwrap().unwrap();
        let expires_at = started + ttl;
        let completed_before_expiry = expires_at - Duration::from_nanos(1);

        let result = lease.with_frame_between(
            || started,
            || {
                // Model another operation obtaining the pool lock after the read
                // callback has returned but before its result check does.
                assert_eq!(
                    pool.offer_at(Arc::new(next(&mut s)), expires_at),
                    Offer::DroppedAllLeased
                );
                completed_before_expiry
            },
            |frame| frame.meta.id.0,
        );

        assert_eq!(result.unwrap(), 1);
        assert_eq!(
            lease.with_frame_at(expires_at, |_| ()).unwrap_err().kind(),
            ErrorKind::ExpiredFrame
        );
    }

    #[test]
    fn ttl_must_be_explicit_and_nonzero() {
        let pool = LeasePool::new(1, Generation(1));
        assert_eq!(
            pool.latest_for(Duration::ZERO).err().unwrap().kind(),
            ErrorKind::InvalidArgument
        );
    }

    #[test]
    fn outstanding_lease_records_are_bounded_by_pool_slots() {
        let mut s = source();
        let pool = LeasePool::new(1, Generation(1));
        assert_eq!(pool.offer(next(&mut s)), Offer::Accepted);
        let first = pool.latest_for(Duration::from_secs(1)).unwrap().unwrap();
        assert_eq!(
            pool.latest_for(Duration::from_secs(1))
                .err()
                .unwrap()
                .kind(),
            ErrorKind::Busy
        );
        drop(first);
        assert!(pool.latest_for(Duration::from_secs(1)).unwrap().is_some());
    }

    #[test]
    fn lease_handle_limit_allows_up_to_the_configured_slot_count() {
        let mut s = source();
        let pool = LeasePool::new(2, Generation(1));
        assert_eq!(pool.offer(next(&mut s)), Offer::Accepted);
        let first = pool.latest_for(Duration::from_secs(1)).unwrap().unwrap();
        let second = pool.latest_for(Duration::from_secs(1)).unwrap().unwrap();
        assert_eq!(
            pool.latest_for(Duration::from_secs(1))
                .err()
                .unwrap()
                .kind(),
            ErrorKind::Busy
        );
        drop(second);
        assert!(pool.latest_for(Duration::from_secs(1)).unwrap().is_some());
        drop(first);
    }

    #[test]
    fn concurrent_reads_keep_an_expired_slot_until_every_reader_returns() {
        let mut s = source();
        let pool = LeasePool::new(1, Generation(1));
        let started = Instant::now();
        assert_eq!(
            pool.offer_at(Arc::new(next(&mut s)), started),
            Offer::Accepted
        );
        let ttl = Duration::from_secs(1);
        let expired_at = started + ttl;
        let lease = Arc::new(pool.latest_at(ttl, started).unwrap().unwrap());
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_first_tx, release_first_rx) = std::sync::mpsc::channel();
        let (release_second_tx, release_second_rx) = std::sync::mpsc::channel();

        let first_lease = Arc::clone(&lease);
        let first_entered = entered_tx.clone();
        let first = std::thread::spawn(move || {
            first_lease.with_frame_between(
                || started,
                || expired_at,
                |_| {
                    first_entered.send(()).unwrap();
                    release_first_rx.recv().unwrap();
                },
            )
        });
        let second_lease = Arc::clone(&lease);
        let second = std::thread::spawn(move || {
            second_lease.with_frame_between(
                || started,
                || expired_at,
                |_| {
                    entered_tx.send(()).unwrap();
                    release_second_rx.recv().unwrap();
                },
            )
        });

        entered_rx.recv().unwrap();
        entered_rx.recv().unwrap();
        assert_eq!(
            pool.offer_at(Arc::new(next(&mut s)), expired_at),
            Offer::DroppedAllLeased
        );
        assert_eq!(pool.bytes_in_use(), FRAME_BYTES);

        release_first_tx.send(()).unwrap();
        assert_eq!(
            first.join().unwrap().unwrap_err().kind(),
            ErrorKind::ExpiredFrame
        );
        assert_eq!(pool.bytes_in_use(), FRAME_BYTES);
        assert_eq!(
            pool.offer_at(Arc::new(next(&mut s)), expired_at),
            Offer::DroppedAllLeased
        );

        release_second_tx.send(()).unwrap();
        assert_eq!(
            second.join().unwrap().unwrap_err().kind(),
            ErrorKind::ExpiredFrame
        );
        assert_eq!(
            pool.offer_at(Arc::new(next(&mut s)), expired_at),
            Offer::Accepted
        );
    }

    #[test]
    fn an_expired_handle_releases_its_slot_and_cannot_read_a_reused_frame() {
        let mut s = source();
        let pool = LeasePool::new(1, Generation(1));
        let started = Instant::now();
        assert_eq!(
            pool.offer_at(Arc::new(next(&mut s)), started),
            Offer::Accepted
        );
        let ttl = Duration::from_millis(10);
        let lease = pool.latest_at(ttl, started).unwrap().unwrap();
        let expired_at = started + ttl;

        assert_eq!(
            pool.offer_at(Arc::new(next(&mut s)), expired_at),
            Offer::Accepted
        );
        assert_eq!(
            lease.with_frame_at(expired_at, |_| ()).unwrap_err().kind(),
            ErrorKind::ExpiredFrame
        );
        assert_eq!(pool.bytes_in_use(), FRAME_BYTES);
        assert_eq!(
            pool.latest_for(Duration::from_secs(1))
                .unwrap()
                .unwrap()
                .with_frame(|frame| frame.meta.id.0)
                .unwrap(),
            2
        );
    }

    #[test]
    fn a_read_pins_its_slot_until_the_callback_returns_after_expiry() {
        let mut s = source();
        let pool = LeasePool::new(1, Generation(1));
        let started = Instant::now();
        assert_eq!(
            pool.offer_at(Arc::new(next(&mut s)), started),
            Offer::Accepted
        );
        let ttl = Duration::from_millis(10);
        let lease = pool.latest_at(ttl, started).unwrap().unwrap();
        let expired_at = started + ttl;

        let read_id = Cell::new(None);
        let result = lease.with_frame_between(
            || started,
            || expired_at,
            |frame| {
                assert_eq!(frame.meta.id.0, 1);
                assert_eq!(
                    pool.offer_at(Arc::new(next(&mut s)), expired_at),
                    Offer::DroppedAllLeased
                );
                read_id.set(Some(frame.meta.id.0));
                frame.meta.id.0
            },
        );
        assert_eq!(result.unwrap_err().kind(), ErrorKind::ExpiredFrame);
        assert_eq!(read_id.get(), Some(1));
        assert_eq!(
            pool.offer_at(Arc::new(next(&mut s)), expired_at),
            Offer::Accepted
        );
        assert_eq!(
            lease.with_frame_at(expired_at, |_| ()).unwrap_err().kind(),
            ErrorKind::ExpiredFrame
        );
    }

    #[test]
    fn generation_change_waits_for_a_read_before_reusing_its_slot() {
        let mut s = source();
        let pool = LeasePool::new(1, Generation(1));
        let started = Instant::now();
        assert_eq!(
            pool.offer_at(Arc::new(next(&mut s)), started),
            Offer::Accepted
        );
        let lease = pool
            .latest_at(Duration::from_secs(1), started)
            .unwrap()
            .unwrap();
        let mut next_frame = next(&mut s);
        next_frame.meta.id.0 += 1;
        next_frame.meta.generation = Generation(2);
        let next_frame = Arc::new(next_frame);

        let read_completed = Cell::new(false);
        let result = lease.with_frame_at(started, |frame| {
            assert_eq!(frame.meta.generation, Generation(1));
            pool.begin_generation(Generation(2));
            assert_eq!(
                pool.offer_at(Arc::clone(&next_frame), started),
                Offer::DroppedAllLeased
            );
            read_completed.set(true);
        });
        assert_eq!(result.unwrap_err().kind(), ErrorKind::StaleReference);
        assert!(read_completed.get());
        assert_eq!(
            lease.with_frame_at(started, |_| ()).unwrap_err().kind(),
            ErrorKind::StaleReference
        );
        assert_eq!(pool.offer_at(next_frame, started), Offer::Accepted);
        assert_eq!(
            pool.latest_at(Duration::from_secs(1), started)
                .unwrap()
                .unwrap()
                .with_frame_at(started, |frame| frame.meta.generation)
                .unwrap(),
            Generation(2)
        );
    }

    #[test]
    fn close_defers_reclaim_only_until_an_active_read_returns() {
        let mut s = source();
        let pool = LeasePool::new(1, Generation(1));
        let started = Instant::now();
        assert_eq!(
            pool.offer_at(Arc::new(next(&mut s)), started),
            Offer::Accepted
        );
        let lease = pool
            .latest_at(Duration::from_secs(1), started)
            .unwrap()
            .unwrap();

        let read_completed = Cell::new(false);
        let result = lease.with_frame_at(started, |frame| {
            pool.close();
            assert_eq!(pool.bytes_in_use(), FRAME_BYTES);
            assert_eq!(frame.meta.id.0, 1);
            read_completed.set(true);
        });
        assert_eq!(result.unwrap_err().kind(), ErrorKind::StaleReference);
        assert!(read_completed.get());
        assert_eq!(pool.bytes_in_use(), 0);
        assert_eq!(
            lease.with_frame_at(started, |_| ()).unwrap_err().kind(),
            ErrorKind::StaleReference
        );
    }

    #[test]
    fn callback_panic_during_close_releases_the_active_slot_pin() {
        let mut s = source();
        let pool = LeasePool::new(1, Generation(1));
        assert_eq!(pool.offer(next(&mut s)), Offer::Accepted);
        let lease = pool.latest_for(TEST_TTL).unwrap().unwrap();

        let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = lease.with_frame(|frame| {
                assert_eq!(frame.meta.id.0, 1);
                pool.close();
                panic!("simulate caller panic while a read is active");
            });
        }));

        assert!(panic.is_err());
        assert_eq!(pool.bytes_in_use(), 0);
        assert_eq!(
            lease.with_frame(|_| ()).unwrap_err().kind(),
            ErrorKind::StaleReference
        );
    }

    #[test]
    fn unleased_frames_do_not_accumulate() {
        let mut s = source();
        let pool = LeasePool::new(3, Generation(1));
        for _ in 0..100 {
            pool.offer(next(&mut s));
        }
        assert_eq!(pool.bytes_in_use(), FRAME_BYTES);
        assert_eq!(pool.stats().accepted, 100);
    }

    #[test]
    fn leased_frame_survives_newer_offers_and_is_freed_on_release() {
        let mut s = source();
        let pool = LeasePool::new(2, Generation(1));
        pool.offer(next(&mut s));
        let held = pool.latest_for(Duration::from_secs(60)).unwrap().unwrap();
        pool.offer(next(&mut s));
        pool.offer(next(&mut s));
        assert_eq!(held.with_frame(|frame| frame.meta.id.0).unwrap(), 1);
        assert_eq!(pool.bytes_in_use(), 2 * FRAME_BYTES);
        held.release();
        assert_eq!(pool.bytes_in_use(), FRAME_BYTES);
    }

    #[test]
    fn all_slots_leased_drops_and_counts() {
        let mut s = source();
        let pool = LeasePool::new(2, Generation(1));
        pool.offer(next(&mut s));
        let a = pool.latest_for(TEST_TTL).unwrap().unwrap();
        pool.offer(next(&mut s));
        let b = pool.latest_for(TEST_TTL).unwrap().unwrap();
        assert_eq!(pool.offer(next(&mut s)), Offer::DroppedAllLeased);
        assert_eq!(pool.stats().dropped_all_leased, 1);
        drop(a);
        assert_eq!(pool.offer(next(&mut s)), Offer::Accepted);
        drop(b);
    }

    #[test]
    fn new_generation_makes_leases_stale_and_rejects_old_frames() {
        let mut s = source();
        let pool = LeasePool::new(2, Generation(1));
        pool.offer(next(&mut s));
        let held = pool.latest_for(Duration::from_secs(60)).unwrap().unwrap();
        let old_frame = next(&mut s);

        s.resize(8, 8);
        pool.begin_generation(Generation(2));

        assert!(pool.latest_for(Duration::from_secs(60)).unwrap().is_none());
        let err = held.with_frame(|_| ()).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::StaleReference);
        assert_eq!(pool.offer(old_frame), Offer::DroppedStale);
        assert_eq!(pool.stats().dropped_stale, 1);
        assert_eq!(pool.offer(next(&mut s)), Offer::Accepted);
    }

    #[test]
    fn dropping_a_lease_across_threads_never_leaks_slots() {
        let mut s = source();
        let pool = LeasePool::new(4, Generation(1));
        pool.offer(next(&mut s));
        std::thread::scope(|scope| {
            for _ in 0..4 {
                let pool = pool.clone();
                scope.spawn(move || {
                    for _ in 0..1000 {
                        let lease = pool.latest_for(TEST_TTL).unwrap().unwrap();
                        lease.with_frame(|_| ()).unwrap();
                    }
                });
            }
        });
        assert_eq!(pool.bytes_in_use(), FRAME_BYTES);
        // Every lease was released, so the pool still accepts frames.
        assert_eq!(pool.offer(next(&mut s)), Offer::Accepted);
    }
}

#[cfg(test)]
mod close_tests {
    use super::*;
    use spectrum_contracts::Delivery;
    use spectrum_horizon::{CaptureSource, synthetic::SyntheticSource};

    #[test]
    fn close_frees_unleased_frames_and_stales_leases() {
        let mut s = SyntheticSource::new(8, 8, Delivery::Polled);
        let pool = LeasePool::new(3, Generation(1));
        pool.offer(s.poll_frame().unwrap().unwrap());
        let held = pool.latest_for(Duration::from_secs(60)).unwrap().unwrap();
        pool.offer(s.poll_frame().unwrap().unwrap());

        pool.close();

        assert!(pool.latest_for(Duration::from_secs(60)).unwrap().is_none());
        assert_eq!(
            held.with_frame(|_| ()).unwrap_err().kind(),
            ErrorKind::StaleReference
        );
        // An idle lease handle does not retain frame pixels after close.
        assert_eq!(pool.bytes_in_use(), 0);
        drop(held);
        assert_eq!(pool.bytes_in_use(), 0);
    }

    #[test]
    fn closed_pool_rejects_offers_and_ignores_new_generations() {
        let mut s = SyntheticSource::new(8, 8, Delivery::Polled);
        let pool = LeasePool::new(2, Generation(1));
        pool.close();
        pool.close(); // idempotent
        assert_eq!(pool.offer(s.poll_frame().unwrap().unwrap()), Offer::Closed);
        pool.begin_generation(Generation(2));
        assert_eq!(pool.bytes_in_use(), 0);
        assert!(pool.latest_for(Duration::from_secs(60)).unwrap().is_none());
    }
}
