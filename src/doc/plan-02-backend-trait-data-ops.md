# Plan 02: BackendTrait Data Operations + DIMSE-to-DIMSE

## Context

Plan 01 introduced `BackendTrait` with `echo()` and established the pattern. This plan extends the trait to cover the three data operations — **find**, **retrieve**, **store** — and replaces the hardwired match arms in all handlers with trait method calls. Once all three backends implement the full trait, the previously-rejected DIMSE SCP → DIMSE SCU combination becomes valid, enabling:

- **C-GET ↔ C-MOVE bridging**: client sends C-GET, gateway fetches via C-MOVE from downstream PACS (or vice versa), controlled by the existing `retrieve_method` config
- **TLS termination**: legacy DIMSE clients connect plain to the gateway; the gateway's SCU leg connects to the downstream PACS over TLS

## Prerequisites

Plan 01 merged and `BackendTrait` with `echo()` in place.

---

## Step 1 — Define common intermediate types

**File:** `src/backend_types.rs` (new file, re-exported from `src/backend.rs`)

The trait needs protocol-neutral types that all backends can produce/consume.

```rust
/// A matched dataset returned by a find operation.
pub type FindResult = InMemDicomObject;

/// Raw instance bytes with its transfer syntax UID.
pub struct InstanceData {
    pub bytes: Vec<u8>,
    pub transfer_syntax: String,
}

/// Hierarchical identifier for a retrieve or store target.
pub enum InstanceId {
    Study { study_uid: String },
    Series { study_uid: String, series_uid: String },
    Instance { study_uid: String, series_uid: String, sop_uid: String },
}

/// Parsed query filters for a find operation.
pub struct FindQuery {
    pub level: QueryLevel,
    pub identifier: InMemDicomObject,
}

pub enum QueryLevel { Patient, Study, Series, Image }
```

These types are already used internally in various forms — this step formalises them as shared types.

---

## Step 2 — Extend `BackendTrait`

**File:** `src/backend.rs`

```rust
pub trait BackendTrait: Send + Sync {
    async fn echo(&self) -> Result<()>;                                    // Plan 01
    async fn find(&self, query: &FindQuery) -> Result<Vec<FindResult>>;
    async fn retrieve(&self, id: &InstanceId) -> Result<Vec<InstanceData>>;
    async fn store(&self, instance: InstanceData) -> Result<()>;
}
```

**Design notes:**
- `retrieve` returns `Vec<InstanceData>` (buffered). The DicomWeb backend currently streams via an mpsc channel; it will collect into a Vec inside the impl. Streaming can be revisited later if memory pressure on large studies becomes an issue.
- `store` takes a single `InstanceData`; callers loop per instance (matches existing handler patterns).

---

## Step 3 — Implement `find` for each backend

The implementation body for each variant is lifted from the existing match arms in:
- `src/dicomweb/server/qido/handlers.rs` (`run_cfind`)
- `src/dimse/scp/handler.rs` (`handle_cfind`)

| Backend | Implementation |
|---|---|
| `DicomWeb` | Call `cfind_dicomweb(&query.identifier, &level, &self.qido).await` |
| `Dimse` | Acquire semaphore, `spawn_blocking`: `establish_association_cfind` → `execute_cfind` |
| `LocalArchive` | `spawn_blocking`: match level, call `store.find_studies/find_series/find_instances` |

---

## Step 4 — Implement `retrieve` for each backend

The implementation body is lifted from:
- `src/dicomweb/server/wado/handlers.rs` (`run_retrieve`)
- `src/dimse/scp/handler.rs` (`handle_cget`, `handle_cmove`)

| Backend | Implementation |
|---|---|
| `DicomWeb` | Call `wado.retrieve_*()`, collect channel items into `Vec<InstanceData>` |
| `Dimse` | Acquire semaphore, `spawn_blocking`: establish association, `execute_cget` or `execute_cmove` per `retrieve_method` config |
| `LocalArchive` | `spawn_blocking`: `store.get_instances_for_*()`, read bytes from disk |

---

## Step 5 — Implement `store` for each backend

The implementation body is lifted from:
- `src/dicomweb/server/stow/handlers.rs` (`run_store`)
- `src/dimse/scp/handler.rs` (`handle_cstore`)

| Backend | Implementation |
|---|---|
| `DicomWeb` | `self.stow.store_instance(instance.bytes).await` |
| `Dimse` | Acquire semaphore, `spawn_blocking`: establish C-STORE association, `execute_cstore` |
| `LocalArchive` | `spawn_blocking`: decode dataset, extract metadata, `store.store_instance(bytes, ts, meta)` |

---

## Step 6 — Refactor handlers to use trait methods

Once all backends implement the full trait, replace every `match backend { ... }` block in the handlers with a single trait call.

**DICOMWeb HTTP frontend** (`src/dicomweb/server/`):

| Handler | Before | After |
|---|---|---|
| `qido/handlers.rs` `run_cfind()` | 3-arm match | `state.backend.find(&query).await?` |
| `wado/handlers.rs` `run_retrieve()` | 3-arm match | `state.backend.retrieve(&id).await?` |
| `stow/handlers.rs` `run_store()` | 3-arm match | loop `state.backend.store(instance).await?` |

**DIMSE SCP frontend** (`src/dimse/scp/handler.rs`):

| Handler | Before | After |
|---|---|---|
| `handle_cfind` | 3-arm match | `backend.find(&query).await?` → encode results |
| `handle_cget` | 3-arm match | `backend.retrieve(&id).await?` → send C-STORE sub-ops |
| `handle_cmove` | 3-arm match | `backend.retrieve(&id).await?` → establish SCU, C-STORE sub-ops |
| `handle_cstore` | 3-arm match | `backend.store(instance).await?` |

---

## Step 7 — Enable DIMSE SCP → DIMSE SCU combination

**File:** `src/main.rs`, `build_scp_backend()`

Remove the error guard that rejects `BackendMode::Dimse` for the DIMSE SCP frontend:

```rust
// Before:
BackendMode::Dimse => {
    return Err(anyhow!("DIMSE SCU backend is not supported with the DIMSE SCP frontend"));
}

// After:
BackendMode::Dimse => {
    Backend::Dimse {
        config: Arc::new(dimse_cfg),
        semaphore: Arc::new(Semaphore::new(max_conn)),
    }
}
```

This works because `BackendTrait::retrieve()` already handles the `retrieve_method` config (C-GET vs C-MOVE), so the gateway transparently bridges between the two retrieval methods in either direction.

---

## Step 8 — Update config validation and documentation

**File:** `src/config.rs` (or equivalent validation)

Update startup validation messages and `--help` text to reflect that DIMSE→DIMSE is now valid.

Document the DIMSE-to-DIMSE use cases:
- C-GET ↔ C-MOVE bridging (controlled by `backend.dimse.retrieve_method`)
- TLS termination for legacy DIMSE clients

---

## Critical files

| File | Change |
|---|---|
| `src/backend_types.rs` | New: `FindQuery`, `FindResult`, `InstanceData`, `InstanceId`, `QueryLevel` |
| `src/backend.rs` | Extend `BackendTrait`, `impl BackendTrait for Backend` (find/retrieve/store) |
| `src/dicomweb/server/qido/handlers.rs` | Replace match with `backend.find()` |
| `src/dicomweb/server/wado/handlers.rs` | Replace match with `backend.retrieve()` |
| `src/dicomweb/server/stow/handlers.rs` | Replace match with `backend.store()` |
| `src/dimse/scp/handler.rs` | Replace match in cfind/cget/cmove/cstore with trait calls |
| `src/main.rs` | Remove DIMSE→DIMSE rejection in `build_scp_backend()` |

## Key design risks

| Risk | Mitigation |
|---|---|
| Streaming vs buffered retrieve | DicomWeb backend collects channel into Vec; revisit if large-study memory is a concern |
| Semaphore scoping in trait impl | Each Dimse impl acquires and releases within the method — same pattern as current handlers |
| DIMSE→DIMSE C-ECHO loop | DIMSE SCP C-ECHO forwards to DIMSE SCU echo — association overhead per C-ECHO; acceptable since C-ECHO is low-frequency |
| Transfer syntax negotiation in DIMSE→DIMSE store | SCU association must negotiate based on incoming instance's TS; same logic as current DICOMWeb→DIMSE STOW path |

## Verification

1. `cargo build` — no errors
2. All existing frontend/backend combinations continue to work (regression)
3. New DIMSE→DIMSE combination:
   - Start gateway with DIMSE SCP frontend + DIMSE SCU backend pointing at a PACS
   - Send C-FIND → results returned from downstream PACS
   - Send C-GET to gateway → gateway fetches via C-MOVE if `retrieve_method = cmove` (bridging)
   - Send C-MOVE to gateway → gateway fetches via C-GET if `retrieve_method = cget` (bridging)
   - Send C-STORE to gateway → forwarded to downstream PACS via SCU
4. TLS: configure DIMSE SCU backend with TLS; plain DIMSE client can still reach gateway
