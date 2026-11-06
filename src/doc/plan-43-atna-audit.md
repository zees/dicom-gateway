# Plan 43 — IHE ATNA: node authentication and audit trail

> *Status: **steps 1–3 built 2026-10-27, steps 4 and 5 built 2026-10-28**
> on branch `atna-audit` (build order steps 1, 2, 5, 7 and 8); step 7, the
> documentation, written 2026-11-06 (see *What step 7 wrote*). See *What
> step 4 built* and *What step 5 built* below. The amendment *TLS terminated by a reverse proxy* (2026-10-29) is
> not built. Every DIMSE,
> DICOMweb, FHIR, archive and admin operation that touches patient data or
> security now emits its audit event; see *What step 3 records* below for
> what was built and how it differs from the design. Not run: an end-to-end
> start of the binary against a real ARR or PACS. Based on IHE ITI TF-1 §9
> (ATNA), ITI TF-2 §3.19 (Authenticate Node [ITI-19]) and §3.20 (Record Audit
> Event [ITI-20]), and DICOM PS3.15 Annex A.5 (Audit Trail Message Format
> Profile). The plan was written from those documents as known; the current
> revision's cipher-suite table and the A.5 schema have to be re-checked
> before building step 4 (open decision 1).*

### What step 3 records

- **Stores** (C-STORE, STOW-RS): Instances Transferred, action C, one record
  per study per association or request, for the caller's leg and, with a
  relaying backend, the gateway → backend leg (requestor: the caller).
- **Queries** (C-FIND, QIDO-RS, FHIR Patient / ImagingStudy): Query, both
  legs. QIDO-RS and FHIR are recorded under the Study Root C-FIND SOP class
  with the request's path and query string as the query; FHIR through one
  middleware.
- **Retrieves** (C-GET, C-MOVE, SEND-RS, WADO-RS retrieve and `/metadata`):
  Instances Transferred, action R, backend → gateway and gateway →
  recipient, with Begin Transferring on the leg the gateway sends once
  something of a study went out. SEND-RS retrieves and re-sends through the
  gateway (`execute_push`), so the "backend pushes directly" case of
  *Gateway mode* does not occur. A WADO-RS response is complete only with
  its full body. Bulk data, frames and the bulk data relay: one record per
  request, named by the study in the path, SOP class unknown (open decision
  7). Retrieve cache hits have no backend leg (`backend::track_relay`).
- **Data changes**: DICOMweb and archive-browser DELETE (Instances Accessed
  D, the patient looked up before the delete); admin UI patient operations
  (Patient Record U for old and new patients, Instances Accessed U for the
  studies afterwards); pipeline rewrites (Instances Accessed U, actor
  `pipeline <AE>`) and pipeline-emitted instances (Instances Accessed C,
  plus the backend leg). The archive never overwrites a valid file
  (ADR-22), so there is no overwrite event.
- **Security alerts**: refused TLS handshakes on both frontends and a
  certificate that does not match the token (Node Authentication); refused
  tokens and AE titles, `allowed_callers` refusals and DICOMweb 401s (Use of
  Restricted Function), rate-limited to one per kind and peer per minute;
  configuration saves (Software Configuration); client onboarding, trusted
  backend certificates and the runtime token API (Security Configuration).
  Association limits are capacity, not a security decision, and are logged
  only; a connection that just closes is no authentication attempt.
- **Admin UI and archive browser**: logins (success and failure) and
  logouts (User Authentication); the browser's searches (Query), instance
  views (Instances Accessed R), deletes and sends, with the actor `archive
  browser` (it has no login, and its listener gives no client address).

Deviations from the design below: `ScopeTemplate` boxes its `Leg` (clippy
`large_enum_variant`); `AuditLogUsed` is already in the model for plan 44;
the backend leg comes from the frontend handler, not from `Backend`; the
DICOMweb auth layer records what it verified as a `VerifiedIdentity`
extension; the DIMSE access check records why it refused.

### What step 4 built

- `[atna.audit]` (`host`, `port`, `transport`, `tls_ca_cert`,
  `tls_client_cert` / `_key`, `spool_dir`, `spool_max_bytes`) next to
  `[atna.repository]`; either alone starts the pipeline, both store locally
  *and* send. The writer encodes each event once and hands the same bytes to
  the repository and to the spool (`src/audit/spool.rs`), from which
  `src/audit/sender.rs` sends RFC 5425 frames over TLS 1.2/1.3 or RFC 5426
  datagrams. A connection the ARR has closed is detected before a batch goes
  out on it; failures back off 1 s to 60 s; shutdown gives the sender 3 s and
  leaves the rest spooled. A full spool drops the newest and records Audit
  Recording Stopped (`audit-spool`).
- **The config editor has an "Audit trail" tab** (Logging group) for
  `[atna]`, the repository and the sender. Any admin may switch either off;
  the save is recorded as a Software Configuration alert before the restart.
  Accepted for a test archive; a production build would restrict it.
- The Audit page shows the sender's state (target, connected, sent,
  backlog, last error) from `GET /api/audit/verify`.

Deviations, all shortcuts for a test archive: `tls_ca_cert` and the client
certificate are optional (without a CA the OS store is used; without a
client certificate the frontend's, else none), where the design required
them; step 5's `enforce` is where they become mandatory. A UDP message over
65 507 bytes is not sent (logged and counted) rather than sent with the
query truncated. No `events` filter. Open decision 1 was not re-checked
against the current ITI TF-2 / PS3.15 releases (no network access in this
session); the transports follow RFC 5424/5425/5426 as written.

### What step 5 built

`[atna] enforce = true` makes `validate` refuse, all at once and each
naming its key ([config.rs](../config.rs) `atna_refusals`): a DIMSE or
DICOMweb listener without TLS or with client certificates other than
`required`; a non-loopback admin listener without TLS or
`require_client_cert`; a non-loopback archive browser (it has neither TLS
nor a login); the backend in use, every move destination (C-STORE and
`send_rs_url`) and a remote FHIR endpoint without TLS or a client
certificate, and a non-https OAuth token endpoint; `[atna.audit]` over UDP,
or over TLS without `tls_ca_cert` or any client certificate. The editor's
Audit trail tab has the switch, and a save that strict mode refuses shows
the list. A C-MOVE to `RET<port>` is refused at runtime with A801 and a Use
of Restricted Function alert. A test pins every `tls_version_mode` at
TLS 1.2 or later.

Additions to the design: the archive browser and the OAuth token endpoint,
which the list above did not mention; the ARR connection's CA and client
certificate, optional without `enforce` (step 4).

Not checked: whether audit records go anywhere. `enforce` validates
`[atna.audit]` when it is configured, but does not require it, so a
configuration with no ARR, or with only the local repository, passes. That
matters most in gateway mode: the gateway holds no data, its records belong
with the site's, and the local repository is not an ARR before plan 44
part B. Open decision 8.

### What step 7 wrote

- Manual: `[atna]` and `[atna.audit]` in the configuration reference;
  "ATNA strict mode" in `05_tls.md` (the table of rules, a complete
  archive example and its gateway variant, versions and cipher suites);
  "Audit trail" in `06_operations.md` (the spool, ARR health with the log
  lines, gateway mode, the clock). The audit page itself is plan 44's
  `12_audit_log.md`.
- A test, `config::tests::the_manuals_strict_mode_examples_pass`, reads
  both examples out of `05_tls.md` and runs `validate` on them under
  `enforce`, with real certificates; it caught three mistakes in the first
  draft.
- DCS: §6.6 replaces *Not implemented*; §8.2 the NTP requirement; §8.4.2
  the cipher-suite statement; a new §8.9 (Secure Application, the audited
  events with their codes, strict mode, limitations); a new section 10,
  the IHE Integration Statement (ATNA Secure Application, STX BCP195, ATX
  TLS and UDP Syslog).
- arc42: ADR-26; the §11 risk closed, with a new one for audit loss under
  load.
- STRIDE: item 8 implemented; the Repudiation rows of §3–§7 updated; §7
  "Audit spool and the ARR connection".

Found while writing it: the spool folder is not created `0700` (only the
repository's is), and the backlog warning after 15 minutes of step 4 was
not built. Both are stated in the docs as they are. The DCS profile table
in §8.4.2 claims the Basic and AES TLS profiles; with rustls offering no
CBC suites, those claims need checking with open decision 1. The
Integration Statement's options are claimed from the documents as known,
not re-checked.

## Build order (plans 43 and 44 together)

Plan 44 depends on this plan's event model and encoder, but its local
repository is the easiest way to see and test this plan's call sites. The
two are built interleaved:

| # | Step | Result |
|---|---|---|
| 1 | 43 step 1: event model, `AuditScope`, no-op sink | Call sites can be written |
| 2 | 43 step 2: encoder (A.5 XML, RFC 5424 / 5425 framing) | Golden messages |
| 3 | 44 A2: parser, store, hash chain | Golden messages round-trip into SQLite |
| 4 | 44 A1 + A3: `[atna.repository]` config, sink → local repository | The gateway records its own events |
| 5 | 43 step 3: call sites, including gateway mode | Every event visible in the repository |
| 6 | 44 A4 + A5: retention, verification, admin page, `audit_reader` | Auditors can read the log |
| 7 | 43 step 4: syslog sender and spool | ITI-20 to a remote ARR; forwarding |
| 8 | 43 step 5: `[atna] enforce` | ITI-19 |
| 9 | 44 part B, then part C | Site-wide ARR, ITI-81 |

After step 6 the gateway keeps a complete audit trail but is **not yet ATNA
compliant**: a Secure Application must send ITI-20 (step 7) and enforce
node authentication (step 8). Step 8 does not depend on the others and may
be moved earlier.

## Context

The gateway has no audit trail. That is recorded in three places:
[arc42 §11](../../doc/arc42/11_risks_and_technical_debt.md) ("No audit
trail", open), STRIDE recommendation 8
([09_recommendations.md](../../doc/stride/09_recommendations.md)), and the
conformance statement, whose §6.6 "Configuration of Audit Trail – Syslog"
says *Not implemented* ([06_configuration.md](../../doc/dcs/06_configuration.md)).
Plan 42 lists ATNA as needed before the MADO actors can be claimed formally.

ATNA has three parts:

| ATNA requirement | What it asks | This gateway today |
|---|---|---|
| Authenticate Node [ITI-19] | Every connection carrying PHI is TLS with *mutual* certificate authentication against configured trust | **Partly**: TLS 1.2/1.3 on the frontends, `tls_client_auth_dimse` / `_dicomweb` (`off` by default), `tls_client_cert` on all backends. Nothing *enforces* it as a whole |
| Record Audit Event [ITI-20] | Send DICOM audit messages to an Audit Record Repository (ARR) | **Missing** |
| Consistent Time [ITI-1] | Grouped with a Time Client; clocks within about one second | **Missing** as a statement; in practice the OS clock |

### Design decisions

1. **Secure Application, not Secure Node.** The gateway is software on a
   general-purpose OS run as a Windows service or a systemd unit. Secure Node
   would also make it responsible for OS-level events (logins, OS
   configuration, local file access by other programs). Secure Application
   covers the gateway's own actions only. The DCS says so explicitly.
2. **A dedicated audit path, not a `tracing` layer.** Audit records must not
   be filtered by `RUST_LOG`, rotated away with the log files, or reshaped by
   a log format change. `src/audit/` has typed events, its own channel and its
   own sender. A `debug!` line per emitted event is still written for
   operators.
3. **Emitting never blocks traffic.** Call sites push an event into a
   bounded `mpsc` channel with `try_send`. A full channel increments a drop
   counter; the next successful send is preceded by a Security Alert carrying
   that count (see design decision 6).
4. **Reliable delivery through a disk spool.** The sender task writes each
   encoded message to an append-only spool under the instance directory
   before sending, and advances a committed offset once the TLS write
   succeeds. While the ARR is unreachable the spool grows up to
   `spool_max_bytes`; a restart resumes from the committed offset. Syslog over
   TLS has no application-level acknowledgement, so a message lost in a
   connection that breaks after the write may be sent twice on reconnect.
   Duplicates are acceptable in ATNA; losses are not.
5. **One message per study per association or request, not per instance.**
   PS3.15 aggregates *DICOM Instances Transferred* per study, listing SOP
   classes and instance counts. The DIMSE handler and the DICOMweb request
   handlers collect into an `AuditScope` and flush it on A-RELEASE / abort or
   at the end of the HTTP request. A C-STORE association that sends 2000
   images of one study produces one message, not 2000.
6. **Both legs of a relay are audited.** The gateway sits between a client
   and a backend. A C-STORE forwarded as STOW-RS gives one record for the
   frontend leg (source: the peer, destination: the gateway) and one for the
   backend leg (source: the gateway, destination: the backend), so the ARR can
   join the modality's and the PACS's records through the gateway. Archive
   mode has only the frontend leg.
7. **Identity comes from what the gateway actually verified.** An
   ActiveParticipant's `UserID` is, in order: the JWT `sub` (or the token's
   AE title, as `validate_token` returns it), the client certificate subject,
   the calling AE title. `UserIsRequestor`, `NetworkAccessPointID` (peer IP)
   and `AlternativeUserID` (AE title) are filled where known. Nothing the
   client merely *claimed* is passed off as authenticated: an unauthenticated
   calling AE title is recorded as the AE title, not as a user.
8. **Strict ITI-19 is a mode, not the new default.** `[atna] enforce = true`
   makes `validate` refuse any configuration with a PHI-carrying connection
   that is not mutually authenticated TLS. Without it nothing about TLS
   changes, and auditing can be used on its own.

---

## Configuration

```toml
[atna]
enforce = true                       # ITI-19 strict mode (step 5); default false
audit_source_id      = "GATEWAY01"   # default: [name], else the host name
enterprise_site_id   = "Example Hospital"

[atna.audit]
enabled              = true
host                 = "arr.example.org"
port                 = 6514          # RFC 5425 default
transport            = "tls"         # "tls" (RFC 5425) | "udp" (RFC 5426)
tls_ca_cert          = "/pki/arr-ca.pem"
tls_client_cert      = "/pki/gateway.pem"   # default: [frontend] tls_cert
tls_client_key       = "/pki/gateway.key"   # default: [frontend] tls_key
spool_max_bytes      = 104857600     # 100 MiB
events               = ["all"]       # or a list of the event names of step 3
```

- `validate`: `host` required when enabled; `transport = "tls"` requires a
  CA and a client certificate (directly or by fallback); `udp` is refused
  when `[atna] enforce = true`, because it is neither authenticated nor
  encrypted.
- Paths are anchored against the config file like the other TLS paths
  ([config.rs:1658](../config.rs)).
- Changing `[atna.audit]` restarts the instance through the config watcher,
  as every other section does; the spool survives it.

---

## Implementation

### 1. Event model: `src/audit/event.rs` (new)

```rust
pub enum AuditEvent {
    ApplicationActivity { action: AppAction /* Start | Stop */ },
    SecurityAlert       { kind: AlertKind, detail: String, actor: Option<Actor> },
    UserAuthentication  { outcome: Outcome, actor: Actor, logout: bool },
    Query               { leg: Leg, actor: Actor, sop_class: String, query: Vec<u8> },
    BeginTransferring   { leg: Leg, actor: Actor, studies: Vec<StudyRef> },
    InstancesTransferred{ leg: Leg, action: TransferAction, outcome: Outcome, studies: Vec<StudyRef> },
    InstancesAccessed   { action: AccessAction, actor: Actor, studies: Vec<StudyRef> },
    PatientRecord       { action: AccessAction, actor: Actor, patient: PatientRef },
}
```

- `Leg { source: Node, destination: Node }`, `Node { ae_title, address,
  user_id }`; `StudyRef { study_uid, patient: PatientRef, sop_classes:
  BTreeMap<String, u32>, accession }`.
- `Outcome` maps to `EventOutcomeIndicator` (0 / 4 / 8 / 12); a failed
  C-STORE sub-operation in an otherwise successful association gives 4.
- `AuditScope`: a per-association / per-request accumulator keyed by study,
  with `flush(self, &AuditSink)`. Dropping an unflushed scope flushes it with
  outcome 8, so an early `return` or a panic in a handler still leaves a
  record.
- `AuditSink` (clonable handle around the `mpsc::Sender`) lives in
  `GatewayState` and `AppState`. Without `[atna.audit]` it is a no-op sink,
  so call sites need no `if`.

Tests: aggregation of several instances of two studies into two
`StudyRef`s; drop of an unflushed scope yields outcome 8.

### 2. Message encoding: `src/audit/encode.rs` (new)

- PS3.15 A.5 XML (`AuditMessage` with `EventIdentification`,
  `ActiveParticipant`, `AuditSourceIdentification`,
  `ParticipantObjectIdentification`). Event IDs and type codes from DCM
  (110100 Application Activity, 110113 Security Alert, 110114 User
  Authentication, 110112 Query, 110102 Begin Transferring, 110104 Instances
  Transferred, 110103 Instances Accessed, 110110 Patient Record) and the role
  codes 110153 Source / 110152 Destination / 110150 Application.
- `ParticipantObjectIdentification` for a study: type 2, role 3, ID type
  110180 Study Instance UID, `ParticipantObjectDescription` with the SOP
  classes and counts and the accession. For the patient: type 1, role 1, ID
  type 2, `PatientID^^^&issuer&ISO` when the issuer is known.
- Query: the C-FIND identifier as Part-10-less Explicit VR LE bytes, or the
  QIDO-RS / FHIR query string as UTF-8, base64 in `ParticipantObjectQuery`.
- No XML crate is in the tree; the schema is small and fixed, so a writer
  with explicit escaping is enough. Not worth a dependency.
- RFC 5424 framing: `<85>1 {timestamp} {hostname} {APP-NAME} {PROCID}
  IHE+RFC-3881 - {BOM}{xml}` (facility 10 authpriv, severity 5 notice);
  timestamp RFC 3339 UTC with milliseconds from `chrono`. For TLS, the
  RFC 5425 octet-counting frame (`{len} {msg}`).
- `EventDateTime` is taken when the event is *created*, not when it is sent,
  so a spooled event keeps its real time.

Tests: golden XML for each event type; escaping of `<`, `&` and non-ASCII
patient names; the RFC 5425 length prefix counts bytes, not chars.

### 3. Call sites

| Event | Where | Notes |
|---|---|---|
| Application Activity start / stop | [main.rs](../main.rs) `run_frontend`, [service.rs](../service.rs) `run_service`, the restart path `restart_process` | Stop is sent *and* spooled before exit; the sender gets a short drain deadline |
| Security Alert: node authentication failure | [frontend_tls.rs](../frontend_tls.rs) handshake errors, [dimse/scp/handler.rs](../dimse/scp/handler.rs) around `peer_certificates` | Type code 110126 Node Authentication; peer IP; certificate subject when one was presented |
| Security Alert: association rejected | [dimse/scp/run.rs](../dimse/scp/run.rs) limit rejections, [handler.rs:759](../dimse/scp/handler.rs) A-ASSOCIATE-RJ for unknown called AE / bad identity | Rate-limited per peer (one per peer per minute with a count), or a flood becomes an audit flood |
| Security Alert: authentication failure | [dicomweb/server/auth.rs](../dicomweb/server/auth.rs) `require_auth`, [dimse/auth.rs](../dimse/auth.rs), `validate_token` failures in [auth.rs](../auth.rs) | Same rate limit |
| Security Alert: configuration change | [admin/config_routes.rs](../admin/config_routes.rs) write paths, [admin/token_routes.rs](../admin/token_routes.rs) (plan 40), client onboarding and CRL updates in [admin/clients_routes.rs](../admin/clients_routes.rs) | Type 110131 Software Configuration / 110129 Security Configuration; the actor is the admin session user |
| User Authentication | [admin/auth.rs](../admin/auth.rs) login, logout, failed login | Admin UI only; DICOM clients are covered by node authentication and the alerts above |
| Query | [dimse/scp/cfind.rs](../dimse/scp/cfind.rs), the QIDO-RS routes under [dicomweb/server/qido/](../dicomweb/server/qido), [fhir/handlers.rs](../fhir/handlers.rs) searches; backend leg see *Gateway mode* below | One event per query, not aggregated |
| Instances Transferred (Create) | [dimse/scp/cstore.rs](../dimse/scp/cstore.rs), STOW-RS under [stow/](../dicomweb/server/stow); backend leg see *Gateway mode* below | Through `AuditScope` |
| Begin Transferring + Instances Transferred (Read) | [cmove.rs](../dimse/scp/cmove.rs), [cget.rs](../dimse/scp/cget.rs), WADO-RS under [wado/](../dicomweb/server/wado), SEND-RS under [send/](../dicomweb/server/send), [push.rs](../push.rs); the C-MOVE sub-association to the destination is its own leg | Begin at the first sub-operation, Transferred at the end |
| Instances Accessed (Delete) | [archive/delete.rs](../archive/delete.rs), the DICOMweb delete routes, [archive_browser/delete.rs](../archive_browser/delete.rs) | |
| Instances Accessed (Update) | [archive/modify.rs](../archive/modify.rs) (plan 32), pipelines that change a dataset ([pipeline/](../pipeline)), the overwrite branch of [archive/ingest.rs](../archive/ingest.rs) | |
| Patient Record (Update) | [archive/patients.rs](../archive/patients.rs) reconciliation / merge | Old and new patient as two participant objects |

Archive-browser downloads and the retrieve cache need no own event: a cache
hit is still a WADO-RS retrieve and is audited there.

#### Gateway mode (DICOMweb and DIMSE backends)

The frontend handlers above run in every backend mode, so the frontend leg
is the same in gateway and archive mode. The backend leg exists only when
`Backend::is_relay()` is true, and needs these additions:

- **Both legs from the frontend handler.** *(Built differently from the
  first draft, which emitted the backend leg inside `impl BackendTrait for
  Backend`: the backend does not know the requestor, and stores reach it one
  instance at a time.)* The handler builds a `TransferAudit`
  ([audit/context.rs](../audit/context.rs)) with the caller, and for a relay
  `Backend::audit_node()` and `Backend::audit_credential()`. Each instance is
  added once and counted on both legs (on the caller's leg only when it
  failed before reaching the backend). Source and destination of the backend
  leg are the gateway and the configured backend URL or AE title / host; its
  requestor is the caller.
- **Requestor and credential.** When the backend leg uses the fallback token
  (plans 17 and 40) rather than the client's own, the record lists two
  ActiveParticipants: the client as requestor (`UserIsRequestor = true`) and
  the gateway as the party presenting the credential, with `UserID` the
  token's subject, or `fallback-token` when the token is opaque. An auditor
  can then see that the PACS's record of the gateway's credential stands for
  this client.
- **Retrieve cache hits.** A WADO-RS `/metadata` request followed by a pixel
  request served from the retrieve cache
  ([backend/retrieve_cache.rs](../backend/retrieve_cache.rs)) has no backend
  leg for the second request. The cache path does not emit one.
- **Bulk data relayed unparsed.** `relay_bulkdata`
  ([wado/bulk.rs:422](../dicomweb/server/wado/bulk.rs)) passes the backend's
  response through without parsing a dataset. Its record takes the study,
  series and instance UIDs from the request path and has no SOP class
  counts.
- **C-MOVE has three legs.** Client → gateway (the C-MOVE), gateway ←
  backend (C-GET or WADO-RS), and gateway → move destination (C-STORE
  sub-association, [cmove.rs](../dimse/scp/cmove.rs)). With a destination
  that has `send_rs_url`, the backend pushes to the destination directly
  ([push.rs](../push.rs)) and the gateway never sees the instances: the
  record is Begin Transferring with the backend as source and the
  destination as destination, sent when the SEND-RS request is accepted.
  The outcome of the push is recorded if SEND-RS reports it.
- **Pooled backend associations.** The DIMSE backend reuses associations
  across clients, so backend-leg scopes are per request, never per backend
  association.
- **Pipelines** (plan 33) that change a dataset in flight produce Instances
  Accessed (Update) in gateway mode as in archive mode, with the pipeline
  script's name in `ParticipantObjectDetail`.

Tests: in gateway mode with a mock DICOMweb backend, a C-STORE association
yields one frontend-leg and one backend-leg Instances Transferred per study
with the same requestor; a C-MOVE yields three legs; a cache hit yields no
backend leg; with the fallback token the backend leg has two participants.

### 4. Sender and spool: `src/audit/sender.rs`, `src/audit/spool.rs` (new)

- One task, started in `run_frontend` before any listener accepts.
- Spool: `{instance}/audit-spool/` with segment files of at most 4 MiB, each
  record length-prefixed, and a `committed` file with segment + offset,
  written atomically (rename). Fully committed segments are deleted. Over
  `spool_max_bytes` the *newest* event is dropped and counted (design
  decision 3); the oldest records are the ones an investigation needs.
- TLS: `tokio-rustls` client with the configured CA and client certificate,
  the same builder [backend/tls.rs](../backend/tls.rs) uses for the DIMSE
  backend, so ITI-19 rules (step 5) apply to the ARR connection too.
  Reconnect with exponential backoff, 1 s to 60 s.
- UDP: one datagram per message; messages over 8 KiB (large C-FIND
  identifiers) are sent with the query truncated and flagged, since RFC 5426
  gives no reassembly.
- Health: the admin UI's existing status area shows ARR connected / backlog
  size / dropped count; a backlog older than 15 minutes is a `warn!`.

Tests: a local TLS listener receives framed messages in order; killing it
mid-stream and restarting the sender delivers everything once or twice but
never zero times; a full spool drops and counts.

### 5. ITI-19 strict mode: `src/config.rs` `validate`

With `[atna] enforce = true`, refuse:

- a DIMSE or DICOMweb frontend listener without TLS, or with
  `tls_client_auth_* != "required"`;
- the DICOMweb backend, the DIMSE backend, any `move_destinations` entry and
  the remote FHIR endpoint without TLS *and* a `tls_client_cert`;
- the admin listener on a non-loopback address without TLS and
  `require_client_cert` (the admin UI shows PHI in the patients and
  archive-browser pages);
- `[atna.audit] transport = "udp"`.

One path is decided at runtime, not in the config: the C-MOVE auto-route
`RET<port>` ([cmove.rs:61](../dimse/scp/cmove.rs)) connects to the caller's
IP without TLS. With `enforce = true` such a C-MOVE is refused with status
A801 (Move Destination unknown) and a Security Alert, since the
`move_destinations` checks above cannot see it.

All three `tls_version_mode` values meet the TLS 1.2 floor, so the version
needs no rule today. A test pins that, so adding a TLS 1.0/1.1 mode later
fails it.

Each refusal names the key to change, as the existing `tls_client_ca` check
does ([config.rs:2083](../config.rs)). The config editor shows `[atna]
enforce` and, when on, the same messages inline.

Cipher suites: rustls offers only ECDHE key exchange with AES-GCM or
ChaCha20-Poly1305, which meets the BCP195 option. It cannot offer
`TLS_RSA_WITH_AES_128_CBC_SHA`, the old DICOM/ATNA baseline. Peers that only
speak that suite cannot connect; the DCS states this (open decision 2).

Tests: one refusal per rule; a fully mutual-TLS config passes; `enforce =
false` accepts everything it accepts today.

### 6. Consistent Time [ITI-1]

No code. The gateway uses the OS clock; the manual and the DCS require the
host to run an NTP client (Windows Time service configured against the site's
NTP server, or chrony / systemd-timesyncd) with accuracy better than one
second. The Application Activity start event could carry a warning when the
OS reports the clock unsynchronised (`timedatectl` / `w32tm /query /status`);
open decision 4.

### 7. Documentation

- `doc/manual/03_configuration_reference.md`: `[atna]`, `[atna.audit]`.
- `doc/manual/05_tls.md`: a section "ATNA strict mode" with a complete
  mutual-TLS example for frontend, backend and ARR.
- `doc/manual/06_operations.md`: the spool, ARR health, NTP requirement.
  In gateway mode, configure `[atna.audit]`: the gateway's records belong
  in the site's ARR, usually the one the PACS behind it uses, and nothing
  enforces this yet (open decision 8).
- `doc/dcs/06_configuration.md` §6.6: replace *Not implemented* with the
  syslog configuration. `doc/dcs/08_security.md`: the audited events table
  (step 3), Secure Application, the cipher-suite statement, the time
  requirement.
- An IHE Integration Statement page: ATNA Secure Application with the
  options claimed (STX: TLS 1.2 floor using BCP195, ATX: TLS Syslog, ATX: UDP
  Syslog), Consistent Time Client by the OS.
- `doc/arc42`: ADR-26 "Audit trail as a dedicated path with a disk spool, not
  a log layer"; close the §11 risk.
- `doc/stride`: recommendation 8 done; `R3`, `R5`, `R7` closed for
  deployments with `[atna.audit]`. New entries: the spool is PHI at rest
  (patient IDs, query contents) with the same filesystem protection as the
  archive; the ARR connection is a new outbound path.

---

## What stays the same

- Without `[atna]`, behaviour is unchanged: no audit messages, no new
  validation, no spool directory.
- The `tracing` logs and their rotation. Audit events add one `debug!` line
  each, nothing at `info`.
- The admin UI's association list and Performance tab stay operational views,
  not audit records.

## Verification

- `cargo build --all-targets`, `cargo test`, plus the tests of steps 1, 2, 4
  and 5.
- **Schema:** validate every golden message of step 2 against the DICOM
  audit message XSD (PS3.15 A.5.1) and with the Gazelle EVS Client audit
  message validator.
- **Against an ARR:** run a reference Audit Record Repository (e.g. the
  Gazelle syslog collector, or rsyslog with `imtcp` + TLS and a client CA)
  and drive these scenarios, checking the received messages for each:
  - service start and stop;
  - a C-STORE association with two studies → two Instances Transferred, both
    legs when the backend is DICOMweb;
  - the same scenarios in gateway mode, once with a DICOMweb and once with a
    DIMSE backend, checking that the backend's own audit records (where the
    PACS emits them) match the gateway's backend leg by time, study and
    credential;
  - C-FIND, QIDO-RS, a FHIR ImagingStudy search → Query with the query
    content;
  - C-MOVE to a destination → Begin Transferring and Instances Transferred
    for the frontend leg and the move-destination leg;
  - a TLS client without a certificate under `required` → Node
    Authentication Security Alert;
  - an expired JWT → authentication Security Alert;
  - a config save in the admin UI → Software Configuration alert with the
    admin user;
  - an archive delete and a patient merge.
- **Outage:** stop the ARR, store a study, restart the gateway, start the
  ARR: all events arrive, the start/stop events in order.
- **Load:** a 2000-instance C-STORE with auditing on stays within 2 % of the
  throughput without it (`tools/` perf scripts).
- **Strict mode:** the shipped example configs fail `validate` with
  `enforce = true` and name the keys; the mutual-TLS example of step 7
  passes.

## Open decisions

1. **Spec revision.** Re-check ITI TF-2 §3.19 (required STX options and
   cipher suites) and PS3.15 A.5 (current schema, event type codes, the
   Patient Record and Security Alert subtypes) against the current releases
   before steps 2 and 5.
2. **Legacy cipher suite.** Accept that `TLS_RSA_WITH_AES_128_CBC_SHA`-only
   peers cannot connect (proposed), or add a non-rustls TLS stack for them?
   The latter is a large change for old equipment, and BCP195 discourages the
   suite anyway.
3. **Full spool.** Drop the newest events and alert (proposed), or refuse new
   associations / requests until the ARR is reachable again ("fail closed")?
   Some sites require the latter; it could be a second setting.
4. **Clock check.** Query the OS sync state and alert, or only document the
   NTP requirement?
5. **Query content.** C-FIND identifiers and QIDO-RS query strings carry
   patient names and IDs into the ARR. Always include them (the profile
   expects it), or make it configurable?
6. **Audit Log Used.** Not required of a Secure Application. Needed only if
   the admin UI ever displays audit records, which this plan does not do.
7. **Frame-by-frame retrieves.** Each WADO-RS frames or bulk data request
   is a record of its own; a viewer scrolling a large multi-frame instance
   makes hundreds. Aggregate them per caller, study and minute, or keep one
   record per request as RAD-107 auditing reads?
8. **An ARR under `enforce`.** A Secure Application sends ITI-20 to an ARR,
   but `enforce` does not require `[atna.audit]` (see *What step 5 built*).
   Proposed: with `enforce` and a relaying backend (gateway mode), refuse a
   configuration without `[atna.audit]`, naming the key; in archive mode,
   accept the local repository alone, which suits a test archive. The Audit
   trail tab's forwarding section would say so in its hint. Where the PACS
   behind the gateway runs an ARR, `[atna.audit]` normally points there, so
   the gateway's backend-leg records and the PACS's own sit side by side.
   Not built (2026-10-29): documented only.

## Amendment: TLS terminated by a reverse proxy (2026-10-29, not built)

**The problem.** A common deployment puts nginx, HAProxy or Traefik in
front of the DICOMweb and admin listeners
([plan 18](plan-18-frontend-edge-hardening.md)). The proxy does TLS and
forwards plain HTTP over loopback. Today that breaks ATNA in three ways:

- `[atna] enforce` refuses the configuration, because the listener has no
  TLS and no `required` client authentication.
- Audit records name the proxy (`127.0.0.1`) as the requesting node, with
  no certificate subject. The real client is lost.
- A failed client-certificate handshake happens in the proxy, so the
  gateway never sees it and raises no ITI-19 Security Alert.

**What ATNA asks.** ITI-19 covers links between nodes over the network. It
does not cover a hop inside one host. If the proxy runs on the gateway's
host and is run by the same administrators, the proxy and the gateway
together are the Secure Application, and a plaintext loopback hop between
them is acceptable. Two conditions follow:

1. The proxy must check client certificates (`ssl_verify_client on`, plan
   18 D9) and pass the verified identity on.
2. The gateway must accept that identity only from the proxy.

A proxy on **another host** puts a network link between the two. That link
needs mutual TLS itself: the gateway's listener keeps TLS with `required`
client auth, and the proxy presents a client certificate (nginx
`proxy_ssl_certificate`). This works today and needs no change; audit
records then name the proxy, not the end client.

### Design

**A1. Client identity from the proxy.** Two keys, on `[frontend.dicomweb]`
and on `[admin]`:

```toml
trusted_proxies    = ["127.0.0.1/32", "::1/128"]  # plan 18 step 2
client_cert_header = "X-Client-Cert"              # default: unset
```

`trusted_proxies` and the client-IP resolution are plan 18 step 2, which
this amendment needs first. `client_cert_header` names a header holding
the client certificate as URL-encoded PEM (nginx
`$ssl_client_escaped_cert`, HAProxy `ssl_c_der` base64 also accepted).

For a request from a trusted proxy, the gateway:

1. parses the certificate;
2. checks its chain against the listener's client CA (`tls_client_ca`),
   which catches a proxy left at `ssl_verify_client optional`. Revocation
   stays the proxy's job (`ssl_crl`).
3. puts its common name into the same `PeerCertificate` extension that
   `frontend_tls::PeerCertificateAcceptor` fills for a direct TLS
   connection.

Everything downstream reads `PeerCertificate`, so the auth check, the audit
`Actor::http_client` and the request log need no change.

The header is **removed** from a request whose peer is not a trusted proxy.
With `client_cert_header` set, a request from a trusted proxy without a
valid certificate gets 401, as a direct connection without a certificate
would under `required`, and raises the same Security Alert (Node
Authentication failure, with the client IP from the forwarded header).

```nginx
ssl_verify_client on;
proxy_set_header X-Client-Cert   $ssl_client_escaped_cert;
proxy_set_header X-Forwarded-For $remote_addr;
```

**A2. Strict mode.** `atna_refusals` accepts a DICOMweb or admin listener
without TLS when all of these hold:

- `bind_addr` is loopback;
- every `trusted_proxies` entry is loopback;
- `client_cert_header` is set and `tls_client_ca` is configured.

Any other plaintext listener is still refused. The refusal text names both
remedies: TLS with `required` on the listener, or loopback with
`client_cert_header`.

**A3. Audit records.** The requesting participant's network access point
is the resolved client IP, its user ID the certificate's common name. The
proxy does not appear. A gap remains: the proxy's own handshake failures (a
client with no certificate or a wrong one never reaches the gateway). The
manual says to send the proxy's error log to the ARR as well, and the
conformance statement records that these alerts come from the proxy, not
the gateway.

**A4. Web UI.** `trusted_proxies` and `client_cert_header` as fields in the
DICOMweb listener and admin sections, shown only when TLS is off.

**A5. DIMSE behind something on the same host.** DIMSE has no headers, but
two setups put a plaintext DIMSE hop on loopback:

1. **A chained gateway.** A client speaks DICOMweb over mutual TLS to a
   DICOMweb-to-DIMSE gateway, for example a second instance of this
   software in gateway mode. That gateway opens plaintext DIMSE
   associations to the archive on the same host. The gateway is an
   application, not a proxy: it uses its own AE title and audits the
   original client itself (IP, certificate name, the DICOMweb request).
   The archive records the gateway's AE at `127.0.0.1` as the requesting
   node. That split is what ATNA expects: each application audits its own
   edge, and the ARR has both records. Nothing has to be forwarded; only
   strict mode has to allow the hop, **on both sides**: the archive's
   plaintext listener, and the gateway's DIMSE backend, which
   `atna_refusals` also refuses today.
2. **A TCP proxy terminating TLS**, for example a Traefik TCP router with a
   `RequireAndVerifyClientCert` TLS option, or HAProxy in `mode tcp`. The
   archive sees `127.0.0.1` and the calling AE title. PROXY protocol, sent
   by the proxy before the association, carries the client IP:
   - Traefik sends v1 or v2 with addresses only, as far as known; whether
     a current version adds the TLS TLVs (the client certificate's name)
     has to be checked.
   - HAProxy sends the name with `send-proxy-v2-ssl-cn`.

   Two more points to check:
   - Traefik routes TCP with TLS by SNI. Many DIMSE TLS clients send none,
     so the router needs `HostSNI(*)`.
   - In this case, a client that fails the certificate check is rejected
     by the proxy; that is the same gap as A3.

The design covers both setups with one strict-mode switch and one optional
identity mechanism:

```toml
[atna]
trust_loopback = true           # default false

[frontend.dimse]
trusted_proxies = ["127.0.0.1/32", "::1/128"]
proxy_protocol  = true          # default false
```

**`trust_loopback`** is an explicit statement by the operator: whatever
connects over loopback is part of this Secure Application. That is either
a proxy that verifies client certificates, or an application that enforces
ATNA itself. The gateway cannot check that statement. With it, strict mode
accepts:

- a plaintext DIMSE listener whose `bind_addr` is loopback;
- a DIMSE or DICOMweb backend, or a move destination, whose host is a
  loopback address. This is setup 1 seen from the gateway's side.

`validate` still refuses a plaintext listener that is not on loopback. The
startup log says once that `trust_loopback` is on, and the conformance
statement names the setting. It does **not** relax A2: an HTTP proxy can
always pass the certificate, so the DICOMweb and admin listeners still
need `client_cert_header`.

**`proxy_protocol`** reads a PROXY v1 or v2 header at the start of a
connection from a trusted proxy:

- The client IP from the header replaces the peer address in limits, logs
  and audit records.
- A v2 `PP2_SUBTYPE_SSL_CN` TLV, when present, fills `PeerCertificate`,
  as a direct TLS connection does.
- A connection from a trusted proxy without a valid header is closed, and
  a connection from any other peer is read as plain DIMSE.

The header is optional under `trust_loopback`: without it the records name
`127.0.0.1`, which is accurate but not useful.

**A6. Not covered.**

- **The archive browser.** It has no login, so a proxy in front of it does
  not change the refusal.
- **Outgoing connections** (backends, move destinations, the ARR). A
  proxy in front of the gateway does not affect them.

**Security note.** On a loopback listener, any local process can connect
and set the header or a PROXY header, or, under `trust_loopback`, open a
DIMSE association with no certificate at all. Local processes are inside
the trust boundary already; they can read the config file and the TLS
keys. The manual says so.

### Build

After plan 18 step 2 (client IP), and independent of plan 44.

| # | Step | Done when |
|---|---|---|
| A1 | Header parsing and chain check; `PeerCertificate` from the header | Header from a trusted peer sets the CN; from an untrusted peer it is ignored; an unverifiable or missing certificate gives 401 and a Security Alert |
| A2 | `atna_refusals` exception | Loopback + loopback-only `trusted_proxies` + header + CA passes; a non-loopback bind, a non-loopback proxy entry, or a missing header or CA is refused, naming the key |
| A3 | Audit participant from the forwarded IP and CN | A proxied DICOMweb retrieve records the client IP and CN, not `127.0.0.1` |
| A4 | Editor fields | The fields round-trip through `ConfigDraft` |
| A5a | `[atna] trust_loopback` in `atna_refusals` | With it, a loopback DIMSE listener and a loopback backend or move destination pass; a non-loopback one is still refused; the DICOMweb and admin rules of A2 are unchanged |
| A5b | PROXY protocol v1/v2 on the DIMSE listener | A trusted peer's header sets the client IP and, with the SSL CN TLV, the CN; a trusted peer without a header is closed; an untrusted peer is read as plain DIMSE |
| A5c | Live check of the two setups | Two instances (gateway → archive over loopback) under `enforce` record the client at the gateway and the gateway's AE at the archive; a Traefik TCP router with client auth reaches the archive, with and without PROXY protocol |
| A6 | Manual and conformance statement | nginx, HAProxy and Traefik examples; `trust_loopback` and the proxy-alert gap stated |

## Later (not in this plan)

- The ATNA FHIR Feed option (`AuditEvent` per the BALP IG, sent to a FHIR
  ARR with `POST AuditEvent` or a batch Bundle), sharing the event model of
  step 1.
- Secure Node, if the gateway ships as an appliance image that owns its OS.
- Showing the audit backlog and recent alerts on a page of the admin UI.
- An Audit Record Repository inside the gateway: [plan 44](plan-44-audit-record-repository.md).
