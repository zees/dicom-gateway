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
//! Per-source-IP admission control, shared by both frontends.
//!
//! A global cap (`max_associations`, `max_concurrent_requests`) bounds the
//! process but not any single caller: one peer taking the whole pool starves
//! everyone else until its work ends. [`PeerLimiter`] adds a second cap, keyed
//! by source IP, checked before the expensive work starts.
//!
//! On the DIMSE side the peer IP is the only identity available at admission —
//! the association slot is claimed before the A-ASSOCIATE-RQ is read, so the
//! calling AE title is not yet known.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};

/// Counts in-flight associations per peer IP and refuses those above the cap.
pub(crate) struct PeerLimiter {
    max_per_peer: usize,
    active: Mutex<HashMap<IpAddr, usize>>,
}

impl PeerLimiter {
    /// `max_per_peer` of `usize::MAX` disables the cap.
    pub(crate) fn new(max_per_peer: usize) -> Arc<Self> {
        Arc::new(Self {
            max_per_peer: max_per_peer.max(1),
            active: Mutex::new(HashMap::new()),
        })
    }

    /// Claim a slot for `ip`, or return `None` when that peer is already at its
    /// cap. The returned guard releases the slot on drop.
    pub(crate) fn try_admit(self: &Arc<Self>, ip: IpAddr) -> Option<PeerSlot> {
        if self.max_per_peer == usize::MAX {
            return Some(PeerSlot { limiter: None, ip });
        }
        let mut active = self.active.lock().unwrap_or_else(|e| e.into_inner());
        let count = active.entry(ip).or_insert(0);
        if *count >= self.max_per_peer {
            return None;
        }
        *count += 1;
        Some(PeerSlot { limiter: Some(Arc::clone(self)), ip })
    }

    pub(crate) fn max_per_peer(&self) -> usize {
        self.max_per_peer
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

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn admits_up_to_the_cap_then_refuses() {
        let limiter = PeerLimiter::new(2);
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
        let limiter = PeerLimiter::new(1);
        let _noisy = limiter.try_admit(ip("10.0.0.1")).expect("first slot");
        assert!(limiter.try_admit(ip("10.0.0.1")).is_none(), "noisy peer is capped");
        assert!(
            limiter.try_admit(ip("10.0.0.2")).is_some(),
            "a different peer must still get in"
        );
    }

    #[test]
    fn releasing_every_slot_drops_the_peer_entry() {
        let limiter = PeerLimiter::new(4);
        let slots: Vec<_> = (0..3).map(|_| limiter.try_admit(ip("10.0.0.1"))).collect();
        assert_eq!(limiter.active.lock().unwrap().get(&ip("10.0.0.1")), Some(&3));
        drop(slots);
        assert!(limiter.active.lock().unwrap().is_empty(), "map must not leak peer keys");
    }

    #[test]
    fn usize_max_disables_the_cap() {
        let limiter = PeerLimiter::new(usize::MAX);
        let slots: Vec<_> = (0..1000)
            .map(|_| limiter.try_admit(ip("10.0.0.1")))
            .collect();
        assert!(slots.iter().all(|s| s.is_some()));
        assert!(limiter.active.lock().unwrap().is_empty(), "disabled cap tracks nothing");
    }

    #[test]
    fn ipv4_and_ipv6_peers_are_counted_separately() {
        let limiter = PeerLimiter::new(1);
        assert!(limiter.try_admit(ip("10.0.0.1")).is_some());
        assert!(limiter.try_admit(ip("::1")).is_some());
    }
}
