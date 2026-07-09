# 9 — Architecture Decisions

## ADR-01: BackendTrait as the single abstraction boundary

**Context:** The gateway must support multiple backend types (DICOMWeb, DIMSE SCU, local archive) without coupling the frontends to any specific backend.

**Decision:** Define a `BackendTrait` with four operations (`echo`, `find`, `retrieve`, `store`). Backends are wrapped in a `Backend` enum that implements the trait. Frontends depend only on the trait.

**Consequences:** Adding a backend requires only a new enum variant and a trait impl. Frontend code is never touched.

---

## ADR-02: `dicom-ul` inside `spawn_blocking`, not a native async DIMSE library

**Context:** `dicom-ul` is synchronous. Calling `block_on` inside Tokio's `spawn_blocking` would panic ("cannot start a runtime from within a runtime").

**Decision:** Run all DIMSE I/O inside `spawn_blocking` (stand-alone tasks) or `block_in_place` (within an existing blocking context). Do not use an async DIMSE library.

**Consequences:** No panic risk. Code is slightly more verbose at async/sync boundaries. DIMSE throughput is bounded by the blocking thread pool (Tokio default: 512 threads).

---

## ADR-03: `reqwest` blocking client instead of `dicom-web` crate

**Context:** The `dicom-web` crate uses `reqwest` 0.13 (fully async). Calling it from `spawn_blocking` would require a nested runtime, which panics.

**Decision:** Use `reqwest::blocking` with `dicom-json` for response parsing. This runs the HTTP I/O on a dedicated std thread with its own runtime, safe from Tokio nesting.

**Consequences:** No async DICOMWeb client in the outbound path. Acceptable because each DIMSE operation already occupies a blocking thread.

---

## ADR-04: SQLite (bundled) for the local archive

**Context:** The local archive needs queryable metadata storage without requiring an external database process.

**Decision:** Use `rusqlite` with the `bundled` feature, which compiles SQLite into the binary.

**Consequences:** Single binary, no external dependencies. Archive size is limited by filesystem; suitable for testing and small deployments, not for production-scale archives.

---

## ADR-06: Unified push pipeline for SEND-RS and C-MOVE

**Context:** SEND-RS (Supplement 248) and C-MOVE are semantically equivalent push operations: find matching instances, retrieve them, deliver to a destination. Before unification, separate `execute_send` and `run_cmove_inner` functions duplicated the find → retrieve → deliver logic, and improvements (transcoding, TUI reporting) had to be made in two places.

**Decision:** Introduce `src/push.rs` with `execute_push` as the shared pipeline. A `PushDelivery` enum abstracts over the two delivery strategies. For SEND-RS, `execute_send` is now a thin wrapper that calls `backend.find()` then delegates to `execute_push`. For C-MOVE, `handle_cmove` passes the C-MOVE identifier dataset as a synthetic single-element scope list and uses `PushDelivery::DimseCStore`.

The two delivery strategies differ structurally:
- **STOW-RS**: streams each instance immediately as it arrives from `backend.retrieve()`.
- **DIMSE C-STORE**: drains all instances first (to know the exact SOP-class list for presentation-context negotiation), then opens one C-STORE association and delivers all instances in sequence. No connection is opened when the retrieve returns nothing.

Terminal status semantics are handled by callers: `execute_push` uses SEND-RS rules (empty retrieve → Failure); `handle_cmove` applies C-MOVE rules on top of the returned counters (empty sub-operations → Success, per PS3.4 Table C.4-2).

**Consequences:** Bug fixes and capability improvements apply to both protocols automatically. The drain-first DIMSE approach uses more memory for large studies but eliminates unnecessary outbound connections and ensures association negotiation uses the exact SOP-class set.

---

## ADR-05: Shared TLS certificate for both frontends

**Context:** Running DIMSE SCP and DICOMWeb HTTP simultaneously (archive mode) with separate certificates complicates administration.

**Decision:** Both frontends share one `[frontend] tls_cert` / `tls_key`. Fine-grained control via `tls_dimse_enabled` / `tls_dicomweb_enabled` flags.

**Consequences:** Simpler certificate management. The certificate must be valid for both use cases (DICOM-TLS and HTTPS).
