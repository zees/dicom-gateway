# 11 — Risks and Technical Debt

The security risks here summarise the STRIDE analysis in [`doc/stride/`](../../doc/stride/index.md). Its prioritised work list is in [Recommendations](../../doc/stride/09_recommendations.md). The threat model for the reference deployment (a public multi-vendor test archive reached without VPN) is **third-party attackers**; the connecting vendors are trusted users.

## Risks

| Risk | Likelihood | Impact | Mitigation / status |
|---|---|---|---|
| **SSRF via FHIR Subscription endpoint.** A client-supplied rest-hook URL is POSTed to without checking where it resolves | Medium | High | STRIDE P1 item 1; **open** |
| **SSRF via SEND-RS destination.** A client-supplied STOW-RS URL receives archive data | Medium | High | STRIDE P1 item 18. Switch done (`disabled_services = ["send_rs"]`, still on by default); SSRF check **open** |
| **Admin UI open to DNS rebinding.** A loopback admin UI without accounts or TLS has no `Host` check, so a web page on the host can read the CSRF token and rewrite the configuration | Low (needs a local browser) | High | STRIDE P1 item 17: reuse the archive browser's `Host` allow-list; **open** |
| **Unauthenticated backend token API.** With `[admin] allow_token_api`, any process that can reach the admin listener can replace the backend's fallback token (plan 40) | Low (off by default, loopback default) | Medium | Listener binding, TLS and `require_client_cert`; non-simple CORS requests keep browsers out. STRIDE P3 item 23 (own credential); **open** |
| **Archive without `[auth]` is unauthenticated.** An absent section silently means "no auth" | Medium | High | STRIDE P1 item 2 (require explicit opt-out); **open** |
| **`RET<port>` auto-routing.** Plaintext C-STORE to the caller's IP, bypassing `move_destinations` | Low | Medium | Only reachable by a caller that already holds an association; STRIDE P1 item 4 proposes an opt-in switch; **open**. Refused under `[atna] enforce` (ADR-26) |
| **Archive browser exposed beyond loopback.** No login, no TLS, can send data anywhere | Low (needs a config change) | High | Loopback default plus DNS-rebinding guard; accepted as a test feature (ADR-14). STRIDE P2 item 19 proposes refusing a non-loopback address without a waiver |
| **Edge hardening incomplete.** No request-size limit on HTTP frontends, no rate limiting, IP-keyed limits only | Medium | Medium | Plan 18 written, not built; concurrency caps exist (ADR-12) |
| ~~**No audit trail.** No ATNA-style record of who stored, moved or deleted what~~ | — | — | **Resolved** for deployments with `[atna.audit]` or `[atna.repository]` (ADR-26, ADR-27). Off by default; not yet validated against a reference ARR |
| **Audit messages lost under load or a long ARR outage.** A full queue or spool drops events; there is no fail-closed mode | Low | Medium | Losses are recorded as Audit Recording Stopped; size `spool_max_bytes` for the longest expected outage (plan 43 open decision 3) |
| **Gateway CA key on disk.** `pki/<instance>/ca.key` lets whoever reads it mint client certificates the frontend trusts | Low (needs file access as the service account or an admin session) | High | Written 0600 on unix; admin mTLS never trusts the gateway CA (ADR-21). Protect and back up the folder; Windows ACLs are inherited |
| **Client bundle intercepted.** The bundle holds a private key and a bearer token | Low | High | Issued only over an HTTPS or loopback admin listener; embedded in one `no-store` page, never written or logged (ADR-21) |
| **Windows code paths lightly tested.** SCM, named-pipe ACLs, tray elevation and the config restart are built but seldom exercised | Medium | High | Verify on Windows before relying on it; config restart is plan 27 |
| **Windows service runs as LocalSystem** | Medium | High | STRIDE P1 item 3 (document / use a low-privilege account); **open** |
| **`dicom-rs` API changes** between minor versions (0.9 → 0.10 already required changes) | Medium | Medium | Pin `0.10`; workarounds are documented at their call sites |
| **Blocking thread pool exhaustion** under heavy DIMSE load | Low | High | `max_associations` and per-peer caps bound concurrency; the 512-thread tokio default is the real ceiling (see debt) |
| **Parallel C-GET overwhelms a PACS.** Several associations per retrieve, on by default | Medium | Medium | Rejections are retried; thresholds are configurable; **not yet verified against a real PACS** |
| **A pipeline script slows or fails stores.** `on_receive` runs inline on every C-STORE to its AE title; an error fails the C-STORE, and a slow `on_stored` delays the next request on that association | Medium | Medium | Only associations to a pipeline's AE title are affected; operation limit per hook call; script time shown per C-STORE in the Performance tab; test scripts with `pipeline-test` before switching senders over |
| **A script changes or generates wrong data.** Scripts run with the gateway's access to the backend and can rewrite any attribute except the SOP UIDs | Low | High | Scripts are configuration, written by the operator and kept outside the repository; `pipeline-test` shows forwarded and generated instances before go-live |
| **Pipeline state lost on restart.** `collect` buckets and `mark` sets live in memory; a restart (including a config save) drops instances waiting to settle | Medium | Medium | Re-sending the trigger regenerates the same instances (`derived_uid`); persistent per-pipeline state is plan 34 |
| **SQLite archive used at production scale** | High (if misused) | Medium | Documented as test / small-deployment only |
| **Snapshot / observe protocol drift** between binaries of different versions (tray vs. gateway) | Low | Low | Ship the three binaries together from one build |

## Technical Debt

| Item | Description | Priority | Status |
|---|---|---|---|
| Windows config restart | A save through the admin UI or editor does not bring a Windows SCM service back (spawn-and-exit leaves the SCM with a stopped service) | High | Open, plan 27 |
| FHIR subscription retry / quarantine | A failed rest-hook delivery is not retried; the subscription is marked `error` and is still attempted on every later event. There is no retry policy, no quarantine and no delivery timeout (STRIDE P2 item 10) | Medium | Open |
| Secrets in `config.toml` | JWT `secret_key`, OAuth `client_secret` and `auth_token` live in plaintext; no `*_file` indirection (STRIDE P2 item 6) | Medium | Open |
| Token hash comparison | `src/auth.rs` compares token hashes with `==`, not in constant time (STRIDE P2 item 5; the admin UI already uses `constant_time_eq`) | Low | Open |
| Transcoding coverage | Transcoding to an accepted syntax is limited to what `dicom-rs` can encode; JPEG Lossless cannot be produced | Medium | Plan 24 written, not built |
| C-CANCEL | C-CANCEL-RQ is only recognised between operations (and ignored there, per PS3.7); a C-FIND / C-GET / C-MOVE in progress is not interrupted and runs to completion | Low | Open |
| Backend pool fairness is per operation, not per client | `FairPool` does not know which client an operation belongs to. Per-client fairness relies on frontend per-peer caps; fixing it means passing the caller's identity through every `BackendTrait` call | Low | Open |
| Blocking-thread ceiling not derived from config | `Runtime::new()` keeps `max_blocking_threads` at 512 regardless of `max_associations`; the two should be sized together | Low | Open |
| Pipelines on DIMSE only | STOW-RS does not run pipelines; it would need the same hooks in `store_stream` | Low | Open |
| Pipeline API is alpha | Hook signatures and `ctx` functions may change; site scripts may need edits on upgrade | Low | Accepted |
| Admin UI step 6 | The last step of plan 19 is not built | Low | Open |
| Fuzzing | No fuzz targets for the DIMSE PDU / DICOM JSON / multipart parsers (STRIDE P3 item 11) | Low | Open |
| ~~Pipeline emit queue unbounded~~ | ~~A backend slower than the generated output grew memory without limit~~ | — | **Resolved**: 64 MiB budget per pipeline; the emitting hook waits |
| ~~Blocking HTTP client in DIMSE SCU path~~ | ~~`reqwest::blocking` with its own runtime~~ | — | **Resolved**: own async clients (ADR-03) |
| ~~`dicom-web` crate unused~~ | ~~Could not be used from a blocking context~~ | — | **Resolved**: no longer needed (ADR-03) |
| ~~Config reloading~~ | ~~Config changes required a manual service restart~~ | — | **Resolved** on Linux: the file watcher restarts the process (ADR-10); Windows see above |
| ~~Log files unbounded~~ | ~~A new file per start, never pruned~~ | — | **Resolved**: size rotation plus `retain_days` / `max_files` |
| ~~No frontend mTLS~~ | ~~Only Bearer tokens identified HTTP clients~~ | — | **Resolved**: ADR-07 |
| ~~No certificate revocation, tokens not bound to a caller~~ | ~~A removed client's certificate stayed valid; any token worked from any AE title~~ | — | **Resolved**: CRL and `bind_identity` (ADR-21) |
| ~~No conformance statement~~ | ~~Supported SOP classes and transfer syntaxes undocumented~~ | — | **Resolved**: [`doc/dcs/`](../../doc/dcs/02_toc.md) |
| ~~Archive not streaming~~ | ~~Retrieve buffered all instances~~ | — | **Resolved**: channel-based retrieve with a readahead budget |
| ~~C-STORE delivery drains before connecting~~ | ~~Push buffered a whole study to learn its SOP classes~~ | — | **Resolved**: `list_sop_classes` + streaming delivery (ADR-06) |
