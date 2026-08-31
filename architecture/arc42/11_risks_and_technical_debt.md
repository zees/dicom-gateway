# 11 — Risks and Technical Debt

## Risks

| Risk | Likelihood | Impact | Mitigation |
|---|---|---|---|
| `dicom-ul` API breakage on minor version bump | Medium | High | Pin to `0.9.*`; monitor changelog before upgrading |
| DICOM conformance gaps | Low | Medium | DICOM Conformance Statement maintained in `doc/dcs/`; test against real equipment |
| Blocking thread pool exhaustion under high C-GET load | Low | High | Each C-GET occupies a blocking thread; `max_associations` (and `max_associations_per_peer`) limit concurrency. The tokio default of 512 blocking threads is the real ceiling and is not configured explicitly — a `max_associations` well above it is not backed by threads. |
| SQLite archive not suitable for production scale | High (if misused) | Medium | Document archive as testing/small-deployment only |
| `RET<port>` auto-routing bypasses destination allowlist | Low | Low | Only usable by a caller that already has a DIMSE association; no TLS |

## Technical Debt

| Item | Description | Priority | Status |
|---|---|---|---|
| Blocking HTTP client in DIMSE SCU path | `reqwest::blocking` runs its own runtime; migrating to a truly async DIMSE library would unify the async model | Low | Open |
| ~~No conformance statement~~ | ~~SOP classes and transfer syntaxes supported are undocumented formally~~ | ~~Medium~~ | **Resolved** — DICOM Conformance Statement published in `doc/dcs/` |
| ~~Archive not streaming~~ | ~~Large retrieve operations buffer all instances in memory before sending~~ | ~~Medium~~ | **Resolved** — archive retrieval now streams instances via channel |
| Backend pool sharing is per-operation, not per-client | `FairPool` divides a backend pool between in-flight operations; it does not know which client each belongs to. Per-client backend fairness relies on the frontend per-peer caps bounding how many operations a client can start. Identifying the client at the pool would mean threading a caller identity through every `BackendTrait` call. | Low | Open |
| Blocking-thread ceiling not derived from config | The runtime is built with `Runtime::new()`, so `max_blocking_threads` stays at the tokio default of 512 regardless of `max_associations`; the two limits should be sized together | Low | Open |
| `dicom-web` crate unused | The official `dicom-web` crate cannot be used (nested runtime); worth revisiting when/if it gains a blocking or `spawn_blocking`-friendly API | Low | Open |
| Config reloading | Config changes require a service restart | Low | Open |
