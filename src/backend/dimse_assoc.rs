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
//! Outbound DIMSE associations that outlive one operation (plan 38).
//!
//! [`Open`] is one association to the PACS together with its row in the
//! Associations tab, so it can carry several operations: a retrieve's
//! inventory C-FIND and its C-GET, or a burst of QIDO searches. [`IdlePool`]
//! keeps C-FIND and C-ECHO associations open between operations, which saves
//! each search after the first the whole association setup.

use std::io::ErrorKind;
use std::net::TcpStream;
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant};

use anyhow::Result;
use dicom_ul::association::client::TlsStream;
use dicom_ul::ClientAssociation;
use tracing::debug;

use crate::config::DimseClientConfig;
use crate::limits::{FairPool, ParkedPermit, PoolPermit, Reclaim};
use crate::perf::{self, AssocMeter, AssocOutcome, OutboundAssocs};

/// An established association, over a plain or a TLS socket.
// One per open association, a handful at most: the TLS variant's size is not
// worth a box the generic drivers would have to see through.
#[allow(clippy::large_enum_variant)]
pub(super) enum Conn {
    Plain(ClientAssociation<TcpStream>),
    Tls(ClientAssociation<TlsStream>),
}

/// Evaluate `$body` with `$a` bound to the association inside a [`Conn`],
/// whichever socket it runs over: the DIMSE drivers are generic over it.
macro_rules! on_conn {
    ($conn:expr, $a:ident => $body:expr) => {
        match $conn {
            $crate::backend::dimse_assoc::Conn::Plain($a) => $body,
            $crate::backend::dimse_assoc::Conn::Tls($a) => $body,
        }
    };
}
pub(super) use on_conn;

impl Conn {
    /// Whether the PACS has closed, or sent something on, an association
    /// that ought to be idle. Either way it is no use for another request:
    /// an idle timeout ends one with A-RELEASE-RQ, A-ABORT or a bare FIN.
    ///
    /// A look at the socket without waiting. What it cannot see — a PACS that
    /// dropped the association without a word — shows up as a request that
    /// gets no answer, which [`super::dimse`] retries once.
    fn is_stale(&mut self) -> bool {
        let sock: &TcpStream = match self {
            Conn::Plain(a) => a.inner_stream(),
            Conn::Tls(a) => &a.inner_stream().sock,
        };
        if sock.set_nonblocking(true).is_err() {
            return true;
        }
        let mut byte = [0u8; 1];
        let peeked = sock.peek(&mut byte);
        let restored = sock.set_nonblocking(false).is_ok();
        !restored || !matches!(peeked, Err(e) if e.kind() == ErrorKind::WouldBlock)
    }

    /// Whether `abstract_syntax` was accepted on this association.
    pub(super) fn accepted(&self, abstract_syntax: &str) -> bool {
        on_conn!(self, a => a.presentation_contexts().iter().any(|pc| pc.abstract_syntax == abstract_syntax))
    }
}

/// One association to the PACS, with its row in the Associations tab and
/// the Message IDs it has used.
pub(super) struct Open {
    pub(super) conn: Conn,
    meter: Option<AssocMeter>,
    opened: Instant,
    /// The last Message ID sent: they count up over the association's life,
    /// whichever operation sends them.
    pub(super) message_id: u16,
}

impl Open {
    /// Open one association to the PACS, filing it as an outbound association
    /// of the backend. A rejected association leaves a failed negotiation in
    /// the Associations tab, which is what makes a PACS at its limit visible.
    pub(super) fn establish(
        cfg: &DimseClientConfig,
        assocs: &OutboundAssocs,
        open: impl FnOnce() -> crate::error::Result<Conn>,
    ) -> Result<Self> {
        let mut meter = assocs.start(format!("{}:{}", cfg.host, cfg.port), &cfg.called_ae_title);
        let conn = open()?;
        if let Some(meter) = &mut meter {
            meter.established(&cfg.called_ae_title);
        }
        Ok(Self { conn, meter, opened: Instant::now(), message_id: 0 })
    }

    /// The Message ID for the next request.
    pub(super) fn next_message_id(&mut self) -> u16 {
        self.message_id = self.message_id.wrapping_add(1);
        self.message_id
    }

    /// Drive one operation on the association, counting what it carried on
    /// the association's row.
    pub(super) fn drive<T>(&mut self, f: impl FnOnce(&mut Self) -> T) -> T {
        let before = perf::dimse::tally();
        let out = f(self);
        if let Some(meter) = &mut self.meter {
            let (instances, bytes) = perf::dimse::tally();
            meter.carried(instances - before.0, bytes - before.1);
        }
        out
    }

    /// End the association with A-RELEASE: the row shows a clean end.
    pub(super) fn release(self) {
        let Self { conn, mut meter, .. } = self;
        if let Some(meter) = &mut meter {
            meter.set_outcome(AssocOutcome::Released);
        }
        on_conn!(conn, a => { let _ = a.release(); });
    }

    fn age(&self) -> Duration {
        self.opened.elapsed()
    }
}

// Dropping an `Open` closes its socket without a release, and its row shows
// an abort: what follows an error, after which the association's state is
// unknown.

/// What an idle association was negotiated for, beyond the backend's own
/// configuration (host, TLS, AE titles): only an operation asking the same
/// may reuse it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PoolKey {
    pub(super) service: Service,
    /// The credential presented in the User Identity sub-item. Associations
    /// are never shared between credentials.
    pub(super) token: Option<String>,
}

/// The presentation contexts an idle association carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Service {
    /// Study Root FIND.
    Find,
    /// Verification.
    Echo,
}

/// Idle associations kept per key — enough for a viewer's burst of searches,
/// few enough that the pool never crowds out real work.
const MAX_IDLE_PER_KEY: usize = 2;

/// Age beyond which an association is not reused, idle or not. A token's
/// expiry is checked only when an association is established, so this bounds
/// how long an expired one can stay in use.
const MAX_AGE: Duration = Duration::from_secs(60);

/// How often idle associations past their time are released.
const SWEEP_EVERY: Duration = Duration::from_secs(5);

struct Idle {
    key: PoolKey,
    open: Open,
    /// Its place in `max_connections`, kept while it waits.
    permit: ParkedPermit,
    since: Instant,
}

/// C-FIND and C-ECHO associations kept open between operations.
///
/// An idle association keeps its permit of the backend's [`FairPool`] —
/// `max_connections` is what the PACS's own limit is set against — but no
/// operation's lease, so it does not shrink anyone's fair share. An acquire
/// that finds the pool empty has the oldest idle association released for
/// its permit, and nothing is kept idle while an acquire waits.
pub struct IdlePool {
    pool: Arc<FairPool>,
    /// Oldest first.
    idle: Mutex<Vec<Idle>>,
    /// Zero keeps nothing.
    idle_for: Duration,
}

impl IdlePool {
    pub(super) fn new(pool: &Arc<FairPool>, idle_for: Duration) -> Arc<Self> {
        let this = Arc::new(Self { pool: Arc::clone(pool), idle: Mutex::new(Vec::new()), idle_for });
        let reclaimer: Weak<dyn Reclaim> = Arc::downgrade(&this) as Weak<dyn Reclaim>;
        pool.set_reclaimer(reclaimer);
        if !idle_for.is_zero() {
            let weak = Arc::downgrade(&this);
            let spawned = std::thread::Builder::new()
                .name("dimse-idle-sweep".into())
                .spawn(move || loop {
                    std::thread::sleep(SWEEP_EVERY);
                    let Some(pool) = weak.upgrade() else { return };
                    pool.sweep();
                });
            if let Err(e) = spawned {
                tracing::warn!(error = %e, "No sweeper for idle DIMSE associations; they expire on next use");
            }
        }
        this
    }

    /// An idle association for `key` — the most recently used — with its
    /// permit, if one is fit for another operation.
    pub(super) fn take(&self, key: &PoolKey) -> Option<(Open, ParkedPermit)> {
        if self.idle_for.is_zero() {
            return None;
        }
        let (taken, expired) = {
            let mut idle = self.lock();
            let expired = self.drain_expired(&mut idle);
            let taken = idle.iter().rposition(|i| i.key == *key).map(|at| idle.remove(at));
            (taken, expired)
        };
        retire(expired);
        let Idle { mut open, permit, .. } = taken?;
        if open.conn.is_stale() {
            // Nothing to release: the PACS has ended it, or is ending it.
            debug!("Idle DIMSE association was closed by the PACS; opening another");
            drop((open, permit));
            return None;
        }
        Some((open, permit))
    }

    /// Keep `open` for the next operation under `key`, or release it when it
    /// is too old, the key has its share of idle associations, or an
    /// operation is waiting for a permit.
    pub(super) fn put(&self, key: PoolKey, open: Open, permit: PoolPermit) {
        if self.idle_for.is_zero() || open.age() >= MAX_AGE {
            retire(vec![(open, permit.park())]);
            return;
        }
        let mut retired = Vec::new();
        {
            let mut idle = self.lock();
            // Under the lock: an acquire counts itself waiting before it asks
            // this pool for a permit, so it is either seen here or finds this
            // association there.
            if self.pool.has_waiters() {
                retired.push((open, permit.park()));
            } else {
                if idle.iter().filter(|i| i.key == key).count() >= MAX_IDLE_PER_KEY
                    && let Some(at) = idle.iter().position(|i| i.key == key)
                {
                    let Idle { open, permit, .. } = idle.remove(at);
                    retired.push((open, permit));
                }
                idle.push(Idle { key, open, permit: permit.park(), since: Instant::now() });
            }
        }
        retire(retired);
    }

    /// Release the idle associations negotiated with `token`: the fallback
    /// token was replaced, so no operation asks for them any more and they
    /// would only hold their permits until they expire.
    pub(super) fn release_token(&self, token: &str) {
        let stale = {
            let mut idle = self.lock();
            let mut stale = Vec::new();
            let mut at = 0;
            while at < idle.len() {
                if idle[at].key.token.as_deref() == Some(token) {
                    let Idle { open, permit, .. } = idle.remove(at);
                    stale.push((open, permit));
                } else {
                    at += 1;
                }
            }
            stale
        };
        if !stale.is_empty() {
            debug!(count = stale.len(), "Releasing idle DIMSE associations opened with the replaced fallback token");
        }
        retire(stale);
    }

    /// Release the idle associations past their time.
    fn sweep(&self) {
        let expired = self.drain_expired(&mut self.lock());
        retire(expired);
    }

    fn drain_expired(&self, idle: &mut Vec<Idle>) -> Vec<(Open, ParkedPermit)> {
        let mut expired = Vec::new();
        let mut at = 0;
        while at < idle.len() {
            if idle[at].since.elapsed() >= self.idle_for || idle[at].open.age() >= MAX_AGE {
                let Idle { open, permit, .. } = idle.remove(at);
                expired.push((open, permit));
            } else {
                at += 1;
            }
        }
        expired
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<Idle>> {
        self.idle.lock().unwrap_or_else(PoisonError::into_inner)
    }

    #[cfg(test)]
    pub(super) fn idle_count(&self) -> usize {
        self.lock().len()
    }
}

impl Reclaim for IdlePool {
    fn reclaim_one(&self) -> bool {
        let oldest = {
            let mut idle = self.lock();
            (!idle.is_empty()).then(|| idle.remove(0))
        };
        match oldest {
            Some(Idle { open, permit, .. }) => {
                debug!("Releasing an idle DIMSE association for an operation waiting for one");
                retire(vec![(open, permit)]);
                true
            }
            None => false,
        }
    }
}

impl Drop for IdlePool {
    fn drop(&mut self) {
        let idle = std::mem::take(&mut *self.lock());
        retire(idle.into_iter().map(|i| (i.open, i.permit)).collect());
    }
}

/// Release associations in the background, each permit going back to the
/// pool only once its A-RELEASE-RP is in: the PACS counts an association
/// until then, and a permit freed earlier lets the next one be refused at
/// its limit.
fn retire(associations: Vec<(Open, ParkedPermit)>) {
    if associations.is_empty() {
        return;
    }
    let release = move || {
        for (open, permit) in associations {
            open.release();
            drop(permit);
        }
    };
    if let Err(e) = std::thread::Builder::new().name("dimse-release".into()).spawn(release) {
        tracing::warn!(error = %e, "Could not release idle DIMSE associations in the background");
    }
}
