# 11 — Risks and Technical Debt

## Risks

| Risk | Likelihood | Impact | Mitigation |
|---|---|---|---|
| `dicom-ul` API breakage on minor version bump | Medium | High | Pin to `0.9.*`; monitor changelog before upgrading |
| DICOM conformance gaps | Medium | Medium | Test against real equipment; maintain a conformance statement |
| Blocking thread pool exhaustion under high C-GET load | Low | High | Each C-GET occupies a blocking thread; `max_associations` limits concurrency |
| SQLite archive not suitable for production scale | High (if misused) | Medium | Document archive as testing/small-deployment only |
| `RET<port>` auto-routing bypasses destination allowlist | Low | Low | Only usable by a caller that already has a DIMSE association; no TLS |

## Technical Debt

| Item | Description | Priority |
|---|---|---|
| Blocking HTTP client in DIMSE SCU path | `reqwest::blocking` runs its own runtime; migrating to a truly async DIMSE library would unify the async model | Low |
| No conformance statement | SOP classes and transfer syntaxes supported are undocumented formally | Medium |
| Archive not streaming | Large retrieve operations buffer all instances in memory before sending | Medium |
| `dicom-web` crate unused | The official `dicom-web` crate cannot be used (nested runtime); worth revisiting when/if it gains a blocking or `spawn_blocking`-friendly API | Low |
| Config reloading | Config changes require a service restart | Low |
