# 9 — Architecture Decisions

## ADR-01: BackendTrait as the single abstraction boundary

**Context:** The broker must support multiple backend types (DICOMWeb, DIMSE SCU, local archive) without coupling the frontends to any specific backend.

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

## ADR-05: Shared TLS certificate for both frontends

**Context:** Running DIMSE SCP and DICOMWeb HTTP simultaneously (archive mode) with separate certificates complicates administration.

**Decision:** Both frontends share one `[frontend] tls_cert` / `tls_key`. Fine-grained control via `tls_dimse_enabled` / `tls_dicomweb_enabled` flags.

**Consequences:** Simpler certificate management. The certificate must be valid for both use cases (DICOM-TLS and HTTPS).
