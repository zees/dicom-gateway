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
//! Byte budget for instances retrieved ahead of the code that sends them on.
//!
//! A retrieve hands its instances over a channel a few items deep, so that
//! receiving from the PACS runs a little ahead of delivery. For CT images that
//! is a few megabytes; for RT Doses of a hundred megabytes and more, a few
//! items is a lot of memory. The budget counts the bytes of instances that
//! have been received and not yet let go of — in the channel or still being
//! sent on — and makes the receiving side wait before it takes in more. The
//! PACS meanwhile waits for its C-STORE-RSP, or TCP flow control holds the
//! HTTP response, so nothing piles up elsewhere.

use std::sync::Arc;

use bytes::Bytes;
use tokio::runtime::Handle;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// Bytes one retrieve may hold ahead of delivery before it waits. An instance
/// larger than this waits until nothing else of its retrieve is held.
pub const READ_AHEAD_BYTES: usize = 64 << 20;

/// Budget granularity: one permit per KiB keeps the count within `u32`.
const UNIT: usize = 1 << 10;

pub struct ReadAheadBudget {
    permits: Arc<Semaphore>,
    total: u32,
    runtime: Handle,
}

impl ReadAheadBudget {
    /// A budget of [`READ_AHEAD_BYTES`]. Create it inside the Tokio runtime;
    /// [`admit_blocking`](Self::admit_blocking) then works from any thread.
    pub fn new() -> Self {
        Self::with_limit(READ_AHEAD_BYTES)
    }

    pub fn with_limit(bytes: usize) -> Self {
        let total = bytes.div_ceil(UNIT).clamp(1, u32::MAX as usize) as u32;
        Self {
            permits: Arc::new(Semaphore::new(total as usize)),
            total,
            runtime: Handle::current(),
        }
    }

    /// Wait until `bytes` fits the budget, then return them tied to it: they
    /// count against the budget until the last clone of the returned `Bytes`
    /// — or of any slice of it — is dropped.
    pub async fn admit(&self, bytes: Bytes) -> Bytes {
        match self.reserve(bytes.len()).await {
            Some(permit) => Bytes::from_owner(Held { bytes, _permit: permit }),
            None => bytes,
        }
    }

    /// Wait until `len` bytes fit the budget and hold them until the returned
    /// permit is dropped: for data that is held as more than one `Bytes`.
    pub async fn reserve(&self, len: usize) -> Option<OwnedSemaphorePermit> {
        let wanted = len.div_ceil(UNIT).min(self.total as usize) as u32;
        // The semaphore is never closed.
        Arc::clone(&self.permits).acquire_many_owned(wanted).await.ok()
    }

    /// [`reserve`](Self::reserve) for synchronous code. Blocks the calling
    /// thread; never call it from async code.
    pub fn reserve_blocking(&self, len: usize) -> Option<OwnedSemaphorePermit> {
        self.runtime.block_on(self.reserve(len))
    }

    /// [`admit`](Self::admit) for synchronous code, such as a DIMSE receive
    /// loop. Blocks the calling thread; never call it from async code.
    pub fn admit_blocking(&self, bytes: Bytes) -> Bytes {
        self.runtime.block_on(self.admit(bytes))
    }
}

/// The owner behind an admitted `Bytes`: the data and its share of the budget.
struct Held {
    bytes: Bytes,
    _permit: OwnedSemaphorePermit,
}

impl AsRef<[u8]> for Held {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn kib(n: usize) -> Bytes {
        Bytes::from(vec![7u8; n * UNIT])
    }

    async fn completes<T>(fut: impl std::future::Future<Output = T>) -> Option<T> {
        tokio::time::timeout(Duration::from_millis(100), fut).await.ok()
    }

    #[tokio::test]
    async fn instances_within_the_budget_pass_at_once() {
        let budget = ReadAheadBudget::with_limit(64 * UNIT);
        let held: Vec<Bytes> = vec![budget.admit(kib(10)).await, budget.admit(kib(10)).await];
        assert!(completes(budget.admit(kib(10))).await.is_some());
        assert_eq!(held[0], kib(10), "admitted data is unchanged");
    }

    #[tokio::test]
    async fn an_instance_waits_until_earlier_ones_are_let_go() {
        let budget = ReadAheadBudget::with_limit(4 * UNIT);
        let first = budget.admit(kib(3)).await;
        let slice = first.slice(10..20); // a slice keeps the instance held too
        drop(first);
        assert!(completes(budget.admit(kib(3))).await.is_none(), "must wait while the first is held");
        drop(slice);
        assert!(completes(budget.admit(kib(3))).await.is_some(), "passes once the first is gone");
    }

    #[tokio::test]
    async fn an_instance_larger_than_the_budget_passes_when_nothing_is_held() {
        let budget = ReadAheadBudget::with_limit(4 * UNIT);
        let big = completes(budget.admit(kib(100))).await.expect("nothing held, so it passes");
        assert!(completes(budget.admit(kib(1))).await.is_none(), "it takes the whole budget");
        drop(big);
        assert!(completes(budget.admit(kib(1))).await.is_some());
    }

    #[tokio::test]
    async fn a_reservation_holds_until_its_permit_is_dropped() {
        let budget = ReadAheadBudget::with_limit(4 * UNIT);
        let held = completes(budget.reserve(3 * UNIT)).await.expect("fits");
        assert!(completes(budget.reserve(3 * UNIT)).await.is_none(), "must wait while held");
        drop(held);
        assert!(completes(budget.reserve(100 * UNIT)).await.is_some(), "larger than the budget passes when free");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn admit_blocking_works_from_a_plain_thread() {
        let budget = ReadAheadBudget::with_limit(4 * UNIT);
        let data = std::thread::spawn(move || budget.admit_blocking(kib(2))).join().unwrap();
        assert_eq!(data.len(), 2 * UNIT);
    }
}
