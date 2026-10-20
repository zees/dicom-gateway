/*
 * DICOM Gateway: A DICOM gateway translating DIMSE <-> DICOMWeb
 * Copyright (C) 2026 IHE-RO Tooling Group
 *
 * This program is free software: you can redistribute it and/or modify
 * it under the terms of the GNU Affero General Public License as published by
 * the Free Software Foundation, version 3.
 *
 * This program is distributed in the hope that it will be useful,
 * but WITHOUT ANY WARRANTY. See the GNU Affero General Public License
 * for more details (https://www.gnu.org/licenses/).
 */
//! Admission control and fair sharing, used by both frontends and the backends.
//!
//! Two complementary mechanisms live here:
//!
//! - [`PeerLimiter`] caps concurrent work per source IP at the *frontend* edge.
//!   A global cap (`max_associations`, `max_concurrent_requests`) bounds the
//!   process but not any single caller: one peer taking the whole pool starves
//!   everyone else until its work ends.
//!
//! - [`FairPool`] divides a *backend* connection pool between the operations
//!   in flight, so one large operation cannot monopolise it.
//!
//! The two compose to bound a client's share of the backend: `PeerLimiter`
//! bounds how many operations one client may have running, and `FairPool`
//! bounds each operation's share of the pool.
//!
//! On the DIMSE side the peer IP is the only identity available at admission —
//! the association slot is claimed before the A-ASSOCIATE-RQ is read, so the
//! calling AE title is not yet known.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore};

use crate::config::PeerCap;

/// Counts in-flight work per peer IP and refuses whatever is over that peer's
/// current cap.
pub(crate) struct PeerLimiter {
    cap: PeerCap,
    active: Mutex<HashMap<IpAddr, usize>>,
}

impl PeerLimiter {
    pub(crate) fn new(cap: PeerCap) -> Arc<Self> {
        Arc::new(Self { cap, active: Mutex::new(HashMap::new()) })
    }

    /// Claim a slot for `ip`, or return `None` when that peer is already at its
    /// cap. The returned guard releases the slot on drop.
    pub(crate) fn try_admit(self: &Arc<Self>, ip: IpAddr) -> Option<PeerSlot> {
        if self.cap == PeerCap::Unlimited {
            return Some(PeerSlot { limiter: None, ip });
        }
        let mut active = self.active.lock().unwrap_or_else(|e| e.into_inner());
        let limit = match self.cap {
            PeerCap::Unlimited => unreachable!("handled above"),
            PeerCap::Fixed(n) => n.max(1),
            PeerCap::Elastic { total } => {
                // Count this peer among the active ones even on its first
                // admission, so the share never assumes a peer that is not
                // really there.
                let peers = active.len() + usize::from(!active.contains_key(&ip));
                (total / peers.max(1)).max(1)
            }
        };
        let count = active.entry(ip).or_insert(0);
        if *count >= limit {
            return None;
        }
        *count += 1;
        Some(PeerSlot { limiter: Some(Arc::clone(self)), ip })
    }

    /// This peer's cap right now, for logging. Meaningless as a stable value
    /// under [`PeerCap::Elastic`] — it moves as peers come and go.
    pub(crate) fn current_cap_for(&self, ip: IpAddr) -> usize {
        match self.cap {
            PeerCap::Unlimited => usize::MAX,
            PeerCap::Fixed(n) => n.max(1),
            PeerCap::Elastic { total } => {
                let active = self.active.lock().unwrap_or_else(|e| e.into_inner());
                let peers = active.len() + usize::from(!active.contains_key(&ip));
                (total / peers.max(1)).max(1)
            }
        }
    }

    fn release(&self, ip: IpAddr) {
        let mut active = self.active.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(count) = active.get_mut(&ip) {
            *count -= 1;
            // Drop the key so the map tracks only currently-connected peers
            // and cannot grow without bound across many short-lived sources.
            if *count == 0 {
                active.remove(&ip);
            }
        }
    }
}

/// Releases its peer's association slot when dropped.
pub(crate) struct PeerSlot {
    /// `None` when the per-peer cap is disabled — nothing to release.
    limiter: Option<Arc<PeerLimiter>>,
    ip: IpAddr,
}

impl Drop for PeerSlot {
    fn drop(&mut self) {
        if let Some(limiter) = &self.limiter {
            limiter.release(self.ip);
        }
    }
}

// ── Fair sharing of a backend connection pool ────────────────────────────────

/// Why an acquire did not produce a permit.
#[derive(Debug, PartialEq, Eq)]
pub enum PoolError {
    /// The wait exceeded the configured acquire timeout.
    Timeout,
    /// The pool was closed — the gateway is shutting down.
    Closed,
}

impl std::fmt::Display for PoolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Timeout => write!(f, "timed out waiting for a backend connection"),
            Self::Closed => write!(f, "backend connection pool closed"),
        }
    }
}

impl std::error::Error for PoolError {}

/// A connection pool shared fairly between the operations using it.
///
/// A plain semaphore is FIFO, which is fair between *waiters* but not between
/// *operations*: a retrieve that queues 5000 instance downloads puts 5000
/// waiters ahead of the next caller's first one, so that caller waits for
/// nearly the whole transfer. `FairPool` instead gives each live [`PoolLease`]
/// a share of `total / live_leases`, and a lease never queues more than its
/// share on the shared semaphore. A newcomer therefore waits behind at most a
/// pool's worth of waiters, not an operation's worth.
///
/// Shares are advisory ceilings on *new* acquires, never preemption: an
/// operation already above its share when another starts keeps what it holds
/// and simply stops growing until it drops back under.
///
/// This deliberately does not identify the client behind an operation. Doing so
/// would mean threading a caller identity through every backend call; instead
/// the frontends' [`PeerLimiter`] bounds operations per client, and this bounds
/// the pool per operation.
pub struct FairPool {
    total: usize,
    sem: Arc<Semaphore>,
    /// Live leases — the divisor for each lease's share.
    leases: AtomicUsize,
    /// Pulsed whenever a permit is released or a lease ends, i.e. whenever a
    /// blocked lease's situation may have improved.
    changed: Notify,
    /// How long an acquire may wait before failing. `None` waits forever.
    acquire_timeout: Option<Duration>,
    /// Acquires waiting for a permit right now. While there are any, nothing
    /// should be [parked](PoolPermit::park): a parked permit would sit idle
    /// while they wait.
    waiting: AtomicUsize,
    /// Gives back a [parked](PoolPermit::park) permit when an acquire finds
    /// none free.
    reclaimer: OnceLock<Weak<dyn Reclaim>>,
}

impl std::fmt::Debug for FairPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FairPool")
            .field("total", &self.total)
            .field("available", &self.sem.available_permits())
            .field("leases", &self.leases)
            .finish_non_exhaustive()
    }
}

/// Whoever holds [parked](PoolPermit::park) permits: asked to give one back
/// when an acquire finds the pool empty.
pub trait Reclaim: Send + Sync {
    /// Start giving back one parked permit, the one least likely to be
    /// wanted. It may return to the pool later — an association is released
    /// before its permit is — and an acquire waiting by then takes it.
    /// `false` when there was none.
    fn reclaim_one(&self) -> bool;
}

impl FairPool {
    pub fn new(total: usize, acquire_timeout: Option<Duration>) -> Arc<Self> {
        let total = total.max(1);
        Arc::new(Self {
            total,
            sem: Arc::new(Semaphore::new(total)),
            leases: AtomicUsize::new(0),
            changed: Notify::new(),
            acquire_timeout,
            waiting: AtomicUsize::new(0),
            reclaimer: OnceLock::new(),
        })
    }

    /// Register what holds this pool's parked permits. Set once.
    pub fn set_reclaimer(&self, reclaimer: Weak<dyn Reclaim>) {
        let _ = self.reclaimer.set(reclaimer);
    }

    /// Whether an acquire is waiting for a permit — a reason not to park one.
    pub fn has_waiters(&self) -> bool {
        self.waiting.load(Ordering::SeqCst) > 0
    }

    /// Ask the reclaimer to give back a parked permit.
    fn reclaim(&self) -> bool {
        self.reclaimer
            .get()
            .and_then(Weak::upgrade)
            .is_some_and(|reclaimer| reclaimer.reclaim_one())
    }

    /// Start an operation. Its share is recomputed as leases come and go, so a
    /// lone operation may use the whole pool and yields ground only when
    /// another actually starts.
    pub fn lease(self: &Arc<Self>) -> Arc<PoolLease> {
        self.leases.fetch_add(1, Ordering::AcqRel);
        // Existing leases now have a smaller share, but nothing is taken from
        // them; no wake-up is needed for a share that only shrinks.
        Arc::new(PoolLease {
            pool: Arc::clone(self),
            held: AtomicUsize::new(0),
        })
    }

    /// Permits one lease may hold concurrently, given how many are live.
    fn share(&self) -> usize {
        let leases = self.leases.load(Ordering::Acquire).max(1);
        (self.total / leases).max(1)
    }
}

/// One operation's handle on a [`FairPool`].
#[derive(Debug)]
pub struct PoolLease {
    pool: Arc<FairPool>,
    /// Permits held plus slots reserved by an in-flight acquire.
    held: AtomicUsize,
}

impl PoolLease {
    /// Take one permit, waiting until this lease is under its share and the
    /// pool has capacity.
    pub async fn acquire(self: &Arc<Self>) -> Result<PoolPermit, PoolError> {
        let deadline = self.pool.acquire_timeout.map(|t| tokio::time::Instant::now() + t);

        loop {
            // Register for the wake-up *before* testing, so a release that
            // lands between the test and the await is not missed.
            let changed = self.pool.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();

            if self.try_reserve_slot() {
                break;
            }

            // At this lease's share: wait for one of its own permits to come
            // back, or for another lease to end and widen the share.
            match deadline {
                Some(deadline) => {
                    if tokio::time::timeout_at(deadline, changed).await.is_err() {
                        return Err(PoolError::Timeout);
                    }
                }
                None => changed.await,
            }
        }

        // The slot is reserved; now wait for an actual permit. At most `share`
        // of this lease's tasks can be parked here at once. Counted as waiting
        // before the pool is searched, so a permit parked from here on is not
        // left idle while this waits, and one parked before is given back.
        let _waiting = Waiting::on(&self.pool);
        if let Ok(permit) = Arc::clone(&self.pool.sem).try_acquire_owned() {
            return Ok(PoolPermit { lease: Arc::clone(self), permit: Some(permit) });
        }
        // None free: an idle association gives its permit back once it is
        // released, and the wait below takes it.
        self.pool.reclaim();
        let permit = match deadline {
            Some(deadline) => {
                match tokio::time::timeout_at(deadline, Arc::clone(&self.pool.sem).acquire_owned())
                    .await
                {
                    Ok(Ok(permit)) => permit,
                    Ok(Err(_)) => return Err(self.abandon_slot(PoolError::Closed)),
                    Err(_) => return Err(self.abandon_slot(PoolError::Timeout)),
                }
            }
            None => match Arc::clone(&self.pool.sem).acquire_owned().await {
                Ok(permit) => permit,
                Err(_) => return Err(self.abandon_slot(PoolError::Closed)),
            },
        };

        Ok(PoolPermit { lease: Arc::clone(self), permit: Some(permit) })
    }

    /// Take one permit if one is free right now, within this lease's share;
    /// `None` rather than waiting. A parked permit is not reclaimed for it:
    /// it would come back only after this has given up.
    pub fn try_acquire(self: &Arc<Self>) -> Option<PoolPermit> {
        if !self.try_reserve_slot() {
            return None;
        }
        match Arc::clone(&self.pool.sem).try_acquire_owned() {
            Ok(permit) => Some(PoolPermit { lease: Arc::clone(self), permit: Some(permit) }),
            Err(_) => {
                self.release_slot();
                None
            }
        }
    }

    /// Hold `parked` as one of this lease's permits, with no wait: the
    /// permit of an idle association taken up by this lease's operation. It
    /// counts toward the lease's share even beyond it, as an operation never
    /// gives back what it holds.
    pub fn adopt(self: &Arc<Self>, parked: ParkedPermit) -> PoolPermit {
        self.held.fetch_add(1, Ordering::AcqRel);
        PoolPermit { lease: Arc::clone(self), permit: Some(parked.0) }
    }

    /// Claim a slot inside this lease's share, if one is free.
    fn try_reserve_slot(&self) -> bool {
        let share = self.pool.share();
        self.held
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |held| {
                (held < share).then_some(held + 1)
            })
            .is_ok()
    }

    /// Give back a slot reserved by an acquire that then failed.
    fn abandon_slot(&self, err: PoolError) -> PoolError {
        self.release_slot();
        err
    }

    fn release_slot(&self) {
        self.held.fetch_sub(1, Ordering::AcqRel);
        self.pool.changed.notify_waiters();
    }

    #[cfg(test)]
    fn held(&self) -> usize {
        self.held.load(Ordering::Acquire)
    }
}

impl Drop for PoolLease {
    fn drop(&mut self) {
        self.pool.leases.fetch_sub(1, Ordering::AcqRel);
        // Every remaining lease just got a larger share.
        self.pool.changed.notify_waiters();
    }
}

/// A permit from a [`FairPool`]; returns to the pool on drop.
#[derive(Debug)]
pub struct PoolPermit {
    lease: Arc<PoolLease>,
    /// `None` only once [parked](Self::park).
    permit: Option<OwnedSemaphorePermit>,
}

impl PoolPermit {
    /// Keep the pool's permit but leave the operation: for an association
    /// kept open after its operation ended, which still counts against the
    /// pool's total. The lease's share slot is freed; the permit is not.
    pub fn park(mut self) -> ParkedPermit {
        ParkedPermit(self.permit.take().expect("a permit is parked once"))
    }
}

impl Drop for PoolPermit {
    fn drop(&mut self) {
        // Release the share slot first, then the semaphore permit drops with
        // the struct — both are visible to the waiters we then wake.
        self.lease.release_slot();
    }
}

/// A permit held by no operation — see [`PoolPermit::park`]. Returns to the
/// pool on drop.
#[derive(Debug)]
pub struct ParkedPermit(OwnedSemaphorePermit);

/// Counts an acquire as waiting for a permit while it lives.
struct Waiting<'a>(&'a FairPool);

impl<'a> Waiting<'a> {
    fn on(pool: &'a FairPool) -> Self {
        pool.waiting.fetch_add(1, Ordering::SeqCst);
        Self(pool)
    }
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.0.waiting.fetch_sub(1, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn admits_up_to_the_cap_then_refuses() {
        let limiter = PeerLimiter::new(PeerCap::Fixed(2));
        let a = limiter.try_admit(ip("10.0.0.1"));
        let b = limiter.try_admit(ip("10.0.0.1"));
        assert!(a.is_some() && b.is_some());
        assert!(limiter.try_admit(ip("10.0.0.1")).is_none());
        drop(a);
        assert!(limiter.try_admit(ip("10.0.0.1")).is_some(), "slot must free on drop");
        drop(b);
    }

    #[test]
    fn one_peer_at_its_cap_does_not_block_another() {
        let limiter = PeerLimiter::new(PeerCap::Fixed(1));
        let _noisy = limiter.try_admit(ip("10.0.0.1")).expect("first slot");
        assert!(limiter.try_admit(ip("10.0.0.1")).is_none(), "noisy peer is capped");
        assert!(
            limiter.try_admit(ip("10.0.0.2")).is_some(),
            "a different peer must still get in"
        );
    }

    #[test]
    fn releasing_every_slot_drops_the_peer_entry() {
        let limiter = PeerLimiter::new(PeerCap::Fixed(4));
        let slots: Vec<_> = (0..3).map(|_| limiter.try_admit(ip("10.0.0.1"))).collect();
        assert_eq!(limiter.active.lock().unwrap().get(&ip("10.0.0.1")), Some(&3));
        drop(slots);
        assert!(limiter.active.lock().unwrap().is_empty(), "map must not leak peer keys");
    }

    #[test]
    fn unlimited_disables_the_cap() {
        let limiter = PeerLimiter::new(PeerCap::Unlimited);
        let slots: Vec<_> = (0..1000)
            .map(|_| limiter.try_admit(ip("10.0.0.1")))
            .collect();
        assert!(slots.iter().all(|s| s.is_some()));
        assert!(limiter.active.lock().unwrap().is_empty(), "disabled cap tracks nothing");
    }

    /// Regression: a fixed quarter-share cap rejected most of a viewer's burst
    /// on an otherwise idle gateway. A DICOM browser opens one association per
    /// image and fans out a whole series at once — 142 images here — and with
    /// nobody else connected it must get all of them.
    #[test]
    fn a_lone_peer_may_fill_the_whole_pool() {
        let limiter = PeerLimiter::new(PeerCap::Elastic { total: 200 });
        let slots: Vec<_> = (0..142)
            .map(|_| limiter.try_admit(ip("127.0.0.1")))
            .collect();
        assert!(
            slots.iter().all(|s| s.is_some()),
            "a lone peer must not be capped below the global limit"
        );
    }

    #[test]
    fn an_elastic_cap_shrinks_only_when_another_peer_appears() {
        let limiter = PeerLimiter::new(PeerCap::Elastic { total: 4 });
        // Alone: the whole pool is available.
        let a: Vec<_> = (0..4).map(|_| limiter.try_admit(ip("10.0.0.1"))).collect();
        assert!(a.iter().all(|s| s.is_some()));

        // A second peer appears: shares become 2 each. The first peer is over
        // its new share, so it stops growing — but keeps what it holds.
        assert!(limiter.try_admit(ip("10.0.0.2")).is_some(), "the newcomer gets in");
        assert!(
            limiter.try_admit(ip("10.0.0.1")).is_none(),
            "the peer above its share cannot take more"
        );
        assert_eq!(a.iter().filter(|s| s.is_some()).count(), 4, "and is not preempted");
    }

    #[test]
    fn an_elastic_cap_widens_again_when_a_peer_leaves() {
        let limiter = PeerLimiter::new(PeerCap::Elastic { total: 4 });
        let other = limiter.try_admit(ip("10.0.0.2"));
        let mine: Vec<_> = (0..2).map(|_| limiter.try_admit(ip("10.0.0.1"))).collect();
        assert!(mine.iter().all(|s| s.is_some()), "half the pool while sharing");
        assert!(limiter.try_admit(ip("10.0.0.1")).is_none(), "capped at half");

        drop(other); // the other peer disconnects
        assert!(
            limiter.try_admit(ip("10.0.0.1")).is_some(),
            "the remaining peer expands back into the freed share"
        );
    }

    #[test]
    fn an_elastic_cap_still_never_lets_one_peer_starve_another() {
        // The protection the cap exists for is preserved: with the pool full
        // from one peer, a newcomer is still admitted.
        let limiter = PeerLimiter::new(PeerCap::Elastic { total: 8 });
        let _hog: Vec<_> = (0..8).map(|_| limiter.try_admit(ip("10.0.0.1"))).collect();
        assert!(
            limiter.try_admit(ip("10.0.0.2")).is_some(),
            "a new peer must always get at least its share"
        );
    }

    #[test]
    fn ipv4_and_ipv6_peers_are_counted_separately() {
        let limiter = PeerLimiter::new(PeerCap::Fixed(1));
        assert!(limiter.try_admit(ip("10.0.0.1")).is_some());
        assert!(limiter.try_admit(ip("::1")).is_some());
    }
}

#[cfg(test)]
mod pool_tests {
    use super::*;

    fn pool(total: usize) -> Arc<FairPool> {
        FairPool::new(total, Some(Duration::from_millis(200)))
    }

    #[tokio::test]
    async fn try_acquire_takes_a_free_permit_and_never_waits() {
        let pool = pool(2);
        let lease = pool.lease();
        let first = lease.try_acquire().expect("the pool is free");
        let second = lease.try_acquire().expect("one left");
        assert!(lease.try_acquire().is_none(), "the pool is full");
        assert_eq!(lease.held(), 2, "a refused try leaves no slot reserved");
        drop(first);
        assert!(lease.try_acquire().is_some());
        drop(second);

        // Within the lease's share only: a second operation halves it.
        let other = pool.lease();
        let _mine = lease.try_acquire().unwrap();
        assert!(lease.try_acquire().is_none(), "over its share of one");
        assert!(other.try_acquire().is_some());
    }

    #[tokio::test]
    async fn a_lone_operation_gets_the_whole_pool() {
        // The property that motivates proportional shares over a fixed reserve:
        // with nobody else asking, one caller runs at full width.
        let pool = pool(8);
        let lease = pool.lease();
        let mut permits = Vec::new();
        for _ in 0..8 {
            permits.push(lease.acquire().await.expect("lone lease may take everything"));
        }
        assert_eq!(lease.held(), 8);
    }

    #[tokio::test]
    async fn a_second_operation_is_not_stuck_behind_the_first() {
        // The starvation this exists to prevent: a big retrieve queues far more
        // work than the pool is wide, and a newcomer must not wait it out.
        let pool = pool(8);
        let big = pool.lease();

        // The big operation fills the pool while it is alone.
        let mut held: Vec<_> = Vec::new();
        for _ in 0..8 {
            held.push(big.acquire().await.unwrap());
        }

        // A newcomer arrives; shares become 4 each. The big operation is over
        // its new share, so the next permit it returns must go to the newcomer
        // rather than to its own queued work.
        let newcomer = pool.lease();
        let waiting = {
            let newcomer = Arc::clone(&newcomer);
            tokio::spawn(async move { newcomer.acquire().await })
        };
        // Also queue more of the big operation's own work, to prove the
        // newcomer is not simply first in a FIFO queue.
        let big_more = {
            let big = Arc::clone(&big);
            tokio::spawn(async move { big.acquire().await })
        };
        tokio::task::yield_now().await;

        drop(held.pop()); // one permit returns to the pool

        assert!(
            waiting.await.unwrap().is_ok(),
            "the newcomer must get the freed permit"
        );
        assert_eq!(
            big_more.await.unwrap().unwrap_err(),
            PoolError::Timeout,
            "the over-share operation must not grab it first"
        );
    }

    #[tokio::test]
    async fn an_operation_over_its_share_is_not_preempted() {
        // Shares gate new acquires only: work already running is never yanked.
        let pool = pool(4);
        let first = pool.lease();
        let held: Vec<_> = vec![
            first.acquire().await.unwrap(),
            first.acquire().await.unwrap(),
            first.acquire().await.unwrap(),
            first.acquire().await.unwrap(),
        ];
        let _second = pool.lease(); // shares drop to 2 each
        assert_eq!(first.held(), 4, "existing permits stay with their operation");
        drop(held);
        assert_eq!(first.held(), 0);
    }

    #[tokio::test]
    async fn a_finished_operation_widens_everyone_elses_share() {
        let pool = pool(4);
        let a = pool.lease();
        let b = pool.lease();
        // Two leases: 2 permits each.
        let _a1 = a.acquire().await.unwrap();
        let _a2 = a.acquire().await.unwrap();
        assert_eq!(
            a.acquire().await.unwrap_err(),
            PoolError::Timeout,
            "a is capped at its half while b is live"
        );

        drop(b); // b finishes; a's share grows back to the whole pool
        assert!(a.acquire().await.is_ok(), "a must expand into the freed share");
    }

    #[tokio::test]
    async fn acquiring_from_an_exhausted_pool_times_out_rather_than_hanging() {
        // One lease, so shares do not limit it — the pool itself is empty.
        let pool = pool(1);
        let lease = pool.lease();
        let _held = lease.acquire().await.unwrap();
        let started = tokio::time::Instant::now();
        assert_eq!(lease.acquire().await.unwrap_err(), PoolError::Timeout);
        assert!(started.elapsed() >= Duration::from_millis(150), "must actually wait");
    }

    #[tokio::test]
    async fn a_timed_out_acquire_does_not_leak_its_share_slot() {
        // A failed acquire that kept its reservation would shrink the lease's
        // usable share for the rest of the operation.
        let pool = pool(1);
        let lease = pool.lease();
        let held = lease.acquire().await.unwrap();
        assert_eq!(lease.acquire().await.unwrap_err(), PoolError::Timeout);
        assert_eq!(lease.held(), 1, "the abandoned reservation must be given back");
        drop(held);
        assert!(lease.acquire().await.is_ok());
    }

    #[tokio::test]
    async fn no_timeout_configured_means_waiting_indefinitely() {
        let pool = FairPool::new(1, None);
        let lease = pool.lease();
        let held = lease.acquire().await.unwrap();
        let waiting = {
            let lease = Arc::clone(&lease);
            tokio::spawn(async move { lease.acquire().await })
        };
        // Long enough that a default timeout would have fired.
        tokio::time::sleep(Duration::from_millis(250)).await;
        assert!(!waiting.is_finished(), "must still be waiting, not timed out");
        drop(held);
        assert!(waiting.await.unwrap().is_ok());
    }

    /// The regression this whole type exists to prevent, stated as a direct
    /// comparison with the plain semaphore it replaced.
    ///
    /// A big operation queues far more work than the pool is wide. On a plain
    /// FIFO semaphore the newcomer's single request lands behind every one of
    /// those waiters and is served last; a `FairPool` lease never parks more
    /// than its share on the shared semaphore, so the newcomer is served while
    /// the big operation is still running.
    #[tokio::test]
    async fn a_plain_semaphore_starves_the_newcomer_and_the_pool_does_not() {
        const POOL: usize = 4;
        const BIG: usize = 40;

        // ── Plain FIFO semaphore: the behaviour before FairPool ──────────────
        let sem = Arc::new(Semaphore::new(POOL));
        let order = Arc::new(Mutex::new(Vec::new()));
        let mut tasks = Vec::new();
        for _ in 0..BIG {
            let sem = Arc::clone(&sem);
            let order = Arc::clone(&order);
            tasks.push(tokio::spawn(async move {
                let _p = sem.acquire_owned().await.unwrap();
                tokio::time::sleep(Duration::from_millis(5)).await;
                order.lock().unwrap().push("big");
            }));
        }
        tokio::task::yield_now().await; // let the big operation enqueue
        {
            let sem = Arc::clone(&sem);
            let order = Arc::clone(&order);
            tasks.push(tokio::spawn(async move {
                let _p = sem.acquire_owned().await.unwrap();
                order.lock().unwrap().push("newcomer");
            }));
        }
        for t in tasks {
            t.await.unwrap();
        }
        let plain = order.lock().unwrap().clone();
        let plain_pos = plain.iter().position(|w| *w == "newcomer").unwrap();
        assert!(
            plain_pos >= BIG - POOL,
            "a plain semaphore should serve the newcomer near-last, got position {plain_pos}"
        );

        // ── Same workload through a FairPool ────────────────────────────────
        let pool = FairPool::new(POOL, None);
        let big_lease = pool.lease();
        let order = Arc::new(Mutex::new(Vec::new()));
        let mut tasks = Vec::new();
        for _ in 0..BIG {
            let lease = Arc::clone(&big_lease);
            let order = Arc::clone(&order);
            tasks.push(tokio::spawn(async move {
                let _p = lease.acquire().await.unwrap();
                tokio::time::sleep(Duration::from_millis(5)).await;
                order.lock().unwrap().push("big");
            }));
        }
        tokio::task::yield_now().await;
        {
            let lease = pool.lease();
            let order = Arc::clone(&order);
            tasks.push(tokio::spawn(async move {
                let _p = lease.acquire().await.unwrap();
                order.lock().unwrap().push("newcomer");
            }));
        }
        for t in tasks {
            t.await.unwrap();
        }
        let fair = order.lock().unwrap().clone();
        let fair_pos = fair.iter().position(|w| *w == "newcomer").unwrap();
        assert!(
            fair_pos < POOL * 3,
            "the pool should serve the newcomer early, got position {fair_pos} of {BIG}"
        );
    }

    #[tokio::test]
    async fn permits_return_to_the_pool_for_other_leases() {
        let pool = pool(2);
        let a = pool.lease();
        let b = pool.lease();
        let a1 = a.acquire().await.unwrap();
        let _b1 = b.acquire().await.unwrap();
        // Pool is full; a is at its share of 1.
        assert_eq!(a.acquire().await.unwrap_err(), PoolError::Timeout);
        drop(a1);
        assert!(a.acquire().await.is_ok(), "a reuses its own returned permit");
    }
}
