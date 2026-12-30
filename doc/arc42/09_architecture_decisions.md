# 9 — Architecture Decisions

The detailed reasoning for most decisions lives in the plan documents (`src/doc/plan-NN-*.md`); each ADR names its plan where there is one.

| ADR | Decision | Status |
|---|---|---|
| [01](#adr-01-backendtrait-as-the-single-abstraction-boundary) | `BackendTrait` as the single abstraction boundary | Accepted |
| [02](#adr-02-dicom-ul-on-blocking-threads-not-a-native-async-dimse-library) | `dicom-ul` on blocking threads | Accepted |
| [03](#adr-03-own-async-dicomweb-clients-supersedes-the-blocking-client) | Own async DICOMweb clients | Accepted (supersedes the blocking client) |
| [04](#adr-04-sqlite-bundled-for-the-local-archive) | SQLite (bundled) for the archive | Accepted |
| [05](#adr-05-shared-tls-certificate-for-both-frontends) | Shared TLS certificate for both frontends | Accepted |
| [06](#adr-06-unified-push-pipeline-for-send-rs-and-c-move) | Unified push pipeline | Accepted, amended (streaming C-STORE) |
| [07](#adr-07-frontend-mtls-enforced-at-the-handshake-fail-closed) | Frontend mTLS at the handshake, fail closed | Accepted |
| [08](#adr-08-authenticate-for-the-archive-relay-for-gateway-backends) | Authenticate for the archive, relay for gateway backends | Accepted |
| [09](#adr-09-one-snapshot-many-views) | One snapshot, many views | Accepted |
| [10](#adr-10-configuration-changes-apply-by-restart) | Configuration changes apply by restart | Accepted |
| [11](#adr-11-admin-ui-in-process-on-its-own-listener) | Admin UI in-process on its own listener | Accepted |
| [12](#adr-12-shed-load-at-the-edge-share-backend-pools-per-operation) | Shed load at the edge, share pools per operation | Accepted |
| [13](#adr-13-non-standard-extensions-are-opt-in-and-archive-only) | Non-standard extensions opt-in, archive-only | Accepted |
| [14](#adr-14-archive-browser-on-its-own-listener-without-authentication) | Archive browser without authentication | Accepted (test feature) |
| [15](#adr-15-learn-sop-classes-instead-of-proposing-everything) | Learn SOP classes instead of proposing everything | Accepted |
| [16](#adr-16-refuse-dicomweb-frontend-with-dicomweb-backend) | Refuse DICOMweb → DICOMweb | Superseded by ADR-20 |
| [17](#adr-17-parallel-retrieve-on-by-default) | Parallel retrieve on by default | Accepted, unverified against a real PACS |
| [18](#adr-18-tray-owns-the-fleet-view-privileged-work-stays-in-the-cli) | Tray owns the fleet view; privileged work stays in the CLI | Accepted |
| [19](#adr-19-no-desktop-config-editor) | No desktop config editor | Accepted |
| [20](#adr-20-dicomweb--dicomweb-for-encoding-translation) | DICOMweb → DICOMweb for encoding translation | Accepted |
| [21](#adr-21-a-gateway-ca-per-instance-kept-apart-from-the-admin-ui) | A gateway CA per instance, kept apart from the admin UI | Accepted |
| [22](#adr-22-patient-corrections-rewrite-the-files-the-archive-keeps-the-first-copy) | Patient corrections rewrite the files; the archive keeps the first copy | Accepted |
| [23](#adr-23-pipelines-are-scripts-run-by-a-hook-beside-the-backend-and-chosen-by-called-ae-title) | Pipelines are scripts, run by a hook beside the backend | Accepted |
| [24](#adr-24-instance-attributes-read-from-the-files-on-demand-unanswerable-queries-refused) | Instance attributes read from the files on demand; unanswerable queries refused | Accepted |
| [25](#adr-25-runtime-fallback-token-memory-only) | Runtime fallback token, memory-only | Accepted |
| [26](#adr-26-audit-trail-as-a-dedicated-path-with-a-disk-spool-not-a-log-layer) | Audit trail as a dedicated path with a disk spool, not a log layer | Accepted |
| [27](#adr-27-audit-repository-a-separate-database-the-raw-message-as-the-record-a-hash-chain) | Audit repository: a separate database, the raw message as the record, a hash chain | Accepted (part A) |

---

## ADR-01: BackendTrait as the single abstraction boundary

**Context:** The gateway supports several backend types (DICOMweb, DIMSE SCU, local archive) without coupling the frontends to any of them.

**Decision:** Define a `BackendTrait` that all frontends call. It started with `echo`, `find`, `retrieve` and `store`. Since then it has gained `store_batch`, `store_stream`, `list_sop_classes` and `delete`, and every data operation takes the client token. `retrieve` returns a channel. Backends are variants of one `Backend` enum that implements the trait (static dispatch, no `dyn`).

**Consequences:** Adding a backend means a new variant and its methods; the frontends stay untouched. The trait grows when a frontend needs something a backend can answer cheaply, as with `list_sop_classes` for negotiation. Methods a backend cannot support return `None` (`delete`, `list_sop_classes`) rather than failing.

---

## ADR-02: `dicom-ul` on blocking threads, not a native async DIMSE library

**Context:** `dicom-ul` is synchronous. Calling `block_on` from within Tokio panics, and there is no mature async DIMSE library.

**Decision:** Keep `dicom-ul` and run its calls with `spawn_blocking` (outbound operations) or `block_in_place` (inside SCP association tasks). The C-MOVE move listener runs on plain std threads.

**Consequences:** No panic risk and no fork of the protocol layer, at the cost of some verbosity at the async/sync boundaries. DIMSE concurrency is bounded by the blocking pool (tokio default 512 threads, not derived from config; see [§11](11_risks_and_technical_debt.md)).

---

## ADR-03: Own async DICOMweb clients (supersedes the blocking client)

**Context:** The original outbound path used `reqwest::blocking`, because the `dicom-web` crate is fully async and could not be called from `spawn_blocking`. Plans 08, 09 and 23 needed streaming multipart parsing, parallel instance GETs, retries on 503/429 and per-phase timing, none of which the blocking client or `dicom-web` provided.

**Decision:** Write our own async QIDO / WADO / STOW clients on `reqwest` (`src/dicomweb/client/`): a SIMD multipart boundary scanner, instances forwarded verbatim as `Bytes`, one shared connection pool per backend, and `FairPool` for parallel retrieves. The `dicom-web` crate and `reqwest::blocking` are gone.

**Consequences:** The outbound HTTP path is fully async and observable in the Performance tab. We maintain a small DICOMweb client ourselves.

---

## ADR-04: SQLite (bundled) for the local archive

**Context:** The local archive needs queryable metadata storage without an external database process.

**Decision:** Use `rusqlite` with `bundled` (WAL mode, a small blocking pool) for the index, and one Part-10 file per instance on disk. The files are the source of truth: a background reconcile at startup rebuilds a lost, empty or stale index from them. The schema is extended non-destructively; there are no migrations.

**Consequences:** One self-contained process. Archive size is bounded by the filesystem and write throughput by SQLite's single writer. That is enough for the test-archive and small-deployment use cases, but it is not a production-scale PACS.

---

## ADR-05: Shared TLS certificate for both frontends

**Context:** Running the DIMSE SCP and DICOMweb (+ FHIR) together (`mode = "both"`) with separate certificates complicates administration.

**Decision:** Both frontends share one `[frontend] tls_cert` / `tls_key`, with per-listener `tls_dimse_enabled` / `tls_dicomweb_enabled`. The admin UI deliberately does **not** share it: it has its own `[admin]` certificate, because it is a different trust surface.

**Consequences:** Simpler certificate management; the certificate must suit both DICOM-TLS and HTTPS.

---

## ADR-06: Unified push pipeline for SEND-RS and C-MOVE

**Context:** SEND-RS (Supplement 248) and C-MOVE are both push operations: find, retrieve, deliver to a destination. Separate implementations duplicated that logic.

**Decision:** `src/push.rs::execute_push` is the shared pipeline, with a `PushDelivery` enum (`StowRs`, `DimseCStore`). SEND-RS calls `find` and passes the matches. C-MOVE passes its identifier as a one-element scope. The archive browser's send uses it as well.

*Amendment (plans 22 / 25):* the original DIMSE delivery drained every instance before connecting, in order to know the SOP-class set. It now **streams**: SOP classes come from `backend.list_sop_classes` (falling back to the standard storage list), the association opens when the first instance arrives, and up to `cmove_associations` parallel associations deliver while instances queue up.

**Consequences:** Fixes and capabilities (transcoding, parallel delivery, performance metering) apply to all push paths. Callers keep their own terminal-status rules: an empty retrieve is a failure for SEND-RS and a success for C-MOVE (PS3.4 C.4-2). Memory is bounded by the readahead budget instead of the study size.

---

## ADR-07: Frontend mTLS enforced at the handshake, fail closed

**Context:** Deployments with a device PKI want the strongest available identity binding on the frontends (STRIDE recommendation 16). Plan 13.

**Decision:** One shared `tls_client_ca` plus per-listener `tls_client_auth_dimse` / `tls_client_auth_dicomweb` (`off` / `optional` / `required`), built into the `rustls` `ServerConfig` by `src/frontend_tls.rs`. The flat keys match the existing `tls_*` convention. Any mode other than `off` without a CA, a certificate or enabled TLS is refused at startup.

**Consequences:** DIMSE and HTTP get identical semantics, and a misconfiguration can never silently degrade to "no client auth". Revocation checking was not implemented; ADR-21 adds CRLs and a CA of the gateway's own.

---

## ADR-08: Authenticate for the archive, relay for gateway backends

**Context:** In archive mode the gateway *is* the data owner. In gateway mode the backend (PACS, VNA) is. A second authority in front of the backend would be weaker than the backend's own and would disagree with it. Plans 03, 16 and 17.

**Decision:**
- **Archive:** `[auth]` JWT access control on every frontend; only token hashes are stored.
- **Gateway backends:** relay whatever the client presented, byte-for-byte (Bearer, PS3.7 User Identity), and validate nothing.
- `auth_token` on the backend connection is a fallback only when the client presented nothing.
- On DIMSE, the peer JWT is captured through an access-control hook, because `dicom-ul` does not expose the RQ's user identity.

**Consequences:**
- In gateway mode, access is decided by the backend. To keep anonymous clients from reaching it at all, restrict them with mTLS or network controls.
- Anything cached across requests must be keyed per token (the retrieve cache is).
- An absent `[auth]` on the archive means no authentication (STRIDE P1 item 2, open).
- Amended by ADR-21: an archive token is bound to the AE title it was issued for (`bind_identity`), and a token issued with a certificate expires with it.

---

## ADR-09: One snapshot, many views

**Context:** The live state is shown by the in-process TUI, the attached TUI in another process, the tray app and the admin UI. Separate views would drift. Plans 11, 12 and 19.

**Decision:** `GatewayState` is the single in-process source. One adapter (`tui::wire`) produces a `Snapshot` (plain data types in the library, in `src/snapshot.rs`). The observe endpoint sends snapshots over owner-only local IPC. `attach` rebuilds a `GatewayState` from them and reuses the TUI renderer unchanged. The admin UI reads the same snapshot in-process.

**Consequences:** There is only one TUI definition, and every view shows the same numbers. The tray reads counters without linking the gateway. The snapshot format is a compatibility surface between binaries of different versions.

---

## ADR-10: Configuration changes apply by restart

**Context:** Hot-reloading every component (listeners, TLS, pools, backends) would be complex and error-prone. Two editors write the file.

**Decision:** The gateway polls its config file's mtime every 2 s. On a change it shuts down gracefully and restarts: `exec()` on Unix, spawn-and-exit in the foreground on Windows, and exit code 3 under the SCM, whose recovery actions start the service again (plan 27). The editors validate before writing, keep a `.bak`, and write atomically by rename. The admin UI waits for a new process to answer before it reloads.

Renewed certificates take the same path (plan 49). A second watcher hashes the TLS files read once at startup every 10 s (`src/cert_watch.rs`). Unlike the config file, nobody waits for the result of a renewal, a certificate and its key are replaced one after the other, and some components fall back quietly on unusable material (the admin UI does not start, FHIR push loses its pinned CA). So the watcher restarts only when two reads agree and every TLS configuration that worked at startup builds from the new files with the startup builders; otherwise it warns once per set of contents and keeps running. CRLs are not watched, since CAs reissue them on a schedule; the DIMSE client and C-MOVE destination certificates are read per association and need no restart.

**Consequences:** One code path for "apply config", with no partial states. Sessions end on a save and on a certificate renewal; what is in progress gets time to finish ([ADR-29](#adr-29-one-bounded-wait-at-a-stop-with-the-web-side-up)). A renewing service needs no rights over the gateway's service, only over the files. An operator's own CRL still needs a manual restart.

---

## ADR-11: Admin UI in-process, on its own listener

**Context:** Operators need a view where there is no terminal, and one page per instance when several run side by side. Plan 19.

**Decision:**
- The admin UI is served by each instance on its own `[admin] bind_addr` (default `127.0.0.1:8443`), separate from the DICOMweb listener, which is the internet-facing surface.
- It has no external assets. Snapshots are delivered over SSE.
- Leaving loopback requires TLS and at least one account unless explicitly waived.
- A refused admin config refuses only this listener.
- `[admin]` and `[observe]` are not editable from the browser.

**Consequences:** A stopped instance serves no page, so first-time setup and diagnosis of a failed start stay with the tray (Edit, Certificate) and the logs (see [ADR-19](#adr-19-no-desktop-config-editor)). Every instance has the same default port, so the tray has to detect clashes.

---

## ADR-12: Shed load at the edge, share backend pools per operation

**Context:** One client with many parallel requests or associations could starve every other client, and queueing hides overload. Plans 18 (part) and 25, STRIDE D3 / D12.

**Decision:**
- `PeerLimiter` applies global and per-source-IP caps at the frontends. Excess load is refused (A-ASSOCIATE-RJ, `503 Retry-After`) rather than queued.
- `FairPool` divides each backend pool between the operations in flight, with a bounded `acquire_timeout_secs`.
- Backend-side "busy" is passed on as 503, not as 502.

**Consequences:** Clients get fair shares and fast feedback. The limits are IP-keyed, so AEs behind one proxy share a budget. The pool does not know the client (see [§11](11_risks_and_technical_debt.md)). The limits bound concurrency, not rate.

---

## ADR-13: Non-standard extensions are opt-in and archive-only

**Context:** Test tooling (dicom-browser) needs to remove data and to notice new data cheaply. PS3.18 has neither DELETE nor a change feed. Plan 16.

**Decision:**
- DELETE on study, series and instance, behind `[archive] allow_delete`.
- `GET {mount}/changes`, behind `[archive] changes`, backed by an `AUTOINCREMENT` `changes` table. `seq` never goes backwards, and loss is reported as `truncated`.
- Both are archive-only; other backends answer 404.
- Both are labelled non-standard in code, config and the conformance statement.

**Consequences:** A standards-conformant surface by default. Clients that use the extensions are tied to this gateway.

---

## ADR-14: Archive browser on its own listener without authentication

**Context:** Testers want to search the archive and send studies onward from a browser. Plan 26.

**Decision:**
- A separate listener, `[archive] browser_bind_addr` (default `127.0.0.1:8090`), serves a QIDO search page (a subset of the frontend's QIDO code), a DICOM dump and send (C-STORE / STOW-RS via `execute_push`).
- It has **no login and no TLS** by choice, as a test feature.
- On loopback it answers only requests addressed to a loopback name, which guards against DNS rebinding.
- Its traffic is not recorded in the Performance tab.

**Consequences:** Convenient on the host. Exposing it beyond loopback gives anyone PHI access and a send-to-anywhere primitive. This is recorded as a risk.

---

## ADR-15: Learn SOP classes instead of proposing everything

**Context:** An association carries at most 128 presentation contexts, but there are more storage SOP classes than that, plus private ones. A C-GET must propose every class it might receive. Plans 15 and 21.

**Decision:**
- Outbound, propose the requester's own classes when there is a DIMSE requester. Otherwise propose a base list (built-in + `extra_sop_classes` + learned), capped at 128 by construction.
- When the PACS fails sub-operations for classes that were not proposed, inventory the scope, re-fetch those instances on a suitable association, and **learn** the classes per PACS (LRU, persisted).
- Inbound, `extra_sop_classes` and `accept_unknown_sop_classes` admit private classes.

**Consequences:** Retrieves converge on the right set without configuration. The first retrieve of a new class pays for the recovery. Everything is visible in the SOP Classes tab.

---

## ADR-16: Refuse DICOMweb frontend with DICOMweb backend

**Status:** Superseded by [ADR-20](#adr-20-dicomweb--dicomweb-for-encoding-translation).

**Context:** DICOMweb → DICOMweb involves no protocol translation. It would be a partial reverse proxy with its own semantics (auth, caching, metadata).

**Decision:** `validate` refuses `frontend.mode = "dicom_web"` unless the backend is the archive or DIMSE. `mode = "both"` and `[fhir]` require the archive.

**Consequences:** Less surface to maintain. Plan 28's DICOMweb → DICOMweb metadata path cannot be reached.

---

## ADR-17: Parallel retrieve on by default

**Context:** A study retrieve over one association (DIMSE) or one WADO-RS stream costs a round trip per instance. Plans 08, 23 and 25.

**Decision:** Above `parallel_retrieve_threshold` instances (DIMSE default 50), split the retrieve across `retrieve_associations` C-GET associations (default 4). The DICOMweb backend does the same with instance-level WADO GETs when `parallel_retrieve_threshold` is set. Association rejections at the PACS limit are retried.

**Consequences:** Large studies arrive much faster. The PACS sees several associations per request, which its own limits must allow. The behaviour has not yet been verified against a real vendor PACS.

---

## ADR-18: Tray owns the fleet view; privileged work stays in the CLI

**Context:** Several instances share a folder, and each instance can only see itself. Service installation needs elevation. Plans 11 and 19.

**Decision:**
- The tray enumerates every config in the folder. It shows state, ports, clash warnings and Web UI links, and prunes logs.
- For service changes, the tray decides whether elevation is needed and shells out to `dicom-gateway service <verb>`. All platform logic lives in `src/service_ctl/`.
- Services run in place (user scope by default on Linux).

**Consequences:** There is one scriptable implementation of service control and a single elevation boundary, and the tray stays unprivileged. The Windows tray and SCM code are built but see little testing.

## ADR-19: No desktop config editor

**Context:** The egui `dicom-gateway-config` and the admin UI form edited the same file through the same `config_edit` library, so every setting was built twice. The desktop editor could do three things the browser could not: work on a stopped instance, create self-signed certificates, and trust a backend's CA after a failed test. Plan 29.

**Decision:**
- The desktop editor is removed. The admin UI form is the only form editor.
- The tray's **Edit** opens the `.toml` in the desktop's text editor. That covers `[admin]`, `[observe]` and a config that no longer starts.
- The tray's **Certificate** menu creates self-signed pairs for the frontend and admin listeners, because the admin listener's certificate must exist before the admin UI can.
- CA trust moves into the admin UI's connection test. The server fetches the chain again and writes it only if the leaf fingerprint matches what the operator was shown.

**Consequences:** One form to maintain. A headless server with neither a desktop nor a running instance has only a text editor and `openssl`. The trust endpoint writes a file beside the config before Save, so an abandoned trust leaves a CA file behind that nothing references.

---

## ADR-20: DICOMweb → DICOMweb for encoding translation

**Context:** Plan 28 gave DICOMweb two instance encodings: binary (Part-10 multipart) and JSON (`/metadata`, bulk data, frames, JSON STOW-RS). Not every client and server supports both. OHIF uses only JSON; some archives and older clients use only Part-10. A gateway whose frontend and backend use different encodings translates between them, which is the translation ADR-16 found missing. Plan 30.

**Decision:**
- `frontend.mode = "dicom_web"` with `backend.mode = "dicom_web"` is allowed for every combination of `[frontend.dicomweb] encoding` and `[dicomweb] encoding`. The same-encoding combinations are allowed on purpose: they are a plain proxy that still adds the gateway's mTLS, service switches and observation. The startup log names the combination and whether it translates.
- With `[dicomweb] encoding = "json"`, `/metadata`, bulk data and frames pass through, with `BulkDataURI`s rewritten to `{mount}/bulkdata-relay/…`.
- With `encoding = "binary"`, they are served from the **retrieve cache**, filled by a binary WADO-RS retrieve, with the DIMSE backend's limits and per-token rule. The cache exists only when the frontend offers JSON and `[dicomweb] retrieve_cache` is on. Without it the routes answer 501 and are left out of the capabilities document.
- `validate` refuses a `base_url` that is the gateway's own listener (a local address on the listener's port under its mount) or lies under `[frontend.dicomweb] public_url`.
- `mode = "both"` and `[fhir]` still require the archive.

**Consequences:**
- Plan 28 Phase 3 (`/metadata` pass-through, `/bulkdata-relay`) is reachable.
- The retrieve cache serves two backends. Its `retrieve_cache*` keys are shared by `[dimse_client]` and `[dicomweb]`.
- `/bulkdata-relay` faces the internet wherever the frontend does. `base_url` fixes its host, and the backend authorises each request.
- No transcoding: a Part-10 file made from JSON has the syntax its bulk parts imply (plan 24).

---

## ADR-21: A gateway CA per instance, kept apart from the admin UI

**Context:** Connecting one more client meant editing up to five places that had to agree on one AE title: the token, the move destination, the allowed caller, the client CA the operator had to bring, and the server certificate copied to the client by hand. The gateway could not issue a client certificate, could not revoke one, and accepted any registered token from any calling AE title. The admin UI verified operator certificates against the same `[frontend] tls_client_ca`. Plan 31.

**Decision:**
- **One CA per instance**, ECDSA P-256, ten years, in `pki/<instance>/` beside the configuration (`[pki]` overrides the paths). It is created on first use and never overwritten. Per instance rather than per folder, because several instances share a deployment folder and a client of one must not be trusted by the others.
- **The Clients page** (`src/admin/clients_*.rs` over `config_edit::onboard`) issues a client's certificate (CN = AE title, client-auth only; key generated, or the client's CSR signed with its subject and extensions ignored) and token together. It writes the move destination, allowed caller and CORS origin through the configuration draft, and hands everything out as one ZIP embedded in the response page. The draft is checked and saved before the page is sent; a failed save undoes the PKI files it wrote. The download is refused over plain HTTP off loopback.
- **Frontend trust:** `tls_client_ca` becomes the gateway CA, or a bundle of the operator's CA and the gateway CA. **Revocation** is a CRL signed by the CA (`[frontend] tls_crl`), loaded into the `WebPkiClientVerifier` with end-entity checking and unknown status allowed, so an operator CA without a CRL keeps working. It takes effect with the restart that follows the save.
- **Admin trust is separate:** `[admin] tls_client_ca`, falling back to the frontend CA only when that is neither the gateway CA nor the bundle. When onboarding moves the frontend off the operator's CA, it pins the admin UI to it.
- **Tokens:** an onboarded token carries `exp` = the certificate's `notAfter` and is then also verified against `[auth] secret_key`. Tokens without `exp` are checked by hash as before.
- **Identity binding** (`[auth] bind_identity`, default on): the DIMSE calling AE title must equal the token's subject (A-ASSOCIATE-RJ otherwise), and a presented client certificate's CN must too (association abort, or HTTP 403). The DICOMweb listener gets the CN through an acceptor wrapper that adds it to every request of the connection.
- The gateway CA can also issue the frontend's server certificate — from the Clients page, or from the tray on a stopped instance.

**Consequences:**
- The CA key is a file beside the configuration, readable by the service account. Whoever reads it can mint client certificates. Back up and protect `pki/<instance>/`.
- Binding changes behaviour on upgrade: a client calling with an AE title other than its token's is refused. `bind_identity = false` restores the old behaviour.
- In proxy mode the gateway still does not check tokens (ADR-08). The page warns; a token it issues there means something only if the backend trusts the gateway's key.
- Revocation needs a restart, which every save causes anyway. There is no OCSP and no CRL distribution point.
- `rcgen` now uses `aws-lc-rs` (for RSA key generation), which `rustls` already built; `p12-keystore`, `zip` and `tokio-rustls` are new direct dependencies.

---

## ADR-22: Patient corrections rewrite the files; the archive keeps the first copy

**Context:** Patient data in the archive was whatever the senders sent. A study from an emergency registration, a misspelled name or a study filed under the wrong patient could only be fixed by deleting it and sending it again from outside. The index can be rebuilt from the files at any time (`reconcile.rs`), and every retrieve path reads the file, so a correction stored only in the database would be lost on a rebuild and would not reach any client retrieving the instance. Plan 32.

**Decision:**
- **The files are rewritten.** A correction, merge or move sets patient attributes (name, ID, issuer, birth date, sex) on every instance of the chosen studies. `modify.rs` splices the file: untouched elements and everything after `(0400,0561)` — pixel data included — are copied byte for byte, so nothing is re-encoded. Each rewrite appends an item to the **Original Attributes Sequence** with the previous values, the time (identical for all instances of one operation, and used as its key), Modifying System `DICOM Gateway <name>`, and reason `CORRECT`. SOP Instance, Series and Study UIDs stay the same.
- On a merge or move that changes the Patient ID, the old ID goes into **Other Patient IDs Sequence** `(0010,1002)` (default on).
- **Undo is a change too.** It restores the values from the operation's own trace item and appends another item. It is refused while a later operation on the same instances is still in effect.
- **The journal** (`patient_ops`, `patient_op_instances`) groups the instances of an operation for the history, undo and crash recovery. It is not needed to keep the data right: the files are.
- **The archive keeps the first copy** of an instance. A C-STORE or STOW-RS of a SOP Instance UID already stored is answered as stored and dropped. Files are written to a temporary name and linked into place without replacing, which also closes the race between two copies arriving at once. The backends' store result tells `New` from `AlreadyStored`, so a dropped copy produces no change-feed entry and no FHIR notification.
- **The Patients page is in the admin UI**, behind its login, and changes nothing unless `[archive] allow_patient_edit` is on (default off).

**Consequences:**
- A client retrieving after a correction gets the corrected file, by every protocol, with the trace in it. Copies retrieved before are not updated; the `/changes` feed gets a `PatientUpdated` entry for the old and the new Patient ID, and FHIR subscribers are notified.
- A sender can no longer replace an instance by sending it again; it has to be deleted first.
- A rebuilt database keeps the corrections but not the journal, so history and undo start empty. The file trace would allow rebuilding it; that is not implemented.
- A non-ASCII value in a file without Specific Character Set adds `ISO_IR 192`; undo keeps it. Files in Big Endian or Deflated transfer syntaxes cannot be rewritten and fail alone.

## ADR-23: Pipelines are scripts, run by a hook beside the backend and chosen by called AE title

**Context:** Sites need instances changed on their way to a target (attributes a target requires, local conventions), and sometimes instances created from what arrives. What exactly is site-specific, and some of it reflects internal processes that do not belong in a published code base. It must not happen to normal traffic, and it must work in front of any backend. Plan 33.

**Decision:**
- **Selected by called AE title.** `[[frontend.scp.pipelines]]` adds AE titles to the SCP. An association to one of them runs through that pipeline; every other association is unchanged. The SCP already accepted any called AE title, so negotiation does not change.
- **A hook, not a backend.** The frontends take the `Backend` enum, which C-GET, C-MOVE and SEND-RS share. Instead of a wrapping backend arm, the SCP calls the pipeline before a C-STORE reaches the backend (`on_receive`, which may replace the dataset), after the C-STORE-RSP is out (`on_stored`) and when the association ends. The pipeline holds its own handle on the backend and stores what a script emits there with `store_batch`, so it works with every backend and can send from a timer (`on_settled`) after the association is gone.
- **Rhai scripts.** The behaviour lives in a script per pipeline, next to the configuration and outside the repository; the repository ships the engine and neutral examples. Rhai is pure Rust (no C toolchain on any build target), sandboxed by default, and has built-in limits on operations, call depth and sizes. Lua (mlua) would bring a C build and needs care to sandbox; an external process (e.g. Python) would need an interpreter on every machine and a process protocol; JavaScript or WASM engines are much heavier for an alpha.
- **Sandboxed.** No module loading, no `eval`, no file access except `load()` from one configured folder, 50 million operations per hook call.
- **Generic state primitives instead of use-case code:** per-association lists, `collect` (keyed, decided after a quiet period) and `mark` (remembered values with a lifetime). `derived_uid` gives deterministic UIDs, so a re-sent trigger regenerates the same instances.
- **An offline runner.** `dicom-gateway pipeline-test` runs a configured script over files, without network or backend, so a script can be checked before senders are switched over.

**Consequences:**
- The open-source gateway carries no site-specific behaviour; a site's scripts can stay private.
- `on_receive` runs inline: its time adds to every C-STORE on that AE title, and its errors fail the C-STORE. All other hooks never change what the sender sees.
- A received instance is decoded only when a script looks past its UIDs, and forwarded byte for byte when the script does not change it.
- State kept by `collect` and `mark` is in memory; a restart loses it.
- The API is alpha and may change. DIMSE frontend only; STOW-RS would need the same hooks in `store_stream`.

## ADR-24: Instance attributes read from the files on demand; unanswerable queries refused

**Context:** The archive answered C-FIND and QIDO-RS from the columns of its `instances` table and dropped every other key without notice. A query for the RT Doses referencing one structure set, through Referenced Structure Set Sequence `(300C,0060)`, returned every dose of the series as a successful answer, and the client could not tell. Instance-level queries are rare, so a table of every attribute of every instance would cost storage and ingest time for little use. Plan 37.

**Decision:**
- **On demand.** At IMAGE level, an attribute without a column is read from the instance's file (the token-level `read_metadata`, which stops before the pixel data) the first time a query needs it, and kept in `instance_attrs`: the whole top-level element per instance and tag, as a one-element Explicit VR Little Endian dataset in UTF-8, or a row without a value when the instance lacks it. Rows are checked against the instance's file size, dropped whenever the file or its index row changes (store, delete, reconcile, patient change), and written only while the instance still has the file they were read from. Matching on them — sequences included — is done in Rust, not SQL.
- **Scope rule.** Such keys are only served when the query names one series or one instance, and that holds whatever is cached, so the same query always gets the same answer. It bounds a query's file reads to one series.
- **Refuse, don't ignore.** A key the archive cannot answer correctly is refused: an IMAGE-level key outside the columns without the scope, a value on a binary VR, bulk data as a key, and at STUDY and SERIES level a value on a key the SQL cannot match. C-FIND answers `0xC000` with an Error Comment, QIDO-RS `400`. Empty return keys the level does not have are still left out, as PS3.4 allows; QIDO-RS requests some on every study search.
- **A size cap that limits the cache, not the queries.** Elements over 64 KB (an ROI Contour Sequence, a VMAT Beam Sequence) are answered from the file on every query and not kept.
- **Columns for the standard QIDO-RS matching keys** Referring Physician's Name and Performed Procedure Step Start Date/Time instead of refusing them, and for the default instance return keys Number of Frames and Bits Allocated, so that a viewer's plain instance search never takes the file path. Older rows are filled in by a one-off backfill at startup.

**Consequences:**
- Any attribute can be queried at instance level, and a query either gets a correct answer or a refusal naming the key.
- A plain instance-level QIDO-RS search is answered from the index alone. The first build left Bits Allocated to the files, which made every viewer's instance search read every header of the series once and then look each instance up in the cache; the performance tab showed them as unusually slow, and the column followed.
- Clients that sent values on keys the archive cannot match at STUDY or SERIES level now get a refusal instead of an over-broad answer.
- Relay backends are unchanged: they pass the identifier on.

## ADR-25: Runtime fallback token, memory-only

**Context:** A relaying backend presents its configured `auth_token` for clients that present none (plan 17). One deployment's token issuer expires tokens on a short schedule. Editing `config.toml` restarts the instance through the config watcher, which drops every association, transfer and admin session and starts the caches and pools cold. Plan 40.

**Decision:**
- **An admin API replaces the token at runtime:** `GET`/`PUT`/`DELETE /api/backend/auth-token` on the existing admin listener, for a rotator script. It is off unless `[admin] allow_token_api` is set, and it takes no session and no CSRF header, so it is protected by the listener's binding, TLS and client certificate alone (STRIDE §8, item 23).
- **Memory-only.** The backend holds a `FallbackToken` (`src/backend/token.rs`): the configured value plus an optional runtime one, read per operation. Nothing is written to `config.toml`, which would restart the instance; after a restart the configured value applies again, and `GET` reports `source: "config"`.
- **Only the fallback changes.** A client-presented token is still relayed in preference; SEND-RS destinations still get only the client's token.
- **The token is never echoed.** Answers and logs carry a 12-character SHA-256 fingerprint and, for a JWT, its unverified `exp`.
- **Rotation keeps the pools and caches useful.** Idle DIMSE associations opened under the old token are released at once. The retrieve cache fingerprints every fallback token as one identity, so its entries survive a rotation; client tokens are still kept apart (plan 28, Decision 6).

**Consequences:**
- A short-lived backend token can be kept current without interrupting traffic.
- A rotator has to push again after every restart, or on a schedule shorter than the token's lifetime.
- Replacing the token with one of *another* backend identity still serves cached entries the old one retrieved until they expire or the instance restarts.
- Any local process that can reach the admin listener can replace the token while the switch is on.

## ADR-26: Audit trail as a dedicated path with a disk spool, not a log layer

**Context:** The gateway had no audit trail (STRIDE item 8). IHE ATNA asks a Secure Application to send DICOM audit messages (PS3.15 A.5) to an Audit Record Repository (ITI-20) and to mutually authenticate every node it exchanges patient data with (ITI-19). The gateway already logs every operation through `tracing`, so a log layer that formats some lines as audit messages was the obvious shortcut. Plan 43.

**Decision:**
- **Secure Application, not Secure Node.** The gateway audits its own actions; the OS it runs on is out of scope.
- **A dedicated path.** `src/audit/` has typed events, its own bounded channel and its own sender. Audit records are not subject to `RUST_LOG`, log rotation or a change of log format. Each event adds one `debug!` line for operators, nothing more.
- **Emitting never blocks traffic.** Call sites `try_send` into a queue of 4096 events. A full queue counts the loss, and the next batch is preceded by an Audit Recording Stopped alert carrying the count.
- **One record per study per association or request.** DIMSE and DICOMweb handlers collect into a scope that is flushed at A-RELEASE or the end of the request; a scope dropped unflushed is flushed with a failure outcome, so an early return still leaves a record.
- **Both legs of a relay**, built in the frontend handler, which knows the requestor; the backend does not. The client is the requestor of both legs.
- **Identity from what was verified:** token subject, then certificate subject, then calling AE title, which is recorded as an AE title, not as a user.
- **A disk spool before the network.** Each message is encoded once and written to an append-only spool (`audit/<instance>-spool/`); the sender advances a committed position after a successful write. Syslog over TLS has no acknowledgement, so delivery is at least once. A full spool drops the newest messages, not the oldest.
- **Strict ITI-19 is a mode** (`[atna] enforce`), checked by `validate` with one refusal per connection, naming the key. It is not the default.

**Consequences:**
- The audit trail survives an unreachable ARR and a restart; the ARR may see duplicates after a broken connection.
- An overloaded gateway loses audit events rather than slowing clinical traffic, and says so in the audit trail itself. Sites that need "fail closed" have no such setting (plan 43 open decision 3).
- The spool is patient data at rest (STRIDE §7).
- `rustls` cannot offer `TLS_RSA_WITH_AES_128_CBC_SHA`; peers limited to it cannot connect, with or without strict mode.
- A reverse proxy terminating TLS on the same host is refused under `enforce` until plan 43's amendment is built.

## ADR-27: Audit repository: a separate database, the raw message as the record, a hash chain

**Context:** The gateway emits ATNA audit messages (plan 43). Many sites that run it have no Audit Record Repository, so the messages would have nowhere to go, and a test archive needs a way to see them at all. The repository is meant to grow into a site-wide ARR that receives other nodes' messages over syslog (ITI-20) and answers ITI-81 searches, so its first version must not need a migration for that. Plan 44.

**Decision:**
- **A separate SQLite database** (`audit/<instance>.db`), not a table in the archive index. It works with every backend, deleting studies, rebuilding the index or merging patients never touches it, and audit writes do not compete with the archive's writer. One writer task stores whatever is queued, up to 500 records, in one transaction.
- **The raw message is the record.** The gateway's own events are encoded once, as the RFC 5424 message a remote ARR would receive, and those bytes are what is stored and what is sent. The repository parses them back (`quick-xml`) into columns and child tables used only for searching and display. A message that does not parse is stored anyway, with the error. Every record, local now and foreign later, takes the same ingest path, so the parser part B depends on is in use from the start.
- **A SHA-256 hash chain.** Each record's hash covers the previous hash, its sequence number, receive time, origin, origin subject, transport and the raw bytes. Pruning moves an anchor to the last deleted record in the same transaction, so the remaining chain still verifies. The newest 1000 records are verified at startup, the whole chain on demand.
- **Reading is audited.** Every search and every record opened on the admin UI's Audit page stores an Audit Log Used event. Under `[atna] enforce` only accounts with `audit_reader = true` may read; otherwise whoever may use the admin UI.

**Consequences:**
- The gateway keeps a complete, searchable audit trail without any other system, in either backend mode.
- The chain is tamper *evidence*, not protection: anyone with write access to the host can rebuild a consistent chain. Only a copy outside the host, through `[atna.audit]`, guards against that.
- Each local event is encoded and parsed once more than it strictly needs to be. The audit path is low-volume, so this costs little.
- The database is patient data at rest (patient IDs, names, query contents), with its own backup and access needs (STRIDE §8).
- Part A alone is not an ARR in IHE terms: it receives no ITI-20. Part B adds the syslog receiver (`src/audit/repo/receive.rs`, TLS with client certificates and UDP), whose messages take the same ingest path with the sender's address and certificate subject as origin. Its records are written by a second writer task; the store's single writer connection, under a lock, keeps the chain in order between the two.
- Pruning and a broken chain are recorded as Audit Log Used and as a Use of Restricted Function alert, until the right PS3.15 codes are checked (plan 44 open decision 1).

## ADR-28: Metrics from the performance recorder, over OTLP

**Context:** The admin UI, the TUI and the tray show one instance at a time and forget their measurements at a restart. Sites want history, several instances side by side and alerts, in the monitoring system they already have. Plan 50.

**Decision:**
- **OTLP over HTTP with protobuf**, through the OpenTelemetry SDK. gRPC would add `tonic`; HTTP uses the `reqwest` already in the tree.
- **The existing `PerfRecorder` is the source**, not spans from `#[instrument]`. Much of the work crosses blocking threads, where a current span is lost and the `OpMeter` is not. The exported numbers are those of the Performance tab.
- **Labels from closed sets only.** UIDs, addresses, paths and error texts are never exported, and the calling AE title only when asked for.
- **Best effort.** Recording adds to counters in memory, and a thread of the SDK sends them. An unusable `[otel]` section costs the metrics, not the start.
- **Traces hang on the `OpMeter` too.** It holds the operation's span; backend requests and destination associations add theirs as children. A request must carry the ID of its own span, and the SDK assigns IDs itself, so spans start live rather than from the finished record. Archive, delivery and script times stay attributes: a span per query or file would give thousands per study.
- **Traces, and passing them on (`propagate`), are separate switches, both off by default.** Trusting a client's `traceparent` lets it decide what is sampled.
- **Log export is a further switch, off by default, with a level of its own.** Log lines are not chosen field by field, so they name peers, AE titles and UIDs. A collector reading the log files is the preferred way. Lines from the HTTP and TLS crates are never sent, whatever the level, because sending one would produce the next.

**Consequences:**
- Switching an operation off in the Performance tab also stops its export.
- The exporter uses a blocking HTTP client, which must be created and dropped outside the Tokio runtime. Both entry points (`main.rs`, `service.rs`) therefore start it before the runtime and stop it after.
- Operation ids, outcomes, metric names and span attributes are an interface: renaming one breaks dashboards.
- The audit trail stays on its own path (ADR-26), which does not lose messages while the receiver is away.

## ADR-29: One bounded wait at a stop, with the web side up

**Context:** Every configuration save and every certificate renewal restarts the instance (ADR-10), and a restart that cuts associations loses work: a C-STORE batch breaks off, and what a pipeline's close hook emits is gone although its sender saw a clean release. A modality can keep an association open for as long as an examination takes. A silent peer keeps one until the idle timeout. So a stop has to wait, the wait can be long, and it needs an end, or one busy peer blocks a certificate renewal for good.

**Decision:**
- **The SCP stops accepting and waits** for its open associations, then for the pipeline work they started. A stop and a restart wait alike.
- **DICOMweb, the admin UI, the archive browser and the observe endpoint serve until that wait is over.** They need nothing the waiting SCP has given up. Closing them at the start, as was done first, took viewers and the page an operator watches the restart on offline for up to 15 minutes because of one idle DIMSE peer.
- **Work a client was told is accepted is waited for too**: SEND-RS deliveries and archive browser sends, answered with 202, and patient changes. Only what is running when the SCP has finished, so clients that keep starting sends cannot hold the stop.
- **Then DICOMweb closes, then the pages, then the archive is checkpointed** (`src/shutdown.rs`). An SCP that fails takes the same way out.
- **One deadline for all of it**, `shutdown_wait_limit_secs`, 900 s by default. At the deadline the associations still open are closed. HTTP requests and sends get at least 30 s after the SCP has finished. 15 minutes lets a large study over a slow link, or a run of acquisitions on one association, finish. With the web side up, the price of a long wait is only that new associations are refused. Most modalities and PACS retry by themselves, but DICOM does not require it. A site that prefers a quick restart sets less; `shutdown_wait_limit = false` waits without a limit.
- **The gateway limits itself; the service manager does not.** The generated systemd unit sets `TimeoutStopSec=infinity`. A number derived from the configuration at installation would be wrong after the next save, and would then kill the gateway before the checkpoint.
- **A second signal stops at once**, and a stop wins over a restart that is waiting.

**Consequences:**
- With `mode = "both"`, an open association during a restart takes DIMSE offline until it ends: a silent one up to the idle timeout, a busy one up to the limit. DICOMweb and the admin UI are gone only for the moment the process needs to start again, or longer while a DICOMweb request or send started during the wait finishes.
- During the wait the instance still runs with the old configuration and certificates. It reads the files again when it starts, so changes made meanwhile are not missed.
- The admin UI can say what the gateway is waiting for (`/api/shutdown`), instead of suggesting that a restart has failed.
- Instances sent by STOW-RS during the wait are stored as usual. FHIR notifications still queued at the end are lost, as at any stop.
- A host shutdown can take as long as the wait. systemd units installed by an earlier version keep the 90 s default until they are installed again.
