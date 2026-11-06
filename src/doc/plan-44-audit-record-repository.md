# Plan 44 — Audit Record Repository

> *Status: **part B built 2026-11-06** on branch `atna-audit`; see *What
> part B built* below. **Part A built 2026-10-27** (A1–A5;
> A6, the documentation, written 2026-11-06: manual page
> `12_audit_log.md`, `[atna]` / `[atna.repository]` / `[atna.audit]` and
> `audit_reader` in the configuration reference, arc42 ADR-27, STRIDE §8
> "the audit repository". The DCS is unchanged: part A is not an ARR. ADR-26
> and the rest of the `[atna]` documentation are plan 43 step 7). A1: `[atna]`, `[atna.repository]` with
> `retain_days`, `audit_reader` on `[[admin.users]]`; the config editor's
> Logging → Audit trail tab came with plan 43 step 4. A2: `src/audit/repo/` (parser, store, hash chain, search, verify,
> prune). A3: `src/audit/runtime.rs`, around the frontends in
> `run_frontend`. A4: `repo/maintenance.rs`, the newest 1000 records
> verified at startup, pruning once a day. A5: the Audit page
> (`admin/audit_routes.rs`, `assets/audit.html`, `assets/audit.js`), linked
> from the dashboard, Patients and Clients. Live-checked on a scratch
> instance: Application Start, a QIDO-RS Query, the login, the page's API as
> an `audit_reader`, a full chain verification, and Audit Log Used for each
> read. Not run: Application Stop in the binary (a Windows background
> process cannot be sent Ctrl-C; the unit test covers it). Deviations: the
> hash also covers `origin`, `origin_subject` and `transport`, which are not
> derived from `raw`; the child tables have an index on `seq` and no
> `REFERENCES` constraint; `audit_source_id` and `enterprise_site_id` sit in
> `[atna]`, as they label every destination; the default database is
> `audit/<instance>.db`, since instances may share a folder; the writer
> takes what is queued (up to 500) instead of waiting up to 200 ms; an
> unopenable repository stops the start; `audit_reader` is required only
> under `[atna] enforce` (2026-10-28), otherwise whoever may use the admin
> UI reads the log, recorded under the account or "admin UI without
> login"; under `enforce` without admin accounts nobody may read it; pruning is recorded as Audit Log
> Used by the gateway and a broken chain as a Use of Restricted Function
> alert, outcome major failure, until open decision 1 settles the codes; the
> verification runs inside the request rather than polled. Depends on plan
> 43 (event model, encoder, sender). Based on IHE ITI TF-1 §9 (ATNA), ITI
> TF-2 §3.20 (Record Audit Event [ITI-20]), the RESTful ATNA transactions
> Retrieve ATNA Audit Event [ITI-81] and Record Audit Event FHIR feed, and
> DICOM PS3.15 Annex A.5. As in plan 43, the details have to be re-checked
> against the current revisions before building parts B and C (open
> decision 1).*

### What part B built

- **Config:** `listen_tls`, `listen_udp`, `allowed_networks` on
  `[atna.repository]`, with `validate` rules: addresses and networks parse
  (a small `IpNetwork` in `config.rs`, no crate); `listen_tls` needs
  `[frontend] tls_cert`, `tls_key` and `tls_client_ca`; `[atna.audit]`
  pointing at this instance's own listener (a loopback name or address,
  or the bind address, with the same port and transport) is refused.
  `[atna] enforce` refuses `listen_udp`. All three fields are on the
  editor's Audit trail tab.
- **B1, `src/audit/repo/receive.rs`:** a TLS listener (the frontend
  certificate, client certificate required against `tls_client_ca` and
  `tls_crl`, TLS 1.3 and 1.2 whatever `tls_version_mode` says) reading
  RFC 5425 octet-counted frames, and a UDP listener, one record per
  datagram. `allowed_networks` before the handshake and per datagram.
  Origin is the sender's `ip:port` (IPv4-mapped addresses canonicalised),
  `origin_subject` the certificate's full subject DN (`pki::subject`, new).
  An oversized frame is read to the end and stored cut to `max_message + 1`
  bytes, so the store flags it truncated. A malformed frame header stores
  what was read, closes the connection and raises a Use of Restricted
  Function alert; a connection closed inside a message stores what came.
  TLS senders get back-pressure (the listener awaits the bounded queue);
  UDP datagrams are dropped and counted per sender when it is full, and
  the loss is an Audit Recording Stopped alert (`audit-receiver-udp`).
  A refused handshake is a Node Authentication alert, a sender outside
  `allowed_networks` a Use of Restricted Function alert, both through
  the existing per-peer rate limit. At most 256 TLS connections at once.
- **Writer:** its own task, batches of up to 500, through
  `AuditRepo::insert_reporting` (new: says per record whether it parsed),
  so the same lock-guarded writer connection keeps one chain with the
  gateway's own events.
- **B2:** received messages are appended to plan 43's spool as raw bytes,
  unchanged. No new spool record type was needed: the spool holds whole
  syslog messages and the sender frames them. Loop guard: a message
  whose origin address is one of the remote ARR's resolved addresses is
  not forwarded.
- **B3:** `GET /api/audit/verify` returns `receiving`: the bound listener
  addresses, UDP drops, refusals, and per sender (by address) the
  certificate subject, records in the last hour (per-minute buckets),
  total, parse errors, drops and last message. The Audit page shows it as
  a Receiving panel; clicking a sender fills the new *Sent from* search
  field. The `origin` filter now matches a sender's address on any port.
- **Startup and shutdown:** the receiver starts in `run_frontend` after
  the audit context exists (it raises alerts through it) and stops before
  the audit runtime, so its queue is stored before Application Stop. A
  listener that cannot be bound stops the start, after recording
  Application Stop.
- Also: the spool folder is now `0700` on Unix (plan 43 step 7 found it
  was not).

Tests: frame reading (octet counts, oversize, every malformed case); the
per-source status; the gateway's own sender delivering over mutual TLS to
the receiver, with origin, subject, a non-IHE message stored, and the
chain intact; a sender without a certificate refused and alerted; UDP
refused outside `allowed_networks`, stored and forwarded unchanged inside,
and not forwarded back to its origin; the origin filter; the config rules;
the editor round trip.

Not done: the back-pressure test (a TLS sender slowed with nothing lost),
the part B load test, and a live run of two instances or `logger` /
`openssl s_client` against the binary. The 3 onboarding tests and 1 tray
test that fail on Windows (path separators) fail the same way without
these changes. Open decision 1 (alert codes for a malformed frame or a
refused network) is still open; both use Use of Restricted Function.

## Build order

Built interleaved with plan 43; the order is in
[plan 43, *Build order*](plan-43-atna-audit.md#build-order-plans-43-and-44-together).
In short: 43 steps 1–2, then A2, A1 + A3, 43 step 3, A4 + A5, 43 steps 4–5,
then parts B and C.

## Context

Plan 43 makes the gateway a Secure Application that *sends* audit messages
to an Audit Record Repository (ARR). Many sites that would run this gateway
have no ARR at all, so the messages would have nowhere to go. This plan adds
the ARR actor to the gateway itself.

The goal is a **site-wide** repository that other systems (modalities,
viewers, the PACS) send to. It is built in three parts so that the first is
small and useful on its own:

| Part | Scope | Who sends |
|---|---|---|
| **A** (this plan, built first) | Store, retention, tamper evidence, admin UI page, forwarding | The gateway itself, in process |
| **B** | ITI-20 receiver: syslog over TLS and UDP, foreign messages | Any node on the site |
| **C** | ITI-81 search and the FHIR feed on the FHIR frontend | Any node; any consumer reading audit records |

Parts B and C are specified here at the level needed to make part A's
schema and module boundaries fit them, so they need no migration. They get
their own status lines when built.

### Design decisions

1. **One ingest path for every record.** Whatever its origin (in process,
   TLS, UDP, FHIR), a record enters as raw bytes plus an `Origin`, is parsed
   by the same code, and is stored by the same writer. In part A the
   gateway's own events are encoded by plan 43's encoder and parsed back. That
   costs a little CPU on a low-volume path and means the parser that part B
   relies on is exercised from day one.
2. **The raw message is the record.** The original bytes are stored
   unchanged. Parsed columns exist only to search and display. A message that
   does not parse is still stored, with `parse_error` set; ATNA requires an
   ARR to accept messages it does not understand.
3. **Independent of the backend mode.** The repository is a separate SQLite
   database under the instance directory, not a table in the archive index.
   It works with a DICOMweb or DIMSE backend too. Deleting studies, archive
   reconciliation and patient merges never touch it, and audit writes do not
   compete with the archive's writer.
4. **Tamper evident, not tamper proof.** Every record carries a SHA-256
   hash over the previous record's hash and its own content. An edit or
   deletion in the middle breaks the chain, and the admin page can verify it.
   Someone with full access to the host can rebuild the whole chain; only an
   external copy guards against that (design decision 6 and open decision 3).
   The plan does not claim more than this.
5. **Reading the log is audited.** Every search or record view on the admin
   page, and later every ITI-81 search, stores an *Audit Log Used* (110101)
   event naming the user and the query. Only admin users with
   `audit_reader = true` can read the log.
6. **Forwarding is plan 43's sender.** With both `[atna.repository]` and
   `[atna.audit]` configured, the gateway stores locally *and* sends to the
   remote ARR through plan 43's spool. In part B, received foreign messages
   are forwarded the same way, unchanged. A site can therefore use the gateway
   as a local buffer and keep the authoritative copy elsewhere.
7. **Batched writes.** One writer task takes records from a bounded channel
   and commits them in a single transaction per batch (up to 500 records or
   200 ms). Readers use a WAL connection pool, as
   [archive/pool.rs](../archive/pool.rs) does.

---

## Configuration

```toml
[atna.repository]
enabled      = true
db           = "audit/<instance>.db" # default; relative to the config file
retain_days  = 2190                 # 6 years; 0 keeps everything
max_message  = 65536                # bytes; larger messages are stored truncated and flagged

# Part B: listeners. Absent = no network receiver.
listen_tls   = "0.0.0.0:6514"       # RFC 5425; uses [frontend] tls_cert/tls_key/tls_client_ca
listen_udp   = "0.0.0.0:514"        # RFC 5426
allowed_networks = ["10.20.0.0/16"] # optional source filter for both listeners

[[admin.users]]
name          = "auditor"
password_hash = "..."
audit_reader  = true                # new; default false
```

- `validate`: the TLS listener requires `[frontend] tls_cert`, `tls_key` and
  `tls_client_ca` (the ARR authenticates its senders, ITI-19). With `[atna]
  enforce = true` (plan 43) `listen_udp` is refused.
- `[atna.repository]` alone, without `[atna.audit]`, is valid: the gateway
  stores its own events and forwards nowhere.
- Without `[atna.audit]`, plan 43's sink is still created when the
  repository is on, with the local store as its only destination.

---

## Part A — local repository

### A1. Config: `src/config.rs`

- `AtnaConfig` (plan 43) gets `repository: Option<RepositoryConfig>`.
- `AdminUserConfig` gets `audit_reader: bool` (`#[serde(default)]`).
- Path anchoring of `db` against the instance directory; `validate` rules as
  above.
- Config editor ([draft.rs](../config_edit/draft.rs),
  [form.rs](../admin/form.rs)): a "Repository" group under ATNA; the
  `audit_reader` checkbox on admin users.

### A2. Store: `src/audit/repo/schema.rs`, `store.rs` (new)

```sql
CREATE TABLE IF NOT EXISTS records (
    seq            INTEGER PRIMARY KEY,
    received_at    INTEGER NOT NULL,   -- ms since epoch, gateway clock
    event_time     INTEGER,            -- ms since epoch, from the message; NULL if unparsed
    origin         TEXT    NOT NULL,   -- 'local' | peer IP:port
    origin_subject TEXT,               -- TLS client certificate subject (part B)
    transport      TEXT    NOT NULL,   -- 'local' | 'tls' | 'udp' | 'fhir'
    format         TEXT    NOT NULL,   -- 'dicom-xml' | 'fhir-json' | 'other'
    event_id       TEXT,               -- code^system, e.g. '110104^DCM'
    event_types    TEXT,               -- JSON array of code^system
    action         TEXT,               -- C R U D E
    outcome        INTEGER,            -- 0 4 8 12
    source_id      TEXT,               -- AuditSourceID
    site_id        TEXT,               -- AuditEnterpriseSiteID
    parse_error    TEXT,
    truncated      INTEGER NOT NULL DEFAULT 0,
    raw            BLOB    NOT NULL,
    hash           BLOB    NOT NULL    -- SHA-256(prev hash || seq || received_at || origin || origin_subject || transport || raw)
);
CREATE INDEX IF NOT EXISTS idx_records_time   ON records(event_time);
CREATE INDEX IF NOT EXISTS idx_records_event  ON records(event_id, event_time);
CREATE INDEX IF NOT EXISTS idx_records_source ON records(source_id, event_time);

CREATE TABLE IF NOT EXISTS participants (
    seq INTEGER NOT NULL REFERENCES records(seq),
    user_id TEXT, alt_user_id TEXT, user_name TEXT,
    is_requestor INTEGER, role TEXT, net_access_point TEXT
);
CREATE INDEX IF NOT EXISTS idx_participants_user ON participants(user_id);

CREATE TABLE IF NOT EXISTS objects (
    seq INTEGER NOT NULL REFERENCES records(seq),
    type INTEGER, role INTEGER, id_type TEXT, id TEXT, name TEXT
);
CREATE INDEX IF NOT EXISTS idx_objects_id ON objects(id_type, id);

CREATE TABLE IF NOT EXISTS chain (
    id          INTEGER PRIMARY KEY CHECK (id = 1),
    anchor_seq  INTEGER NOT NULL,  -- last pruned seq, 0 initially
    anchor_hash BLOB    NOT NULL   -- its hash; the chain restarts from here
);
```

- `parse.rs`: PS3.15 A.5 XML into the columns and the two child tables.
  This needs a real XML parser, unlike plan 43's writer, because foreign
  messages vary: add `quick-xml`. Patient IDs (`id_type` 2) and Study
  Instance UIDs (`110180`) are the object ids the admin page filters on.
- `store.rs`: `AuditRepo::open`, the writer task of design decision 7,
  `search(Filter, Page) -> Vec<RecordSummary>`, `get(seq) -> Record`,
  `verify(range) -> VerifyResult`, `prune(retain_days)`.
- The database file and its directory are created with mode `0700` on
  Unix; on Windows they inherit the instance directory's ACL, as the
  retrieve cache does.
- A full writer channel blocks the *sender* side for local events only up
  to 50 ms, then drops and counts, as plan 43's design decision 3 does. It
  never blocks a DICOM or HTTP handler.

Tests: round trip of every plan 43 golden message through parse and
store; an unparsable message is stored with `parse_error`; the chain
verifies after 10 000 inserts and fails at the exact seq after one `raw` is
changed or one row deleted; a batch is one transaction.

### A3. Sink wiring: `src/audit/mod.rs`

- Plan 43's `AuditSink` gets a list of destinations: `LocalRepo` (encode,
  then `AuditRepo::ingest` with `Origin::Local`) and `Remote` (plan 43's
  spool and sender). Each is optional; both may be present.
- Startup and shutdown order: the repository opens before the first
  Application Activity start event and closes after the stop event.

### A4. Retention and verification: `src/audit/repo/maintenance.rs`

- Daily task: `prune(retain_days)` deletes records with `received_at`
  older than the limit, oldest first, and moves the chain anchor to the last
  deleted record in the same transaction. Pruning is itself an audit event
  (event code per open decision 1) with the seq range removed.
- `verify` walks the chain from the anchor in pages, so a large log does not
  hold a read transaction for minutes. On startup only the last 1000 records
  are checked; the full check runs from the admin page.
- A verification failure is an `error!`, a Security Alert into the
  repository itself, and a red banner on the admin page.

### A5. Admin UI: `src/admin/audit_routes.rs` (new)

| Route | Returns |
|---|---|
| `GET /audit` | The page (search form, result table, detail pane) |
| `GET /api/audit/records` | Search: `from`, `to`, `event`, `outcome`, `user`, `patient`, `study`, `source`, `origin`, `parse_error`, `cursor`, `limit` |
| `GET /api/audit/records/{seq}` | One record: parsed fields plus the raw message |
| `POST /api/audit/verify` | Starts a full chain check; result polled on the same route with `GET` |

- All four require a session whose user has `audit_reader`; others get
  `403` and the nav entry is hidden. Each search and each record view stores
  an Audit Log Used event (design decision 5).
- The table shows time, event, outcome, user, source and patient / study;
  the detail pane shows the participants, the objects and the pretty-printed
  XML. The page follows [patients_routes.rs](../admin/patients_routes.rs):
  static HTML, a JS asset, JSON API, cursor paging on `seq`.
- Export (CSV / raw XML zip) is not in part A; see *Later*.

Tests: a user without `audit_reader` gets `403` on every route; a search
stores exactly one Audit Log Used; filters by patient and by study match the
objects table.

### A6. Documentation

- `doc/manual`: a page "Audit repository": enabling it, the `audit_reader`
  role, reading and verifying the log, retention, forwarding.
- `doc/manual/03_configuration_reference.md`: `[atna.repository]`,
  `audit_reader`.
- `doc/dcs`: Integration Statement adds ATNA Audit Record Repository (part
  B onward; part A alone is not an ARR in IHE terms, because it receives no
  ITI-20).
- `doc/arc42`: ADR-27 "Audit repository: separate database, raw message as
  the record, hash chain".
- `doc/stride`: the audit database is PHI at rest, readable by
  `audit_reader` users; the hash chain is tamper *evidence* only; the
  `audit_reader` role is a new privilege.

---

## Part B — ITI-20 receiver (site-wide)

### B1. Listeners: `src/audit/repo/receive.rs`

- **TLS** (RFC 5425): `tokio-rustls` acceptor from the frontend
  certificate, client certificate *required* and verified against
  `tls_client_ca` (the gateway CA from plan 31 issues the senders'
  certificates). Octet-counting framing; a frame over `max_message` is read
  to the end, stored truncated and flagged. A malformed frame header closes
  the connection after storing what was read, with a Security Alert.
- **UDP** (RFC 5426): one record per datagram.
- `allowed_networks`, when set, is checked before the TLS handshake and on
  every datagram.
- Back-pressure: TLS stops reading when the writer channel is full, so TCP
  slows the sender; UDP drops and counts per source.
- Origin: peer address and, for TLS, the certificate subject, stored in
  `origin` / `origin_subject`. The ARR does *not* trust `AuditSourceID` in
  the message to say who sent it.
- Every RFC 5424 message is stored, including ones whose MSGID is not
  `IHE+RFC-3881` (`format = 'other'`); ATNA requires this.

### B2. Forwarding foreign messages

- With `[atna.audit]` configured, each received message is also handed to
  plan 43's spool as raw bytes, unchanged, in a new spool record type.
  Gateway events and foreign events share the spool and its limits.
- Loop guard: a message is not forwarded to an ARR whose address is its
  origin, and two gateways must not forward to each other (documented; a
  config check refuses the obvious case of `[atna.audit] host` resolving to
  this instance).

### B3. Admin UI

- Status area: listener state, records received per source in the last
  hour, dropped UDP count, sources with parse errors.
- The search gets an "origin" filter (already in A5's API).

Tests: a TLS sender without a client certificate is refused at the
handshake and alerted; frames split across reads are reassembled; an
oversized frame is stored truncated; a non-IHE syslog message is stored;
under writer back-pressure the TLS sender slows and nothing is lost.

## Part C — ITI-81 and the FHIR feed

- `GET {fhir}/AuditEvent` on the FHIR frontend
  ([fhir/mod.rs](../fhir/mod.rs) `build_fhir_router`), with the ITI-81
  search parameters (`date`, `address`, `patient.identifier`, `entity`,
  `entity-type`, `entity-role`, `source`, `type`, `subtype`, `outcome`,
  `agent`; to be checked, open decision 1), mapped onto the indexed columns
  and child tables.
- `GET {fhir}/AuditEvent/{seq}`.
- DICOM XML → `AuditEvent` conversion following the ITI-81 mapping table,
  done on read; `fhir-json` records are returned as stored.
- `POST {fhir}/AuditEvent` and a `transaction` / `batch` Bundle of them:
  the FHIR feed option. Stored with `format = 'fhir-json'`, parsed into the
  same columns.
- Access: the FHIR frontend's JWT auth. Reading audit records needs a
  token that carries an audit scope, which does not exist yet (open
  decision 4). Every ITI-81 search stores an Audit Log Used event.
- `fhir.mode = "local"` today requires the archive backend; the
  `AuditEvent` routes are mounted whenever the repository is on, which means
  splitting that condition in the router.

---

## What stays the same

- Without `[atna.repository]`, plan 43 behaves as planned: send only.
- The archive index, its schema and its retention (`changes_retain`).
- The FHIR resources other than `AuditEvent`.
- Admin users without `audit_reader` see no change apart from the hidden
  nav entry.

## Verification

- `cargo build --all-targets`, `cargo test`, plus the tests of A2, A5
  and B1.
- **Part A, end to end:** enable the repository, run plan 43's scenario
  list (start, C-STORE, C-FIND, C-MOVE, failed TLS client, config save,
  delete, patient merge, stop). Every event is on the admin page with the
  right participants and objects; searching by patient ID finds the
  C-STORE and the C-FIND; each search added one Audit Log Used.
- **Tamper evidence:** change one `raw` value with `sqlite3`, run Verify:
  it reports that seq. Delete one row: it reports the gap.
- **Retention:** with `retain_days = 1` and backdated test rows, the prune
  removes them, moves the anchor, and Verify still passes.
- **Forwarding:** with `[atna.audit]` pointed at an rsyslog TLS
  collector, every local record also arrives there.
- **Part B:** send messages from a second gateway instance (plan 43) and
  from `logger --rfc5424 --octet-count` over `openssl s_client` and over
  UDP. All are stored, with the right origin and certificate subject.
- **Part B load:** 500 messages per second over TLS for 10 minutes from
  five senders: nothing lost, archive C-STORE throughput on the same
  instance within 5 % of the baseline.
- **Part C:** the HL7 FHIR validator with the IHE ITI RESTful ATNA package
  on `AuditEvent` search results for each plan 43 event type. No errors.

## Open decisions

1. **Spec details.** Check the ITI-81 search parameters and DICOM →
   AuditEvent mapping, and which event code fits pruning (an Audit Log Used
   with action D, or a Security Alert), against the current RESTful ATNA
   and PS3.15 releases.
2. **Default retention.** Six years (`2190`) is a common regulatory
   minimum, not an IHE requirement. Keep it as the default, or `0` (keep
   everything) and leave the choice to the site?
3. **External chain anchoring.** Send the current chain head (seq + hash)
   hourly to the remote ARR and the log, so a rebuilt chain is detectable
   from outside the host? Cheap, but only useful where a remote ARR exists.
4. **ITI-81 access.** Add a scope claim to the gateway's JWTs (plan 3 / 7),
   or allow ITI-81 only with an mTLS client certificate on a configured
   list?
5. **Repository without the admin UI.** With `[admin] enabled = false`
   nothing can read the log before part C. Allow it (write-only store,
   forwarded elsewhere) or refuse it in `validate`?

## Later (not in this plan)

- Export of a search result as CSV or as a zip of raw messages, itself an
  Audit Log Used event.
- Alert rules on incoming records (repeated authentication failures from
  one source, a node that stopped sending).
- A separate retention per source or event type.
- Running the repository as its own instance type without any DICOM
  frontend, for sites that want the ARR on a different host from the
  gateway.
